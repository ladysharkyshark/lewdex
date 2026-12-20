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
    crate::testutil::ffmpeg(args);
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

fn fs_count(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}
