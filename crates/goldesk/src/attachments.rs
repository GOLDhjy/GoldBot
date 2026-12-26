use std::{
    fs::File,
    io::{Cursor, Read},
    path::PathBuf,
    sync::Arc,
};

use goldbot_core::{EmbeddedText, HistoryEvent, ImageError, ImageInput, ImageLimits};
use gpui_kit::*;
use image::{DynamicImage, ImageDecoder, codecs::bmp::BmpDecoder};

use crate::{Goldesk, style::*};

#[derive(Clone)]
pub struct Attachment {
    pub name: String,
    pub event: HistoryEvent,
    pub preview: Option<Arc<Image>>,
}

pub enum Source {
    File(PathBuf),
    Clipboard(Image),
}

const MAX_TEXT: usize = 256 * 1024;

// Windows 截图常以 DIB 进入剪贴板，GPUI 已为它补上 BMP 文件头。
// 解码前检查像素大小，单张图片的 4 MiB 限制由核心在转成 PNG 后检查。
fn clipboard_bitmap(bytes: Vec<u8>) -> Result<ImageInput, ImageError> {
    let invalid = |_| ImageError::Invalid("剪贴板位图解码失败，请重新截图");
    let decoder = BmpDecoder::new(Cursor::new(bytes)).map_err(invalid)?;
    let (width, height) = decoder.dimensions();
    let (width, height) = (width as usize, height as usize);
    ImageInput::rgba_len(width, height)?;
    let pixels = DynamicImage::from_decoder(decoder)
        .map_err(invalid)?
        .into_rgba8();
    ImageInput::from_rgba(width, height, &pixels)
}

impl Attachment {
    fn image(name: String, image: Image) -> Result<Self, ImageError> {
        let (input, preview) = if image.format == ImageFormat::Bmp {
            let input = clipboard_bitmap(image.bytes)?;
            let preview = Image::from_bytes(ImageFormat::Png, input.decode_bytes()?);
            (input, preview)
        } else {
            let input = ImageInput::from_bytes(image.format.mime_type(), &image.bytes)?;
            (input, image)
        };
        Ok(Self {
            name,
            event: HistoryEvent::image(input),
            preview: Some(Arc::new(preview)),
        })
    }

    fn load(source: Source) -> Result<Self, String> {
        let path = match source {
            Source::Clipboard(image) => {
                return Self::image("剪贴板图片".into(), image).map_err(|e| e.to_string());
            }
            Source::File(path) => path,
        };
        let name = path
            .file_name()
            .ok_or("无法确定文件名")?
            .to_string_lossy()
            .into_owned();
        let format = match path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "png" => Some(ImageFormat::Png),
            "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
            "webp" => Some(ImageFormat::Webp),
            _ => None,
        };
        let max = if format.is_some() {
            4 * 1024 * 1024
        } else {
            MAX_TEXT
        };
        if !path.is_file() {
            return Err("请选择普通文件".into());
        }
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|f| f.take(max as u64 + 1).read_to_end(&mut bytes))
            .map_err(|_| format!("{name} 无法读取"))?;
        if bytes.len() > max {
            return Err(format!("{name} 超过大小限制（{} KiB）", max / 1024));
        }
        if let Some(format) = format {
            return Self::image(name, Image::from_bytes(format, bytes)).map_err(|e| e.to_string());
        }
        let text = String::from_utf8(bytes)
            .ok()
            .filter(|s| !s.contains('\0'))
            .ok_or("仅支持 UTF-8 文本、PNG、JPEG 和 WebP 文件")?;
        let embedded = EmbeddedText::new(name.clone(), text, Some("text/plain".into()));
        Ok(Self {
            name,
            event: HistoryEvent::embedded_resource(embedded),
            preview: None,
        })
    }
}

fn extend_files(
    mut files: Vec<Attachment>,
    src: Vec<Source>,
    images: bool,
) -> Result<Vec<Attachment>, String> {
    if files.len() + src.len() > 12 {
        return Err("每条消息最多选择 12 个附件".into());
    }
    for source in src {
        files.push(Attachment::load(source)?);
    }
    let mut limits = ImageLimits::default();
    let mut text_bytes = 0;
    for f in &files {
        match &f.event {
            HistoryEvent::Image { image, .. } => {
                if !images {
                    return Err("当前模型不支持图片，请切换视觉模型".into());
                }
                limits.account(image).map_err(|e| e.to_string())?;
            }
            HistoryEvent::EmbeddedResource { resource, .. } => text_bytes += resource.text().len(),
            _ => {}
        }
    }
    if text_bytes > MAX_TEXT {
        return Err("文本附件合计不能超过 256 KiB".into());
    }
    Ok(files)
}

