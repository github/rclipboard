//! PNG decoding, for platforms that write other image formats beside PNG.

use crate::error::{Error, ErrorKind, Result};

/// An 8-bit image, top row first, with one to four channels for each pixel.
pub(crate) struct Pixels {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) channels: usize,
    pub(crate) data: Vec<u8>,
}

/// The largest image, in bytes with 4 channels: 16384 by 16384 pixels.
const MAX_BYTES: usize = 1 << 30;

/// Decodes a PNG and checks all of its chunks. Invalid data, or an image
/// larger than `MAX_BYTES` with 4 channels, gives `InvalidInput`. Callers
/// can then expand the pixels to 4 channels.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn decode_png(png: &[u8]) -> Result<Pixels> {
    let invalid =
        |e: png::DecodingError| Error::new(ErrorKind::InvalidInput, format!("invalid PNG: {e}"));
    let limits = png::Limits { bytes: MAX_BYTES };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), limits);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(invalid)?;
    // A small PNG can declare a huge size, so check it before the allocation.
    let (width, height) = reader.info().size();
    let size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&rgba| rgba <= MAX_BYTES)
        .and_then(|_| reader.output_buffer_size())
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "PNG too large"))?;
    let mut data = vec![0; size];
    let info = reader.next_frame(&mut data).map_err(invalid)?;
    // The chunks after the image data, through `IEND`, must be valid too.
    reader.finish().map_err(invalid)?;
    data.truncate(info.buffer_size());
    Ok(Pixels {
        width: info.width as usize,
        height: info.height as usize,
        channels: info.color_type.samples(),
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32, color: png::ColorType, pixels: &[u8]) -> Vec<u8> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(color);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
        writer.finish().unwrap();
        png
    }

    #[test]
    fn huge_png_is_rejected_before_allocation() {
        // 512 MiB as gray, but 2 GiB with 4 channels.
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 32768, 16384);
        encoder.set_color(png::ColorType::Grayscale);
        let mut writer = encoder.write_header().unwrap();
        writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
        drop(writer);
        let error = decode_png(&png).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(error.to_string().contains("too large"), "{error}");
    }

    #[test]
    fn corrupt_trailing_chunk_is_invalid() {
        let mut png = png(1, 1, png::ColorType::Rgba, &[1, 2, 3, 4]);
        assert!(decode_png(&png).is_ok());
        // The last byte is part of the `IEND` CRC.
        *png.last_mut().unwrap() ^= 1;
        let error = decode_png(&png).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{error}");
    }
}
