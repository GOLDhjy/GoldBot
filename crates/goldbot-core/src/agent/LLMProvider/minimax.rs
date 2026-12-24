use super::request::GenerationParams;

pub(super) fn request_params(model: &str) -> GenerationParams {
    GenerationParams {
        model: model.to_owned(),
        // 始终分流思考内容，避免关闭终端预览时将思考混入答复。
        reasoning_split: Some(true),
        temperature: Some(1.0),
        ..Default::default()
    }
}
