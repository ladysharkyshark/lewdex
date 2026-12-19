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

    /// Runs ffmpeg with the shared test flags.
    pub fn ffmpeg(args: &[&str]) -> bool {
        if !have_ffmpeg() {
            return false;
        }
        let out = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ffmpeg {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.status.success()
    }

    /// Runs ffmpeg and returns stdout for test probes.
    pub fn ffmpeg_output(args: &[&str]) -> Option<Vec<u8>> {
        if !have_ffmpeg() {
            return None;
        }
        let mut full = vec!["-nostdin", "-v", "error", "-y"];
        full.extend_from_slice(args);
        let out = Command::new("ffmpeg").args(full).output().unwrap();
        assert!(
            out.status.success(),
            "ffmpeg {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(out.stdout)
    }

    /// Makes a three-second H.264/AAC clip with optional extra ffmpeg arguments.
    pub fn clip(out: &std::path::Path, extra: &[&str]) -> bool {
        if !have_ffmpeg() {
            return false;
        }
        let mut args = vec![
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=25:d=3,noise=alls=40:allf=t",
            "-f",
            "lavfi",
            "-i",
            "sine=d=3",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
            "-shortest",
            "-metadata",
            "title=Old",
        ];
        args.extend_from_slice(extra);
        args.push(out.to_str().unwrap());
        ffmpeg(&args)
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

/// `router` behind the real access guard, with every request coming from
/// `identity` (for module tests that don't build the whole app). Keep the
/// directory guard alive as long as the router.
pub fn guarded(
    router: axum::Router,
    identity: vaultauth::Identity,
) -> (axum::Router, tempfile::TempDir) {
    let dir = scratch();
    let state = statedir::StateDir::open(dir.path()).unwrap();
    let now: vaultauth::Now = std::sync::Arc::new(std::time::SystemTime::now);
    let auth_dir = state.subdir("auth").unwrap();
    let users = vaultauth::Users::open(auth_dir.clone(), std::sync::Arc::clone(&now)).unwrap();
    let links = vaultauth::MediaLinks::open(
        &auth_dir,
        users.clone(),
        std::time::Duration::from_secs(3600),
        now,
    )
    .unwrap();
    let sections = crate::sections::Sections::open(
        state,
        crate::sections::Visibility::Users,
        &[crate::library::PRO, crate::library::AMATEUR],
    )
    .unwrap();
    let router = router
        .layer(axum::middleware::from_fn_with_state(
            crate::meta::auth::Guard {
                users,
                sections,
                links,
            },
            crate::meta::auth::guard,
        ))
        .layer(axum::Extension(identity));
    (router, dir)
}

/// An admin, or a user who isn't one.
pub fn member(admin: bool) -> vaultauth::Identity {
    vaultauth::Identity::User {
        id: if admin { "a" } else { "b" }.repeat(32).parse().unwrap(),
        admin,
    }
}
