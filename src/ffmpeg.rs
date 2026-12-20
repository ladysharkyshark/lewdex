//! Running ffmpeg and ffprobe: one runner (time limit, killed when dropped,
//! the reason from stderr) and one probe for what thumbnails and similarity
//! need to know about a file.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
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

/// Runs `program` with `args` for at most `timeout`, handing its stdout to
/// `on_stdout` as it arrives. The process is killed if it runs out of time
/// or the future is dropped.
pub async fn run<S: AsRef<OsStr>>(
    program: &OsStr,
    args: impl IntoIterator<Item = S>,
    timeout: Duration,
    mut on_stdout: impl FnMut(&[u8]),
) -> Result<(), RunError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(RunError::Start)?;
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

/// Logs which ffmpeg and ffprobe will be used, once at startup.
pub fn log_tools() {
    tracing::info!(
        ffmpeg = %Path::new(&*FFMPEG).display(),
        ffprobe = %Path::new(&*FFPROBE).display(),
        "media tools"
    );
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
        "format=duration:stream=index,codec_type,width,height,avg_frame_rate:stream_disposition=attached_pic",
        "-of",
        "flat=s=_",
        "-i",
    ]
    .map(OsStr::new);
    run(
        &FFPROBE,
        args.into_iter().chain([path.as_os_str()]),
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
        .map(|(n, s)| VideoStream {
            index: s.index.unwrap_or(*n),
            width: s.width,
            height: s.height,
            fps: s.fps,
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
    use crate::testutil::have_ffmpeg;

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
            OsStr::new("/nonexistent/pornvault-tool"),
            ["-version"],
            Duration::from_secs(5),
            |_| {},
        )
        .await;
        assert!(matches!(missing, Err(RunError::Start(_))));
        if !have_ffmpeg() {
            return;
        }
        let mut out = Vec::new();
        run(&FFMPEG, ["-version"], Duration::from_secs(10), |b| {
            out.extend_from_slice(b);
        })
        .await
        .unwrap();
        assert!(String::from_utf8_lossy(&out).starts_with("ffmpeg version"));
        let bad = run(
            &FFPROBE,
            ["-v", "error", "-i", "/nonexistent/x.mp4"],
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
            Duration::from_millis(300),
            |_| {},
        )
        .await;
        assert!(matches!(slow, Err(RunError::TimedOut)), "{slow:?}");
    }
}
