//! In-memory image input for the authenticated ask endpoint.
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine,
};
use hyper::StatusCode;
use sag_protocol::runtime::RuntimeSettings;
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio_util::sync::CancellationToken;

use crate::{chat_image::detect_extension, conversion::vision, http_api::ApiError};

pub(super) const TEXT_BODY_LIMIT: usize = 256 * 1024;
pub(super) const IMAGE_BODY_LIMIT: usize = 28 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AskImage {
    data: String,
    #[serde(default, deserialize_with = "optional_string")]
    mime: Option<String>,
    #[serde(rename = "name", default, deserialize_with = "optional_string")]
    _name: Option<String>,
}

fn optional_string<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    String::deserialize(value).map(Some)
}

pub(super) fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "request_too_large",
        "请求体过大",
    )
}

/// Whitespace, metadata and all other fields count toward the text allowance.
pub(super) fn check_body_size(body: &[u8], images: &[AskImage]) -> Result<(), ApiError> {
    if images.len() > 4 {
        return Err(ApiError::bad("最多可上传 4 张图片"));
    }
    if body.len() <= TEXT_BODY_LIMIT {
        return Ok(());
    }
    if images.is_empty() {
        return Err(too_large());
    }
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        images: Vec<ImageData<'a>>,
    }
    #[derive(Deserialize)]
    struct ImageData<'a> {
        #[serde(borrow)]
        data: &'a RawValue,
    }
    let raw: Envelope<'_> =
        serde_json::from_slice(body).map_err(|_| ApiError::bad("问答请求格式不正确"))?;
    let data_bytes: usize = raw
        .images
        .iter()
        .map(|item| item.data.get().len() - 2)
        .sum();
    if body.len() - data_bytes > TEXT_BODY_LIMIT {
        return Err(too_large());
    }
    Ok(())
}

fn invalid_image() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "bad_chat_image",
        "请上传有效的 PNG、JPEG、WebP 或 GIF 图片",
    )
}

pub(super) fn prepare(
    images: Vec<AskImage>,
    runtime: &RuntimeSettings,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ApiError> {
    images
        .into_iter()
        .map(|image| {
            if cancel.is_cancelled() {
                return Err(ApiError::stopped());
            }
            let (encoded, declared) = match image.data.strip_prefix("data:") {
                Some(url) => {
                    let (mime, data) = url.split_once(";base64,").ok_or_else(invalid_image)?;
                    (data, Some(mime))
                }
                None => (image.data.as_str(), None),
            };
            let image_too_large = || {
                ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "chat_image_too_large",
                    "单张图片不能超过 5 MiB",
                )
            };
            if encoded.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
                return Err(image_too_large());
            }
            let engine = if encoded.ends_with('=') {
                &STANDARD
            } else {
                &STANDARD_NO_PAD
            };
            let bytes = engine.decode(encoded).map_err(|_| invalid_image())?;
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(image_too_large());
            }
            let (extension, mime) = match detect_extension(&bytes) {
                Some("png") => ("png", "image/png"),
                Some("jpg") => ("jpg", "image/jpeg"),
                Some("webp") => ("webp", "image/webp"),
                Some("gif") => ("gif", "image/gif"),
                _ => return Err(invalid_image()),
            };
            if [declared, image.mime.as_deref()]
                .into_iter()
                .flatten()
                .any(|value| !value.eq_ignore_ascii_case(mime))
            {
                return Err(invalid_image());
            }
            vision::check_in_memory_photo(&bytes).map_err(|_| invalid_image())?;
            let (bytes, mime, _, _) =
                vision::chat_photo(&bytes, extension, runtime, &|| cancel.is_cancelled()).map_err(
                    |_| {
                        if cancel.is_cancelled() {
                            ApiError::stopped()
                        } else {
                            invalid_image()
                        }
                    },
                )?;
            Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
        })
        .collect()
}

pub(super) const UNSUPPORTED_CODE: &str = "image_input_unsupported";

pub(super) fn unsupported_model(error: &str) -> bool {
    let message = error.to_ascii_lowercase();
    [
        "image",
        "vision",
        "multimodal",
        "multi-modal",
        "content_type",
        "图片",
        "视觉",
        "多模态",
    ]
    .iter()
    .any(|kind| message.contains(kind))
        && [
            "not support",
            "unsupported",
            "does not accept",
            "text only",
            "text-only",
            "only text",
            "only supports text",
            "only supported by",
            "invalid content_type",
            "invalid content type",
            "unknown variant `image_url`, expected `text`",
            "不支持",
            "仅支持文本",
        ]
        .iter()
        .any(|reason| message.contains(reason))
}

pub(super) fn unsupported_error() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        UNSUPPORTED_CODE,
        "当前模型暂不支持图片输入，请去掉图片后重试或切换支持视觉的模型。",
    )
}
