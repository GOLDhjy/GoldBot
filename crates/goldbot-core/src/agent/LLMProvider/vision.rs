//! 图片仅作为结构化输入传给模型。文本预览、日志和 token 估算只接触占位符。

use std::{io::Cursor, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{
    ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, codecs::png::PngEncoder,
};
use serde::{Deserialize, Serialize};

use super::{LlmBackend, Message, Provider, Role, mimo};

const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROMPT_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGES: usize = 4;
const MAX_SIDE: u32 = 8192;
pub const IMAGE_LABEL: &str = "[图片]";

#[derive(Debug)]
pub enum ImageError {
    Invalid(&'static str),
    Corrupt,
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid(reason) => reason,
            Self::Corrupt => "模型上下文中的图片位置或数据无效",
        })
    }
}

impl std::error::Error for ImageError {}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageInput {
    pub(super) mime_type: String,
    pub(super) data: Arc<str>,
}

impl std::fmt::Debug for ImageInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ImageInput(..)")
    }
}

impl ImageInput {
    pub const MAX_DECODE_BYTES: usize = 64 * 1024 * 1024;

    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    pub fn base64_data(&self) -> &str {
        &self.data
    }

    /// 将内部 Base64 数据解码为原始图片文件字节（PNG / JPEG / WebP），供 GUI 直接渲染。
    pub fn decode_bytes(&self) -> Result<Vec<u8>, ImageError> {
        STANDARD
            .decode(self.data.as_bytes())
            .map_err(|_| ImageError::Corrupt)
    }

    /// 直接从压缩图片字节（PNG / JPEG / WebP）构造并校验尺寸与格式，无需经 RGBA 重编码。
    pub fn from_bytes(mime_type: impl Into<String>, bytes: &[u8]) -> Result<Self, ImageError> {
        use ImageError::Invalid;
        let mime_type = mime_type.into().trim().to_ascii_lowercase();
        let format = parse_image_format(&mime_type)?;
        if bytes.is_empty() {
            return Err(Invalid("图片数据不能为空"));
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(Invalid("单张图片不能超过 4 MiB，请缩小图片后重试"));
        }
        decode_checked(bytes, format)?;
        Ok(Self {
            mime_type,
            data: STANDARD.encode(bytes).into(),
        })
    }

    pub fn rgba_len(width: usize, height: usize) -> Result<usize, ImageError> {
        use ImageError::Invalid;
        let side = 1..=MAX_SIDE as usize;
        if !side.contains(&width) || !side.contains(&height) {
            return Err(Invalid("图片宽高须在 1 到 8192 像素之间"));
        }
        let expected = width * height * 4;
        if expected > Self::MAX_DECODE_BYTES {
            return Err(Invalid("图片像素数据超过 64 MiB，请缩小图片后重试"));
        }
        Ok(expected)
    }

    pub fn from_rgba(width: usize, height: usize, bytes: &[u8]) -> Result<Self, ImageError> {
        use ImageError::Invalid;
        // 编码器会断言缓冲区长度与尺寸匹配，先在输入边界拒绝不完整的数据。
        if bytes.len() != Self::rgba_len(width, height)? {
            return Err(Invalid("图片像素数据与尺寸不符，请重新复制图片"));
        }
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(bytes, width as u32, height as u32, ExtendedColorType::Rgba8)
            .map_err(|_| Invalid("无法将图片编码为 PNG，请重新复制图片"))?;
        if png.len() > MAX_IMAGE_BYTES {
            return Err(Invalid("图片转为 PNG 后超过 4 MiB，请缩小图片后重试"));
        }
        Ok(Self {
            mime_type: "image/png".into(),
            data: STANDARD.encode(png).into(),
        })
    }
}

/// 只在接收新内容时解码校验，后续请求和会话快照共享原始编码。
#[derive(Default)]
pub struct ImageLimits {
    count: usize,
    bytes: usize,
}

impl ImageLimits {
    pub fn check(&mut self, image: &ImageInput) -> Result<(), ImageError> {
        self.accept(&image.mime_type, &image.data)
    }

    /// 编辑草稿时只统计本地图片的数量和大小，提交时仍由 TurnInput 完整校验。
    pub fn account(&mut self, image: &ImageInput) -> Result<(), ImageError> {
        *self = self.including(&image.data)?;
        Ok(())
    }

    fn including(&self, data: &str) -> Result<Self, ImageError> {
        use ImageError::Invalid;
        if self.count >= MAX_IMAGES {
            return Err(Invalid("单次请求最多支持 4 张图片"));
        }
        if data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err(Invalid("单张图片不能超过 4 MiB"));
        }
        // 标准 Base64 的每个非填充字符携带 6 位，向下取整即为原文件字节数。
        let size = data.trim_end_matches('=').len() * 3 / 4;
        if size > MAX_IMAGE_BYTES || self.bytes + size > MAX_PROMPT_BYTES {
            return Err(Invalid(
                "单张图片不能超过 4 MiB，单次请求图片合计不能超过 8 MiB",
            ));
        }
        Ok(Self {
            count: self.count + 1,
            bytes: self.bytes + size,
        })
    }

    fn accept(&mut self, mime: &str, data: &str) -> Result<(), ImageError> {
        use ImageError::Invalid;
        let next = self.including(data)?;
        let format = parse_image_format(mime)?;
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| Invalid("图片 Base64 无效"))?;
        decode_checked(&bytes, format)?;
        *self = next;
        Ok(())
    }
}