impl Goldesk {
    pub fn pick_files(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(id) = self.active.clone() else {
            return;
        };
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("添加附件".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                let _ = this.update(cx, |desk, cx| {
                    desk.attach(id, paths.into_iter().map(Source::File).collect(), cx)
                });
            }
        })
        .detach();
    }

    pub fn attach(&mut self, id: String, sources: Vec<Source>, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.get_mut(&id) else {
            return;
        };
        if self.loading || chat.attaching || chat.history.submitting {
            return;
        }
        chat.attaching = true;
        let files = chat.files.clone();
        let images = chat.handle.snapshot().supports_images;
        let job = cx.background_spawn(async move { extend_files(files, sources, images) });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |desk, cx| {
                if let Some(chat) = desk.chats.get_mut(&id) {
                    chat.attaching = false;
                    match result {
                        Ok(files) => chat.files = files,
                        Err(e) => chat.history.notice = Some(e),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn attachment_row(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut tray = row().gap_1().flex_wrap();
        if let Some(chat) = self.chat() {
            for (i, file) in chat.files.iter().enumerate() {
                let mut chip = row().pl_2().gap_1().bg(p.rail).rounded_lg();
                chip = if let Some(image) = &file.preview {
                    chip.child(
                        Self::thumbnail(("draft-image", i), image.clone(), cx)
                            .size(px(40.))
                            .rounded_md()
                            .test_support(),
                    )
                } else {
                    chip.child(icon("file-text", 16.))
                };
                tray =
                    tray.child(
                        chip.child(div().max_w(px(146.)).truncate().child(file.name.clone()))
                            .child(button(("remove", i), "x", "移除附件", p).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(chat) =
                                        this.active.as_ref().and_then(|id| this.chats.get_mut(id))
                                        && !chat.attaching
                                        && !chat.history.submitting
                                        && i < chat.files.len()
                                    {
                                        chat.files.remove(i);
                                    }
                                    cx.notify();
                                }),
                            )),
                    );
            }
            if chat.attaching {
                tray = tray.child("正在读取附件…");
            }
        }
        tray
    }
}

#[cfg(test)]
mod tests {
    use goldbot_core::HistoryEvent;
    use gpui_kit::{Image, ImageFormat};

    use super::{Attachment, MAX_TEXT, Source, clipboard_bitmap};

    // GPUI 为 32 位 BI_RGB 截图补上文件头，像素按从下到上的 BGRX 顺序存放。
    fn bitmap_header(width: u32, height: u32) -> Vec<u8> {
        let mut bmp = vec![0; 54];
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&(54 + width * height * 4).to_le_bytes());
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&width.to_le_bytes());
        bmp[22..26].copy_from_slice(&height.to_le_bytes());
        bmp[26..30].copy_from_slice(&[1, 0, 32, 0]);
        bmp
    }

    #[test]
    fn clipboard_bitmap_preserves_colors_and_applies_size_limit_after_encoding() {
        let mut bmp = bitmap_header(1024, 1024);
        bmp.resize(54 + 4 * 1024 * 1024, 0);
        bmp[54..58].copy_from_slice(&[10, 20, 30, 0]);
        let source = Source::Clipboard(Image::from_bytes(ImageFormat::Bmp, bmp));
        let attachment = Attachment::load(source).unwrap();
        let HistoryEvent::Image { image, .. } = attachment.event else {
            panic!("截图应作为图片附件");
        };
        assert_eq!(image.mime_type(), "image/png");
        let png = image.decode_bytes().unwrap();
        let pixels = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(pixels.dimensions(), (1024, 1024));
        assert_eq!(pixels.get_pixel(0, 1023).0, [30, 20, 10, 255]);
    }

    #[test]
    fn clipboard_bitmap_rejects_truncated_and_oversized_images() {
        assert!(clipboard_bitmap(bitmap_header(1, 1)).is_err());
        for (w, h, limit) in [(8193, 1, "8192"), (8192, 8192, "64 MiB")] {
            let error = clipboard_bitmap(bitmap_header(w, h)).unwrap_err();
            assert!(error.to_string().contains(limit), "{error}");
        }
    }

    #[test]
    fn clipboard_png_keeps_original_bytes() {
        let png = include_bytes!("../assets/goldesk.png");
        let source = Source::Clipboard(Image::from_bytes(ImageFormat::Png, png.to_vec()));
        let attachment = Attachment::load(source).unwrap();
        let HistoryEvent::Image { image, .. } = attachment.event else {
            panic!("PNG 应作为图片附件");
        };
        assert_eq!(image.decode_bytes().unwrap(), png.as_slice());
        assert_eq!(attachment.preview.unwrap().bytes, png.as_slice());
    }

    #[test]
    fn non_images_must_be_small_utf8_files() {
        let dir = std::env::temp_dir().join(format!("goldesk-input-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("代码.txt");
        for bytes in [b"a\0b".to_vec(), vec![b'a'; MAX_TEXT + 1]] {
            std::fs::write(&file, bytes).unwrap();
            assert!(Attachment::load(Source::File(file.clone())).is_err());
        }
        std::fs::write(&file, "文本").unwrap();
        let attached = Attachment::load(Source::File(file.clone())).unwrap();
        assert!(
            matches!(attached.event,HistoryEvent::EmbeddedResource{resource,..}if resource.text()=="文本")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
