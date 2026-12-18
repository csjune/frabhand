//! Read an image from the system clipboard into a private temporary file.

#[cfg(not(any(target_os = "macos", windows)))]
use anyhow::Context;
use anyhow::Result;
#[cfg(any(target_os = "macos", windows))]
use anyhow::ensure;
#[cfg(not(target_os = "macos"))]
use std::io::Write;
use std::time::Duration;

pub(super) async fn image() -> Result<tempfile::NamedTempFile> {
    const LIMIT: usize = frabhand::attachments::INPUT_MAX;
    #[cfg(target_os = "macos")]
    {
        let file = tempfile::Builder::new().suffix(".png").tempfile()?;
        let script = "on run argv\nset f to open for access POSIX file (item 1 of argv) with write permission\n\
            try\nwrite (the clipboard as «class PNGf») to f\nend try\nclose access f\nend run";
        let status = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::process::Command::new("osascript")
                .args(["-e", script, "--"])
                .arg(file.path())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await??;
        ensure!(
            status.success() && file.as_file().metadata()?.len() <= LIMIT as u64,
            "could not read clipboard image"
        );
        let data = std::fs::read(file.path())?;
        ensure!(
            frabhand::provider::image_mime(&data).is_some(),
            "no supported image on the clipboard"
        );
        return Ok(file);
    }
    #[cfg(windows)]
    {
        let mut file = tempfile::Builder::new().suffix(".png").tempfile()?;
        if let Ok(Ok(Some(data))) = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::task::spawn_blocking(move || windows::read_image(LIMIT)),
        )
        .await
        {
            ensure!(
                data.len() <= LIMIT && frabhand::provider::image_mime(&data).is_some(),
                "no supported image on the clipboard"
            );
            file.write_all(&data)?;
            return Ok(file);
        }
        // Fallback for unusual GDI clipboard formats not covered by raw PNG/DIB decoding.
        let script = "$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName System.Windows.Forms; \
            $img = [System.Windows.Forms.Clipboard]::GetImage(); \
            if ($null -eq $img) { exit 2 }; \
            try { $img.Save($env:FRABHAND_CLIPBOARD_IMAGE, [System.Drawing.Imaging.ImageFormat]::Png) } \
            finally { $img.Dispose() }";
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(frabhand::shell::pwsh().await?)
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    script,
                ])
                .env("FRABHAND_CLIPBOARD_IMAGE", file.path())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await;
        if let Ok(Ok(status)) = status
            && status.success()
            && file.as_file().metadata()?.len() <= LIMIT as u64
        {
            let data = std::fs::read(file.path())?;
            if frabhand::provider::image_mime(&data).is_some() {
                return Ok(file);
            }
        }
        anyhow::bail!("no supported image on the clipboard");
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        use tokio::io::AsyncReadExt;
        let mut file = tempfile::Builder::new().suffix(".png").tempfile()?;
        let mut reason = "Install wl-paste or xclip to paste images";
        for (program, args) in [
            ("wl-paste", ["--type", "image/png"].as_slice()),
            (
                "xclip",
                ["-selection", "clipboard", "-t", "image/png", "-o"].as_slice(),
            ),
        ] {
            let child = tokio::process::Command::new(program)
                .args(args)
                .kill_on_drop(true)
                .stderr(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .spawn();
            let Ok(mut child) = child else { continue };
            reason = "No supported image on the clipboard";
            let mut data = Vec::new();
            let mut output = child
                .stdout
                .take()
                .context("clipboard has no output")?
                .take((LIMIT + 1) as u64);
            if !matches!(
                tokio::time::timeout(Duration::from_secs(3), output.read_to_end(&mut data)).await,
                Ok(Ok(_))
            ) {
                reason = "Could not read clipboard image";
                continue;
            }
            if data.len() > LIMIT {
                anyhow::bail!("Clipboard image exceeds 20 MB");
            }
            if frabhand::provider::image_mime(&data).is_some() {
                file.write_all(&data)?;
                return Ok(file);
            }
        }
        anyhow::bail!(reason)
    }
}

