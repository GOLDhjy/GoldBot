//! 部分截图的 DIBV5 头被 arboard 改写后会导致解码器多跳过 12 字节。
//! 常规读取失败时，直接解码 Windows 提供的原始位图，不改写剪贴板。

use std::{io::Cursor, num::NonZeroU32};

use clipboard_win::{Clipboard, formats, is_format_avail, raw, seq_num};
use image::{DynamicImage, ImageDecoder, RgbaImage, codecs::bmp::BmpDecoder};

use goldbot_core::{
    agent::provider::ImageInput,
    session::{Result, SessionError::Invalid},
};

pub(super) fn read_bitmap(sequence: Option<NonZeroU32>) -> Result<Option<ImageInput>> {
    let clipboard =
        Clipboard::new_attempts(5).map_err(|_| Invalid("剪贴板正被占用，请稍后再按 F4"))?;
    if seq_num() != sequence {
        return Err(Invalid("剪贴板内容已变化，请重新粘贴"));
    }
    let Some(format) = [formats::CF_DIB, formats::CF_DIBV5]
        .into_iter()
        .find(|&format| is_format_avail(format))
    else {
        return Ok(None);
    };
    let size = raw::size(format)
        .ok_or(Invalid("无法读取剪贴板位图大小"))?
        .get();
    // 在分配前限制原始数据，给位图头、掩码和调色板留出空间。
    if size > ImageInput::MAX_DECODE_BYTES + 4096 {
        return Err(Invalid("剪贴板位图过大，请缩小图片后重试"));
    }
    let mut data = vec![0; size];
    let read = raw::get(format, &mut data).map_err(|_| Invalid("无法读取剪贴板位图"))?;
    drop(clipboard);
    let pixels = decode_bitmap(&data[..read])?;
    let (width, height) = pixels.dimensions();
    Ok(Some(ImageInput::from_rgba(
        width as usize,
        height as usize,
        &pixels,
    )?))
}

fn decode_bitmap(data: &[u8]) -> Result<RgbaImage> {
    let decoder = BmpDecoder::new_without_file_header(Cursor::new(data))
        .map_err(|_| Invalid("剪贴板位图格式无效，请重新截图"))?;
    let (width, height) = decoder.dimensions();
    ImageInput::rgba_len(width as usize, height as usize)?;
    DynamicImage::from_decoder(decoder)
        .map(|image| image.into_rgba8())
        .map_err(|_| Invalid("剪贴板位图解码失败，请重新截图"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 复现同一次截图提供的两种头部。普通 DIB 的三色掩码在头部之后，
    // DIBV5 的掩码在头部之内，像素紧接 124 字节的头部。
    fn screenshot(v5: bool) -> Vec<u8> {
        let header_len: u32 = if v5 { 124 } else { 40 };
        let mut data = vec![0; header_len as usize];
        data[0..4].copy_from_slice(&header_len.to_le_bytes());
        data[4..8].copy_from_slice(&1i32.to_le_bytes());
        data[8..12].copy_from_slice(&2i32.to_le_bytes());
        data[12..16].copy_from_slice(&[1, 0, 32, 0]);
        if v5 {
            data[52..56].copy_from_slice(&0xff000000u32.to_le_bytes());
        } else {
            data[16..20].copy_from_slice(&3u32.to_le_bytes());
            data[20..24].copy_from_slice(&8u32.to_le_bytes());
            for mask in [0xff0000u32, 0xff00, 0xff] {
                data.extend(mask.to_le_bytes());
            }
        }
        data.extend([0, 0, 255, 255, 255, 0, 0, 255]);
        data
    }

    #[test]
    fn windows_screenshot_formats_preserve_row_order_and_channels() {
        for v5 in [false, true] {
            let pixels = decode_bitmap(&screenshot(v5)).unwrap();
            assert_eq!(pixels.dimensions(), (1, 2));
            assert_eq!(pixels.into_raw(), [0, 0, 255, 255, 255, 0, 0, 255]);
        }
    }

    #[test]
    fn truncated_and_oversized_bitmaps_are_rejected() {
        let mut data = screenshot(true);
        data.pop();
        assert!(decode_bitmap(&data).is_err());
        data[4..8].copy_from_slice(&8193i32.to_le_bytes());
        let err = decode_bitmap(&data).unwrap_err();
        assert!(err.to_string().contains("8192"));
    }
}
