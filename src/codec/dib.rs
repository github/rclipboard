//! Windows `CF_DIB` and `CF_DIBV5` data to PNG.

use crate::error::{Error, ErrorKind, Result};

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const INFO_HEADER: usize = 40;
const V5_HEADER: usize = 124;

/// Converts a 24-bit or 32-bit DIB (`BITMAPINFOHEADER` or `BITMAPV5HEADER`,
/// then the pixels) into an RGBA PNG.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn to_png(dib: &[u8]) -> Result<Vec<u8>> {
    let header_size = u32_at(dib, 0)? as usize;
    if header_size != INFO_HEADER && header_size != V5_HEADER {
        return Err(unsupported(format!("DIB header size {header_size}")));
    }
    if dib.len() < header_size {
        return Err(malformed("truncated DIB header"));
    }
    let width = i32_at(dib, 4)?;
    let height = i32_at(dib, 8)?;
    let bit_count = u16_at(dib, 14)?;
    let compression = u32_at(dib, 16)?;
    let colors_used = u32_at(dib, 32)?;
    if bit_count != 24 && bit_count != 32 {
        return Err(unsupported(format!("{bit_count} bits per pixel")));
    }
    let mut pixel_offset = header_size;
    let [red, green, blue, alpha] = match compression {
        BI_RGB => [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0],
        BI_BITFIELDS if bit_count != 32 => {
            return Err(malformed("BI_BITFIELDS needs 32 bits per pixel"));
        }
        BI_BITFIELDS if header_size == INFO_HEADER => {
            pixel_offset += 12;
            [u32_at(dib, 40)?, u32_at(dib, 44)?, u32_at(dib, 48)?, 0]
        }
        BI_BITFIELDS => [
            u32_at(dib, 40)?,
            u32_at(dib, 44)?,
            u32_at(dib, 48)?,
            u32_at(dib, 52)?,
        ],
        _ => return Err(unsupported(format!("DIB compression {compression}"))),
    };
    if ![red, green, blue].into_iter().all(valid_mask) {
        return Err(malformed("invalid DIB color mask"));
    }
    let alpha = (valid_mask(alpha) && alpha & (red | green | blue) == 0).then_some(alpha);
    if width <= 0 || height == 0 {
        return Err(malformed("invalid DIB size"));
    }

    let width = width as usize;
    let rows = height.unsigned_abs() as usize;
    let bytes_per_pixel = usize::from(bit_count / 8);
    let row_len = width
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| malformed("DIB too large"))?;
    let stride = row_len
        .checked_add(3)
        .ok_or_else(|| malformed("DIB too large"))?
        / 4
        * 4;
    let pixels = (colors_used as usize)
        .checked_mul(4)
        .and_then(|palette| pixel_offset.checked_add(palette))
        .and_then(|start| Some(start..start.checked_add(stride.checked_mul(rows)?)?))
        .and_then(|range| dib.get(range))
        .ok_or_else(|| malformed("truncated DIB pixels"))?;

    let mut rgba = Vec::with_capacity(width * rows * 4);
    for y in 0..rows {
        // A positive height means the rows are stored bottom-up.
        let row = if height > 0 { rows - 1 - y } else { y };
        for pixel in pixels[row * stride..][..row_len].chunks_exact(bytes_per_pixel) {
            let mut value = [0; 4];
            value[..bytes_per_pixel].copy_from_slice(pixel);
            let value = u32::from_le_bytes(value);
            rgba.extend([
                channel(value, red),
                channel(value, green),
                channel(value, blue),
                alpha.map_or(u8::MAX, |alpha| channel(value, alpha)),
            ]);
        }
    }

    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width as u32, rows as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&rgba))
        .map_err(|e| Error::new(ErrorKind::Os, format!("PNG encoding failed: {e}")))?;
    Ok(png)
}

/// A mask is valid if it is one run of set bits.
fn valid_mask(mask: u32) -> bool {
    if mask == 0 {
        return false;
    }
    let bits = u64::from(mask >> mask.trailing_zeros());
    bits & (bits + 1) == 0
}

fn channel(value: u32, mask: u32) -> u8 {
    let max = (1u64 << mask.count_ones()) - 1;
    let level = u64::from((value & mask) >> mask.trailing_zeros());
    (level * 255 / max) as u8
}

fn bytes<const N: usize>(dib: &[u8], at: usize) -> Result<[u8; N]> {
    dib.get(at..at + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| malformed("truncated DIB header"))
}

fn u16_at(dib: &[u8], at: usize) -> Result<u16> {
    bytes(dib, at).map(u16::from_le_bytes)
}

fn u32_at(dib: &[u8], at: usize) -> Result<u32> {
    bytes(dib, at).map(u32::from_le_bytes)
}

fn i32_at(dib: &[u8], at: usize) -> Result<i32> {
    bytes(dib, at).map(i32::from_le_bytes)
}

fn malformed(message: &str) -> Error {
    Error::new(ErrorKind::Os, message)
}

