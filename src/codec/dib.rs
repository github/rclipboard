//! Windows `CF_DIB` and `CF_DIBV5` data to and from PNG, and DIB to BMP.

use super::pixels::{Pixels, decode_png};
use crate::Image;
use crate::error::{Error, ErrorKind, Result};
use crate::platform::mime;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;
const INFO_HEADER: usize = 40;
const V5_HEADER: usize = 124;
const FILE_HEADER: usize = 14;
/// `LCS_sRGB`, the `bV5CSType` for sRGB pixels.
const LCS_SRGB: u32 = 0x7352_4742;
/// `LCS_GM_IMAGES`, the `bV5Intent` for photographs and images.
const LCS_GM_IMAGES: u32 = 4;

/// The image in these DIBs: the first that converts to PNG, else the last
/// that converts to BMP. Windows makes `CF_DIB` from `CF_DIBV5`, and decoders
/// handle its short header best, so the caller passes `CF_DIB` last.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn to_image(dibs: impl IntoIterator<Item = Vec<u8>>) -> Result<Option<Image>> {
    let (mut bitmap, mut error) = (None, None);
    for dib in dibs {
        match to_png(&dib) {
            Ok(png) => {
                return Ok(Some(Image {
                    mime: mime::PNG,
                    data: png,
                }));
            }
            // Keep an earlier bitmap if this one is also malformed as BMP.
            Err(e) if e.kind() == ErrorKind::Unsupported => match to_bmp(&dib) {
                Ok(bmp) => bitmap = Some(bmp),
                Err(e) => {
                    error.get_or_insert(e);
                }
            },
            Err(e) => {
                error.get_or_insert(e);
            }
        }
    }
    match (bitmap, error) {
        (Some(bmp), _) => Ok(Some(Image {
            mime: mime::BMP,
            data: bmp,
        })),
        (None, Some(error)) => Err(error),
        (None, None) => Ok(None),
    }
}

/// A BMP file of a DIB: the 14-byte file header, then the DIB unchanged.
/// Any bit depth or compression is kept, for a decoder to handle.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn to_bmp(dib: &[u8]) -> Result<Vec<u8>> {
    let header_size = u32_at(dib, 0)? as usize;
    if header_size < INFO_HEADER {
        return Err(unsupported(format!("DIB header size {header_size}")));
    }
    let bit_count = u16_at(dib, 14)?;
    let compression = u32_at(dib, 16)?;
    let colors_used = u32_at(dib, 32)? as usize;
    // An info header is followed by any color masks, then the color table.
    let masks = match compression {
        BI_BITFIELDS if header_size == INFO_HEADER => 12,
        BI_ALPHABITFIELDS if header_size == INFO_HEADER => 16,
        _ => 0,
    };
    let colors = match colors_used {
        // `BI_JPEG` and `BI_PNG` have a bit count of 0 and no color table.
        0 if (1..=8).contains(&bit_count) => 1 << bit_count,
        colors => colors,
    };
    // `header_size` comes from the clipboard, so a 32-bit `usize` can overflow.
    let offset = colors
        .checked_mul(4)
        .and_then(|table| table.checked_add(header_size))
        .and_then(|offset| offset.checked_add(FILE_HEADER + masks))
        .filter(|&offset| offset <= FILE_HEADER + dib.len())
        .ok_or_else(|| malformed("truncated DIB"))?;
    let size = u32::try_from(FILE_HEADER + dib.len()).map_err(|_| malformed("DIB too large"))?;
    let mut bmp = Vec::with_capacity(FILE_HEADER + dib.len());
    bmp.extend(b"BM");
    bmp.extend(size.to_le_bytes());
    bmp.extend([0; 4]);
    bmp.extend((offset as u32).to_le_bytes());
    bmp.extend_from_slice(dib);
    Ok(bmp)
}

