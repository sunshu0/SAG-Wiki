//! Read bounded pages from an authorized, indexed document.
use super::{ApiError, KeyScope, Service, Store};
use http_body_util::{BodyExt, Limited};
use hyper::{body::Incoming, Request, StatusCode};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;

const MAX_LINES: usize = 400;
const MAX_PAGE_BYTES: usize = 256 * 1024;
const DEADLINE: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRequest {
    path: String,
    #[serde(default = "first_line")]
    start_line: usize,
    #[serde(default = "max_lines")]
    max_lines: usize,
}

fn first_line() -> usize {
    1
}

fn max_lines() -> usize {
    MAX_LINES
}

#[derive(Serialize)]
struct FilePage {
    path: String,
    title: String,
    converted: bool,
    start_line: usize,
    end_line: usize,
    total_lines: usize,
    has_more: bool,
    truncated_by_bytes: bool,
    next_start_line: Option<usize>,
    lines: Vec<String>,
}

fn missing() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "file_not_found",
        "文档未索引或已不存在",
    )
}

fn forbidden() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "path_not_allowed", "无权查看该文档")
}

fn unreadable() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "file_unreadable",
        "无法读取文档的 UTF-8 正文",
    )
}

fn timed_out() -> ApiError {
    ApiError::new(StatusCode::GATEWAY_TIMEOUT, "file_timeout", "读取文档超时")
}

fn internal() -> ApiError {
    ApiError::internal("无法查询文档索引")
}

pub(super) async fn handle(
    request: Request<Incoming>,
    service: Arc<Service>,
    access: KeyScope,
    cancel: CancellationToken,
    started: Instant,
) -> Result<Value, ApiError> {
    let content_type = request
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .unwrap_or("");
    if !content_type
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(ApiError::bad("Content-Type 必须为 application/json"));
    }
    let deadline = started + DEADLINE;
    let body = timeout_at(
        deadline,
        Limited::new(request.into_body(), sag_protocol::MAX_REQUEST as usize).collect(),
    )
    .await
    .map_err(|_| {
        ApiError::new(
            StatusCode::REQUEST_TIMEOUT,
            "invalid_request",
            "请求体接收超时",
        )
    })?
    .map_err(|error| {
        if error.is::<http_body_util::LengthLimitError>() {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "请求体过大",
            )
        } else {
            ApiError::bad("无法接收请求体")
        }
    })?;
    let input: FileRequest = serde_json::from_slice(&body.to_bytes())
        .map_err(|_| ApiError::bad("文档读取参数格式不正确"))?;
    let task = tokio::task::spawn_blocking(move || {
        read_file(&service.store, &access, input, &cancel, deadline)
    });
    let page = timeout_at(deadline, task)
        .await
        .map_err(|_| timed_out())?
        .map_err(|_| internal())??;
    serde_json::to_value(page).map_err(|_| internal())
}

struct IndexedFile {
    output: String,
    source: Option<String>,
}

fn indexed_file(store: &Store, path: &str) -> Result<Option<IndexedFile>, ApiError> {
    let db = store.connection();
    // Look up both plain documents and the source or output of a valid conversion.
    db.query_row(
        "SELECT d.path, c.source FROM documents d
         LEFT JOIN conversions c ON c.output = d.path
         WHERE d.path = ?1 AND (c.source IS NULL OR c.valid = 1)
         UNION ALL
         SELECT d.path, c.source FROM conversions c JOIN documents d ON d.path = c.output
         WHERE c.source = ?1 AND c.valid = 1
         LIMIT 1",
        [path],
        |row| {
            Ok(IndexedFile {
                output: row.get(0)?,
                source: row.get(1)?,
            })
        },
    )
    .optional()
    .map_err(|_| internal())
}