fn unsupported(message: String) -> Error {
    Error::new(ErrorKind::Unsupported, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dib(
        header_size: usize,
        (width, height): (i32, i32),
        bit_count: u16,
        compression: u32,
        colors_used: u32,
        masks: &[u32],
        pixels: &[u8],
    ) -> Vec<u8> {
        let mut data = vec![0; header_size];
        data[0..4].copy_from_slice(&(header_size as u32).to_le_bytes());
        data[4..8].copy_from_slice(&width.to_le_bytes());
        data[8..12].copy_from_slice(&height.to_le_bytes());
        data[12..14].copy_from_slice(&1u16.to_le_bytes());
        data[14..16].copy_from_slice(&bit_count.to_le_bytes());
        data[16..20].copy_from_slice(&compression.to_le_bytes());
        data[32..36].copy_from_slice(&colors_used.to_le_bytes());
        let mask_bytes = masks.iter().flat_map(|mask| mask.to_le_bytes());
        if header_size == V5_HEADER {
            for (i, byte) in mask_bytes.enumerate() {
                data[40 + i] = byte;
            }
        } else {
            data.extend(mask_bytes);
        }
        data.extend(std::iter::repeat_n(0xEE, colors_used as usize * 4));
        data.extend_from_slice(pixels);
        data
    }

    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgba);
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    #[test]
    fn bottom_up_24_bit_with_row_padding() {
        // Width 3 gives 9-byte rows, padded to 12. The bottom row comes first.
        #[rustfmt::skip]
        let pixels = [
            1, 2, 3,  4, 5, 6,  7, 8, 9,  0, 0, 0,
            10, 11, 12,  13, 14, 15,  16, 17, 18,  0, 0, 0,
        ];
        let png = to_png(&dib(INFO_HEADER, (3, 2), 24, BI_RGB, 0, &[], &pixels)).unwrap();
        #[rustfmt::skip]
        let expected = vec![
            12, 11, 10, 255,  15, 14, 13, 255,  18, 17, 16, 255,
            3, 2, 1, 255,  6, 5, 4, 255,  9, 8, 7, 255,
        ];
        assert_eq!(decode(&png), (3, 2, expected));
    }

    #[test]
    fn v5_bitfields_32_bit_keeps_alpha_and_reads_masks_at_offset_40() {
        let masks = [0x0000_00FF, 0x0000_FF00, 0x00FF_0000, 0xFF00_0000];
        let pixels = [10, 20, 30, 128, 40, 50, 60, 0];
        let png = to_png(&dib(
            V5_HEADER,
            (1, -2),
            32,
            BI_BITFIELDS,
            0,
            &masks,
            &pixels,
        ))
        .unwrap();
        assert_eq!(decode(&png), (1, 2, pixels.to_vec()));
    }

    #[test]
    fn info_bitfields_masks_follow_the_header() {
        let masks = [0x0000_00FF, 0x0000_FF00, 0x00FF_0000];
        let pixels = [10, 20, 30, 0];
        let png = to_png(&dib(
            INFO_HEADER,
            (1, 1),
            32,
            BI_BITFIELDS,
            0,
            &masks,
            &pixels,
        ))
        .unwrap();
        assert_eq!(decode(&png), (1, 1, vec![10, 20, 30, 255]));
    }

    #[test]
    fn rgb_32_bit_without_alpha_mask_is_opaque() {
        let pixels = [1, 2, 3, 0, 4, 5, 6, 77];
        let png = to_png(&dib(INFO_HEADER, (2, -1), 32, BI_RGB, 0, &[], &pixels)).unwrap();
        assert_eq!(decode(&png), (2, 1, vec![3, 2, 1, 255, 6, 5, 4, 255]));
    }

    #[test]
    fn colors_used_moves_the_pixels() {
        let pixels = [1, 2, 3, 0];
        let png = to_png(&dib(INFO_HEADER, (1, 1), 32, BI_RGB, 2, &[], &pixels)).unwrap();
        assert_eq!(decode(&png), (1, 1, vec![3, 2, 1, 255]));
    }

    #[test]
    fn truncated_buffer_is_os_error() {
        let data = dib(
            V5_HEADER,
            (2, 2),
            32,
            BI_BITFIELDS,
            1,
            &[0xFF, 0xFF00, 0xFF_0000, 0xFF00_0000],
            &[0; 16],
        );
        assert!(to_png(&data).is_ok());
        for len in 0..data.len() {
            assert_eq!(
                to_png(&data[..len]).unwrap_err().kind(),
                ErrorKind::Os,
                "length {len}"
            );
        }
    }

    #[test]
    fn bitfields_24_bit_is_os_error() {
        let data = dib(
            INFO_HEADER,
            (1, 1),
            24,
            BI_BITFIELDS,
            0,
            &[0xFF, 0xFF00, 0xFF_0000],
            &[0; 4],
        );
        assert_eq!(to_png(&data).unwrap_err().kind(), ErrorKind::Os);
    }

    #[test]
    fn other_layouts_are_unsupported() {
        let data = dib(INFO_HEADER, (1, 1), 8, BI_RGB, 0, &[], &[0; 4]);
        assert_eq!(to_png(&data).unwrap_err().kind(), ErrorKind::Unsupported);
    }
}
