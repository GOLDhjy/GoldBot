//! 统一的附件加载与配额校验（文本与图片文件、剪贴板位图/图片字节）。
//! 所有业务限制（单条数量上限、文本总大小上限、单图上限与模型多模态约束）均收口在核心。

use std::{fmt, fs::File, io::Read, path::PathBuf};

use crate::{
    agent::provider::{ImageInput, ImageLimits},
    session::{EmbeddedText, HistoryEvent},
};

pub const MAX_ATTACHMENTS: usize = 12;
pub const MAX_TEXT_ATTACHMENT_BYTES: usize = 256 * 1024;
pub const MAX_IMAGE_ATTACHMENT_BYTES: usize = 4 * 1024 * 1024;

/// 结构化附件加载与校验错误。展示文案均不含文件名，由宿主按需拼接展示名称。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentError {
    MissingFileName,
    NotFoundOrInaccessible,
    DirectoryUnsupported,
    NotRegularFile,
    ReadFailed,
    TooLarge { max_bytes: usize },
    UnsupportedFormat,
    InvalidImage(String),
    TooManyAttachments { max: usize },
    ImagesNotSupported,
    TextBudgetExceeded { max_bytes: usize },
}

impl fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingFileName => f.write_str("无法确定文件名"),
            Self::NotFoundOrInaccessible => f.write_str("文件不存在或无法访问"),
            Self::DirectoryUnsupported => f.write_str("不支持文件夹，请选择其中的文件"),
            Self::NotRegularFile => f.write_str("请选择普通文件"),
            Self::ReadFailed => f.write_str("无法读取"),
            Self::TooLarge { max_bytes } => {
                write!(f, "超过大小限制（{} KiB）", max_bytes / 1024)
            }
            Self::UnsupportedFormat => f.write_str("仅支持 UTF-8 文本、PNG、JPEG 和 WebP 文件"),
            Self::InvalidImage(reason) => f.write_str(reason),
            Self::TooManyAttachments { max } => {
                write!(f, "每条消息最多选择 {max} 个附件")
            }
            Self::ImagesNotSupported => f.write_str("当前模型不支持图片，请切换视觉模型"),
            Self::TextBudgetExceeded { max_bytes } => {
                write!(f, "文本附件合计不能超过 {} KiB", max_bytes / 1024)
            }
        }
    }
}

impl std::error::Error for AttachmentError {}