#[cfg(any(windows, test))]
fn channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    let value = (pixel & mask) >> shift;
    if max == 255 {
        value as u8
    } else if max == 0 {
        0
    } else {
        ((u64::from(value) * 255 + u64::from(max) / 2) / u64::from(max)) as u8
    }
}

/// Convert uncompressed 24-bit or 32-bit Windows CF_DIB / CF_DIBV5 bytes into PNG.
#[cfg(any(windows, test))]
fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    use image::{ImageFormat, RgbaImage};
    use std::io::Cursor;

    if dib.len() < 40 {
        return None;
    }
    let le_u32 = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            dib.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let le_i32 = |offset: usize| -> Option<i32> {
        Some(i32::from_le_bytes(
            dib.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let le_u16 = |offset: usize| -> Option<u16> {
        Some(u16::from_le_bytes(
            dib.get(offset..offset + 2)?.try_into().ok()?,
        ))
    };
    let header_size = usize::try_from(le_u32(0)?).ok()?;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let width = u32::try_from(le_i32(4)?).ok()?;
    let raw_height = le_i32(8)?;
    if width == 0 || raw_height == 0 {
        return None;
    }
    let top_down = raw_height < 0;
    let height = raw_height.unsigned_abs();
    if u64::from(width) * u64::from(height) > 40_000_000 {
        return None;
    }
    if le_u16(12)? != 1 {
        return None;
    }
    let bpp = le_u16(14)?;
    let compression = le_u32(16)?;
    let clr_used = usize::try_from(le_u32(32)?).ok()?;

    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    if !matches!(
        (bpp, compression),
        (24, BI_RGB) | (32, BI_RGB | BI_BITFIELDS)
    ) {
        return None;
    }
    // For BITMAPINFOHEADER (40 bytes) with BI_BITFIELDS, the 3 channel masks follow the header.
    let extra_masks = if compression == BI_BITFIELDS && header_size == 40 {
        12usize
    } else {
        0
    };
    let masks = if compression == BI_BITFIELDS {
        let r = le_u32(40)?;
        let g = le_u32(44)?;
        let b = le_u32(48)?;
        let a = if header_size >= 56 {
            le_u32(52).unwrap_or(0)
        } else {
            0
        };
        (r, g, b, a)
    } else {
        (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000)
    };
    let pixel_offset = header_size
        .checked_add(extra_masks)?
        .checked_add(clr_used.checked_mul(4)?)?;
    let pixels = dib.get(pixel_offset..)?;
    let bytes_per_pixel = usize::from(bpp / 8);
    let stride = (usize::try_from(width).ok()?.checked_mul(bytes_per_pixel)? + 3) & !3;
    let needed = stride.checked_mul(usize::try_from(height).ok()?)?;
    if pixels.len() < needed {
        return None;
    }
    let mut rgba = vec![0u8; usize::try_from(width).ok()? * usize::try_from(height).ok()? * 4];
    let mut any_nonzero_alpha = false;
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let row = &pixels[src_y * stride..src_y * stride + width as usize * bytes_per_pixel];
        let dst_row = &mut rgba[y * width as usize * 4..(y + 1) * width as usize * 4];
        if bpp == 24 {
            for (src, dst) in row
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }
            any_nonzero_alpha = true;
        } else {
            for (src, dst) in row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                let word = u32::from_le_bytes(*src);
                dst[0] = channel(word, masks.0);
                dst[1] = channel(word, masks.1);
                dst[2] = channel(word, masks.2);
                let alpha = if masks.3 == 0 {
                    255
                } else {
                    channel(word, masks.3)
                };
                any_nonzero_alpha |= alpha != 0;
                dst[3] = alpha;
            }
        }
    }
    // Many Windows apps place 32-bit BI_RGB bitmaps with alpha bytes left at 0 for opaque images.
    if !any_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
    let image = RgbaImage::from_raw(width, height, rgba)?;
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

#[cfg(windows)]
mod windows {
    use super::dib_to_png;
    use std::ffi::c_void;

