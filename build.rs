//! Bakes the commit into the binary as `LEWDEX_COMMIT` for the page footer
//! (#182): a full hash, with `-dirty` when the tree had uncommitted changes.
//!
//! Nix builds have no `.git` in the sandbox, so the flake sets `LEWDEX_COMMIT`
//! itself and that wins. Otherwise `git` is asked; with no git or no checkout
//! the variable stays unset and the footer shows the version alone.
//!
//! Cargo only reruns this when `HEAD`, the branch ref or the index changes,
//! so an edit that is not yet staged may not mark the build dirty.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-env-changed=LEWDEX_COMMIT");
    if std::env::var_os("LEWDEX_COMMIT").is_some() {
        return;
    }
    let Some(hash) = git(&["rev-parse", "HEAD"]) else {
        return;
    };
    for path in ["HEAD", "index", "packed-refs"] {
        watch(git(&["rev-parse", "--git-path", path]));
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch(git(&["rev-parse", "--git-path", &branch]));
    }
    let dirty =
        git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let suffix = if dirty { "-dirty" } else { "" };
    println!("cargo::rustc-env=LEWDEX_COMMIT={hash}{suffix}");
}

/// `git args` in this crate's folder: its trimmed output, or `None` if it failed.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn watch(path: Option<String>) {
    if let Some(path) = path.filter(|p| Path::new(p).exists()) {
        println!("cargo::rerun-if-changed={path}");
    }
}
