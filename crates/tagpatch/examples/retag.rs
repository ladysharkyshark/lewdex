//! Sets or removes tags of an MP4 or Matroska file, writing the result to a new
//! file (the input is never modified).
//!
//! ```sh
//! cargo run --example retag -- IN OUT [KEY=VALUE | KEY=]...
//! ```
//!
//! `KEY=VALUE` sets a tag (repeat a key for several values) and `KEY=` removes
//! it. MP4 keys are item codes such as `©nam` or `----:com.apple.iTunes:MOOD`;
//! Matroska keys are tag names such as `TITLE`.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::process::ExitCode;

use tagpatch::{Plan, mkv, mp4};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, output, edits @ ..] = args.as_slice() else {
        eprintln!("usage: retag IN OUT [KEY=VALUE | KEY=]...");
        return ExitCode::from(2);
    };
    match run(input, output, edits) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("retag: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(input: &str, output: &str, edits: &[String]) -> Result<(), Box<dyn Error>> {
    // KEY -> values; no values means "remove".
    let mut changes: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for e in edits {
        let (key, value) = e
            .split_once('=')
            .ok_or_else(|| format!("expected KEY=VALUE, got {e:?}"))?;
        let values = changes.entry(key).or_default();
        if !value.is_empty() {
            values.push(value);
        }
    }

    let mut src = File::open(input)?;
    let plan = if is_matroska(&mut src)? {
        let mut edit = mkv::Edit::new();
        for (key, values) in &changes {
            edit.tags.set(key, values.iter().copied());
        }
        mkv::plan(&mut src, &edit, &mkv::Options::default())?
    } else {
        let mut edit = mp4::Edit::new();
        for (key, values) in &changes {
            edit.set_text(key, values.iter().copied());
        }
        mp4::plan(&mut src, &edit, &mp4::Options::default())?
    };
    report(&plan);

    // `create_new`: never overwrite an existing file, in particular the input.
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    plan.write_to(&mut src, &mut out)?;
    out.sync_all()?;
    Ok(())
}

/// Matroska files start with the EBML header ID.
fn is_matroska(f: &mut File) -> std::io::Result<bool> {
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    f.seek(SeekFrom::Start(0))?;
    Ok(n == 4 && magic == [0x1A, 0x45, 0xDF, 0xA3])
}

fn report(plan: &Plan) {
    if plan.is_in_place() {
        let patched: usize = plan.patches().map(|(_, b)| b.len()).sum();
        eprintln!("in place: patching a copy would write {patched} bytes");
    } else {
        eprintln!("data moves: {} bytes to write", plan.len());
    }
}
