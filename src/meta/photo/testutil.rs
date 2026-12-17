//! Synthetic images and byte-level helpers for the tests. Nothing here touches a
//! real photo: pixels come from a generated pattern, EXIF is built by hand.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use flate2::{Compression, Crc, write::ZlibEncoder};
use image::{
    ImageEncoder, RgbImage,
    codecs::{jpeg::JpegEncoder, png::PngEncoder},
};

/// A scratch directory that is removed on drop.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("pv-photo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    pub fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.0.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn pattern(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([
            (x * 7 % 256) as u8,
            (y * 5 % 256) as u8,
            ((x ^ y) * 3 % 256) as u8,
        ])
    })
}

// ------------------------------------------------------------------ TIFF / EXIF

pub struct Ent {
    tag: u16,
    typ: u16,
    count: u32,
    data: Vec<u8>,
}

pub fn ascii(tag: u16, s: &str) -> Ent {
    let mut data = s.as_bytes().to_vec();
    data.push(0);
    Ent {
        tag,
        typ: 2,
        count: data.len() as u32,
        data,
    }
}

/// Windows `XP*` tag: BYTE, UTF-16LE, NUL terminated.
pub fn xp(tag: u16, s: &str) -> Ent {
    let mut data: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
    data.extend([0, 0]);
    Ent {
        tag,
        typ: 1,
        count: data.len() as u32,
        data,
    }
}

pub fn short(tag: u16, v: u16) -> Ent {
    Ent {
        tag,
        typ: 3,
        count: 1,
        data: v.to_le_bytes().to_vec(),
    }
}

pub fn rational(tag: u16, num: u32, den: u32) -> Ent {
    let mut data = num.to_le_bytes().to_vec();
    data.extend(den.to_le_bytes());
    Ent {
        tag,
        typ: 5,
        count: 1,
        data,
    }
}

fn layout(es: &[Ent]) -> (usize, usize) {
    let table = 2 + es.len() * 12 + 4;
    let data = es
        .iter()
        .filter(|e| e.data.len() > 4)
        .map(|e| (e.data.len() + 1) & !1)
        .sum();
    (table, data)
}

fn write_ifd(out: &mut Vec<u8>, es: &[Ent], start: usize) {
    let (table, _) = layout(es);
    let mut next = start + table;
    let mut area = Vec::new();
    out.extend((es.len() as u16).to_le_bytes());
    for e in es {
        out.extend(e.tag.to_le_bytes());
        out.extend(e.typ.to_le_bytes());
        out.extend(e.count.to_le_bytes());
        if e.data.len() <= 4 {
            let mut d = e.data.clone();
            d.resize(4, 0);
            out.extend(d);
        } else {
            out.extend((next as u32).to_le_bytes());
            area.extend(&e.data);
            if e.data.len() % 2 == 1 {
                area.push(0);
            }
            next += (e.data.len() + 1) & !1;
        }
    }
    out.extend(0u32.to_le_bytes());
    out.extend(area);
}

/// Little-endian TIFF with IFD0 and, when given, an Exif sub-IFD.
pub fn tiff(mut ifd0: Vec<Ent>, mut exif: Vec<Ent>) -> Vec<u8> {
    if !exif.is_empty() {
        ifd0.push(Ent {
            tag: 0x8769,
            typ: 4,
            count: 1,
            data: vec![0; 4],
        });
    }
    ifd0.sort_by_key(|e| e.tag);
    exif.sort_by_key(|e| e.tag);
    let (t0, d0) = layout(&ifd0);
    let exif_at = 8 + t0 + d0;
    if let Some(p) = ifd0.iter_mut().find(|e| e.tag == 0x8769) {
        p.data = (exif_at as u32).to_le_bytes().to_vec();
    }
    let mut out = b"II*\0".to_vec();
    out.extend(8u32.to_le_bytes());
    write_ifd(&mut out, &ifd0, 8);
    if !exif.is_empty() {
        write_ifd(&mut out, &exif, exif_at);
    }
    out
}

/// The standard test EXIF: description, artist, camera, XP title/keywords, a
/// `DateTimeOriginal`, a resolution and an orientation.
pub fn sample_exif() -> Vec<u8> {
    tiff(
        vec![
            ascii(0x010e, "exif description"),
            ascii(0x013b, "Exif Artist"),
            ascii(0x010f, "ACME"),
            ascii(0x0110, "ACME Cam 9"),
            xp(0x9c9b, "xp title \u{1F49C}"),
            xp(0x9c9e, "xpone;xptwo"),
            short(0x0112, 6),
            rational(0x011a, 300, 1),
            rational(0x011b, 300, 1),
            short(0x0128, 2),
        ],
        vec![
            ascii(0x9003, "2021:03:04 05:06:07"),
            ascii(0x9011, "+02:00"),
            rational(0x829a, 1, 250),
            rational(0x829d, 28, 10),
        ],
    )
}

// ------------------------------------------------------------------ JPEG

pub fn jpeg_segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF, marker];
    v.extend(((payload.len() + 2) as u16).to_be_bytes());
    v.extend(payload);
    v
}

pub fn plain_jpeg(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 85)
        .write_image(pattern(w, h).as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

/// Inserts `segments` right after the leading JFIF segment (or SOI).
pub fn insert_after_app0(jpeg: &[u8], segments: &[Vec<u8>]) -> Vec<u8> {
    let mut at = 2;
    if jpeg[2] == 0xFF && jpeg[3] == 0xE0 {
        at = 4 + usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]));
    }
    let mut out = jpeg[..at].to_vec();
    for s in segments {
        out.extend(s);
    }
    out.extend(&jpeg[at..]);
    out
}