fn parse_image_format(mime: &str) -> Result<ImageFormat, ImageError> {
    match mime {
        "image/png" => Ok(ImageFormat::Png),
        "image/jpeg" => Ok(ImageFormat::Jpeg),
        "image/webp" => Ok(ImageFormat::WebP),
        _ => Err(ImageError::Invalid("仅支持 PNG、JPEG 和 WebP 图片")),
    }
}

fn decode_checked(bytes: &[u8], format: ImageFormat) -> Result<(), ImageError> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(ImageInput::MAX_DECODE_BYTES as u64);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    reader.decode().map_err(|_| {
        ImageError::Invalid("图片损坏、格式与 MIME 不符或尺寸过大，请缩小图片后重试")
    })?;
    Ok(())
}

/// 偏移量只指向程序插入的占位符，用户正文中同样的字样始终保留为文本。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct InlineImage {
    pub offset: usize,
    #[serde(flatten)]
    pub image: ImageInput,
}

impl Message {
    pub(crate) fn has_images(&self) -> bool {
        !self.images.is_empty()
    }

    pub(crate) fn push_image(&mut self, image: ImageInput) {
        self.images.push(InlineImage {
            offset: self.content.len(),
            image,
        });
        self.content.push_str(IMAGE_LABEL);
    }

    pub(crate) fn prepend(&mut self, prefix: &str) {
        self.content.insert_str(0, prefix);
        for image in &mut self.images {
            image.offset += prefix.len();
        }
    }

    pub fn validate_images(&self) -> Result<(), ImageError> {
        let mut end = 0;
        for item in &self.images {
            if self.role != Role::User
                || item.offset < end
                || !self
                    .content
                    .get(item.offset..)
                    .is_some_and(|s| s.starts_with(IMAGE_LABEL))
                || !matches!(
                    item.image.mime_type.as_str(),
                    "image/png" | "image/jpeg" | "image/webp"
                )
                || item.image.data.is_empty()
                || item.image.data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4
            {
                return Err(ImageError::Corrupt);
            }
            end = item.offset + IMAGE_LABEL.len();
        }
        Ok(())
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub(crate) fn encoded_image_bytes(&self) -> usize {
        self.images.iter().map(|item| item.image.data.len()).sum()
    }

    /// 压缩用的文本记录去掉二进制字段，图片按原顺序单独交给视觉模型。
    pub(crate) fn take_images(&mut self) -> impl Iterator<Item = ImageInput> + use<> {
        std::mem::take(&mut self.images)
            .into_iter()
            .map(|i| i.image)
    }
}

impl LlmBackend {
    pub fn supports_images(&self) -> bool {
        self.image_model_allowed(
            crate::agent::credentials::resolve_env("GOLDBOT_IMAGE_MODELS").as_deref(),
        )
    }

    fn image_model_allowed(&self, configured: Option<&str>) -> bool {
        // 网关可能改变模型别名的真实能力。显式配置时只按完整的供应商/模型标识匹配。
        if let Some(list) = configured {
            return list.split(',').any(|entry| {
                entry.trim().split_once('/').is_some_and(|(label, name)| {
                    label.eq_ignore_ascii_case(self.backend_label()) && name == self.model
                })
            });
        }
        if let Some(images) = self.profile.images {
            return images;
        }
        if self.provider == Provider::Mimo {
            return mimo::supports_images(&self.model);
        }
        matches!(
            (self.provider, self.model.as_str()),
            (Provider::DeepSeek, "deepseek-flash")
                | (Provider::Glm, "glm-5.4")
                | (Provider::Kimi, "kimi-k2.5" | "kimi-for-coding")
        )
    }

    pub(crate) fn check_image_context(&self, messages: &[Message]) -> Result<(), ImageError> {
        if messages.iter().any(Message::has_images) && !self.supports_images() {
            return Err(ImageError::Invalid(
                "当前模型不支持图片输入，请切换到支持图片的模型或新建纯文本会话",
            ));
        }
        for message in messages {
            message.validate_images()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_bytes_validates_and_exposes_getters() {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 3)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let raw = png.into_inner();

        let img = ImageInput::from_bytes("IMAGE/PNG", &raw).unwrap();
        assert_eq!(img.mime_type(), "image/png");
        assert!(!img.base64_data().is_empty());
        assert_eq!(img.decode_bytes().unwrap(), raw);
        ImageLimits::default().check(&img).unwrap();

        // MIME 与内容不匹配或空数据必须拒绝。
        assert!(ImageInput::from_bytes("image/jpeg", &raw).is_err());
        assert!(ImageInput::from_bytes("image/png", &[]).is_err());
        assert!(ImageInput::from_bytes("image/gif", &raw).is_err());
    }

    #[test]
    fn rgba_input_preserves_pixels_and_passes_submission_checks() {
        let pixels = [255, 50, 90, 128, 28, 47, 123, 255];
        let image = ImageInput::from_rgba(2, 1, &pixels).unwrap();
        assert_eq!(image.mime_type, "image/png");
        let png = STANDARD.decode(image.data.as_bytes()).unwrap();
        let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.into_raw(), pixels);
        ImageLimits::default().check(&image).unwrap();
    }