fn index_path(path: &Path) -> PathBuf {
    let normalized: PathBuf = path.components().collect();
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = normalized.components().next() {
        use std::path::Prefix;
        match prefix.kind() {
            Prefix::Disk(_) => return PathBuf::from(format!(r"\\?\{}", normalized.display())),
            Prefix::UNC(_, _) => {
                return PathBuf::from(format!(
                    r"\\?\UNC\{}",
                    normalized.to_string_lossy().trim_start_matches('\\')
                ))
            }
            _ => {}
        }
    }
    normalized
}

fn canonical_file(path: &Path) -> Result<PathBuf, ApiError> {
    let actual = path.canonicalize().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            missing()
        } else {
            unreadable()
        }
    })?;
    if actual != index_path(path) {
        return Err(forbidden());
    }
    let metadata = actual.metadata().map_err(|_| unreadable())?;
    if !metadata.is_file() {
        return Err(missing());
    }
    Ok(actual)
}

fn check_index_namespace(granted: Option<&[String]>, path: &Path) -> Result<(), ApiError> {
    if granted.is_some_and(|roots| !roots.iter().any(|root| path.starts_with(root))) {
        return Err(forbidden());
    }
    Ok(())
}

fn read_file(
    store: &Store,
    access: &KeyScope,
    input: FileRequest,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<FilePage, ApiError> {
    let granted = access.validate(store)?;
    let requested = Path::new(&input.path);
    if input.path.trim().is_empty()
        || input.path.contains('\0')
        || input.path.chars().count() > 4096
        || !requested.is_absolute()
        || requested
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || input.start_line == 0
        || !(1..=MAX_LINES).contains(&input.max_lines)
    {
        return Err(ApiError::bad("请提供有效的绝对文档路径及行号范围"));
    }
    // Normalize the spelling without touching unindexed or unauthorized paths.
    let normalized = index_path(requested);
    let indexed = indexed_file(store, &input.path)?;
    let indexed = match (indexed, normalized.to_str()) {
        (None, Some(path)) if path != input.path => indexed_file(store, path)?,
        (indexed, _) => indexed,
    };
    let Some(indexed) = indexed else {
        check_index_namespace(granted.as_deref(), &normalized)?;
        return Err(missing());
    };

    let display = indexed.source.as_deref().unwrap_or(&indexed.output);
    let source = Path::new(display);
    check_index_namespace(granted.as_deref(), &index_path(source))?;
    let actual_source = canonical_file(source)?;
    if store.authorize(source).ok().as_deref() != Some(actual_source.as_path())
        || crate::docling::in_output(source)
    {
        return Err(forbidden());
    }
    access.check_document(store, source)?;

    if indexed.source.is_none() && crate::docling::is_source(source) {
        return Err(unreadable());
    }
    let output = Path::new(&indexed.output);
    let actual_output = if indexed.source.is_some() {
        if !crate::docling::in_output(output)
            || store
                .conversion_source(output)
                .map_err(|_| internal())?
                .as_deref()
                != Some(source)
        {
            return Err(missing());
        }
        canonical_file(output)?
    } else {
        actual_source
    };

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&actual_output).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            missing()
        } else {
            unreadable()
        }
    })?;
    // Check the opened handle itself so replacing an ancestor with a junction
    // between authorization and open cannot redirect the read.
    if !file.metadata().map_err(|_| unreadable())?.is_file()
        || opened_path(&file).ok().as_deref() != Some(actual_output.as_path())
    {
        return Err(forbidden());
    }
    access.validate(store)?;
    access.check_document(store, source)?;
    let title = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("文档")
        .to_owned();
    let mut page = FilePage {
        path: display.to_owned(),
        title,
        converted: indexed.source.is_some(),
        start_line: input.start_line,
        end_line: 0,
        total_lines: 0,
        has_more: false,
        truncated_by_bytes: false,
        next_start_line: None,
        lines: Vec::with_capacity(input.max_lines),
    };
    read_lines(file, &mut page, input.max_lines, cancel, deadline)?;
    Ok(page)
}

