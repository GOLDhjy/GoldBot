//! 桌面端附件选择与预览适配；格式校验、位图转码与配额约束由 `goldbot-core` 统一提供。
use std::{path::PathBuf, sync::Arc};

use goldbot_core::{
    AttachmentInput, HistoryEvent, MAX_ATTACHMENTS, NoticeKind, load_attachment,
    validate_attachments,
};
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{Goldesk, style::*};

#[derive(Clone)]
pub struct Attachment {
    pub name: String,
    pub event: HistoryEvent,
    pub preview: Option<Arc<Image>>,
    /// 仅在草稿中用于路径去重，不进入历史或模型请求。
    pub path: Option<PathBuf>,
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

fn load_source(files: &[Attachment], source: Source, images: bool) -> Result<Attachment, String> {
    let (input, path, original) = match source {
        Source::File(path) => {
            let key = path.canonicalize().map_err(|_| "文件不存在或无法访问")?;
            if files.iter().any(|file| file.path.as_ref() == Some(&key)) {
                return Err("已添加此文件".into());
            }
            if key.is_dir() {
                return Err("不支持文件夹，请选择其中的文件".into());
            }
            (AttachmentInput::File(path), Some(key), None)
        }
        Source::Clipboard(image) => {
            let input = AttachmentInput::ImageBytes {
                name: "剪贴板图片".into(),
                mime_type: image.format.mime_type().to_owned(),
                bytes: image.bytes.clone(),
            };
            (input, None, Some(image))
        }
    };
    let loaded = load_attachment(input)?;
    validate_attachments(
        files.iter().map(|file| &file.event).chain([&loaded.event]),
        images,
    )?;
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
        path,
    })
}

fn extend_files(
    mut files: Vec<Attachment>,
    src: Vec<Source>,
    images: bool,
) -> (Vec<Attachment>, Option<String>) {
    let mut errors = Vec::new();
    let mut skipped = 0;
    let mut sources = src.into_iter();
    while let Some(source) = sources.next() {
        if files.len() >= MAX_ATTACHMENTS {
            skipped += sources.len() + 1;
            errors.push(format!("每条消息最多选择 {MAX_ATTACHMENTS} 个附件"));
            break;
        }
        let name = match &source {
            Source::File(path) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            Source::Clipboard(_) => "剪贴板图片".to_owned(),
        };
        match load_source(&files, source, images) {
            Ok(file) => files.push(file),
            Err(reason) => {
                skipped += 1;
                if errors.len() < MAX_ATTACHMENTS {
                    // 核心的读取和大小错误已经包含文件名。
                    errors.push(if reason.starts_with(&name) {
                        reason
                    } else {
                        format!("{name}：{reason}")
                    });
                }
            }
        }
    }
    let notice = (skipped > 0).then(|| format!("未添加 {skipped} 项。{}", errors.join("；")));
    (files, notice)
}

fn drop_hint(p: Palette, busy: bool) -> Div {
    let (tone, prompt) = if busy {
        (p.warn, "当前操作完成后再添加附件")
    } else {
        (p.accent, "松开以添加附件")
    };
    let hint = row()
        .id("attachment-drop-hint")
        .rounded_full()
        .shadow_sm()
        .gap_2()
        .px_4()
        .py_2()
        .bg(p.field)
        .text_color(tone)
        .child(icon("paperclip", 17.))
        .child(prompt)
        .test_support();
    col()
        .size_full()
        .invisible()
        .drag_over::<ExternalPaths>(|style, _, _, _| style.visible())
        .p_2()
        .child(
            col()
                .size_full()
                .items_center()
                .pt_5()
                .rounded_xl()
                .border_2()
                .border_color(tone.opacity(0.65))
                .bg(tone.opacity(0.06))
                .child(hint),
        )
}