    #[test]
    fn invalid_rgba_is_rejected_before_encoding() {
        for (width, height) in [
            (0, 1),
            (1, 0),
            (usize::MAX, 2),
            (1, MAX_SIDE as usize + 1),
            (MAX_SIDE as usize, MAX_SIDE as usize),
        ] {
            assert!(ImageInput::from_rgba(width, height, &[]).is_err());
        }
        assert!(ImageInput::from_rgba(1, 1, &[0; 3]).is_err());
        assert!(ImageInput::from_rgba(1, 1, &[0; 5]).is_err());
    }

    #[test]
    fn draft_limits_count_unpadded_bytes_and_do_not_commit_failed_additions() {
        let image = |size| ImageInput {
            mime_type: "image/png".into(),
            data: STANDARD.encode(vec![0; size]).into(),
        };
        let mut limits = ImageLimits {
            bytes: MAX_PROMPT_BYTES - 7,
            ..Default::default()
        };
        for size in [1, 2, 3] {
            limits.account(&image(size)).unwrap();
        }
        assert!(limits.account(&image(2)).is_err());
        assert_eq!(limits.bytes, MAX_PROMPT_BYTES - 1);
        limits.account(&image(1)).unwrap();
        assert_eq!(limits.count, MAX_IMAGES);
        assert_eq!(limits.bytes, MAX_PROMPT_BYTES);
        limits.bytes = 0;
        assert!(limits.account(&image(1)).is_err());
    }

    #[test]
    fn image_support_requires_an_exact_provider_and_model_match() {
        for (provider, name, supported) in [
            (Provider::DeepSeek, "deepseek-flash", true),
            (Provider::DeepSeek, "deepseek-v4-pro", false),
            (Provider::DeepSeek, "custom-flash", false),
            (Provider::Glm, "glm-5.4", true),
            (Provider::Glm, "deepseek-flash", false),
            (Provider::Kimi, "kimi-k2.5", true),
            (Provider::Kimi, "kimi-for-coding", true),
            (Provider::Mimo, "mimo-v2-pro", false),
            (Provider::Mimo, "mimo-v2.6-pro", true),
            (Provider::Mimo, "mimo-v2.6-flash", true),
            (Provider::Mimo, "mimo-v2.6-pro-ultraspeed", true),
            (Provider::Mimo, "mimo-v2.6-custom", false),
        ] {
            let backend = LlmBackend::new(provider, name.to_owned());
            assert_eq!(backend.image_model_allowed(None), supported, "{name}");
            assert!(!backend.image_model_allowed(Some("")));
            assert_eq!(
                backend.image_model_allowed(Some(" custom/model , mimo/mimo-v2-pro ")),
                provider == Provider::Mimo && name == "mimo-v2-pro",
            );
        }
    }

    #[test]
    fn decoded_bytes_and_dimensions_are_bounded_before_acceptance() {
        let png = |width| {
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(width, 1)
                .write_to(&mut bytes, ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        };
        let bytes = png(1);
        let encoded = STANDARD.encode(&bytes);
        let mut limits = ImageLimits {
            bytes: MAX_PROMPT_BYTES - bytes.len(),
            ..Default::default()
        };
        assert!(limits.accept("image/png", &encoded).is_ok());
        assert!(limits.accept("image/png", &encoded).is_err());
        assert_eq!(limits.count, 1);
        assert_eq!(limits.bytes, MAX_PROMPT_BYTES);
        assert!(
            ImageLimits::default()
                .accept("image/png", &STANDARD.encode(png(MAX_SIDE + 1)))
                .is_err()
        );
    }

    #[test]
    fn offsets_survive_prefixes_and_reject_invalid_snapshots_without_exposing_data() {
        let mut msg = Message::user("原文[图片]");
        let image = ImageInput {
            mime_type: "image/png".to_owned(),
            data: "sensitive-data".into(),
        };
        msg.push_image(image.clone());
        msg.push_image(image);
        msg.prepend("引用记忆：\n");
        assert_eq!(msg.images[0].offset, "引用记忆：\n原文[图片]".len());
        assert!(msg.validate_images().is_ok());
        assert!(!format!("{msg:?}").contains("sensitive-data"));
        for bad_offset in [0, 1, msg.images[0].offset, usize::MAX] {
            let mut invalid = msg.session_snapshot();
            invalid.images[1].offset = bad_offset;
            assert!(matches!(
                invalid.validate_images(),
                Err(ImageError::Corrupt)
            ));
        }
        msg.role = Role::Assistant;
        assert!(msg.validate_images().is_err());
    }
}
