//! Running ffmpeg and ffprobe: one runner (time limit, killed when dropped,
//! the reason from stderr, a Landlock sandbox) and one probe for what
//! thumbnails and similarity need to know about a file.
//!
//! Every child is sandboxed because it parses files from the internet: it
//! may read only its inputs (the `-i` arguments) and the system's programs
//! and libraries, write only its output directory, and make no TCP
//! connections. Inputs may only use the `file` and `pipe` protocols, so a
//! playlist inside a file can't point ffmpeg somewhere else. On kernels
//! without Landlock (before 6.7 for the TCP part) the children run with
//! what the kernel offers, and [`log_tools`] warns at startup.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use landlock::{
    ABI, Access as _, AccessFs, AccessNet, LandlockStatus, RestrictSelf, Ruleset, RulesetAttr as _,
    RulesetCreated, RulesetCreatedAttr as _, RulesetError, path_beneath_rules,
};
use tokio::{io::AsyncReadExt as _, process::Command};

pub use crate::settings::{FFMPEG, FFPROBE};

/// Why a run did not succeed.
#[derive(Debug)]
pub enum RunError {
    /// The program could not be started: not the file's fault.
    Start(io::Error),
    /// It exited unsuccessfully, giving the last line it wrote to stderr.
    Exit { status: ExitStatus, error: String },
    /// Waiting for it failed.
    Wait(io::Error),
    /// It ran out of time and was killed.
    TimedOut,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Start(e) => write!(f, "could not start ({e})"),
            RunError::Exit { status, error } => write!(f, "{status}: {error}"),
            RunError::Wait(e) => write!(f, "{e}"),
            RunError::TimedOut => f.write_str("timed out"),
        }
    }
}

/// The Landlock ABI the sandbox is written for: 4 (Linux 6.7) is the first
/// that can block TCP.
const LANDLOCK_ABI: ABI = ABI::V4;

/// What every child may read and execute besides its inputs: programs,
/// libraries and what the loader and libavutil look at. Missing ones are
/// skipped. An ffmpeg installed elsewhere (say `/opt`) can't be started.
const SYSTEM_PATHS: [&str; 12] = [
    "/usr",
    "/bin",
    "/lib",
    "/lib32",
    "/lib64",
    "/nix/store",
    "/etc/ld.so.cache",
    "/etc/ld.so.preload",
    "/etc/localtime",
    "/dev/null",
    "/dev/urandom",
    "/sys/devices/system/cpu",
];

/// Runs `program` with `args` for at most `timeout`, handing its stdout to
/// `on_stdout` as it arrives. The process is killed if it runs out of time
/// or the future is dropped.
///
/// It runs sandboxed (see the module docs): it reads the files given after
/// `-i`, each of which gets `-protocol_whitelist file,pipe` in front, and
/// writes only in `output_dir`, if any; stdout is a pipe.
pub async fn run<S: AsRef<OsStr>>(
    program: &OsStr,
    args: impl IntoIterator<Item = S>,
    output_dir: Option<&Path>,
    timeout: Duration,
    mut on_stdout: impl FnMut(&[u8]),
) -> Result<(), RunError> {
    let mut argv: Vec<&OsStr> = Vec::new();
    let mut inputs: Vec<&OsStr> = Vec::new();
    let args: Vec<S> = args.into_iter().collect();
    let mut after_i = false;
    for arg in &args {
        let arg = arg.as_ref();
        if after_i {
            inputs.push(arg);
        }
        after_i = arg == "-i";
        if after_i {
            argv.extend(["-protocol_whitelist", "file,pipe"].map(OsStr::new));
        }
        argv.push(arg);
    }
    let mut ruleset = Some(sandbox(&inputs, output_dir).map_err(|e| {
        RunError::Start(io::Error::other(format!(
            "could not build the sandbox: {e}"
        )))
    })?);
    let mut command = Command::new(program);
    command
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[expect(
        unsafe_code,
        reason = "pre_exec is the only way to sandbox the child alone"
    )]
    // SAFETY: the closure runs in the child between fork and exec, where
    // only async-signal-safe work is allowed. The ruleset was built above;
    // `restrict_self` only makes the `prctl` and `landlock_restrict_self`
    // system calls and closes the ruleset's descriptor, and the error is
    // made without allocating.
    unsafe {
        command.pre_exec(
            move || match ruleset.take().map(RulesetCreated::restrict_self) {
                Some(Err(_)) => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                _ => Ok(()),
            },
        );
    }
    let mut child = command.spawn().map_err(RunError::Start)?;
    let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
    let work = async {
        let read_err = async {
            let mut buf = Vec::new();
            if let Some(e) = stderr.as_mut() {
                let _ = e.read_to_end(&mut buf).await;
            }
            buf
        };
        let read_out = async {
            if let Some(out) = stdout.as_mut() {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match out.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => on_stdout(buf.get(..n).unwrap_or_default()),
                    }
                }
            }
        };
        let (err, ()) = tokio::join!(read_err, read_out);
        (child.wait().await, err)
    };
    match tokio::time::timeout(timeout, work).await {
        Ok((Ok(status), _)) if status.success() => Ok(()),
        Ok((Ok(status), err)) => Err(RunError::Exit {
            status,
            error: last_line(&err),
        }),
        Ok((Err(e), _)) => Err(RunError::Wait(e)),
        Err(_) => Err(RunError::TimedOut),
    }
}

