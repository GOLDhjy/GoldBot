//! 桌面端附件选择与预览适配；格式校验、位图转码与配额约束由 `goldbot-core` 统一提供。
use std::{path::PathBuf, sync::Arc};

use goldbot_core::{
    AttachmentInput, HistoryEvent, LoadedAttachment, load_and_validate_attachments,
};
use gpui_kit::*;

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

fn preview_format(mime_type: &str) -> Option<ImageFormat> {
    match mime_type {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::Webp),
        _ => None,
    }
}

fn into_attachment(
    loaded: LoadedAttachment,
    original: Option<Image>,
) -> Result<Attachment, String> {
    let preview = match &loaded.event {
        HistoryEvent::Image { image, .. } => {
            if let Some(existing) = original
                && existing.format != ImageFormat::Bmp
            {
                Some(Arc::new(existing))
            } else {
                let format = preview_format(image.mime_type())
                    .ok_or_else(|| "不支持的图片预览格式".to_owned())?;
                let bytes = image.decode_bytes().map_err(|e| e.to_string())?;
                Some(Arc::new(Image::from_bytes(format, bytes)))
            }
        }
        _ => None,
    };
    Ok(Attachment {
        name: loaded.name,
        event: loaded.event,
        preview,
    })
}

fn extend_files(
    mut files: Vec<Attachment>,
    src: Vec<Source>,
    images: bool,
) -> Result<Vec<Attachment>, String> {
    let existing: Vec<HistoryEvent> = files.iter().map(|f| f.event.clone()).collect();
    let mut originals = Vec::with_capacity(src.len());
    let mut inputs = Vec::with_capacity(src.len());
    for source in src {
        match source {
            Source::File(path) => {
                originals.push(None);
                inputs.push(AttachmentInput::File(path));
            }
            Source::Clipboard(image) => {
                let mime_type = image.format.mime_type().to_owned();
                let bytes = image.bytes.clone();
                originals.push(Some(image));
                inputs.push(AttachmentInput::ImageBytes {
                    name: "剪贴板图片".into(),
                    mime_type,
                    bytes,
                });
            }
        }
    }
    let loaded = load_and_validate_attachments(&existing, inputs, images)?;
    for (item, original) in loaded.into_iter().zip(originals) {
        files.push(into_attachment(item, original)?);
    }
    Ok(files)
}

impl Goldesk {
    pub fn pick_files(&mut self, cx: &mut Context<Self>) {
        self.ui.menu = None;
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
        if self.workspace.loading || chat.attaching || chat.history.submitting {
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
                        crate::image_preview::thumbnail(("draft-image", i), image.clone(), cx)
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

    use super::{Source, extend_files};

    fn bitmap_2x1() -> Vec<u8> {
        let mut bmp = vec![0; 54 + 2 * 4];
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&(62u32).to_le_bytes());
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&2u32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1u32.to_le_bytes());
        bmp[26..30].copy_from_slice(&[1, 0, 32, 0]);
        bmp[54..58].copy_from_slice(&[10, 20, 30, 0]);
        bmp
    }

    #[test]
    fn clipboard_bitmap_converts_to_png_preview_and_png_keeps_original_bytes() {
        let bmp = Source::Clipboard(Image::from_bytes(ImageFormat::Bmp, bitmap_2x1()));
        let files = extend_files(vec![], vec![bmp], true).unwrap();
        let HistoryEvent::Image { image, .. } = &files[0].event else {
            panic!("截图应作为图片附件");
        };
        assert_eq!(image.mime_type(), "image/png");
        let preview = files[0].preview.as_ref().unwrap();
        assert_eq!(preview.format, ImageFormat::Png);
        assert_eq!(preview.bytes, image.decode_bytes().unwrap());

        let png = include_bytes!("../assets/goldesk.png");
        let source = Source::Clipboard(Image::from_bytes(ImageFormat::Png, png.to_vec()));
        let files = extend_files(vec![], vec![source], true).unwrap();
        let HistoryEvent::Image { image, .. } = &files[0].event else {
            panic!("PNG 应作为图片附件");
        };
        assert_eq!(image.decode_bytes().unwrap(), png.as_slice());
        assert_eq!(files[0].preview.as_ref().unwrap().bytes, png.as_slice());
    }
}
