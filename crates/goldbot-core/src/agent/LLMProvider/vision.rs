//! 图片仅作为结构化输入传给模型。文本预览、日志和 token 估算只接触占位符。

use std::{io::Cursor, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits,
    codecs::{bmp::BmpDecoder, png::PngEncoder},
};
use serde::{Deserialize, Serialize};

use super::{LlmBackend, Message, Role};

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

    /// 解码带 BMP 文件头（`BM`）或无文件头的 Windows `CF_DIB` / `CF_DIBV5` 位图，
    /// 在像素分配前校验尺寸上限并编码为受限 PNG。
    pub fn from_bitmap(bytes: &[u8]) -> Result<Self, ImageError> {
        if bytes.starts_with(b"BM") {
            Self::from_bmp(bytes)
        } else {
            Self::from_dib(bytes)
        }
    }

    /// 解码含 `BITMAPFILEHEADER` 的 BMP 位图并转为受限 PNG。
    pub fn from_bmp(bytes: &[u8]) -> Result<Self, ImageError> {
        let decoder = BmpDecoder::new(Cursor::new(bytes))
            .map_err(|_| ImageError::Invalid("剪贴板位图解码失败，请重新截图"))?;
        Self::from_bmp_decoder(decoder)
    }

    /// 解码无文件头的 Windows `CF_DIB` / `CF_DIBV5` 位图并转为受限 PNG。
    pub fn from_dib(bytes: &[u8]) -> Result<Self, ImageError> {
        let decoder = BmpDecoder::new_without_file_header(Cursor::new(bytes))
            .map_err(|_| ImageError::Invalid("剪贴板位图格式无效，请重新截图"))?;
        Self::from_bmp_decoder(decoder)
    }

    fn from_bmp_decoder<R: std::io::BufRead + std::io::Seek>(
        decoder: BmpDecoder<R>,
    ) -> Result<Self, ImageError> {
        let (width, height) = decoder.dimensions();
        let (width, height) = (width as usize, height as usize);
        Self::rgba_len(width, height)?;
        let pixels = DynamicImage::from_decoder(decoder)
            .map_err(|_| ImageError::Invalid("剪贴板位图解码失败，请重新截图"))?
            .into_rgba8();
        Self::from_rgba(width, height, &pixels)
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

    /// 仅遍历请求中实际发送的文字段，正文里手写的图片标签仍计入文本。
    pub(in crate::agent) fn text_parts(&self) -> impl Iterator<Item = &str> {
        let mut start = 0;
        self.images
            .iter()
            .map(|item| item.offset)
            .chain(std::iter::once(self.content.len()))
            .map(move |end| {
                let text = &self.content[start..end];
                start = end + IMAGE_LABEL.len();
                text
            })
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

    pub(crate) fn strip_prefix_bytes(&mut self, bytes: usize) {
        if self.images.iter().any(|image| image.offset < bytes) {
            return;
        }
        self.content.drain(..bytes);
        for image in &mut self.images {
            image.offset -= bytes;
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

    /// 首任务压缩后仅移除程序插入的图片占位符，保留用户自己输入的同名文本。
    pub(crate) fn remove_images(&mut self) {
        for image in self.images.drain(..).rev() {
            self.content
                .replace_range(image.offset..image.offset + IMAGE_LABEL.len(), "");
        }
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
        self.image_model_allowed(crate::credentials::resolve_env("GOLDBOT_IMAGE_MODELS").as_deref())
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
        // 内置判定来自版本目录；通用供应商未声明图片能力，默认关闭。
        self.builtin().is_some_and(|m| m.images)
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
    use crate::agent::provider::Provider;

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
            let backend = LlmBackend::new(provider.clone(), name.to_owned());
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
        msg.strip_prefix_bytes("引用记忆：\n".len());
        assert_eq!(msg.images[0].offset, "原文[图片]".len());
        assert!(msg.validate_images().is_ok());
        msg.role = Role::Assistant;
        assert!(msg.validate_images().is_err());
    }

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

    fn dib_screenshot(v5: bool) -> Vec<u8> {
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
    fn from_bitmap_decodes_bmp_with_header_and_enforces_limits() {
        let mut bmp = bitmap_header(1024, 1024);
        bmp.resize(54 + 4 * 1024 * 1024, 0);
        bmp[54..58].copy_from_slice(&[10, 20, 30, 0]);
        let image = ImageInput::from_bitmap(&bmp).unwrap();
        assert_eq!(image.mime_type(), "image/png");
        let png = image.decode_bytes().unwrap();
        let pixels = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(pixels.dimensions(), (1024, 1024));
        assert_eq!(pixels.get_pixel(0, 1023).0, [30, 20, 10, 255]);

        assert!(ImageInput::from_bitmap(&bitmap_header(1, 1)).is_err());
        for (w, h, limit) in [(8193, 1, "8192"), (8192, 8192, "64 MiB")] {
            let error = ImageInput::from_bitmap(&bitmap_header(w, h)).unwrap_err();
            assert!(error.to_string().contains(limit), "{error}");
        }
    }

    #[test]
    fn from_bitmap_decodes_dib_and_dibv5_and_rejects_corrupt_or_oversized() {
        for v5 in [false, true] {
            let image = ImageInput::from_bitmap(&dib_screenshot(v5)).unwrap();
            assert_eq!(image.mime_type(), "image/png");
            let png = image.decode_bytes().unwrap();
            let pixels = image::load_from_memory_with_format(&png, ImageFormat::Png)
                .unwrap()
                .into_rgba8();
            assert_eq!(pixels.dimensions(), (1, 2));
            assert_eq!(pixels.into_raw(), [0, 0, 255, 255, 255, 0, 0, 255]);
        }

        let mut data = dib_screenshot(true);
        data.pop();
        assert!(ImageInput::from_dib(&data).is_err());
        data[4..8].copy_from_slice(&8193i32.to_le_bytes());
        let err = ImageInput::from_dib(&data).unwrap_err();
        assert!(err.to_string().contains("8192"), "{err}");
    }
}