/// The Landlock rules for one child, built before forking. Best effort
/// (the crate's default): what the kernel doesn't support is left out.
fn sandbox(inputs: &[&OsStr], output_dir: Option<&Path>) -> Result<RulesetCreated, RulesetError> {
    let read = AccessFs::from_read(LANDLOCK_ABI);
    let write =
        read | AccessFs::WriteFile | AccessFs::MakeReg | AccessFs::RemoveFile | AccessFs::Truncate;
    Ruleset::default()
        .handle_access(AccessFs::from_all(LANDLOCK_ABI))?
        .handle_access(AccessNet::from_all(LANDLOCK_ABI))?
        .create()?
        .add_rules(path_beneath_rules(SYSTEM_PATHS, read))?
        .add_rules(path_beneath_rules(inputs, AccessFs::ReadFile))?
        .add_rules(path_beneath_rules(output_dir, write))
}

/// What the kernel offers. Only reads its Landlock version: no
/// `no_new_privs`, no flags.
fn landlock_status() -> Result<LandlockStatus, RulesetError> {
    RestrictSelf::default()
        .no_new_privs(false)
        .apply()
        .map(|s| s.landlock)
}

/// The last non-empty line a tool wrote to stderr: with `-v error`, the
/// reason it gave up.
fn last_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
}

/// Logs which ffmpeg and ffprobe will be used, once at startup, and warns
/// if the kernel can't sandbox them fully.
pub fn log_tools() {
    tracing::info!(
        ffmpeg = %Path::new(&*FFMPEG).display(),
        ffprobe = %Path::new(&*FFPROBE).display(),
        "media tools"
    );
    match landlock_status() {
        Ok(LandlockStatus::Available { effective_abi, .. }) if effective_abi >= LANDLOCK_ABI => {}
        Ok(LandlockStatus::Available { effective_abi, .. }) => tracing::warn!(
            abi = effective_abi as i32,
            "this kernel's Landlock can't block ffmpeg's network access (needs Linux 6.7+); \
             file access is still sandboxed"
        ),
        status => tracing::warn!(
            ?status,
            "Landlock is unavailable, so ffmpeg and ffprobe run unsandboxed; \
             enable it (Linux 6.7+, lsm=landlock) to confine them to their files"
        ),
    }
}