/// A JPEG with JFIF (written by the encoder, re-added if missing), an EXIF APP1,
/// an ICC APP2 and a COM segment.
pub fn sample_jpeg() -> Vec<u8> {
    let mut j = plain_jpeg(48, 32);
    if !(j[2] == 0xFF && j[3] == 0xE0) {
        let jfif = jpeg_segment(0xE0, b"JFIF\0\x01\x01\x01\x00\x48\x00\x48\x00\x00");
        j = [&j[..2], &jfif[..], &j[2..]].concat();
    }
    let mut exif = b"Exif\0\0".to_vec();
    exif.extend(sample_exif());
    let mut icc = b"ICC_PROFILE\0\x01\x01".to_vec();
    icc.extend((0..200u8).collect::<Vec<_>>());
    insert_after_app0(
        &j,
        &[
            jpeg_segment(0xE1, &exif),
            jpeg_segment(0xE2, &icc),
            jpeg_segment(0xFE, b"a comment"),
        ],
    )
}

/// (marker, payload) of every segment before the scan, plus everything from SOS on.
pub fn jpeg_parts(bytes: &[u8]) -> (Vec<(u8, Vec<u8>)>, Vec<u8>) {
    assert_eq!(&bytes[..2], [0xFF, 0xD8]);
    let mut i = 2;
    let mut segs = Vec::new();
    while bytes[i] == 0xFF && bytes[i + 1] != 0xDA {
        let len = usize::from(u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]));
        segs.push((bytes[i + 1], bytes[i + 4..i + 2 + len].to_vec()));
        i += 2 + len;
    }
    (segs, bytes[i..].to_vec())
}

pub fn is_xmp_segment((m, p): &(u8, Vec<u8>)) -> bool {
    *m == 0xE1 && p.starts_with(b"http://ns.adobe.com/xap/1.0/\0")
}

// ------------------------------------------------------------------ PNG

pub fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut v = (data.len() as u32).to_be_bytes().to_vec();
    v.extend(kind);
    v.extend(data);
    let mut crc = Crc::new();
    crc.update(kind);
    crc.update(data);
    v.extend(crc.sum().to_be_bytes());
    v
}

pub fn text_chunk(k: &str, v: &str) -> Vec<u8> {
    png_chunk(b"tEXt", &[k.as_bytes(), b"\0", v.as_bytes()].concat())
}

pub fn ztxt_chunk(k: &str, v: &str) -> Vec<u8> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(v.as_bytes()).unwrap();
    png_chunk(
        b"zTXt",
        &[k.as_bytes(), b"\0\0", &z.finish().unwrap()[..]].concat(),
    )
}

pub fn itxt_chunk(k: &str, v: &str) -> Vec<u8> {
    png_chunk(
        b"iTXt",
        &[k.as_bytes(), b"\0\0\0\0\0", v.as_bytes()].concat(),
    )
}

pub fn plain_png(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(pattern(w, h).as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

/// Inserts chunks right after IHDR.
pub fn insert_after_ihdr(png: &[u8], chunks: &[Vec<u8>]) -> Vec<u8> {
    let at = 8 + 12 + 13;
    let mut out = png[..at].to_vec();
    for c in chunks {
        out.extend(c);
    }
    out.extend(&png[at..]);
    out
}

/// PNG with pHYs, gAMA, a fake iCCP, an eXIf chunk, tEXt / zTXt / iTXt text.
pub fn sample_png() -> Vec<u8> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(&(0..200u8).collect::<Vec<_>>()).unwrap();
    let iccp = [&b"fake\0\0"[..], &z.finish().unwrap()[..]].concat();
    insert_after_ihdr(
        &plain_png(40, 30),
        &[
            png_chunk(b"gAMA", &45455u32.to_be_bytes()),
            png_chunk(b"iCCP", &iccp),
            png_chunk(
                b"pHYs",
                &[&11811u32.to_be_bytes()[..], &11811u32.to_be_bytes(), &[1]].concat(),
            ),
            png_chunk(b"eXIf", &sample_exif()),
            text_chunk("Title", "png title"),
            text_chunk("Author", "Png Author"),
            ztxt_chunk("Description", "compressed png description"),
            text_chunk("Source", "https://png.example/src"),
            itxt_chunk("Comment", "utf8 comment \u{4F60}\u{597D}"),
            text_chunk("Creation Time", "2019-02-03"),
        ],
    )
}

pub fn png_chunks(bytes: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let mut i = 8;
    let mut out = Vec::new();
    while i < bytes.len() {
        let len = u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = bytes[i + 4..i + 8].try_into().unwrap();
        out.push((kind, bytes[i + 8..i + 8 + len].to_vec()));
        i += 12 + len;
    }
    out
}

pub fn is_xmp_chunk((k, d): &([u8; 4], Vec<u8>)) -> bool {
    k == b"iTXt" && d.starts_with(b"XML:com.adobe.xmp\0")
}

pub fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap()
}

pub fn pixels(p: &Path) -> (u32, u32, Vec<u8>) {
    let img = image::open(p).unwrap().to_rgba8();
    (img.width(), img.height(), img.into_raw())
}