/// 待加载的附件来源（本地文件或内存中的图片/位图字节）。
#[derive(Debug, Clone)]
pub enum AttachmentInput {
    File(PathBuf),
    ImageBytes {
        name: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
}

/// 已完成格式与单文件限额校验的附件结果。
#[derive(Debug, Clone)]
pub struct LoadedAttachment {
    pub name: String,
    pub event: HistoryEvent,
    /// 文件来源经 `canonicalize` 规范化后的绝对路径（仅用于宿主草稿去重，不进入历史）。
    pub canonical_path: Option<PathBuf>,
}

fn image_mime_for_path(path: &std::path::Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// 加载单个文件或图片字节附件，完成存在性/目录检查、MIME 识别、位图转码、UTF-8/NUL 检查与单文件大小校验。
pub fn load_attachment(input: AttachmentInput) -> Result<LoadedAttachment, AttachmentError> {
    match input {
        AttachmentInput::ImageBytes {
            name,
            mime_type,
            bytes,
        } => {
            let mime = mime_type.trim().to_ascii_lowercase();
            let image = if mime == "image/bmp" || mime == "image/x-ms-bmp" {
                ImageInput::from_bitmap(&bytes)
                    .map_err(|e| AttachmentError::InvalidImage(e.to_string()))?
            } else {
                ImageInput::from_bytes(mime, &bytes)
                    .map_err(|e| AttachmentError::InvalidImage(e.to_string()))?
            };
            Ok(LoadedAttachment {
                name,
                event: HistoryEvent::image(image),
                canonical_path: None,
            })
        }
        AttachmentInput::File(path) => {
            let canonical = path
                .canonicalize()
                .map_err(|_| AttachmentError::NotFoundOrInaccessible)?;
            if canonical.is_dir() {
                return Err(AttachmentError::DirectoryUnsupported);
            }
            if !canonical.is_file() {
                return Err(AttachmentError::NotRegularFile);
            }
            let name = path
                .file_name()
                .or_else(|| canonical.file_name())
                .ok_or(AttachmentError::MissingFileName)?
                .to_string_lossy()
                .into_owned();
            let image_mime = image_mime_for_path(&canonical);
            let max = if image_mime.is_some() {
                MAX_IMAGE_ATTACHMENT_BYTES
            } else {
                MAX_TEXT_ATTACHMENT_BYTES
            };
            let mut bytes = Vec::new();
            File::open(&canonical)
                .and_then(|f| f.take(max as u64 + 1).read_to_end(&mut bytes))
                .map_err(|_| AttachmentError::ReadFailed)?;
            if bytes.len() > max {
                return Err(AttachmentError::TooLarge { max_bytes: max });
            }
            if let Some(mime) = image_mime {
                let image = ImageInput::from_bytes(mime, &bytes)
                    .map_err(|e| AttachmentError::InvalidImage(e.to_string()))?;
                return Ok(LoadedAttachment {
                    name,
                    event: HistoryEvent::image(image),
                    canonical_path: Some(canonical),
                });
            }
            let text = String::from_utf8(bytes)
                .ok()
                .filter(|s| !s.contains('\0'))
                .ok_or(AttachmentError::UnsupportedFormat)?;
            let embedded = EmbeddedText::new(name.clone(), text, Some("text/plain".into()));
            Ok(LoadedAttachment {
                name,
                event: HistoryEvent::embedded_resource(embedded),
                canonical_path: Some(canonical),
            })
        }
    }
}

/// 校验整组附件事件的总数量、模型多模态支持、图片配额与文本总字节上限。
pub fn validate_attachments<'a>(
    events: impl IntoIterator<Item = &'a HistoryEvent>,
    supports_images: bool,
) -> Result<(), AttachmentError> {
    let mut count = 0usize;
    let mut limits = ImageLimits::default();
    let mut text_bytes = 0usize;
    for event in events {
        count += 1;
        if count > MAX_ATTACHMENTS {
            return Err(AttachmentError::TooManyAttachments {
                max: MAX_ATTACHMENTS,
            });
        }
        match event {
            HistoryEvent::Image { image, .. } => {
                if !supports_images {
                    return Err(AttachmentError::ImagesNotSupported);
                }
                limits
                    .account(image)
                    .map_err(|e| AttachmentError::InvalidImage(e.to_string()))?;
            }
            HistoryEvent::EmbeddedResource { resource, .. } => {
                // 与 TurnInput 一致，避免刚好到上限的草稿在发送时才因文件名和 MIME 超额。
                text_bytes += resource.byte_len();
            }
            _ => {}
        }
    }
    if text_bytes > MAX_TEXT_ATTACHMENT_BYTES {
        return Err(AttachmentError::TextBudgetExceeded {
            max_bytes: MAX_TEXT_ATTACHMENT_BYTES,
        });
    }
    Ok(())
}

/// 在既有附件事件基础上加载新增附件并完成全量配额校验，返回新加载的附件列表。
#[cfg(test)]
pub fn load_and_validate_attachments(
    existing: &[HistoryEvent],
    inputs: Vec<AttachmentInput>,
    supports_images: bool,
) -> Result<Vec<LoadedAttachment>, AttachmentError> {
    if existing.len() + inputs.len() > MAX_ATTACHMENTS {
        return Err(AttachmentError::TooManyAttachments {
            max: MAX_ATTACHMENTS,
        });
    }
    let mut loaded = Vec::with_capacity(inputs.len());
    for input in inputs {
        loaded.push(load_attachment(input)?);
    }
    validate_attachments(
        existing.iter().chain(loaded.iter().map(|item| &item.event)),
        supports_images,
    )?;
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn make_bmp(width: u32, height: u32) -> Vec<u8> {
        let mut bmp = vec![0; 54 + (width * height * 4) as usize];
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&(54 + width * height * 4).to_le_bytes());
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&width.to_le_bytes());
        bmp[22..26].copy_from_slice(&height.to_le_bytes());
        bmp[26..30].copy_from_slice(&[1, 0, 32, 0]);
        bmp
    }

    fn make_png() -> Vec<u8> {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        png.into_inner()
    }

    #[test]
    fn non_images_must_be_small_utf8_files_without_nul() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("代码.txt");
        for bytes in [b"a\0b".to_vec(), vec![b'a'; MAX_TEXT_ATTACHMENT_BYTES + 1]] {
            std::fs::write(&file, bytes).unwrap();
            assert!(load_attachment(AttachmentInput::File(file.clone())).is_err());
        }
        std::fs::write(&file, "文本").unwrap();
        let attached = load_attachment(AttachmentInput::File(file)).unwrap();
        assert!(matches!(
            attached.event,
            HistoryEvent::EmbeddedResource { resource, .. } if resource.text() == "文本"
        ));
    }

    #[test]
    fn image_bytes_keep_png_and_convert_bmp_to_png() {
        let png = make_png();
        let loaded_png = load_attachment(AttachmentInput::ImageBytes {
            name: "clip.png".into(),
            mime_type: "image/png".into(),
            bytes: png.clone(),
        })
        .unwrap();
        let HistoryEvent::Image { image, .. } = loaded_png.event else {
            panic!("应解析为图片事件");
        };
        assert_eq!(image.decode_bytes().unwrap(), png);

        let bmp = make_bmp(4, 4);
        let loaded_bmp = load_attachment(AttachmentInput::ImageBytes {
            name: "clip.bmp".into(),
            mime_type: "image/bmp".into(),
            bytes: bmp,
        })
        .unwrap();
        let HistoryEvent::Image { image, .. } = loaded_bmp.event else {
            panic!("BMP 应转换为 PNG 图片事件");
        };
        assert_eq!(image.mime_type(), "image/png");
    }

    #[test]
    fn draft_and_turn_count_the_same_embedded_bytes() {
        let name = "说明 文档.txt";
        let mime = "text/plain";
        let limit = MAX_TEXT_ATTACHMENT_BYTES - name.len() - mime.len();
        for size in [limit, limit + 1] {
            let event = HistoryEvent::embedded_resource(EmbeddedText::new(
                name,
                "a".repeat(size),
                Some(mime.into()),
            ));
            assert_eq!(validate_attachments([&event], false).is_ok(), size == limit);
            assert_eq!(crate::TurnInput::new(vec![event]).is_ok(), size == limit);
        }
    }

    #[test]
    fn attachment_quotas_enforce_count_text_budget_and_image_capability() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("a.txt");
        std::fs::write(&small, "ok").unwrap();

        // 超过 12 个附件必须拒绝。
        let thirteen: Vec<_> = (0..=MAX_ATTACHMENTS)
            .map(|_| AttachmentInput::File(small.clone()))
            .collect();
        assert!(load_and_validate_attachments(&[], thirteen, true).is_err());

        // 文本附件合计超过 256 KiB 必须拒绝。
        let half = dir.path().join("half.txt");
        std::fs::write(&half, vec![b'x'; MAX_TEXT_ATTACHMENT_BYTES / 2 + 1]).unwrap();
        assert!(
            load_and_validate_attachments(
                &[],
                vec![
                    AttachmentInput::File(half.clone()),
                    AttachmentInput::File(half),
                ],
                true,
            )
            .is_err()
        );

        // 非视觉模型拒绝图片附件，视觉模型放行且最多 4 张图片。
        let png = make_png();
        let make_img = || AttachmentInput::ImageBytes {
            name: "img.png".into(),
            mime_type: "image/png".into(),
            bytes: png.clone(),
        };
        assert!(load_and_validate_attachments(&[], vec![make_img()], false).is_err());
        let four: Vec<_> = (0..4).map(|_| make_img()).collect();
        assert_eq!(
            load_and_validate_attachments(&[], four, true)
                .unwrap()
                .len(),
            4
        );
        let five: Vec<_> = (0..5).map(|_| make_img()).collect();
        assert!(load_and_validate_attachments(&[], five, true).is_err());
    }

    #[test]
    fn structured_attachment_errors_distinguish_directory_missing_and_size_without_filename_prefix()
    {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load_attachment(AttachmentInput::File(dir.path().to_path_buf())).unwrap_err(),
            AttachmentError::DirectoryUnsupported
        );
        assert_eq!(
            load_attachment(AttachmentInput::File(dir.path().join("missing.txt"))).unwrap_err(),
            AttachmentError::NotFoundOrInaccessible
        );
        let big = dir.path().join("oversize.txt");
        std::fs::write(&big, vec![b'a'; MAX_TEXT_ATTACHMENT_BYTES + 1]).unwrap();
        let err = load_attachment(AttachmentInput::File(big)).unwrap_err();
        assert_eq!(
            err,
            AttachmentError::TooLarge {
                max_bytes: MAX_TEXT_ATTACHMENT_BYTES
            }
        );
        assert!(!err.to_string().contains("oversize.txt"));
    }
}
