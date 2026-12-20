//! Every MP4 reader, and planning an edit, on arbitrary bytes: errors are
//! fine, panics and plans that reach outside the file are not.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use tagpatch::{Piece, mp4};

fuzz_target!(|data: &[u8]| {
    let _ = mp4::top_level_boxes(&mut Cursor::new(data));
    let _ = mp4::read::header_boxes(&mut Cursor::new(data), 1 << 10, 1 << 20);
    let _ = mp4::read::children(data).count();

    // The first byte picks the edit, the rest is the file.
    let Some((&pick, file)) = data.split_first() else {
        return;
    };
    let mut edit = mp4::Edit::new();
    match pick % 3 {
        0 => {
            edit.set_text("©nam", ["fuzz"]);
        }
        1 => {
            edit.set_text("©nam", ["x".repeat(usize::from(pick) * 64)]);
        }
        _ => {
            edit.remove("©nam");
        }
    }
    if let Ok(plan) = mp4::plan(&mut Cursor::new(file), &edit, &mp4::Options::default()) {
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
