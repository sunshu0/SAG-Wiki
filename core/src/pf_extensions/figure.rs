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
use sag_protocol::types::FigureRef;
use serde::Serialize;
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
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

#[cfg(windows)]
fn same_path(first: &Path, second: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};

    let first: Vec<u16> = first.as_os_str().encode_wide().collect();
    let second: Vec<u16> = second.as_os_str().encode_wide().collect();
    // Explicit lengths keep the comparison confined to the two path buffers.
    let result = unsafe {
        CompareStringOrdinal(
            first.as_ptr(),
            first.len() as i32,
            second.as_ptr(),
            second.len() as i32,
            1,
        )
    };
    result == CSTR_EQUAL
}

#[cfg(not(windows))]
fn same_path(first: &Path, second: &Path) -> bool {
    first == second
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn has_directory(path: &Path, name: &str) -> bool {
    path.parent().is_some_and(|parent| {
        parent.components().any(|part| {
            if cfg!(windows) {
                part.as_os_str().eq_ignore_ascii_case(name)
            } else {
                part.as_os_str() == name
            }
        })
    })
}

fn asset(
    store: &Store,
    access: &KeyScope,
    document: &IndexedDocument,
    path: &Path,
) -> Option<(PathBuf, &'static str)> {
    let media = raster_type(path)?;
    if path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let root = document.source.parent()?;
    let literal = index_path(path);
    let actual = literal.canonicalize().ok()?;
    if !same_path(&actual, &literal) || raster_type(&actual) != Some(media) {
        return None;
    }

    let in_figure_dir = has_directory(&actual, figures::FIGURE_DIRECTORY);
    let in_conversion = has_directory(&actual, crate::docling::OUTPUT_DIRECTORY);
    let in_mineru_assets = has_directory(&actual, ".sag-mineru-assets");
    let boundary = if in_figure_dir || in_conversion || in_mineru_assets {
        if !document.converted || store.is_excluded(&actual).ok()? {
            return None;
        }
        let output_parent = document.output.parent()?;
        let allowed = if in_figure_dir {
            actual.starts_with(figures::figure_directory(&document.output).ok()?)
        } else {
            in_mineru_assets
                && (actual.starts_with(output_parent.join(".sag-mineru-assets"))
                    || actual.starts_with(
                        output_parent
                            .join(".sag-pdf-parts")
                            .join(".sag-mineru-assets"),
                    ))
                && store.authorize_image(&actual).is_ok()
        };
        if !allowed {
            return None;
        }
        output_parent
    } else {
        if !actual.starts_with(root)
            || store.authorize(&actual).is_err()
            || access.check_document(store, &actual).is_err()
        {
            return None;
        }
        root
    };
    let levels = actual.strip_prefix(boundary).ok()?.components().count();
    let ancestors: Vec<_> = literal.ancestors().take(levels + 1).collect();
    for ancestor in ancestors.into_iter().rev() {
        if is_link(&fs::symlink_metadata(ancestor).ok()?) {
            return None;
        }
    }
    let metadata = fs::symlink_metadata(&literal).ok()?;
    if !metadata.is_file() || !(1..=figures::MAX_ASSET_BYTES).contains(&metadata.len()) {
        return None;
    }
    Some((actual, media))
}

fn read_asset(
    store: &Store,
    access: &KeyScope,
    document: &IndexedDocument,
    path: &Path,
) -> Option<(PathBuf, Vec<u8>, &'static str)> {
    let (actual, media) = asset(store, access, document, path)?;
    let file = open_regular(&actual).ok()?;
    let metadata = file.metadata().ok()?;
    // Check the opened handle before reading if an ancestor changed after canonicalization.
    if !same_path(&opened_path(&file).ok()?, &actual)
        || !metadata.is_file()
        || is_link(&metadata)
        || !(1..=figures::MAX_ASSET_BYTES).contains(&metadata.len())
    {
        return None;
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    file.take(figures::MAX_ASSET_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    (1..=figures::MAX_ASSET_BYTES)
        .contains(&(data.len() as u64))
        .then_some((actual, data, media))
}

fn original_mentions_figures(path: &Path) -> bool {
    crate::text::is_markdown(path)
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

fn discover(
    store: &Store,
    access: &KeyScope,
    document: &IndexedDocument,
    ranges: &[(usize, usize)],
    id: Option<&str>,
    cancel: &CancellationToken,
) -> Vec<FigureRef> {
    let output = &document.output;
    let read = |path: &Path| {
        if cancel.is_cancelled() {
            return None;
        }
        read_asset(store, access, document, path)
    };
    let mut found = if document.converted {
        figures::manifest_figures_matching(output, ranges, id, |id, path| {
            valid_id(id) && read(path).is_some()
        })
        .unwrap_or_default()
    } else {
        vec![]
    };
    if (id.is_some() && !found.is_empty()) || found.len() == figures::MAX_PER_CANDIDATE {
        return found;
    }
    if document.converted || original_mentions_figures(output) {
        let seen: HashSet<_> = found.iter().map(|figure| figure.id.as_str()).collect();
        let linked = figures::source_figures_matching(
            output,
            ranges,
            document.converted,
            id,
            |id| !seen.contains(id),
            |path| read(path).map(|(actual, data, _)| (actual, Some(data))),
        );
        let remaining = figures::MAX_PER_CANDIDATE - found.len();
        found.extend(linked.into_iter().take(remaining));
    }
    found
}

pub(super) fn for_citation(
    store: &Store,
    access: &KeyScope,
    candidate: &Candidate,
    cancel: &CancellationToken,
) -> CitationFigures {
    let Ok(document) = resolve_indexed_document(store, access, &candidate.path) else {
        return CitationFigures { figures: vec![] };
    };
    let figures = discover(
        store,
        access,
        &document,
        &Store::figure_ranges(candidate),
        None,
        cancel,
    )
    .into_iter()
    .map(|item| {
        let caption = item.caption.trim();
        let file_uri = caption
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"));
        let caption = if Path::new(caption).is_absolute() || file_uri {
            String::new()
        } else {
            caption.chars().take(512).collect()
        };
        AnswerFigure {
            id: item.id,
            caption,
            page: item.page,
        }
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
    let matching = discover(
        store,
        access,
        &document,
        &[(1, usize::MAX)],
        Some(id),
        cancel,
    )
    .pop();
    if cancel.is_cancelled() {
        return Err(timed_out());
    }
    let figure = matching.ok_or_else(missing)?;
    let (_, data, media) =
        read_asset(store, access, &document, Path::new(&figure.path)).ok_or_else(missing)?;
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
pub(crate) mod tests;
