//! 部分截图的 DIBV5 头被 arboard 改写后会导致解码器多跳过 12 字节。
//! 常规读取失败时，直接读取 Windows 原始位图并交给 `goldbot-core` 统一解码与校验。

use std::num::NonZeroU32;

use clipboard_win::{Clipboard, formats, is_format_avail, raw, seq_num};

use goldbot_core::{
    ImageInput,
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
    Ok(Some(ImageInput::from_dib(&data[..read])?))
}
