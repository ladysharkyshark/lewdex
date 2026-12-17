//! A small JPEG marker walker for the facts `kamadak-exif` / `xmpkit` do not give
//! us: JFIF density, ICC profile, progressive flag and the `COM` comment.

use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

use super::super::MetaError;

#[derive(Default)]
pub struct JpegScan {
    pub icc: bool,
    pub progressive: bool,
    /// JFIF density (x, y) in pixels per inch.
    pub jfif_dpi: Option<(f64, f64)>,
    pub comment: Option<String>,
}

pub fn scan(path: &Path) -> Result<JpegScan, MetaError> {
    let mut r = BufReader::new(File::open(path)?);
    let mut soi = [0u8; 2];
    r.read_exact(&mut soi)
        .map_err(|_| MetaError::Parse("not a JPEG".into()))?;
    if soi != [0xFF, 0xD8] {
        return Err(MetaError::Parse("not a JPEG".into()));
    }
    let mut out = JpegScan::default();
    let mut byte = [0u8; 1];
    'segments: loop {
        // Find the next marker: 0xFF, then a non-0xFF, non-0x00 byte.
        let marker = loop {
            if r.read_exact(&mut byte).is_err() {
                break 'segments;
            }
            if byte[0] != 0xFF {
                continue;
            }
            loop {
                if r.read_exact(&mut byte).is_err() {
                    break 'segments;
                }
                if byte[0] != 0xFF {
                    break;
                }
            }
            if byte[0] != 0 {
                break byte[0];
            }
        };
        match marker {
            0xD9 | 0xDA => break, // EOI, SOS: headers are over
            0x01 | 0xD0..=0xD8 => continue,
            _ => {}
        }
        let mut len = [0u8; 2];
        if r.read_exact(&mut len).is_err() {
            break;
        }
        let len = usize::from(u16::from_be_bytes(len)).saturating_sub(2);
        let keep = match marker {
            0xE0 | 0xE2 => len.min(32),
            0xFE => len,
            0xC0..=0xC2 => len.min(1),
            _ => 0,
        };
        let mut head = vec![0u8; keep];
        if r.read_exact(&mut head).is_err() {
            break;
        }
        if len > keep
            && r.seek_relative(i64::try_from(len - keep).unwrap_or(0))
                .is_err()
        {
            break;
        }
        match marker {
            0xE0 if head.starts_with(b"JFIF\0") && head.len() >= 12 => {
                let x = f64::from(u16::from_be_bytes([head[8], head[9]]));
                let y = f64::from(u16::from_be_bytes([head[10], head[11]]));
                match head[7] {
                    1 if x > 0.0 && y > 0.0 => out.jfif_dpi = Some((x, y)),
                    2 if x > 0.0 && y > 0.0 => out.jfif_dpi = Some((x * 2.54, y * 2.54)),
                    _ => {}
                }
            }
            0xE2 if head.starts_with(b"ICC_PROFILE\0") => out.icc = true,
            0xFE if out.comment.is_none() => {
                let s = String::from_utf8_lossy(&head);
                let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
                if !s.is_empty() {
                    out.comment = Some(s.to_owned());
                }
            }
            0xC2 => out.progressive = true,
            _ => {}
        }
    }
    Ok(out)
}