#[cfg(windows)]
fn opened_path(file: &File) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut path = vec![0; 32768];
    // Flags 0 request the normalized path with a DOS volume prefix, as in canonicalize.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            path.as_mut_ptr(),
            path.len() as u32,
            0,
        )
    } as usize;
    if len == 0 || len >= path.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(OsString::from_wide(&path[..len])))
}

#[cfg(target_os = "linux")]
fn opened_path(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "macos")]
fn opened_path(file: &File) -> io::Result<PathBuf> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
    let mut buffer = [0; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let path = std::ffi::CStr::from_bytes_until_nul(&buffer).map_err(io::Error::other)?;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn opened_path(_file: &File) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cannot verify opened file",
    ))
}

fn read_lines(
    mut reader: impl Read,
    page: &mut FilePage,
    max_lines: usize,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(), ApiError> {
    let mut buffer = [0; 32 * 1024];
    let mut carry = 0;
    let mut first_chunk = true;
    let mut in_line = false;
    let mut line = String::new();
    let mut line_bytes = 3; // JSON quotes and possible array separator.
    let mut remaining = MAX_PAGE_BYTES;
    let mut too_long = false;

    loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(timed_out());
        }
        let read = match reader.read(&mut buffer[carry..]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result.map_err(|_| unreadable())?,
        };
        if read == 0 {
            if carry != 0 {
                return Err(unreadable());
            }
            break;
        }
        let size = read + carry;
        let valid = match std::str::from_utf8(&buffer[..size]) {
            Ok(_) => size,
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => return Err(unreadable()),
        };
        let mut text = std::str::from_utf8(&buffer[..valid]).map_err(|_| unreadable())?;
        if first_chunk && !text.is_empty() {
            text = text.strip_prefix('\u{feff}').unwrap_or(text);
            first_chunk = false;
        }
        if text
            .bytes()
            .any(|byte| matches!(byte, 0..=8 | 11..=12 | 14..=31 | 127))
        {
            return Err(unreadable());
        }
        for part in text.split_inclusive('\n') {
            in_line = true;
            let finished = part.ends_with('\n');
            let content = part.strip_suffix('\n').unwrap_or(part);
            let eligible = page.total_lines >= page.start_line - 1
                && page.lines.len() < max_lines
                && !page.truncated_by_bytes;
            if eligible && line_bytes > remaining {
                too_long = true;
            }
            if eligible && !too_long {
                // The encoded budget keeps JSON well below the proxy's limit,
                // including text with many tabs, quotes, or backslashes.
                for character in content.chars() {
                    let bytes = match character {
                        '\t' | '\r' | '"' | '\\' => 2,
                        _ => character.len_utf8(),
                    };
                    if line_bytes + bytes > remaining {
                        too_long = true;
                        break;
                    }
                    line.push(character);
                    line_bytes += bytes;
                }
            }
            if finished {
                if eligible {
                    if !too_long || page.lines.is_empty() {
                        if !too_long && line.ends_with('\r') {
                            line.pop();
                        }
                        page.lines.push(std::mem::take(&mut line));
                        remaining -= line_bytes;
                    }
                    page.truncated_by_bytes = too_long;
                }
                page.total_lines += 1;
                line_bytes = 3;
                too_long = false;
                in_line = false;
            }
        }
        buffer.copy_within(valid..size, 0);
        carry = size - valid;
    }
    if in_line {
        if page.total_lines >= page.start_line - 1
            && page.lines.len() < max_lines
            && !page.truncated_by_bytes
        {
            if !too_long || page.lines.is_empty() {
                page.lines.push(line);
            }
            page.truncated_by_bytes = too_long;
        }
        page.total_lines += 1;
    }
    if !page.lines.is_empty() {
        page.end_line = page.start_line + page.lines.len() - 1;
        page.has_more = page.truncated_by_bytes || page.end_line < page.total_lines;
        page.next_start_line = page.has_more.then_some(page.end_line + 1);
    }
    Ok(())
}

#[cfg(test)]
#[path = "file_tests.rs"]
mod tests;
