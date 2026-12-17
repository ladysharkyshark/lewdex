//! Helpers shared by the tests of several modules.

use std::process::Command;

/// Set (to anything) to make tests that need ffmpeg fail instead of skipping
/// when it is missing. CI sets it, so a broken install can't pass silently.
pub const REQUIRE_FFMPEG: &str = "PORNVAULT_REQUIRE_FFMPEG";

/// Whether `ffmpeg` and `ffprobe` can be run. Without them the end-to-end
/// tests skip themselves, unless [`REQUIRE_FFMPEG`] is set: then this panics.
pub fn have_ffmpeg() -> bool {
    let found = ["ffmpeg", "ffprobe"].iter().all(|tool| {
        Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    assert!(
        found || std::env::var_os(REQUIRE_FFMPEG).is_none(),
        "ffmpeg and ffprobe are required ({REQUIRE_FFMPEG} is set) but cannot be run"
    );
    if !found {
        eprintln!("skipping: ffmpeg/ffprobe not found");
    }
    found
}

/// A fresh scratch directory, removed when the guard drops (also on panic).
pub fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("pornvault-test-")
        .tempdir()
        .expect("cannot create a scratch directory")
}
