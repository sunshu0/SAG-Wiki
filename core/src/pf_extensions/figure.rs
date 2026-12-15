//! Read original document figures without creating conversation snapshots.
use super::file::{
    index_path, open_regular, opened_path, resolve_indexed_document, IndexedDocument,
};
use crate::types::Candidate;
use crate::{
    figures,
    http_api::{ApiError, HttpResponse, KeyScope},
    service::Service,
    store::Store,
};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    Method, Request, Response, StatusCode, Uri,
};
use serde::Serialize;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Serialize)]
pub(super) struct AnswerFigure {
    id: String,
    caption: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<u32>,
}

#[derive(Serialize)]
pub(super) struct CitationFigures {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub figures: Vec<AnswerFigure>,
}

fn valid_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn bad_request() -> ApiError {
    ApiError::bad("请提供有效的文档路径和图表 ID")
}

fn missing() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "figure_not_found",
        "图表或已索引的原文不存在",
    )
}

fn timed_out() -> ApiError {
    ApiError::new(
        StatusCode::GATEWAY_TIMEOUT,
        "figure_timeout",
        "读取图表超时",
    )
}

fn query(uri: &Uri) -> Result<(String, String), ApiError> {
    let raw = uri.query().ok_or_else(bad_request)?;
    if raw.split('&').count() != 2 || raw.split('&').any(|part| !part.contains('=')) {
        return Err(bad_request());
    }
    let url = reqwest::Url::parse(&format!("http://localhost/v1/figure?{raw}"))
        .map_err(|_| bad_request())?;
    let (mut path, mut id) = (None, None);
    for (name, value) in url.query_pairs() {
        match name.as_ref() {
            "path" if path.is_none() && !value.trim().is_empty() && !value.contains('\0') => {
                path = Some(value.into_owned());
            }
            "id" if id.is_none() && valid_id(&value) => id = Some(value.into_owned()),
            _ => return Err(bad_request()),
        }
    }
    path.zip(id).ok_or_else(bad_request)
}

fn raster_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

fn asset(document: &IndexedDocument, path: &Path) -> Option<(PathBuf, &'static str)> {
    let media = raster_type(path)?;
    let root = document.source.parent()?;
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || !(1..=figures::MAX_ASSET_BYTES).contains(&metadata.len()) {
        return None;
    }
    let actual = path.canonicalize().ok()?;
    let in_document_cache = document.converted
        && if actual
            .components()
            .any(|part| part.as_os_str() == figures::FIGURE_DIRECTORY)
        {
            figures::figure_directory(&document.output).is_ok_and(|dir| actual.starts_with(dir))
        } else {
            document
                .output
                .parent()
                .is_some_and(|dir| actual.starts_with(dir))
        };
    let in_source = actual.starts_with(root) && !crate::docling::in_output(&actual);
    if actual != index_path(path) || (!in_source && !in_document_cache) {
        return None;
    }
    Some((actual, media))
}

fn original_mentions_figures(path: &Path) -> bool {
    crate::text::is_markdown(path)
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

pub(super) fn for_citation(store: &Store, candidate: &mut Candidate) -> CitationFigures {
    // The caller has checked the query's exact scope. Reuse the file endpoint's
    // source and conversion checks before opening anything for figure discovery.
    let Ok(document) = resolve_indexed_document(store, &KeyScope::All, &candidate.path) else {
        return CitationFigures { figures: vec![] };
    };
    store.attach_figures(candidate);
    let figures = candidate
        .figures
        .iter()
        .filter_map(|item| {
            if !valid_id(&item.id) {
                return None;
            }
            asset(&document, Path::new(&item.path))?;
            let caption = item.caption.trim();
            let caption = if Path::new(caption).is_absolute() || caption.starts_with("file://") {
                String::new()
            } else {
                caption.chars().take(512).collect()
            };
            Some(AnswerFigure {
                id: item.id.clone(),
                caption,
                page: item.page,
            })
        })
        .collect();
    CitationFigures { figures }
}

fn read_figure(
    store: &Store,
    access: &KeyScope,
    path: &str,
    id: &str,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, &'static str), ApiError> {
    let document = resolve_indexed_document(store, access, path)?;
    if cancel.is_cancelled() {
        return Err(timed_out());
    }
    let output = &document.output;
    let allowed = |path: &Path| !cancel.is_cancelled() && asset(&document, path).is_some();
    let matching = if document.converted {
        figures::manifest_figure(output, id)
            .filter(|figure| allowed(Path::new(&figure.path)))
            .or_else(|| figures::source_figure(output, true, id, allowed))
    } else if original_mentions_figures(output) {
        figures::source_figure(output, false, id, allowed)
    } else {
        None
    };
    let figure = matching.ok_or_else(missing)?;
    let (actual, media) = asset(&document, Path::new(&figure.path)).ok_or_else(missing)?;
    let file = open_regular(&actual).map_err(|_| missing())?;
    let metadata = file.metadata().map_err(|_| missing())?;
    // Verify the open handle as well, since an ancestor can change after canonicalize.
    if opened_path(&file).ok().as_deref() != Some(actual.as_path())
        || !metadata.is_file()
        || !(1..=figures::MAX_ASSET_BYTES).contains(&metadata.len())
    {
        return Err(missing());
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    file.take(figures::MAX_ASSET_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| missing())?;
    if !(1..=figures::MAX_ASSET_BYTES).contains(&(data.len() as u64)) {
        return Err(missing());
    }
    let current = resolve_indexed_document(store, access, path)?;
    if current.source != document.source || current.output != document.output {
        return Err(missing());
    }
    if cancel.is_cancelled() {
        return Err(timed_out());
    }
    Ok((data, media))
}

pub(crate) async fn handle(
    request: Request<Incoming>,
    service: Arc<Service>,
    access: KeyScope,
    cancel: CancellationToken,
    started: Instant,
) -> Result<HttpResponse, ApiError> {
    if request.method() != Method::GET {
        return Err(ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "HTTP 方法不受支持",
        ));
    }
    let (path, id) = query(request.uri())?;
    let task = tokio::task::spawn_blocking(move || {
        read_figure(&service.store, &access, &path, &id, &cancel)
    });
    let (data, media) = timeout_at(started + Duration::from_secs(15), task)
        .await
        .map_err(|_| timed_out())?
        .map_err(|_| ApiError::internal("无法读取图表"))??;
    Ok(Response::builder()
        .header("Content-Type", media)
        .header("X-Content-Type-Options", "nosniff")
        .header("Cache-Control", "private, max-age=300")
        .body(Full::new(Bytes::from(data)).boxed())
        .expect("valid static headers"))
}

#[cfg(test)]
#[path = "figure_tests.rs"]
mod tests;