/// Converts a PNG into a bottom-up 32-bit `BITMAPV5HEADER` DIB with alpha.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn from_png(png: &[u8]) -> Result<Vec<u8>> {
    let Pixels {
        width,
        height,
        channels,
        data: pixels,
    } = decode_png(png)?;
    let image_size = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&size| {
            u32::try_from(size).is_ok()
                && i32::try_from(width).is_ok()
                && i32::try_from(height).is_ok()
        })
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "PNG too large for a DIB"))?;

    let mut dib = vec![0; V5_HEADER];
    let mut put = |at: usize, value: u32| dib[at..at + 4].copy_from_slice(&value.to_le_bytes());
    put(0, V5_HEADER as u32);
    put(4, width as u32);
    // A positive height stores the rows bottom-up, which every reader handles.
    put(8, height as u32);
    put(12, 1 | (32 << 16));
    put(16, BI_BITFIELDS);
    put(20, image_size as u32);
    put(40, 0x00FF_0000);
    put(44, 0x0000_FF00);
    put(48, 0x0000_00FF);
    put(52, 0xFF00_0000);
    put(56, LCS_SRGB);
    put(108, LCS_GM_IMAGES);
    dib.reserve(image_size);
    for row in pixels.chunks_exact(width * channels).rev() {
        for pixel in row.chunks_exact(channels) {
            let (rgb, alpha) = match *pixel {
                [gray] => ([gray; 3], u8::MAX),
                [gray, alpha] => ([gray; 3], alpha),
                [red, green, blue] => ([red, green, blue], u8::MAX),
                [red, green, blue, alpha] => ([red, green, blue], alpha),
                _ => unreachable!("8-bit PNG output has one to four channels"),
            };
            dib.extend([rgb[2], rgb[1], rgb[0], alpha]);
        }
    }
    Ok(dib)
}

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

    fn encode(width: u32, height: u32, color: png::ColorType, pixels: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        let mut encoder = png::Encoder::new(&mut data, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
        writer.finish().unwrap();
        data
    }

    #[test]
    fn from_png_round_trips_through_to_png() {
        #[rustfmt::skip]
        let rgba = [
            1, 2, 3, 4,  5, 6, 7, 8,  9, 10, 11, 12,
            13, 14, 15, 16,  17, 18, 19, 20,  21, 22, 23, 24,
        ];
        let dib = from_png(&encode(3, 2, png::ColorType::Rgba, &rgba)).unwrap();
        assert_eq!(dib.len(), V5_HEADER + rgba.len());
        assert_eq!(decode(&to_png(&dib).unwrap()), (3, 2, rgba.to_vec()));
    }

    #[test]
    fn from_png_expands_gray_and_rgb() {
        let gray = from_png(&encode(
            2,
            1,
            png::ColorType::GrayscaleAlpha,
            &[7, 8, 9, 10],
        ))
        .unwrap();
        assert_eq!(
            decode(&to_png(&gray).unwrap()),
            (2, 1, vec![7, 7, 7, 8, 9, 9, 9, 10])
        );
        let rgb = from_png(&encode(1, 1, png::ColorType::Rgb, &[1, 2, 3])).unwrap();
        assert_eq!(decode(&to_png(&rgb).unwrap()), (1, 1, vec![1, 2, 3, 255]));
    }

    #[test]
    fn from_png_rejects_invalid_data() {
        let error = from_png(b"not a png").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    fn file_header(bmp: &[u8]) -> (&[u8], u32, u32) {
        let size = u32::from_le_bytes(bmp[2..6].try_into().unwrap());
        let offset = u32::from_le_bytes(bmp[10..14].try_into().unwrap());
        (&bmp[..2], size, offset)
    }

    #[test]
    fn to_bmp_points_past_the_color_table() {
        let data = dib(INFO_HEADER, (1, 1), 8, BI_RGB, 0, &[], &[0; 256 * 4 + 4]);
        let bmp = to_bmp(&data).unwrap();
        assert_eq!(
            file_header(&bmp),
            (&b"BM"[..], 14 + data.len() as u32, 14 + 40 + 1024)
        );
        assert_eq!(&bmp[14..], data);

        let data = dib(INFO_HEADER, (1, 1), 4, BI_RGB, 3, &[], &[0; 4]);
        assert_eq!(file_header(&to_bmp(&data).unwrap()).2, 14 + 40 + 12);

        // A `BI_PNG` DIB, with a bit count of 0, has no color table.
        let data = dib(INFO_HEADER, (1, 1), 0, 5, 0, &[], b"\x89PNG");
        assert_eq!(file_header(&to_bmp(&data).unwrap()).2, 14 + 40);
    }

    #[test]
    fn to_bmp_skips_masks_after_an_info_header() {
        let masks = [0xF800, 0x07E0, 0x001F];
        let data = dib(INFO_HEADER, (1, 1), 16, BI_BITFIELDS, 0, &masks, &[0; 4]);
        assert_eq!(file_header(&to_bmp(&data).unwrap()).2, 14 + 40 + 12);
        let data = dib(V5_HEADER, (1, 1), 16, BI_BITFIELDS, 0, &masks, &[0; 4]);
        assert_eq!(file_header(&to_bmp(&data).unwrap()).2, 14 + 124);
    }

    #[test]
    fn to_bmp_rejects_truncated_dibs() {
        let data = dib(INFO_HEADER, (1, 1), 8, BI_RGB, 0, &[], &[0; 4]);
        assert_eq!(to_bmp(&data).unwrap_err().kind(), ErrorKind::Os);
        assert_eq!(to_bmp(&data[..10]).unwrap_err().kind(), ErrorKind::Os);
    }

    #[test]
    fn to_image_keeps_a_bitmap_when_a_later_one_is_malformed() {
        let masks = [0xF800, 0x07E0, 0x001F];
        let v5 = dib(V5_HEADER, (1, 1), 16, BI_BITFIELDS, 0, &masks, &[0; 4]);
        // 8 bits with no color table: unsupported as PNG, truncated as BMP.
        let truncated = dib(INFO_HEADER, (1, 1), 8, BI_RGB, 0, &[], &[0; 4]);
        let image = to_image([v5.clone(), truncated.clone()]).unwrap().unwrap();
        assert_eq!((image.mime, &image.data[14..]), (mime::BMP, &v5[..]));

        let info = dib(INFO_HEADER, (1, 1), 16, BI_BITFIELDS, 0, &masks, &[0; 4]);
        let image = to_image([v5, info.clone()]).unwrap().unwrap();
        assert_eq!(&image.data[14..], &info[..], "the last bitmap wins");

        let error = to_image([truncated]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Os);
    }
}