    const CF_DIB: u32 = 8;
    const CF_DIBV5: u32 = 17;
    const MAX_DIB_BYTES: usize = 64 * 1024 * 1024;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(hmem: *mut c_void) -> *const u8;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GlobalSize(hmem: *mut c_void) -> usize;
    }

    struct OpenGuard;
    impl Drop for OpenGuard {
        fn drop(&mut self) {
            // SAFETY: pairs with a successful OpenClipboard call.
            unsafe {
                CloseClipboard();
            }
        }
    }

    struct LockGuard(*mut c_void);
    impl Drop for LockGuard {
        fn drop(&mut self) {
            // SAFETY: pairs with a successful GlobalLock call.
            unsafe {
                GlobalUnlock(self.0);
            }
        }
    }

    fn read_format(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
        // SAFETY: clipboard is currently opened by OpenGuard on this thread.
        unsafe {
            if IsClipboardFormatAvailable(format) == 0 {
                return None;
            }
            let handle = GetClipboardData(format);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            if size == 0 || size > max_bytes {
                return None;
            }
            let ptr = GlobalLock(handle);
            if ptr.is_null() {
                return None;
            }
            let _unlock = LockGuard(handle);
            Some(std::slice::from_raw_parts(ptr, size).to_vec())
        }
    }

    pub(super) fn read_image(limit: usize) -> Option<Vec<u8>> {
        let mut opened = false;
        for _ in 0..5 {
            // SAFETY: null HWND opens the clipboard for the current task.
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            return None;
        }
        let _guard = OpenGuard;
        let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
        // SAFETY: NUL-terminated UTF-16 format name.
        let png_format = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };
        if png_format != 0
            && let Some(bytes) = read_format(png_format, limit)
            && frabhand::provider::image_mime(&bytes).is_some()
        {
            return Some(bytes);
        }
        for format in [CF_DIBV5, CF_DIB] {
            if let Some(dib) = read_format(format, MAX_DIB_BYTES)
                && let Some(png) = dib_to_png(&dib)
                && png.len() <= limit
            {
                return Some(png);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dib_header(
        header_size: u32,
        width: i32,
        height: i32,
        bpp: u16,
        compression: u32,
    ) -> Vec<u8> {
        let mut buf = vec![0u8; header_size as usize];
        buf[0..4].copy_from_slice(&header_size.to_le_bytes());
        buf[4..8].copy_from_slice(&width.to_le_bytes());
        buf[8..12].copy_from_slice(&height.to_le_bytes());
        buf[12..14].copy_from_slice(&1u16.to_le_bytes());
        buf[14..16].copy_from_slice(&bpp.to_le_bytes());
        buf[16..20].copy_from_slice(&compression.to_le_bytes());
        buf
    }

    #[test]
    fn converts_bottom_up_24bit_and_zero_alpha_32bit_dib_to_png() {
        // 1x2 bottom-up 24-bit BGR: bottom row blue, top row red; stride padded to 4 bytes.
        let mut dib24 = dib_header(40, 1, 2, 24, 0);
        dib24.extend_from_slice(&[255, 0, 0, 0]);
        dib24.extend_from_slice(&[0, 0, 255, 0]);
        let png = dib_to_png(&dib24).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(0, 1).0, [0, 0, 255, 255]);

        // 1x1 top-down 32-bit BI_RGB with zero alpha should become opaque green.
        let mut dib32 = dib_header(40, 1, -1, 32, 0);
        dib32.extend_from_slice(&[0, 255, 0, 0]);
        let png = dib_to_png(&dib32).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(0, 0).0, [0, 255, 0, 255]);

        // 1x1 top-down 32-bit BI_BITFIELDS (V5 header, RGBA masks).
        let mut dibv5 = dib_header(124, 1, -1, 32, 3);
        dibv5[40..44].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        dibv5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dibv5[48..52].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dibv5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        dibv5.extend_from_slice(&[10, 20, 30, 128]);
        let png = dib_to_png(&dibv5).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30, 128]);
    }
}