impl Goldesk {
    /// 常驻释放目标，保证进入后立即松手也能接收。提示由 GPUI 根据拖动类型和命中区域绘制。
    pub fn attachment_drop_target(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let chat = self.chat()?;
        if self.ui.project_popup.is_some() || self.ui.image_preview.is_some() {
            return None;
        }
        let busy = self.workspace.loading || chat.attaching || chat.history.submitting;
        let id = chat.handle.id().to_owned();
        let target = div()
            .absolute()
            .inset_0()
            .on_drag_move::<ExternalPaths>(|drag, w, cx| {
                // GPUI 0.3 在判定输入设备后才将 FileDrop 转为鼠标事件。刚打过字时
                // 需用首次拖动更新设备，否则悬停和 on_drop 都会被键盘模式屏蔽。
                if w.last_input_was_keyboard() && drag.bounds.contains(&drag.event.position) {
                    w.dispatch_event(PlatformInput::MouseMove(drag.event.clone()), cx);
                }
            })
            .on_drop(cx.listener(move |desk, paths: &ExternalPaths, w, cx| {
                if desk.active.as_ref() != Some(&id) || paths.paths().is_empty() {
                    return;
                }
                desk.ui.dismiss_menu();
                if let Some(chat) = desk.chat() {
                    chat.input.update(cx, |input, cx| input.focus(w, cx));
                }
                let sources = paths.paths().iter().cloned().map(Source::File).collect();
                desk.attach(id.clone(), sources, cx);
            }))
            .when(cx.has_active_drag(), |layer| {
                layer.child(drop_hint(p, busy))
            });
        Some(target)
    }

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
            chat.history.notice_kind = NoticeKind::General;
            chat.history.notice = Some("未添加附件，请在当前操作完成后重试。".into());
            cx.notify();
            return;
        }
        chat.attaching = true;
        let files = chat.files.clone();
        let images = chat.handle.snapshot().supports_images;
        let job = cx.background_spawn(async move { extend_files(files, sources, images) });
        cx.spawn(async move |this, cx| {
            let (files, notice) = job.await;
            let _ = this.update(cx, |desk, cx| {
                if let Some(chat) = desk.chats.get_mut(&id) {
                    chat.attaching = false;
                    chat.files = files;
                    if let Some(message) = notice {
                        chat.history.notice_kind = NoticeKind::General;
                        chat.history.notice = Some(message);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn attachment_row(&self, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut tray = row().gap(px(6.)).w_full().flex_wrap();
        if let Some(chat) = self.chat() {
            for (i, file) in chat.files.iter().enumerate() {
                let name = file.name.clone();
                let mut chip = row()
                    .h(px(40.))
                    .gap(px(6.))
                    .bg(p.rail)
                    .border_1()
                    .border_color(p.line)
                    .rounded(px(10.));
                chip = if let Some(image) = &file.preview {
                    chip.pl(px(3.)).child(
                        crate::image_preview::thumbnail(("draft-image", i), image.clone(), cx)
                            .size(px(32.))
                            .rounded_md()
                            .test_support(),
                    )
                } else {
                    chip.pl_2()
                        .child(icon("file-text", 16.).text_color(p.accent))
                };
                let label = div()
                    .id(("attachment-name", i))
                    .min_w_0()
                    .max_w(px(146.))
                    .truncate()
                    .child(name.clone())
                    .tooltip(move |w, cx| Tooltip::new(name.clone()).build(w, cx));
                let remove = button(("remove", i), "x", "移除附件", p)
                    .text_color(p.muted)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(chat) = this.active_chat_mut()
                            && !chat.attaching
                            && !chat.history.submitting
                            && i < chat.files.len()
                        {
                            chat.files.remove(i);
                            cx.notify();
                        }
                    }))
                    .test_support();
                tray = tray.child(chip.child(label).child(remove));
            }
            if chat.attaching {
                tray = tray.child("正在读取附件…");
            }
        }
        div()
            .id("draft-attachments")
            .max_h(px(92.))
            .overflow_y_scroll()
            .child(tray)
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
    fn image_capability_and_count_apply_to_the_whole_draft() {
        let image = || Source::Clipboard(Image::from_bytes(ImageFormat::Bmp, bitmap_2x1()));
        let (files, notice) = extend_files(vec![], vec![image()], false);
        assert!(files.is_empty());
        assert!(notice.unwrap().contains("当前模型不支持图片"));

        let (files, notice) = extend_files(files, vec![image()], true);
        assert!(notice.is_none());
        let (files, notice) = extend_files(files, (0..4).map(|_| image()).collect(), true);
        assert_eq!(files.len(), 4);
        assert!(notice.unwrap().contains("4 张图片"));
    }

    #[test]
    fn clipboard_bitmap_converts_to_png_preview_and_png_keeps_original_bytes() {
        let bmp = Source::Clipboard(Image::from_bytes(ImageFormat::Bmp, bitmap_2x1()));
        let (files, notice) = extend_files(vec![], vec![bmp], true);
        assert!(notice.is_none());
        let HistoryEvent::Image { image, .. } = &files[0].event else {
            panic!("截图应作为图片附件");
        };
        assert_eq!(image.mime_type(), "image/png");
        let preview = files[0].preview.as_ref().unwrap();
        assert_eq!(preview.format, ImageFormat::Png);
        assert_eq!(preview.bytes, image.decode_bytes().unwrap());

        let png = include_bytes!("../assets/goldesk.png");
        let source = Source::Clipboard(Image::from_bytes(ImageFormat::Png, png.to_vec()));
        let (files, notice) = extend_files(vec![], vec![source], true);
        assert!(notice.is_none());
        let HistoryEvent::Image { image, .. } = &files[0].event else {
            panic!("PNG 应作为图片附件");
        };
        assert_eq!(image.decode_bytes().unwrap(), png.as_slice());
        assert_eq!(files[0].preview.as_ref().unwrap().bytes, png.as_slice());
    }
}
