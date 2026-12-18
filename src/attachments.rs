//! Local attachment preparation. Only oversized user images need pixel decoding; previews and tool output are separate.
use anyhow::{Context, Result, bail, ensure};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, codecs::jpeg::JpegEncoder,
    imageops::FilterType,
};
use std::io::Cursor;

pub const INPUT_MAX: usize = 20_000_000;
pub const OUTPUT_MAX: usize = 4_000_000;
pub const COUNT_MAX: usize = 8;
pub type Picture = (&'static str, Vec<u8>);

// Screenshots may have a valid signature before the application has finished writing them.
// Check framing without decoding potentially very large pixel buffers, including during replay.
fn complete_png(mut chunks: &[u8]) -> bool {
    if !chunks.starts_with(b"\0\0\0\rIHDR") {
        return false;
    }
    let mut pixels = false;
    while chunks.len() >= 12 {
        let size = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        if size > chunks.len() - 12 {
            return false;
        }
        let mut crc = flate2::Crc::new();
        crc.update(&chunks[4..8 + size]);
        if chunks[8 + size..12 + size] != crc.sum().to_be_bytes() {
            return false;
        }
        match &chunks[4..8] {
            b"IDAT" if size > 0 => pixels = true,
            b"IEND" => return pixels && size == 0,
            _ => (),
        }
        chunks = &chunks[12 + size..];
    }
    false
}

pub(crate) fn complete_mime(data: &[u8]) -> Option<&'static str> {
    let mime = crate::provider::image_mime(data)?;
    let complete = match mime {
        "image/png" => complete_png(&data[8..]),
        "image/jpeg" => {
            let scan = data.windows(2).position(|w| w == b"\xff\xda")?;
            data.get(scan + 8..)?.windows(2).any(|w| w == b"\xff\xd9")
        }
        "image/gif" if matches!(data.get(..6)?, b"GIF87a" | b"GIF89a") => {
            let body = data.get(13..)?;
            let frame = body.iter().position(|&b| b == 0x2c)?;
            body.get(frame + 11..)?.windows(2).any(|w| w == b"\x00;")
        }
        "image/webp" => {
            let size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
            size > 12
                && size <= data.len() - 8
                && matches!(&data[12..16], b"VP8 " | b"VP8L" | b"VP8X")
        }
        _ => false,
    };
    complete.then_some(mime)
}

pub fn prepare(data: Vec<u8>, limit: usize) -> Result<Picture> {
    ensure!(data.len() <= INPUT_MAX, "image exceeds 20 MB");
    let mime = complete_mime(&data).context("unsupported image format or incomplete image")?;
    let limit = limit.min(OUTPUT_MAX);
    if data.len() <= limit {
        return Ok((mime, data));
    }
    ensure!(limit >= 1024, "image exceeds {limit} bytes");
    let format = ImageFormat::from_mime_type(mime).context("unsupported image format")?;
    let mut decoder = ImageReader::with_format(Cursor::new(&data), format).into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(
        w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 40_000_000,
        "image dimensions outside 40 MP limit"
    );
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    if w.max(h) > 4096 {
        image = image.thumbnail(4096, 4096);
    }
    let jpeg = format == ImageFormat::Jpeg;
    image = if jpeg {
        DynamicImage::ImageRgb8(image.into_rgb8())
    } else {
        DynamicImage::ImageRgba8(image.into_rgba8())
    };
    for _ in 0..8 {
        let mut out = Vec::new();
        if jpeg {
            JpegEncoder::new_with_quality(&mut out, 90).encode_image(&image)?;
        } else {
            image.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
        }
        if out.len() <= limit {
            return Ok((if jpeg { "image/jpeg" } else { "image/png" }, out));
        }
        // Estimate the remaining pixel area rather than halving each side and losing small text.
        let scale = ((limit as f64 / out.len() as f64).sqrt() * 0.96).min(0.9);
        let side = |n: u32| ((n as f64 * scale).round() as u32).max(1);
        image = image.resize_exact(
            side(image.width()),
            side(image.height()),
            FilterType::Lanczos3,
        );
    }
    bail!("image still exceeds {limit} bytes after resizing")
}

