//! Read bounded pages from an authorized, indexed document.
use crate::{http_api::{ApiError, KeyScope}, service::Service, store::Store};
use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{DecoderResult, Encoding, UTF_8};
use http_body_util::{BodyExt, Limited};
use hyper::{body::Incoming, Request, StatusCode};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;

const MAX_LINES: usize = 400;
const MAX_PAGE_BYTES: usize = 256 * 1024;
const DEADLINE: Duration = Duration::from_secs(15);
const CHUNK_BYTES: usize = 32 * 1024;
const DECLARATION_BYTES: usize = 4096;
// Keep the declaration syntax and search window in sync with document_text::decode.
static DECLARATION: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
    r#"(?i)(?:\A(?:[^\r\n]*\r?\n)?[ \t]*\#[^\r\n]*?coding\s*[:=]\s*|<meta\b[^>]*?charset\s*=\s*["']?|\A<\?xml\b[^>]*?encoding\s*=\s*["'])([a-z0-9._-]+)"#
).unwrap()
});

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
        "无法将该文档解码为文本",
    )
}

fn timed_out() -> ApiError {
    ApiError::new(StatusCode::GATEWAY_TIMEOUT, "file_timeout", "读取文档超时")
}

fn internal() -> ApiError {
    ApiError::internal("无法查询文档索引")
}

