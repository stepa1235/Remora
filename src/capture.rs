use image::{ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage};
use std::io::{self, Cursor, ErrorKind};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 3840 * 2160;

/// Capture the full Wayland desktop in memory only. Called after local approval.
#[cfg(target_os = "linux")]
pub fn frame() -> io::Result<Vec<u8>> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    // Bound the lifetime of a compositor request even if no frame arrives.
    let mut child = Command::new("timeout")
        .args([
            "-k", "1s", "3s", "grim", "-c", "-s", "0.6", "-t", "jpeg", "-q", "75", "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .expect("piped stdout")
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes);
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err(io::Error::other(format!("grim failed: {status}")));
    }
    check_size(&bytes)?;
    Ok(bytes)
}

#[cfg(not(target_os = "linux"))]
pub fn frame() -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "Wayland capture only",
    ))
}

fn check_size(data: &[u8]) -> io::Result<()> {
    if data.is_empty() || data.len() > MAX_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidData, "invalid frame size"));
    }
    Ok(())
}

pub fn decode(data: &[u8]) -> io::Result<RgbImage> {
    check_size(data)?;
    let mut reader = ImageReader::with_format(Cursor::new(data), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let invalid = |e| io::Error::new(ErrorKind::InvalidData, e);
    let decoder = reader.into_decoder().map_err(invalid)?;
    let (width, height) = decoder.dimensions();
    // The allocator limit is advisory, so bound the RGB output before allocation.
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 || pixels > MAX_PIXELS {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid pixel count",
        ));
    }
    Ok(image::DynamicImage::from_decoder(decoder)
        .map_err(invalid)?
        .into_rgb8())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .encode_image(&RgbImage::new(width, height))
            .unwrap();
        bytes
    }

    #[test]
    fn synthetic_frame_roundtrip() {
        let img = decode(&jpeg(32, 24)).unwrap();
        assert_eq!(img.dimensions(), (32, 24));
        assert_eq!(img.as_raw().len(), 32 * 24 * 3);
    }

    #[test]
    fn rejects_bad_frames() {
        assert!(decode(&[]).is_err());
        assert!(decode(b"not jpeg").is_err());
        assert!(decode(&vec![0; MAX_BYTES + 1]).is_err());
        assert!(decode(&jpeg(MAX_SIDE + 1, 1)).is_err());

        // Override SOF0 dimensions without allocating a large image.
        let mut bytes = jpeg(16, 16);
        let sof = bytes.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        bytes[sof + 5..sof + 9].copy_from_slice(&[0x10, 0, 0x10, 0]);
        assert!(decode(&bytes).is_err());
    }
}
