//! Video container backends: MP4 (and QuickTime `.mov`) and Matroska (and
//! WebM). The byte-level work lives in the `tagpatch` crate.
pub mod info;
pub mod mkv;
pub mod mp4;

#[cfg(test)]
mod tests {
    use crate::{
        meta::{
            model::{Cover, CoverEdit, CoverEdits, Metadata},
            read_snapshot,
            stage::Stager,
            write_edited,
        },
        testutil::{clip, decodes_cleanly, ffmpeg, have_ffmpeg, scratch},
    };

    /// `.mov` goes through the MP4 backend and `.webm` through Matroska's;
    /// both take an edit, cover included, read it back, and still decode.
    /// (ffmpeg writes a `.mov` title as a QuickTime `udta` string, which the
    /// MP4 backend, reading the iTunes item list, does not see.)
    #[test]
    fn mov_and_webm_are_read_and_edited() {
        if !have_ffmpeg() {
            return;
        }
        let d = scratch();
        let mov = d.path().join("a.mov");
        clip(&mov, &[]);
        let webm = d.path().join("a.webm");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=25:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=d=2",
            "-c:v",
            "libvpx",
            "-deadline",
            "realtime",
            "-c:a",
            "libopus",
            "-shortest",
            "-metadata",
            "title=Old webm",
            webm.to_str().unwrap(),
        ]);
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            12,
            image::Rgb([20, 200, 90]),
        ));
        let cover = Cover {
            mime: "image/webp".into(),
            bytes: crate::meta::cover::encode_webp(&img).unwrap(),
        };
        let wanted = Metadata {
            title: Some("New title".into()),
            performers: vec!["Ann Example".into()],
            ..Metadata::default()
        };
        assert_eq!(
            read_snapshot(&webm).unwrap().metadata.title.as_deref(),
            Some("Old webm")
        );
        for src in [&mov, &webm] {
            read_snapshot(src).unwrap();
            let ext = src.extension().unwrap().to_str().unwrap();
            let out = d.path().join(format!("out.{ext}"));
            write_edited(
                src,
                &out,
                &wanted,
                &CoverEdits::still(CoverEdit::Set(cover.clone())),
                &Stager::new(),
            )
            .unwrap();
            let after = read_snapshot(&out).unwrap();
            assert_eq!(after.metadata, wanted, "{out:?}");
            assert!(after.cover.is_some(), "{out:?}");
            assert!(decodes_cleanly(&out), "{out:?}");
        }
    }
}
