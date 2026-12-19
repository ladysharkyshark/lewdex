use std::process::Command;

use mediasig::Family;

use super::*;
use crate::testutil::{have_ffmpeg, scratch};

#[test]
fn interval_aims_for_one_frame_per_20_seconds_within_bounds() {
    assert_eq!(frame_interval(0.0), 0.0);
    assert_eq!(frame_interval(f64::NAN), 0.0);
    assert_eq!(frame_interval(-3.0), 0.0);
    // Short: at least 32 frames.
    assert!((frame_interval(64.0) - 2.0).abs() < 1e-9);
    // In range: one per 20 s.
    assert!((frame_interval(1200.0) - 20.0).abs() < 1e-9);
    // Long: at most 128 frames.
    assert!((frame_interval(7200.0) - 7200.0 / 128.0).abs() < 1e-9);
}

#[test]
fn probe_skips_covers_and_notes_audio() {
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
            duration: None,
            video: None,
            audio: true
        }
    );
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
fn packets_carry_the_last_time_over_missing_ones() {
    let got: Vec<_> =
        parse_packets("0.000000,100,K__\nN/A,50,___\n0.5,70,_D_\nbad\n1.0,x,K__\n").collect();
    assert_eq!(got, [(100, true, 0.0), (50, false, 0.0), (70, false, 0.5)]);
}

#[test]
fn video_args_select_buckets() {
    let a = video_args(3, 2.5).join(" ");
    assert!(
        a.starts_with("-map 0:3 -fps_mode passthrough -vf select="),
        "{a}"
    );
    assert!(a.contains("floor(t/2.500)"), "{a}");
    assert!(a.ends_with(SCALE), "{a}");
    assert_eq!(
        video_args(0, 0.0).join(" "),
        format!("-map 0:0 -fps_mode passthrough -vf {SCALE}")
    );
}

fn ffmpeg(args: &[&str]) {
    let st = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y"])
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "ffmpeg {args:?}");
}

fn extract(dir: &Path, file: &Path, kind: Kind) -> Result<Signature, ExtractError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(
        Ffmpeg::new(dir.join("scratch"))
            .unwrap()
            .extract(file, kind),
    )
}

#[test]
fn video_with_audio_has_every_family() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = scratch();
    let clip = tmp.path().join("a.mkv");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440",
        "-t",
        "8",
        "-c:v",
        "mpeg4",
        "-g",
        "5",
        "-c:a",
        "flac",
        clip.to_str().unwrap(),
    ]);
    let sig = extract(tmp.path(), &clip, Kind::Video).unwrap();
    assert!(Family::ALL.iter().all(|&f| sig.has(f)), "{sig:?}");
    // The scratch file is gone.
    assert_eq!(fs_count(&tmp.path().join("scratch")), 0);
}

#[test]
fn same_content_gives_the_same_signature() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = scratch();
    let clip = tmp.path().join("a.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "mandelbrot=size=320x180:rate=10",
        "-t",
        "4",
        "-c:v",
        "mpeg4",
        "-g",
        "5",
        clip.to_str().unwrap(),
    ]);
    let a = extract(tmp.path(), &clip, Kind::Video).unwrap();
    let b = extract(tmp.path(), &clip, Kind::Video).unwrap();
    assert_eq!(a, b);
}

#[test]
fn silent_video_has_no_audio_family() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = scratch();
    let clip = tmp.path().join("silent.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=10",
        "-t",
        "4",
        "-c:v",
        "mpeg4",
        "-g",
        "5",
        clip.to_str().unwrap(),
    ]);
    let sig = extract(tmp.path(), &clip, Kind::Video).unwrap();
    assert!(sig.has(Family::Visual) && sig.has(Family::Container));
    assert!(!sig.has(Family::Audio));
}

#[test]
fn photo_has_visual_and_container_only() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = scratch();
    let photo = tmp.path().join("p.png");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "smptebars=size=300x400",
        "-frames:v",
        "1",
        photo.to_str().unwrap(),
    ]);
    let sig = extract(tmp.path(), &photo, Kind::Photo).unwrap();
    assert!(sig.has(Family::Visual) && sig.has(Family::Container));
    assert!(!sig.has(Family::Audio));
}

#[test]
fn garbage_fails_and_missing_is_gone() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = scratch();
    let junk = tmp.path().join("junk.mp4");
    std::fs::write(&junk, b"not a video at all").unwrap();
    assert!(matches!(
        extract(tmp.path(), &junk, Kind::Video),
        Err(ExtractError::Failed(_))
    ));
    assert!(matches!(
        extract(tmp.path(), &tmp.path().join("nope.mp4"), Kind::Video),
        Err(ExtractError::Gone)
    ));
}

#[test]
fn leftover_scratch_files_are_cleared() {
    let tmp = scratch();
    let dir = tmp.path().join("scratch");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("old.rgb"), b"x").unwrap();
    Ffmpeg::new(dir.clone()).unwrap();
    assert_eq!(fs_count(&dir), 0);
}

fn fs_count(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}
