//! A small PNG chunk walker: text chunks (the read-only `png:*` fallbacks) and
//! the header facts. Pixel data is skipped, never inflated.

use std::{
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

use flate2::read::ZlibDecoder;

use super::super::MetaError;

pub const PNG_SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
/// Larger text chunks (and inflated sizes) are ignored.
const MAX_TEXT: u64 = 4 << 20;
const XMP_KEYWORD: &str = "XML:com.adobe.xmp";

#[derive(Default)]
pub struct PngScan {
    pub bit_depth: u8,
    pub color_type: u8,
    pub interlaced: bool,
    /// `pHYs`: pixels per unit x / y and the unit (1 = metre).
    pub phys: Option<(u32, u32, u8)>,
    pub icc: bool,
    pub srgb: bool,
    pub animated: bool,
    /// Keyword, text of every `tEXt` / `zTXt` / `iTXt` except the XMP packet.
    pub text: Vec<(String, String)>,
}

impl PngScan {
    pub fn color_name(&self) -> &'static str {
        match self.color_type {
            0 => "grayscale",
            2 => "RGB",
            3 => "indexed",
            4 => "grayscale + alpha",
            6 => "RGBA",
            _ => "unknown",
        }
    }

    pub fn dpi(&self) -> Option<(f64, f64)> {
        let (x, y, unit) = self.phys?;
        (unit == 1).then(|| (f64::from(x) * 0.0254, f64::from(y) * 0.0254))
    }
}

pub fn scan(path: &Path) -> Result<PngScan, MetaError> {
    let mut r = BufReader::new(File::open(path)?);
    let mut sig = [0u8; 8];
    r.read_exact(&mut sig)
        .map_err(|_| MetaError::Parse("not a PNG".into()))?;
    if sig != PNG_SIGNATURE {
        return Err(MetaError::Parse("not a PNG".into()));
    }
    let mut out = PngScan::default();
    // A truncated file: use what we have.
    while let Ok(Some((kind, len))) = next_chunk(&mut r) {
        let wanted = matches!(&kind, b"IHDR" | b"pHYs" | b"iCCP" | b"sRGB" | b"acTL")
            || (matches!(&kind, b"tEXt" | b"zTXt" | b"iTXt") && len <= MAX_TEXT);
        if !wanted {
            if r.seek_relative(i64::try_from(len + 4).unwrap_or(i64::MAX))
                .is_err()
            {
                break;
            }
            continue;
        }
        let mut data = vec![0u8; usize::try_from(len).unwrap_or(0)];
        if r.read_exact(&mut data).is_err() {
            break;
        }
        r.seek_relative(4).ok(); // CRC
        match &kind {
            b"IHDR" if data.len() >= 13 => {
                out.bit_depth = data[8];
                out.color_type = data[9];
                out.interlaced = data[12] != 0;
            }
            b"pHYs" if data.len() >= 9 => {
                let be =
                    |i: usize| u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
                out.phys = Some((be(0), be(4), data[8]));
            }
            b"iCCP" => out.icc = true,
            b"sRGB" => out.srgb = true,
            b"acTL" => out.animated = true,
            b"tEXt" => {
                if let Some((k, v)) = split_nul(&data) {
                    out.text.push((latin1(k), latin1(v)));
                }
            }
            b"zTXt" => {
                if let Some((k, rest)) = split_nul(&data)
                    && rest.first() == Some(&0)
                    && let Some(v) = inflate(&rest[1..])
                {
                    out.text.push((latin1(k), latin1(&v)));
                }
            }
            b"iTXt" => {
                if let Some((k, v)) = itxt(&data)
                    && k != XMP_KEYWORD
                {
                    out.text.push((k, v));
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// The next chunk of a PNG stream whose signature has been read: its type and
/// data length. The reader is left at the data; the caller consumes the data
/// and the 4-byte CRC after it. `None` at `IEND` or a clean end of input; input
/// that ends inside the chunk header is `UnexpectedEof`.
pub fn next_chunk(r: &mut impl Read) -> io::Result<Option<([u8; 4], u64)>> {
    let mut head = [0u8; 8];
    if r.read(&mut head[..1])? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut head[1..])?;
    let [a, b, c, d, t0, t1, t2, t3] = head;
    let kind = [t0, t1, t2, t3];
    let len = u64::from(u32::from_be_bytes([a, b, c, d]));
    Ok((&kind != b"IEND").then_some((kind, len)))
}

fn split_nul(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = data.iter().position(|&b| b == 0)?;
    Some((&data[..i], &data[i + 1..]))
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| char::from(c)).collect()
}

fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    ZlibDecoder::new(data)
        .take(MAX_TEXT + 1)
        .read_to_end(&mut out)
        .ok()?;
    (out.len() as u64 <= MAX_TEXT).then_some(out)
}

/// keyword NUL flag method lang NUL translated-keyword NUL text (UTF-8).
fn itxt(data: &[u8]) -> Option<(String, String)> {
    let (k, rest) = split_nul(data)?;
    let (&flag, rest) = rest.split_first()?;
    let (&_method, rest) = rest.split_first()?;
    let (_lang, rest) = split_nul(rest)?;
    let (_translated, text) = split_nul(rest)?;
    let text = if flag == 0 {
        text.to_vec()
    } else {
        inflate(text)?
    };
    Some((latin1(k), String::from_utf8_lossy(&text).into_owned()))
}