pub(crate) async fn handle(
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

pub(super) fn index_path(path: &Path) -> PathBuf {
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

pub(super) struct IndexedDocument {
    pub source: PathBuf,
    pub output: PathBuf,
    pub converted: bool,
    pub display: String,
}

pub(super) fn resolve_indexed_document(
    store: &Store,
    access: &KeyScope,
    path: &str,
) -> Result<IndexedDocument, ApiError> {
    let granted = access.validate(store)?;
    let requested = Path::new(path);
    if path.trim().is_empty()
        || path.contains('\0')
        || path.chars().count() > 4096
        || !requested.is_absolute()
        || requested
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(ApiError::bad("请提供有效的绝对文档路径"));
    }
    // Normalize the spelling without touching unindexed or unauthorized paths.
    let normalized = index_path(requested);
    let indexed = indexed_file(store, path)?;
    let indexed = match (indexed, normalized.to_str()) {
        (None, Some(normalized)) if normalized != path => indexed_file(store, normalized)?,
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

    let converted = indexed.source.is_some();
    let output = Path::new(&indexed.output);
    let actual_output = if converted {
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
        actual_source.clone()
    };
    Ok(IndexedDocument {
        source: actual_source,
        output: actual_output,
        converted,
        display: display.to_owned(),
    })
}

pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

fn read_file(
    store: &Store,
    access: &KeyScope,
    input: FileRequest,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<FilePage, ApiError> {
    if input.start_line == 0 || !(1..=MAX_LINES).contains(&input.max_lines) {
        access.validate(store)?;
        return Err(ApiError::bad("请提供有效的绝对文档路径及行号范围"));
    }
    let IndexedDocument { source: actual_source, output: actual_output, converted, display } =
        resolve_indexed_document(store, access, &input.path)?;
    let source = Path::new(&display);
    if !converted && crate::docling::is_source(&actual_source) {
        return Err(unreadable());
    }
    let file = open_regular(&actual_output).map_err(|error| {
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
        path: display,
        title,
        converted,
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
pub(super) fn opened_path(file: &File) -> io::Result<PathBuf> {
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
pub(super) fn opened_path(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "macos")]
pub(super) fn opened_path(file: &File) -> io::Result<PathBuf> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
    let mut buffer = [0; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let path = std::ffi::CStr::from_bytes_until_nul(&buffer).map_err(io::Error::other)?;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(super) fn opened_path(_file: &File) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cannot verify opened file",
    ))
}

fn read_block(
    reader: &mut impl Read,
    buffer: &mut [u8],
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<usize, ApiError> {
    loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(timed_out());
        }
        match reader.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result.map_err(|_| unreadable()),
        }
    }
}

fn detect_encoding(
    reader: &mut impl Read,
    input: &mut [u8],
    decoded: &mut [u8],
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(&'static Encoding, usize), ApiError> {
    let mut length = 0;
    while length < DECLARATION_BYTES {
        let count = read_block(
            reader,
            &mut input[length..DECLARATION_BYTES],
            cancel,
            deadline,
        )?;
        if count == 0 {
            break;
        }
        length += count;
    }
    let sample = &input[..length];
    let signatures: &[&[u8]] = &[b"\x7fELF", b"\x89PNG\r\n\x1a\n", b"%PDF-", b"PK\x03\x04"];
    if signatures.iter().any(|magic| sample.starts_with(magic)) {
        return Err(unreadable());
    }
    if let Some(encoding) = Encoding::for_bom(sample) {
        return Ok(encoding);
    }
    if let Some(label) = DECLARATION.captures(&String::from_utf8_lossy(sample)) {
        let encoding =
            Encoding::for_label_no_replacement(label[1].as_bytes()).ok_or_else(unreadable)?;
        return Ok((encoding, 0));
    }

    // The index prefers UTF-8 only if the entire file is valid. An ASCII
    // first block can precede legacy text, so feed both checks incrementally.
    let mut utf8 = UTF_8.new_decoder_without_bom_handling();
    let mut valid_utf8 = true;
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Allow);
    loop {
        let last = length == 0;
        let bytes = &input[..length];
        if bytes.contains(&0) {
            return Err(unreadable());
        }
        if valid_utf8 {
            let (result, _, _) = utf8.decode_to_utf8_without_replacement(bytes, decoded, last);
            valid_utf8 = result == DecoderResult::InputEmpty;
        }
        detector.feed(bytes, last);
        if last {
            break;
        }
        length = read_block(reader, input, cancel, deadline)?;
    }
    let encoding = if valid_utf8 {
        UTF_8
    } else {
        detector.guess(None, Utf8Detection::Deny)
    };
    Ok((encoding, 0))
}

fn read_lines(
    mut reader: impl Read + Seek,
    page: &mut FilePage,
    max_lines: usize,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(), ApiError> {
    let mut buffer = [0; CHUNK_BYTES];
    // The supported decoders need at most four UTF-8 bytes per input byte,
    // with extra room to flush the prior block's pending sequence.
    let mut decoded = [0; CHUNK_BYTES * 4 + 16];
    let (encoding, bom) =
        detect_encoding(&mut reader, &mut buffer, &mut decoded, cancel, deadline)?;
    reader
        .seek(SeekFrom::Start(bom as u64))
        .map_err(|_| unreadable())?;
    let mut decoder = encoding.new_decoder_without_bom_handling();
    let mut has_text = false;
    let mut pending_cr = false;
    let mut line = String::new();
    let mut line_bytes = 3; // JSON quotes and possible array separator.
    let mut remaining = MAX_PAGE_BYTES;
    let mut too_long = false;

    loop {
        let read = read_block(&mut reader, &mut buffer, cancel, deadline)?;
        let last = read == 0;
        let (result, _, written) =
            decoder.decode_to_utf8_without_replacement(&buffer[..read], &mut decoded, last);
        if result != DecoderResult::InputEmpty {
            return Err(unreadable());
        }
        let text = std::str::from_utf8(&decoded[..written]).map_err(|_| unreadable())?;
        if text.contains('\0') {
            return Err(unreadable());
        }
        has_text |= !text.is_empty();
        for part in text.split_inclusive(['\r', '\n']) {
            // A CR already ended the line. Skip its LF even if the decoder
            // delivers it in a later block.
            if std::mem::replace(&mut pending_cr, part.ends_with('\r')) && part == "\n" {
                continue;
            }
            let content = part.strip_suffix(['\r', '\n']).unwrap_or(part);
            let finished = content.len() != part.len();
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
                    let (character, bytes) = match character {
                        '\t' | '"' | '\\' => (character, 2),
                        character if character.is_control() => ('\u{fffd}', 3),
                        character => (character, character.len_utf8()),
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
                        page.lines.push(std::mem::take(&mut line));
                        remaining -= line_bytes;
                    }
                    page.truncated_by_bytes = too_long;
                }
                page.total_lines += 1;
                line_bytes = 3;
                too_long = false;
            }
        }
        if last {
            break;
        }
    }
    // For nonempty text, the index always counts the final span, including
    // the empty one after a trailing newline. An empty document has no rows.
    if has_text {
        if page.total_lines >= page.start_line - 1
            && page.lines.len() < max_lines
            && !page.truncated_by_bytes
        {
            too_long |= line_bytes > remaining;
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
