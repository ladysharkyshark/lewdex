//! Cover ingestion. The only stored cover codec is WebP (static or animated):
//! WebP decodes everywhere a browser does, supports animation and alpha, and has
//! mature safe Rust bindings. JPEG XL has neither broad browser nor library
//! support yet. Anything else uploaded is transcoded to (lossy) WebP.

use image::{DynamicImage, ImageFormat};

use super::{
    MetaError,
    model::{Cover, CoverInfo},
};

/// WebP quality for transcoded covers.
pub const WEBP_QUALITY: f32 = 88.0;

pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else {
        None
    }
}

/// Animation flag of the `VP8X` chunk (bit 1 of the flags byte).
pub fn webp_is_animated(bytes: &[u8]) -> bool {
    bytes.len() > 20 && &bytes[12..16] == b"VP8X" && bytes[20] & 0x02 != 0
}

pub fn info_of(bytes: &[u8]) -> Option<CoverInfo> {
    let mime = sniff_mime(bytes)?;
    let dims = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok());
    Some(CoverInfo {
        mime: mime.to_owned(),
        animated: mime == "image/webp" && webp_is_animated(bytes),
        bytes: bytes.len() as u64,
        width: dims.map(|d| d.0),
        height: dims.map(|d| d.1),
    })
}

/// Validates an upload and returns what should be stored.
/// * WebP (static or animated) is stored untouched, after a decode check.
/// * PNG / JPEG / BMP / static GIF are transcoded to WebP.
/// * Animated GIF/APNG are refused: supply an animated WebP instead.
pub fn ingest(bytes: Vec<u8>) -> Result<Cover, MetaError> {
    let fmt = image::guess_format(&bytes)
        .map_err(|_| MetaError::Invalid("not a recognised image".into()))?;
    match fmt {
        ImageFormat::WebP => {
            // Decode check; for animations this reads the first frame.
            image::load_from_memory_with_format(&bytes, ImageFormat::WebP)
                .map_err(|e| MetaError::Invalid(format!("invalid WebP: {e}")))?;
            Ok(Cover {
                mime: "image/webp".into(),
                bytes,
            })
        }
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Bmp | ImageFormat::Gif => {
            if fmt == ImageFormat::Gif && gif_is_animated(&bytes) {
                return Err(MetaError::Invalid(
                    "animated GIF is not accepted; convert it to an animated WebP".into(),
                ));
            }
            if fmt == ImageFormat::Png && png_is_animated(&bytes) {
                return Err(MetaError::Invalid(
                    "animated PNG is not accepted; convert it to an animated WebP".into(),
                ));
            }
            let img = image::load_from_memory_with_format(&bytes, fmt)
                .map_err(|e| MetaError::Invalid(format!("cannot decode image: {e}")))?;
            Ok(Cover {
                mime: "image/webp".into(),
                bytes: encode_webp(&img)?,
            })
        }
        other => Err(MetaError::Invalid(format!(
            "{other:?} covers are not supported; use WebP, PNG or JPEG"
        ))),
    }
}

pub fn encode_webp(img: &DynamicImage) -> Result<Vec<u8>, MetaError> {
    let rgba = img.to_rgba8();
    let encoder = webp::Encoder::from_rgba(&rgba, rgba.width(), rgba.height());
    Ok(encoder.encode(WEBP_QUALITY).to_vec())
}

fn gif_is_animated(bytes: &[u8]) -> bool {
    // Count image descriptors (0x2C) cheaply by decoding frames lazily.
    use image::AnimationDecoder;
    image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes))
        .map(|d| d.into_frames().take(2).count() > 1)
        .unwrap_or(false)
}

fn png_is_animated(bytes: &[u8]) -> bool {
    // An `acTL` chunk before the first IDAT marks an APNG.
    let mut i = 8;
    while i + 8 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
        match &bytes[i + 4..i + 8] {
            b"acTL" => return true,
            b"IDAT" | b"IEND" => return false,
            _ => {}
        }
        i += 12 + len;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Vec<u8> {
        let img =
            DynamicImage::ImageRgb8(image::RgbImage::from_pixel(8, 6, image::Rgb([200, 30, 90])));
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn png_is_transcoded_to_webp() {
        let c = ingest(png()).unwrap();
        assert_eq!(c.mime, "image/webp");
        let info = info_of(&c.bytes).unwrap();
        assert_eq!(
            (info.width, info.height, info.animated),
            (Some(8), Some(6), false)
        );
    }

    #[test]
    fn webp_is_stored_untouched() {
        let w = ingest(png()).unwrap().bytes;
        assert_eq!(ingest(w.clone()).unwrap().bytes, w);
    }

    #[test]
    fn junk_is_rejected() {
        assert!(matches!(
            ingest(b"hello".to_vec()),
            Err(MetaError::Invalid(_))
        ));
    }

    #[test]
    fn mime_sniffing() {
        let webp = ingest(png()).unwrap().bytes;
        assert_eq!(sniff_mime(&webp), Some("image/webp"));
        assert_eq!(sniff_mime(&png()), Some("image/png"));
        assert_eq!(sniff_mime(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        for junk in [
            &b""[..],
            b"RIFF",
            b"RIFF\0\0\0\0WAVE",
            b"GIF89a",
            &[0xff, 0xd8],
        ] {
            assert_eq!(sniff_mime(junk), None, "{junk:?}");
            assert!(info_of(junk).is_none());
        }
        let info = info_of(&webp).unwrap();
        assert_eq!((info.mime.as_str(), info.animated), ("image/webp", false));
        assert!(
            !webp_is_animated(b"RIFF\0\0\0\0WEBPVP8X"),
            "too short to tell"
        );
    }

    #[test]
    fn apng_detection_reads_chunks_safely() {
        let mut apng = png()[..33].to_vec(); // signature + IHDR
        apng.extend([0, 0, 0, 8]);
        apng.extend(b"acTL");
        apng.extend([0; 12]);
        assert!(png_is_animated(&apng));
        assert!(!png_is_animated(&png()));
        // Truncated or absurd lengths end the walk instead of panicking.
        for bytes in [
            &png()[..20],
            &[
                0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0xff, 0xff, 0xff, b'a', b'b',
                b'c', b'd',
            ][..],
            &[0; 7][..],
        ] {
            assert!(!png_is_animated(bytes));
        }
        assert!(matches!(ingest(apng), Err(MetaError::Invalid(m)) if m.contains("animated PNG")));
    }
}
