//! Helpers shared by the tests of several modules.

use std::{
    path::Path,
    process::{Command, Output},
};

use crate::ffmpeg::{FFMPEG, FFPROBE};

/// Set (to anything) to make tests that need ffmpeg fail instead of skipping
/// when it is missing. CI sets it, so a broken install can't pass silently.
pub const REQUIRE_FFMPEG: &str = "PORNVAULT_REQUIRE_FFMPEG";

/// Whether ffmpeg and ffprobe (`FFMPEG` / `FFPROBE`, else from `PATH`) can be
/// run. Without them the end-to-end tests skip themselves, unless
/// [`REQUIRE_FFMPEG`] is set: then this panics.
pub fn have_ffmpeg() -> bool {
    let found = [&*FFMPEG, &*FFPROBE].iter().all(|tool| {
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

fn run_ffmpeg(args: &[&str]) -> Output {
    Command::new(&*FFMPEG)
        .args(["-nostdin", "-hide_banner", "-v", "error", "-y"])
        .args(args)
        .output()
        .expect("cannot run ffmpeg")
}

/// Runs ffmpeg quietly and panics unless it succeeds. (Some encoders, such
/// as x265, log to stderr whatever `-v` says.) Call only after
/// [`have_ffmpeg`] said yes.
pub fn ffmpeg(args: &[&str]) {
    let out = run_ffmpeg(args);
    assert!(
        out.status.success(),
        "ffmpeg {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What ffmpeg wrote to stdout (`-encoders`, `framemd5`, ...); panics unless
/// it succeeds without reporting an error.
pub fn ffmpeg_stdout(args: &[&str]) -> String {
    let out = run_ffmpeg(args);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && err.trim().is_empty(),
        "ffmpeg {args:?} failed: {err}"
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// What ffprobe writes to stdout; panics if it fails.
pub fn ffprobe(args: &[&str]) -> String {
    let out = Command::new(&*FFPROBE)
        .args(["-hide_banner", "-v", "error"])
        .args(args)
        .output()
        .expect("cannot run ffprobe");
    assert!(
        out.status.success(),
        "ffprobe {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Whether ffmpeg decodes every stream of `p` without an error.
pub fn decodes_cleanly(p: &Path) -> bool {
    let out = Command::new(&*FFMPEG)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(p)
        .args(["-f", "null", "-"])
        .output()
        .expect("cannot run ffmpeg");
    out.status.success() && out.stderr.is_empty()
}

/// Makes `out`: 3 s of noisy 160x120 H.264 with an AAC tone, then `extra`
/// (tags, `-movflags`, ...) before the output name. The format follows the
/// extension. Call only after [`have_ffmpeg`] said yes.
pub fn clip(out: &Path, extra: &[&str]) {
    let out = out.to_str().expect("test paths are UTF-8");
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
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-shortest",
    ];
    args.extend_from_slice(extra);
    args.push(out);
    ffmpeg(&args);
}

/// A fresh scratch directory, removed when the guard drops (also on panic).
pub fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("pornvault-test-")
        .tempdir()
        .expect("cannot create a scratch directory")
}

/// `routes` behind their real gates, with every request coming from
/// `identity` (for module tests that don't build the whole app). Keep the
/// directory guard alive as long as the router.
pub fn guarded(
    routes: crate::http::access::Routes,
    identity: vaultauth::Identity,
) -> (axum::Router, tempfile::TempDir) {
    let dir = scratch();
    let state = statedir::StateDir::open(dir.path()).unwrap();
    let now: std::sync::Arc<dyn vaultauth::Clock> = std::sync::Arc::new(vaultauth::SystemClock);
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
    let access = crate::http::access::Access {
        users,
        sections,
        links,
    };
    let router = routes
        .build(access.clone())
        .layer(axum::middleware::from_fn_with_state(
            access,
            crate::http::access::principal,
        ))
        .layer(axum::Extension(identity));
    (router, dir)
}

/// The `href`s of the cards in a page or fragment, in order.
pub fn cards(html: &str) -> Vec<String> {
    html.split(r#"<article class="card no-padding "#)
        .skip(1)
        .filter_map(|s| s.split_once(r#"<a href=""#)?.1.split('"').next())
        .map(str::to_owned)
        .collect()
}

/// The next-page link of a page or fragment, unescaped.
pub fn next_page(html: &str) -> Option<String> {
    let (_, rest) = html.split_once(r#"data-next href=""#)?;
    Some(rest.split('"').next()?.replace("&amp;", "&"))
}
