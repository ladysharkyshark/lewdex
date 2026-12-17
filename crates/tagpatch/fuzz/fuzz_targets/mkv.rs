//! Every Matroska reader, and planning an edit, on arbitrary bytes: errors
//! are fine, panics and plans that reach outside the file are not.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use tagpatch::{Piece, mkv};

fuzz_target!(|data: &[u8]| {
    let _ = mkv::scan_file(&mut Cursor::new(data), data.len() as u64);
    let _ = mkv::ebml::scan_slice(data);
    let _ = mkv::ebml::read_header(&mut Cursor::new(data));
    let mut tags = mkv::TagsRead::default();
    tags.add_tags_body(data);
    let _ = tags.into_values();

    let Some((&pick, file)) = data.split_first() else {
        return;
    };
    let mut edit = mkv::Edit::new();
    match pick % 3 {
        0 => {
            edit.tags.set("TITLE", ["fuzz"]);
        }
        1 => {
            edit.tags.set("TITLE", ["x".repeat(usize::from(pick) * 64)]);
        }
        _ => {
            edit.clear_segment_title().remove_attachments(|_| true);
        }
    }
    if let Ok(plan) = mkv::plan(&mut Cursor::new(file), &edit, &mkv::Options::default()) {
        for piece in plan.pieces() {
            if let Piece::Src { start, len } = piece {
                assert!(start + len <= file.len() as u64, "plan reads past the end");
            }
        }
        let mut out = Vec::new();
        plan.write_to(&mut Cursor::new(file), &mut out).unwrap();
        assert_eq!(out.len() as u64, plan.len());
    }
});