/// What `ffprobe` says about a file.
#[derive(Debug, Default, PartialEq)]
pub struct Probe {
    /// Container duration in seconds, if known and positive.
    pub duration: Option<f64>,
    /// ffmpeg stream index of an embedded cover image (`attached_pic`).
    pub cover_stream: Option<u32>,
    /// The first real (non-cover) video stream with a size.
    pub video: Option<VideoStream>,
    /// Whether there is an audio stream.
    pub audio: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct VideoStream {
    /// ffmpeg stream index.
    pub index: u32,
    /// The size as the picture shows, which is how ffmpeg decodes it: a
    /// stream turned a quarter (a phone video stored sideways) has its
    /// stored width and height swapped.
    pub width: u32,
    pub height: u32,
    /// Average frame rate; 0 if unknown.
    pub fps: f64,
}

/// One `ffprobe` call for the duration and the streams of `path`.
pub async fn probe(path: &Path, timeout: Duration) -> Result<Probe, RunError> {
    let mut out = Vec::new();
    let args = [
        "-v",
        "error",
        "-show_entries",
        "format=duration:stream=index,codec_type,width,height,avg_frame_rate:stream_disposition=attached_pic:stream_side_data=rotation",
        "-of",
        "flat=s=_",
        "-i",
    ]
    .map(OsStr::new);
    run(
        &FFPROBE,
        args.into_iter().chain([path.as_os_str()]),
        None,
        timeout,
        |b| out.extend_from_slice(b),
    )
    .await?;
    Ok(parse_probe(&String::from_utf8_lossy(&out)))
}

/// Parses `ffprobe -of flat=s=_` output, e.g.
/// `streams_stream_1_disposition_attached_pic=1` / `format_duration="20.0"`.
fn parse_probe(out: &str) -> Probe {
    #[derive(Default)]
    struct Stream {
        index: Option<u32>,
        kind: String,
        cover: bool,
        width: u32,
        height: u32,
        fps: f64,
        /// Degrees, from the display matrix side data.
        rotation: i64,
    }
    let mut duration = None;
    let mut streams: BTreeMap<u32, Stream> = BTreeMap::new();
    for line in out.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let val = val.trim().trim_matches('"');
        if key == "format_duration" {
            duration = val
                .parse::<f64>()
                .ok()
                .filter(|d| d.is_finite() && *d > 0.0);
        } else if let Some(rest) = key.strip_prefix("streams_stream_")
            && let Some((n, field)) = rest.split_once('_')
            && let Ok(n) = n.parse::<u32>()
        {
            let st = streams.entry(n).or_default();
            match field {
                "index" => st.index = val.parse().ok(),
                "codec_type" => st.kind = val.to_owned(),
                "disposition_attached_pic" => st.cover = val == "1",
                "width" => st.width = val.parse().unwrap_or(0),
                "height" => st.height = val.parse().unwrap_or(0),
                "avg_frame_rate" => st.fps = parse_rate(val),
                f if f.starts_with("side_data_list_") && f.ends_with("_rotation") => {
                    st.rotation = val.parse::<f64>().map_or(0, |d| d.round() as i64);
                }
                _ => {}
            }
        }
    }
    let cover_stream = streams
        .iter()
        .find(|(_, s)| s.kind == "video" && s.cover)
        .map(|(n, s)| s.index.unwrap_or(*n));
    let video = streams
        .iter()
        .find(|(_, s)| s.kind == "video" && !s.cover && s.width > 0 && s.height > 0)
        .map(|(n, s)| {
            let quarter = s.rotation.rem_euclid(180) == 90;
            let (width, height) = if quarter {
                (s.height, s.width)
            } else {
                (s.width, s.height)
            };
            VideoStream {
                index: s.index.unwrap_or(*n),
                width,
                height,
                fps: s.fps,
            }
        });
    Probe {
        duration,
        cover_stream,
        video,
        audio: streams.values().any(|s| s.kind == "audio"),
    }
}

