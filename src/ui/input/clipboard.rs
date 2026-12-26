//! 只在明确的粘贴按键下访问剪贴板。终端转发的 Paste 事件始终按原文处理。

#[cfg(windows)]
mod windows;

use arboard::{Clipboard, Error as ClipboardError};
use crossterm::style::Stylize;

use super::handle_paste;
use goldbot_core::{
    IMAGE_LABEL, ImageInput, ImageLimits, SessionError::Invalid, SessionResult as Result,
};

use crate::{App, ui::screen::Screen};

pub(super) fn paste(app: &mut App, screen: &mut Screen, image_only: bool) {
    let mut run = || {
        let mut clipboard = Clipboard::new().map_err(|_| Invalid("无法访问系统剪贴板"))?;
        // 网页复制可能同时提供文字和图片。Ctrl+V 保留文字优先的行为，F4 明确取图。
        if !image_only
            && let Ok(text) = clipboard.get_text()
            && !text.is_empty()
        {
            handle_paste(app, screen, &text);
            return Ok(());
        }
        check_image_mode(app, screen)?;
        let image = read_image(&mut clipboard)?;
        attach_image(screen, image)
    };
    let result = if matches!(
        tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(tokio::runtime::RuntimeFlavor::MultiThread)
    ) {
        tokio::task::block_in_place(run)
    } else {
        run()
    };
    if let Err(error) = result {
        screen.emit(&[format!("  {}", format!("无法粘贴，{error}").dark_yellow())]);
    }
}

fn read_image(clipboard: &mut Clipboard) -> Result<ImageInput> {
    #[cfg(windows)]
    let sequence = clipboard_win::seq_num();
    let error = match clipboard.get_image() {
        Ok(pixels) => {
            return Ok(ImageInput::from_rgba(
                pixels.width,
                pixels.height,
                &pixels.bytes,
            )?);
        }
        Err(error) => error,
    };
    #[cfg(windows)]
    if !matches!(error, ClipboardError::ClipboardOccupied)
        && let Some(image) = windows::read_bitmap(sequence)?
    {
        return Ok(image);
    }
    Err(Invalid(match error {
        ClipboardError::ClipboardOccupied => "剪贴板正被占用，请稍后再按 F4",
        ClipboardError::ContentNotAvailable => "剪贴板中没有图片，请先截图或复制图片内容",
        ClipboardError::ConversionFailure => "剪贴板图片解码失败，请重新截图后再试",
        _ => "无法读取剪贴板图片，请重新复制后再试",
    }))
}

fn check_image_mode(app: &App, screen: &Screen) -> Result<()> {
    if app.is_running() || app.interjection_mode || app.headless {
        return Err(Invalid("排队和插话只接收文字，请在空闲输入框中粘贴截图"));
    }
    if screen.confirm_selected.is_some()
        || app.pending_confirm_note
        || app.pending_api_key_name.is_some()
        || app.at_file.query.is_some()
        || app.cmd_picker.query.is_some()
        || !app.model_picker.labels.is_empty()
    {
        return Err(Invalid("请先返回对话输入框，再按 F4 粘贴图片"));
    }
    if !app.snapshot.supports_images {
        return Err(Invalid(
            "当前模型不支持图片，请使用 /model 切换到支持图片的模型",
        ));
    }
    Ok(())
}

pub(super) fn attach_image(screen: &mut Screen, image: ImageInput) -> Result<()> {
    let mut limits = ImageLimits::default();
    for (_, existing) in &screen.input_images {
        limits.account(existing)?;
    }
    limits.account(&image)?;
    let start = screen.input_cursor;
    let index = screen
        .input_images
        .partition_point(|(offset, _)| *offset < start);
    screen.insert_at_cursor(IMAGE_LABEL);
    screen.input_images.insert(index, (start, image));
    screen.input_focused = true;
    screen.refresh();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldbot_core::LlmBackend;

    #[tokio::test]
    async fn only_idle_conversation_input_accepts_images() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        for model in ["deepseek-v4-pro", "deepseek-flash"] {
            let backend = LlmBackend::from_label("DeepSeek", model).unwrap();
            app.snapshot.supports_images = backend.supports_images();
            app.snapshot.settings.backend = backend;
            assert_eq!(
                check_image_mode(&app, &screen).is_ok(),
                app.snapshot.supports_images
            );
        }
        app.snapshot.running = true;
        assert!(check_image_mode(&app, &screen).is_err());
        app.snapshot.running = false;
        app.interjection_mode = true;
        assert!(check_image_mode(&app, &screen).is_err());
        app.interjection_mode = false;
        screen.confirm_selected = Some(0);
        assert!(check_image_mode(&app, &screen).is_err());
        screen.confirm_selected = None;
        app.pending_api_key_name = Some("KEY".into());
        assert!(check_image_mode(&app, &screen).is_err());
    }

    #[test]
    fn pasting_above_limit_does_not_change_the_draft() {
        let mut screen = Screen::new_headless().unwrap();
        let image = ImageInput::from_rgba(1, 1, &[0; 4]).unwrap();
        for _ in 0..4 {
            attach_image(&mut screen, image.clone()).unwrap();
        }
        assert!(attach_image(&mut screen, image.clone()).is_err());
        assert_eq!(screen.input, IMAGE_LABEL.repeat(4));
        screen.delete_char_before_cursor();
        assert_eq!(screen.input_images.len(), 3);
        attach_image(&mut screen, image).unwrap();
        screen.clear_input();
        assert!(screen.input_images.is_empty());
    }
}
