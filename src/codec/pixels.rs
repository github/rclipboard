//! PNG decoding, for platforms that write other image formats beside PNG.

use crate::error::{Error, ErrorKind, Result};

/// An 8-bit image, top row first, with one to four channels for each pixel.
pub(crate) struct Pixels {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) channels: usize,
    pub(crate) data: Vec<u8>,
}

/// Decodes a PNG. Invalid data gives `InvalidInput`.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn decode_png(png: &[u8]) -> Result<Pixels> {
    let invalid =
        |e: png::DecodingError| Error::new(ErrorKind::InvalidInput, format!("invalid PNG: {e}"));
    // The caller supplies the image, so its size is not limited.
    let mut decoder =
        png::Decoder::new_with_limits(std::io::Cursor::new(png), png::Limits { bytes: usize::MAX });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(invalid)?;
    let size = reader
        .output_buffer_size()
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