/// `"30000/1001"` → 29.97; anything unusable → 0.
fn parse_rate(s: &str) -> f64 {
    let rate = match s.split_once('/') {
        Some((n, d)) => match (n.parse::<f64>(), d.parse::<f64>()) {
            (Ok(n), Ok(d)) if d != 0.0 => n / d,
            _ => 0.0,
        },
        None => s.parse().unwrap_or(0.0),
    };
    if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{clip, have_ffmpeg, scratch};

    #[test]
    fn probe_finds_cover_video_and_audio() {
        let out = r#"streams_stream_0_index=0
streams_stream_0_codec_type="video"
streams_stream_0_width=600
streams_stream_0_height=600
streams_stream_0_avg_frame_rate="0/0"
streams_stream_0_disposition_attached_pic=1
streams_stream_1_index=1
streams_stream_1_codec_type="audio"
streams_stream_1_avg_frame_rate="0/0"
streams_stream_1_disposition_attached_pic=0
streams_stream_2_index=2
streams_stream_2_codec_type="video"
streams_stream_2_width=1920
streams_stream_2_height=1080
streams_stream_2_avg_frame_rate="30000/1001"
streams_stream_2_disposition_attached_pic=0
format_duration="12.5"
"#;
        let p = parse_probe(out);
        assert_eq!(p.duration, Some(12.5));
        assert_eq!(p.cover_stream, Some(0));
        assert!(p.audio);
        let v = p.video.unwrap();
        assert_eq!((v.index, v.width, v.height), (2, 1920, 1080));
        assert!((v.fps - 29.97).abs() < 0.01);
    }

    #[test]
    fn a_quarter_turn_swaps_the_size() {
        for (rotation, size) in [
            ("90", (1080, 1920)),
            ("-90", (1080, 1920)),
            ("180", (1920, 1080)),
        ] {
            let out = format!(
                "streams_stream_0_index=0\nstreams_stream_0_codec_type=\"video\"\n\
                 streams_stream_0_width=1920\nstreams_stream_0_height=1080\n\
                 streams_stream_0_side_data_list_side_data_0_rotation={rotation}\n"
            );
            let v = parse_probe(&out).video.unwrap();
            assert_eq!((v.width, v.height), size, "{rotation}");
        }
    }

    #[test]
    fn probe_without_video_or_duration() {
        let p = parse_probe(
            "streams_stream_0_index=0\nstreams_stream_0_codec_type=\"audio\"\nformat_duration=\"N/A\"\n",
        );
        assert_eq!(
            p,
            Probe {
                audio: true,
                ..Probe::default()
            }
        );
        assert_eq!(parse_probe(""), Probe::default());
    }

    #[test]
    fn attached_pic_must_be_video_and_duration_positive() {
        let out = "streams_stream_0_codec_type=\"attachment\"\n\
            streams_stream_0_disposition_attached_pic=1\n\
            format_duration=\"0.000000\"\n";
        assert_eq!(parse_probe(out), Probe::default());
    }

    #[test]
    fn rates() {
        assert_eq!(parse_rate("30/1"), 30.0);
        assert_eq!(parse_rate("0/0"), 0.0);
        assert_eq!(parse_rate("25"), 25.0);
        assert_eq!(parse_rate("x"), 0.0);
        assert_eq!(parse_rate("-1/1"), 0.0);
    }

    #[test]
    fn last_line_skips_blank_tail_and_caps_length() {
        assert_eq!(last_line(b"first\n  second  \n\n"), "second");
        assert_eq!(last_line(b""), "");
        assert_eq!(last_line("x".repeat(400).as_bytes()).len(), 300);
    }

    #[tokio::test]
    async fn run_reports_missing_program_failure_and_timeout() {
        let missing = run(
            OsStr::new("/nonexistent/lewdex-tool"),
            ["-version"],
            None,
            Duration::from_secs(5),
            |_| {},
        )
        .await;
        assert!(matches!(missing, Err(RunError::Start(_))));
        if !have_ffmpeg() {
            return;
        }
        let mut out = Vec::new();
        run(&FFMPEG, ["-version"], None, Duration::from_secs(10), |b| {
            out.extend_from_slice(b);
        })
        .await
        .unwrap();
        assert!(String::from_utf8_lossy(&out).starts_with("ffmpeg version"));
        let bad = run(
            &FFPROBE,
            ["-v", "error", "-i", "/nonexistent/x.mp4"],
            None,
            Duration::from_secs(10),
            |_| {},
        )
        .await;
        assert!(
            matches!(&bad, Err(RunError::Exit { error, .. }) if error.contains("No such file")),
            "{bad:?}"
        );
        let slow = run(
            &FFMPEG,
            [
                "-v", "error", "-re", "-f", "lavfi", "-i", "nullsrc", "-t", "30", "-f", "null", "-",
            ],
            None,
            Duration::from_millis(300),
            |_| {},
        )
        .await;
        assert!(matches!(slow, Err(RunError::TimedOut)), "{slow:?}");
    }

    /// Whether this kernel enforces the whole sandbox; the tests below
    /// say so and pass when it doesn't.
    fn full_landlock() -> bool {
        let full = matches!(
            landlock_status(),
            Ok(LandlockStatus::Available { effective_abi, .. }) if effective_abi >= LANDLOCK_ABI
        );
        if !full {
            eprintln!("skipped: this kernel lacks Landlock ABI 4");
        }
        full
    }

    async fn ffmpeg_into(out: &Path, args: &[&OsStr]) -> Result<(), RunError> {
        let args = ["-nostdin", "-v", "error", "-y"]
            .map(OsStr::new)
            .into_iter()
            .chain(args.iter().copied());
        run(&FFMPEG, args, out.parent(), Duration::from_secs(20), |_| {}).await
    }

    #[tokio::test]
    async fn children_read_only_their_inputs_and_write_only_their_output_dir() {
        if !have_ffmpeg() || !full_landlock() {
            return;
        }
        let dir = scratch();
        let (inside, outside) = (dir.path().join("out"), dir.path().join("elsewhere"));
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let input = dir.path().join("in.mp4");
        clip(&input, &[]);
        let secret = outside.join("secret.mp4");
        std::fs::copy(&input, &secret).unwrap();
        // A file naming another file, as an HLS playlist would.
        let list = dir.path().join("list.txt");
        std::fs::write(&list, format!("file '{}'\n", secret.display())).unwrap();
        let out = inside.join("frame.png");
        let frame = ["-frames:v", "1"].map(OsStr::new);

        // The input itself, into the output dir: allowed.
        let direct = [OsStr::new("-i"), input.as_os_str()];
        ffmpeg_into(&out, &[&direct[..], &frame, &[out.as_os_str()]].concat())
            .await
            .unwrap();
        assert!(out.metadata().unwrap().len() > 0);

        // The playlist is readable, the file it points at is not.
        let concat = ["-f", "concat", "-safe", "0", "-i"].map(OsStr::new);
        let read = ffmpeg_into(
            &out,
            &[&concat[..], &[list.as_os_str()], &frame, &[out.as_os_str()]].concat(),
        )
        .await;
        assert!(
            matches!(&read, Err(RunError::Exit { error, .. }) if error.contains("Permission denied")),
            "{read:?}"
        );

        // Writing beside the output dir is refused.
        let stray = outside.join("frame.png");
        let write = run(
            &FFMPEG,
            [&direct[..], &frame, &[stray.as_os_str()]].concat(),
            Some(&inside),
            Duration::from_secs(20),
            |_| {},
        )
        .await;
        assert!(matches!(write, Err(RunError::Exit { .. })), "{write:?}");
        assert!(!stray.exists());
    }

    #[tokio::test]
    async fn children_cannot_open_tcp_connections() {
        if !have_ffmpeg() || !full_landlock() {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        // An output URL: -protocol_whitelist only guards inputs, so this
        // is Landlock's refusal.
        let sent = run(
            &FFMPEG,
            [
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=d=0.1",
                "-f",
                "wav",
                &url,
            ],
            None,
            Duration::from_secs(20),
            |_| {},
        )
        .await;
        assert!(
            matches!(&sent, Err(RunError::Exit { error, .. }) if error.contains("Permission denied")),
            "{sent:?}"
        );
        assert!(listener.accept().is_err(), "ffmpeg reached the listener");
    }

    #[tokio::test]
    async fn inputs_may_only_use_file_and_pipe() {
        if !have_ffmpeg() {
            return;
        }
        // Without the whitelist this is "Connection refused": ffmpeg tried.
        let fetched = run(
            &FFPROBE,
            ["-v", "error", "-i", "http://127.0.0.1:9/x.mp4"],
            None,
            Duration::from_secs(10),
            |_| {},
        )
        .await;
        assert!(
            matches!(&fetched, Err(RunError::Exit { error, .. }) if error.ends_with("Invalid argument")),
            "{fetched:?}"
        );
    }
}
