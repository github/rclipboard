//! PNG decoding, for platforms that write other image formats beside PNG.

use crate::error::{Error, ErrorKind, Result};

/// An 8-bit image, top row first, with one to four channels for each pixel.
pub(crate) struct Pixels {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) channels: usize,
    pub(crate) data: Vec<u8>,
}

/// The largest decoded image, in bytes: 16384 by 16384 pixels with 4 channels.
const MAX_BYTES: usize = 1 << 30;

/// Decodes a PNG. Invalid data or a decoded image larger than `MAX_BYTES`
/// gives `InvalidInput`.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn decode_png(png: &[u8]) -> Result<Pixels> {
    let invalid =
        |e: png::DecodingError| Error::new(ErrorKind::InvalidInput, format!("invalid PNG: {e}"));
    let limits = png::Limits { bytes: MAX_BYTES };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), limits);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(invalid)?;
    // A small PNG can declare a huge size, so check it before the allocation.
    let size = reader
        .output_buffer_size()
        .filter(|&size| size <= MAX_BYTES)
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "PNG too large"))?;
    let mut data = vec![0; size];
    let info = reader.next_frame(&mut data).map_err(invalid)?;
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

    #[test]
    fn huge_png_is_rejected_before_allocation() {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 65535, 65535);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
        drop(writer);
        let error = decode_png(&png).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(error.to_string().contains("too large"), "{error}");
    }
}