// A queued message can be delivered to a different model than the one that accepted the draft.
pub async fn fit(mut images: Vec<Picture>, limit: usize) -> Result<Vec<Picture>> {
    ensure!(images.len() <= COUNT_MAX, "attach at most eight images");
    if images.iter().any(|(_, bytes)| bytes.len() > limit) {
        return tokio::task::spawn_blocking(move || {
            for image in &mut images {
                if image.1.len() > limit {
                    *image = prepare(std::mem::take(&mut image.1), limit)?;
                }
            }
            Ok(images)
        })
        .await?;
    }
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Provider, Settings};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::json;

    fn noisy_png() -> Vec<u8> {
        let mut seed = 7_u32;
        let image = image::RgbaImage::from_fn(180, 160, |_, _| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            image::Rgba(seed.to_le_bytes())
        });
        let mut data = Cursor::new(Vec::new());
        image.write_to(&mut data, ImageFormat::Png).unwrap();
        data.into_inner()
    }

    #[test]
    fn incomplete_files_and_bad_png_checksums_are_rejected_without_resizing() {
        let image = DynamicImage::new_rgb8(2, 2);
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::WebP,
        ] {
            let mut bytes = Cursor::new(Vec::new());
            image.write_to(&mut bytes, format).unwrap();
            let mut bytes = bytes.into_inner();
            assert!(complete_mime(&bytes).is_some(), "{format:?}");
            bytes.pop();
            assert!(prepare(bytes, OUTPUT_MAX).is_err(), "{format:?}");
        }
        let mut png = noisy_png();
        png[25] ^= 1;
        assert!(complete_mime(&png).is_none());
        assert!(complete_mime(b"\x89PNG\r\n\x1a\n").is_none());
    }

    #[test]
    fn file_input_preserves_fitting_bytes_and_only_shrinks_the_sent_copy() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("screen.png");
        let data = noisy_png();
        assert_eq!(prepare(data.clone(), data.len()).unwrap().1, data);
        std::fs::write(&path, &data).unwrap();
        let item = crate::provider::user(
            Provider::Anthropic,
            "image",
            std::slice::from_ref(&path),
            Some(4096),
        )
        .unwrap();
        let source = &item["content"][1]["source"];
        assert_eq!(source["media_type"], "image/png");
        let bytes = STANDARD.decode(source["data"].as_str().unwrap()).unwrap();
        assert!(bytes.len() <= 4096);
        let resized = image::load_from_memory(&bytes).unwrap();
        assert!(resized.width() < 180 && resized.color().has_alpha());
        assert_eq!(std::fs::read(path).unwrap(), data);
    }

    #[tokio::test]
    async fn queued_images_use_the_final_model_budget() {
        let settings: Settings = serde_json::from_value(json!({
            "image_max_bytes": 9000, "model": "normal",
            "model_options": {"small": {"image_max_bytes": 2048}}
        }))
        .unwrap();
        let mut cfg = Config::new(settings, Settings::default(), false).unwrap();
        assert_eq!(cfg.image_budget(), 9000);
        let mut jpeg = Vec::new();
        let image = image::load_from_memory(&noisy_png()).unwrap().into_rgb8();
        JpegEncoder::new(&mut jpeg).encode_image(&image).unwrap();
        assert!(jpeg.len() > 9000);
        cfg.set_model("small".into());
        let images = fit(vec![("image/jpeg", jpeg)], cfg.image_budget())
            .await
            .unwrap();
        assert_eq!(images[0].0, "image/jpeg");
        assert!(images[0].1.len() <= 2048);
        assert!(image::load_from_memory(&images[0].1).is_ok());
        cfg.set_model("normal".into());
        assert_eq!(cfg.image_budget(), 9000);
        cfg.model_options.get_mut("small").unwrap().image_max_bytes = Some(OUTPUT_MAX + 1);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn oversized_or_invalid_inputs_fail_without_large_pixel_allocations() {
        assert!(
            prepare(vec![0; INPUT_MAX + 1], OUTPUT_MAX)
                .unwrap_err()
                .to_string()
                .contains("20 MB")
        );
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0]);
        gif.resize(2048, 0);
        assert!(prepare(gif, 1024).is_err());
        assert!(prepare(vec![0; 2000], 1024).is_err());
    }
}
