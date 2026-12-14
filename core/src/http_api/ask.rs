//! Public v1 contract. Existing fields and their meaning are stable; add fields only.
use super::{access::KeyScope, ApiError, Incoming, Request, StatusCode, Store};
use crate::{
    models,
    service::Service,
    types::{Candidate, Message, Progress, ReasoningEffort, ToolCallRecord},
};
use anyhow::{anyhow, ensure, Result};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::body::{Bytes, Frame};
use sag_protocol::Query;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

mod options;
use options::{bad_option, byok_enabled, model_metadata, parse_limit, ProviderOverride, Redaction};
pub(crate) use options::{AskMode, Byok};

pub(crate) struct ApiExecution {
    pub(crate) history: Vec<Message>,
    pub(crate) tool_scope: ToolScope,
    /// Streaming requests receive the native query progress here; None drops it.
    pub(crate) events: Option<ProgressEvents>,
    pub(crate) mode: Option<AskMode>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) max_output_tokens: Option<usize>,
    pub(crate) max_tool_calls: Option<usize>,
    pub(crate) byok: Option<Byok>,
}

const MAX_REASONING_BYTES: usize = 512 * 1024;

struct ProgressBudget {
    answer_bytes: usize,
    reasoning_bytes_left: usize,
    stage: Option<(String, usize)>,
}

#[derive(Clone)]
pub(crate) struct ProgressEvents {
    sender: mpsc::Sender<Progress>,
    overflow: CancellationToken,
    answer_too_large: CancellationToken,
    budget: Arc<Mutex<ProgressBudget>>,
}

impl ProgressEvents {
    pub(crate) fn send(&self, mut progress: Progress) {
        // Keep accounting and enqueueing in the same order across all senders.
        let mut budget = self.budget.lock().unwrap();
        if self.overflow.is_cancelled() || self.answer_too_large.is_cancelled() {
            return;
        }
        if let Some(delta) = &progress.delta {
            let answer_bytes = if progress.replace {
                delta.len()
            } else {
                budget.answer_bytes.saturating_add(delta.len())
            };
            if answer_bytes > sag_protocol::MAX_RESPONSE as usize {
                self.answer_too_large.cancel();
                return;
            }
            budget.answer_bytes = answer_bytes;
        }
        let stage_changed = !budget
            .stage
            .as_ref()
            .is_some_and(|(stage, count)| stage == &progress.stage && *count == progress.count);
        if let Some(delta) = &progress.reasoning_delta {
            if budget.reasoning_bytes_left == 0 || delta.len() > budget.reasoning_bytes_left {
                budget.reasoning_bytes_left = 0;
                progress.reasoning_delta = None;
                // A suppressed reasoning delta must not fill the queue on its own.
                if !stage_changed && progress.delta.is_none() && progress.tool.is_none() {
                    return;
                }
            } else {
                budget.reasoning_bytes_left -= delta.len();
            }
        }
        if stage_changed {
            budget.stage = Some((progress.stage.clone(), progress.count));
        }
        if let Some(tool) = &mut progress.tool {
            // Only a display summary survives: a bare file or folder name, or the
            // search terms before any path-like input.
            tool.call.query = tool_summary(&tool.call).unwrap_or_default();
            tool.call.result = None;
            tool.call.error = None;
        }
        if self.sender.try_send(progress).is_err() {
            self.overflow.cancel();
        }
    }
}

const MAX_SUMMARY_CHARS: usize = 160;
const MAX_NAME_CHARS: usize = 120;

/// A display-only summary of a tool call for the public stream. Never carries a
/// host path prefix, file contents, results or errors; unknown tools get none.
pub(crate) fn tool_summary(call: &ToolCallRecord) -> Option<String> {
    // Calls without a server are the legacy built-in search with a plain query.
    let kind = if call.tool_name.as_deref() == Some("read_image") {
        "read_image"
    } else if call.server_name.is_none() {
        "search"
    } else if call.server_name.as_deref() == Some("SAG") {
        call.tool_name.as_deref().unwrap_or_default()
    } else {
        return None;
    };
    let arguments = serde_json::from_str::<Value>(&call.query).ok();
    let field = |name: &str| {
        arguments
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let summary = match kind {
        "list" => Some(
            field("path")
                .and_then(|path| safe_name(&path))
                .unwrap_or_else(|| "文件夹".into()),
        ),
        "read" => field("path").and_then(|path| safe_name(&path)),
        "read_image" => {
            let article = field("article")
                .map(|article| clip(&strip_paths(&article), MAX_NAME_CHARS))
                .filter(|article| !article.is_empty())
                .map(|article| format!("《{article}》"))
                .unwrap_or_default();
            let figure = arguments.as_ref().and_then(|args| args.get("figure"));
            let figure = figure
                .and_then(|value| {
                    value.as_i64().map(|number| number.to_string())
                        .or_else(|| value.as_u64().map(|number| number.to_string()))
                        .or_else(|| value.as_str().map(strip_paths))
                })
                .filter(|figure| !figure.is_empty())
                .map(|figure| {
                    if figure.to_ascii_lowercase().starts_with("figure ") {
                        figure
                    } else {
                        format!("Figure {figure}")
                    }
                })
                .unwrap_or_default();
            Some(clip(&format!("{article}{figure}"), MAX_SUMMARY_CHARS))
        }
        "search" | "grep" => {
            let query = match &arguments {
                Some(Value::Object(_)) => field("query").or_else(|| field("pattern")),
                _ if call.server_name.is_none() => Some(call.query.clone()),
                _ => None,
            };
            query.map(|query| clip(&strip_paths(&query), MAX_SUMMARY_CHARS))
        }
        _ => None,
    };
    summary.filter(|text| !text.is_empty())
}

/// The last meaningful segment of a path, or None for an empty path or a root.
fn safe_name(path: &str) -> Option<String> {
    let path = path.trim().trim_end_matches(['/', '\\']);
    let name = path
        .split(['/', '\\'])
        .map(str::trim)
        .next_back()?;
    if matches!(name, "" | "." | ".." | "?" | "~") || name.contains(':') {
        return None;
    }
    let folded = name.to_ascii_lowercase();
    if folded.contains("%2f") || folded.contains("%5c") {
        return None;
    }
    let name = clip(name, MAX_NAME_CHARS);
    (!name.is_empty()).then_some(name)
}

/// An unquoted path can contain spaces, so its endpoint in a query is unknown.
/// Keep the words before the first path-like token and suppress the remainder.
fn strip_paths(text: &str) -> String {
    text.split_whitespace()
        .take_while(|token| {
            let token = token.to_ascii_lowercase();
            !token.contains(['/', '\\', ':']) && !token.contains("%2f") && !token.contains("%5c")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Collapses control characters and truncates on a character boundary.
fn clip(text: &str, max: usize) -> String {
    let clean: String = text
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        clean
    } else {
        let mut cut: String = clean.chars().take(max - 1).collect();
        cut.push('…');
        cut
    }
}

pub(crate) struct WalkEntry {
    pub(crate) path: PathBuf,
    pub(crate) base: PathBuf,
    /// The indexed file for file entries; None for directories.
    pub(crate) read: Option<PathBuf>,
}

/// The display filters of the native walk, applied to names only.
pub(crate) struct WalkFilter<'a> {
    pub(crate) show_hidden: bool,
    pub(crate) excluded_names: &'a [String],
    pub(crate) excluded_directories: &'a [String],
}

impl WalkFilter<'_> {
    fn allows(&self, root: &Path, relative: &Path) -> bool {
        let path = root.join(relative);
        if self
            .excluded_directories
            .iter()
            .any(|directory| path.starts_with(directory))
        {
            return false;
        }
        let count = relative.components().count();
        relative.components().enumerate().all(|(index, part)| {
            let name = part.as_os_str();
            let directory = index + 1 < count;
            (self.show_hidden || !name.to_string_lossy().starts_with('.'))
                && !(directory
                    && self
                        .excluded_names
                        .iter()
                        .any(|excluded| name == excluded.as_str()))
        })
    }
}

/// Tool errors shown to the model in API mode. Filesystem, ignore-rule and
/// database diagnostics may carry unrelated paths or rule text, so they are
/// replaced by one message without either.
pub(crate) fn tool_error(error: &anyhow::Error) -> String {
    let diagnostic = error.chain().any(|cause| {
        cause.is::<std::io::Error>()
            || cause.is::<walkdir::Error>()
            || cause.is::<ignore::Error>()
            || cause.is::<rusqlite::Error>()
    });
    if diagnostic {
        "无法读取授权范围内的文件，请稍后重试".into()
    } else {
        format!("{error:#}")
    }
}

#[derive(Clone)]
pub(crate) struct ToolScope {
    access: KeyScope,
    exact: Option<Arc<ExactScope>>,
}

struct ExactScope {
    /// Indexed document path -> its source.
    files: BTreeMap<PathBuf, Source>,
    /// Displayed (source) path -> indexed document path, sorted for prefix walks.
    display: BTreeMap<PathBuf, PathBuf>,
    roots: Vec<PathBuf>,
    selection: Vec<Selection>,
}

struct Source {
    indexed: PathBuf,
    /// Resolved only when a requested directory must also bound the real path.
    canonical: Option<PathBuf>,
}

enum Selection {
    Directory {
        indexed: PathBuf,
        canonical: PathBuf,
    },
    File(PathBuf),
}

impl Selection {
    fn path(&self) -> &Path {
        match self {
            Self::Directory { indexed, .. } | Self::File(indexed) => indexed,
        }
    }

    fn matches(&self, file: &Path, source: &Source) -> bool {
        match self {
            Self::Directory { indexed, canonical } => {
                source.indexed.starts_with(indexed)
                    && source
                        .canonical
                        .as_ref()
                        .is_none_or(|actual| actual.starts_with(canonical))
            }
            Self::File(path) => file == path || source.indexed == *path,
        }
    }
}

fn scope_denied() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "path_not_allowed", denied())
}

fn denied() -> anyhow::Error {
    anyhow!("该路径不在 API Key 允许的索引范围内")
}

impl ToolScope {
    pub(super) fn new(
        access: KeyScope,
        store: &Store,
        requested: &[String],
    ) -> Result<Self, ApiError> {
        let grants = access.validate(store)?;
        let unrestricted = grants.is_none();
        if unrestricted && requested.is_empty() {
            return Ok(Self {
                access,
                exact: None,
            });
        }
        // One metadata query supplies every document's source; restricted Keys reuse
        // the exact set /v1/search verified, so no file is checked twice here.
        let mut sources: std::collections::HashMap<String, Option<String>> = store
            .files()
            .map_err(|_| ask_failed())?
            .into_iter()
            .map(|file| (file.path, file.source_path))
            .collect();
        let (paths, verified) = if unrestricted {
            (sources.keys().cloned().collect::<Vec<_>>(), false)
        } else {
            (access.search_scope(store, &[], &[])?.0, true)
        };
        let mut exact = ExactScope {
            files: BTreeMap::new(),
            display: BTreeMap::new(),
            roots: grants
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            selection: vec![],
        };
        for path in paths {
            let source = sources
                .remove(&path)
                .flatten()
                .unwrap_or_else(|| path.clone());
            exact.files.insert(
                PathBuf::from(path),
                Source {
                    indexed: PathBuf::from(source),
                    canonical: None,
                },
            );
        }
        let selection = requested
            .iter()
            .map(|path| exact.select(&access, store, path))
            .collect::<Result<Vec<_>, _>>()?;
        // Prune by the requested paths first; only the remaining files touch the disk.
        if !selection.is_empty() {
            exact
                .files
                .retain(|path, source| selection.iter().any(|item| item.matches(path, source)));
        }
        let bound_by_directory = selection
            .iter()
            .any(|item| matches!(item, Selection::Directory { .. }));
        exact.files.retain(|path, source| {
            if !verified
                && !(path.is_file() && store.indexed_path(path).ok().as_deref() == Some(path))
            {
                return false;
            }
            if bound_by_directory {
                let Ok(actual) = store.authorize(&source.indexed) else {
                    return false;
                };
                source.canonical = Some(actual);
                return selection.iter().any(|item| item.matches(path, source));
            }
            true
        });
        exact.selection = selection;
        exact.display = exact
            .files
            .iter()
            .map(|(output, source)| (source.indexed.clone(), output.clone()))
            .collect();
        access.validate(store)?;
        Ok(Self {
            access,
            exact: Some(Arc::new(exact)),
        })
    }

    /// Real file or directory paths safe to delegate to the per-request vision process.
    pub(crate) fn vision_paths(&self, store: &Store) -> Result<Option<Vec<String>>> {
        let Some(exact) = &self.exact else {
            return Ok(None);
        };
        self.validate_call(exact, store)?;
        if exact.files.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut paths = if exact.selection.is_empty() {
            exact.roots.iter().map(|root| store.authorize(root)).collect::<Result<Vec<_>>>()?
        } else {
            exact.selection.iter().map(|item| match item {
                Selection::Directory { canonical, .. } => Ok(canonical.clone()),
                Selection::File(path) => {
                    let indexed = exact.display.get(path).unwrap_or(path);
                    self.check_member(exact, store, indexed)?;
                    store.authorize(path)
                }
            }).collect::<Result<Vec<_>>>()?
        };
        paths.sort();
        let mut minimal = Vec::new();
        for path in paths {
            if !minimal.iter().any(|parent| path.starts_with(parent)) {
                minimal.push(path);
            }
        }
        let mut paths = Vec::new();
        for path in minimal {
            let path = crate::store::path_text(&path)?;
            let path = if cfg!(windows) {
                if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
                    format!(r"\\{unc}")
                } else {
                    path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
                }
            } else {
                path
            };
            paths.push(path);
        }
        Ok(Some(paths))
    }

    // None means an unrestricted Key. An empty exact set grants no documents.
    pub(crate) fn files(
        &self,
        store: &Store,
        requested: Option<&str>,
    ) -> Result<Option<Vec<String>>> {
        let Some(exact) = &self.exact else {
            return Ok(None);
        };
        self.access.validate(store).map_err(|_| denied())?;
        exact.validate_directories(store)?;
        let selection = requested
            .map(|path| exact.select(&self.access, store, path))
            .transpose()
            .map_err(|_| denied())?;
        let files = exact
            .files
            .iter()
            .filter(|(file, source)| {
                selection
                    .as_ref()
                    .is_none_or(|item| item.matches(file, source))
            })
            .map(|(file, _)| crate::store::path_text(file))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(files))
    }

    pub(crate) fn check_file(&self, store: &Store, path: &Path) -> Result<()> {
        let Some(exact) = &self.exact else {
            return Ok(());
        };
        exact.files.get(path).ok_or_else(denied)?;
        self.validate_call(exact, store)?;
        self.check_member(exact, store, path)
    }

    /// Key grants and selected directories, checked once per tool call.
    fn validate_call(&self, exact: &ExactScope, store: &Store) -> Result<()> {
        self.access.validate(store).map_err(|_| denied())?;
        exact.validate_directories(store)
    }

    /// The indexed file is still the same member of the exact set: same index
    /// identity, same source, and its real path is inside the grant (and inside
    /// a requested directory when one bounds it).
    fn check_member(&self, exact: &ExactScope, store: &Store, path: &Path) -> Result<()> {
        let expected = exact.files.get(path).ok_or_else(denied)?;
        ensure!(
            path.is_file()
                && store
                    .indexed_path(path)
                    .is_ok_and(|current| current == path),
            denied()
        );
        let source = store.conversion_source(path).map_err(|_| denied())?;
        let source = source.as_deref().unwrap_or(path);
        ensure!(source == expected.indexed, denied());
        // A requested directory also bounds the real path; otherwise the Key's
        // grant check below resolves the path once.
        if let Some(known) = &expected.canonical {
            ensure!(
                store.authorize(source).is_ok_and(|actual| actual == *known),
                denied()
            );
        }
        self.access
            .check_document(store, source)
            .map_err(|_| denied())
    }

    /// Check for one entry the walk is about to return or read. The walk already
    /// ran `validate_call` for this tool call.
    pub(crate) fn check_entry(&self, store: &Store, path: &Path, directory: bool) -> Result<()> {
        let Some(exact) = &self.exact else {
            return Ok(());
        };
        if !directory {
            let read = exact.display.get(path).ok_or_else(denied)?;
            return self.check_member(exact, store, read);
        }
        self.access
            .check_document(store, path)
            .map_err(|_| denied())?;
        ensure!(
            store
                .indexed_path(path)
                .is_ok_and(|indexed| indexed == path),
            denied()
        );
        Ok(())
    }

    pub(crate) fn walk_roots(
        &self,
        store: &Store,
        requested: Option<&str>,
    ) -> Result<Option<Vec<PathBuf>>> {
        let Some(exact) = &self.exact else {
            return Ok(None);
        };
        self.access.validate(store).map_err(|_| denied())?;
        exact.validate_directories(store)?;
        if let Some(path) = requested {
            let selection = exact
                .select(&self.access, store, path)
                .map_err(|_| denied())?;
            return Ok(Some(vec![selection.path().into()]));
        }
        let mut paths = if exact.selection.is_empty() {
            exact.roots.clone()
        } else {
            exact
                .selection
                .iter()
                .map(|item| item.path().to_owned())
                .collect()
        };
        paths.sort();
        let mut roots: Vec<PathBuf> = vec![];
        for path in paths {
            if !roots.iter().any(|root| path.starts_with(root)) {
                roots.push(path);
            }
        }
        Ok(Some(roots))
    }

    /// Exact-scope replacement for the filesystem walk used by list and grep.
    /// Entries come only from the granted files and their parent directories, so
    /// unrelated entries and project ignore files are never read. Display paths
    /// are source paths (hierarchy and glob); `read` is the indexed document.
    pub(crate) fn walk_entries(
        &self,
        store: &Store,
        roots: &[PathBuf],
        recursive: bool,
        filter: &WalkFilter<'_>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Vec<WalkEntry>>> {
        let Some(exact) = &self.exact else {
            return Ok(None);
        };
        self.validate_call(exact, store)?;
        let mut entries = vec![];
        for root in roots {
            let single = match exact.display.get(root) {
                Some(output) => Some((root.clone(), output.clone())),
                None => exact
                    .files
                    .get(root)
                    .map(|source| (source.indexed.clone(), root.clone())),
            };
            if let Some((display, output)) = single {
                let base = display.parent().unwrap_or(root).to_owned();
                entries.push(WalkEntry {
                    path: display,
                    base,
                    read: Some(output),
                });
                continue;
            }
            let mut found: BTreeMap<PathBuf, Option<PathBuf>> = BTreeMap::new();
            // Paths order by component, so a root's descendants are one contiguous range.
            for (count, (display, output)) in exact.display.range(root.clone()..).enumerate() {
                if count % 1024 == 0 && cancelled() {
                    anyhow::bail!("已停止");
                }
                let Ok(relative) = display.strip_prefix(root) else {
                    break;
                };
                if !filter.allows(root, relative) {
                    continue;
                }
                let mut parts = relative.components();
                let first = root.join(parts.next().ok_or_else(denied)?);
                if !recursive {
                    let file = parts.next().is_none();
                    found.insert(first, file.then(|| output.clone()));
                    continue;
                }
                for ancestor in display.ancestors().skip(1) {
                    if ancestor == root.as_path() {
                        break;
                    }
                    found.entry(ancestor.to_owned()).or_insert(None);
                }
                found.insert(display.clone(), Some(output.clone()));
            }
            entries.extend(found.into_iter().map(|(path, read)| WalkEntry {
                path,
                base: root.clone(),
                read,
            }));
        }
        Ok(Some(entries))
    }

    /// The indexed document bound to a displayed path: its converted output, the
    /// file itself when it is in the exact set, or None for anything else
    /// (for example a synthesized directory that was replaced by a file).
    pub(crate) fn read_path(&self, path: &Path) -> Option<PathBuf> {
        let Some(exact) = &self.exact else {
            return Some(path.to_owned());
        };
        exact.display.get(path).cloned()
    }

    fn check_citation(&self, store: &Store, candidate: &Candidate) -> Result<()> {
        self.check_file(store, Path::new(&candidate.path))
    }
}

impl ExactScope {
    fn select(&self, access: &KeyScope, store: &Store, value: &str) -> Result<Selection, ApiError> {
        let path = Path::new(value);
        if !path.is_absolute() {
            return Err(scope_denied());
        }
        if path.is_dir() {
            let paths = access
                .resolve(store, &[value.to_owned()])
                .map_err(|_| scope_denied())?;
            let indexed = PathBuf::from(paths.into_iter().next().ok_or_else(scope_denied)?);
            let canonical = indexed.canonicalize().map_err(|_| scope_denied())?;
            if !self.selection.is_empty()
                && !self.selection.iter().any(|item| {
                    matches!(item, Selection::Directory { indexed: parent, canonical: actual }
                    if indexed.starts_with(parent) && canonical.starts_with(actual))
                })
            {
                return Err(scope_denied());
            }
            return Ok(Selection::Directory { indexed, canonical });
        }
        let path = store.indexed_path(path).map_err(|_| scope_denied())?;
        if self.files.contains_key(&path)
            || self.files.values().any(|source| source.indexed == path)
        {
            return Ok(Selection::File(path));
        }
        Err(scope_denied())
    }

    fn validate_directories(&self, store: &Store) -> Result<()> {
        for item in &self.selection {
            if let Selection::Directory { indexed, canonical } = item {
                ensure!(
                    indexed.is_dir()
                        && store
                            .authorize(indexed)
                            .is_ok_and(|path| path == *canonical),
                    denied()
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskRequest {
    question: String,
    #[serde(default)]
    history: Vec<History>,
    #[serde(default)]
    scope: Vec<String>,
    /// Optional: answer as server-sent events instead of one JSON body.
    #[serde(default)]
    stream: bool,
    mode: Option<Value>,
    model: Option<String>,
    reasoning_effort: Option<Value>,
    max_output_tokens: Option<Value>,
    max_tool_calls: Option<Value>,
    provider_override: Option<ProviderOverride>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    role: Role,
    content: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Role {
    User,
    Assistant,
}

impl AskRequest {
    fn into_query(&self, id: &str, model: &str) -> Result<(Query, Vec<Message>), ApiError> {
        let question = self.question.trim();
        if question.is_empty() || question.chars().count() > 2000 {
            return Err(ApiError::bad("question 需为 1–2000 个字符"));
        }
        if self.history.len() > 20 || self.history.len() % 2 != 0 {
            return Err(ApiError::bad("history 最多包含 10 轮完整的问答"));
        }
        let mut history = vec![];
        for pair in self.history.chunks_exact(2) {
            let user = pair[0].content.trim();
            let assistant = pair[1].content.trim();
            if pair[0].role != Role::User
                || pair[1].role != Role::Assistant
                || user.is_empty()
                || user.chars().count() > 2000
                || assistant.is_empty()
                || assistant.chars().count() > 12000
            {
                return Err(ApiError::bad(
                    "history 需按 user、assistant 排列，单条问题最多 2000 字，回答最多 12000 字",
                ));
            }
            history.push(Message {
                help: false,
                created_at: None,
                question: user.into(),
                answer: assistant.into(),
                images: vec![],
                image_data: vec![],
                reasoning: String::new(),
                reasoning_blocks: vec![],
                evidence: vec![],
                model: model.into(),
                scope: vec![],
                references: vec![],
                status: "complete".into(),
                error: None,
                retrieval_question: user.into(),
                tool_calls: vec![],
                context: None,
                note_path: None,
            });
        }
        Ok((
            Query {
                id: id.into(),
                kind: "ask".into(),
                question: question.into(),
                scope: vec![],
                references: vec![],
                model: model.into(),
                conversation_id: None,
                replace_from: None,
                page: None,
                images: vec![],
            },
            history,
        ))
    }
}

fn timeout(configured: Option<&str>, mode: Option<AskMode>) -> Duration {
    if configured.is_none() && mode == Some(AskMode::Deep) {
        Duration::from_secs(420)
    } else {
        parse_timeout(configured)
    }
}

fn parse_timeout(configured: Option<&str>) -> Duration {
    Duration::from_secs(
        configured
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| (1..=3600).contains(seconds))
            .unwrap_or(120),
    )
}

pub(super) fn concurrency_limit() -> usize {
    std::env::var("SAG_ASK_MAX_CONCURRENT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|count| (1..=64).contains(count))
        .unwrap_or(3)
}

pub(crate) const NO_KNOWLEDGE_TOOLS: &str = "请为 SAG 问答模型启用至少一个知识库工具";

pub(crate) fn knowledge_tools_available(profile: &crate::types::ModelProfile) -> bool {
    profile.sag2_enabled
        && profile
            .mcp_tools
            .get(crate::sag_mcp::ID)
            .is_none_or(|tools| {
                tools
                    .iter()
                    .any(|name| matches!(name.as_str(), "search" | "read" | "list" | "grep"))
            })
}

fn knowledge_tools_not_configured() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "knowledge_tools_not_configured",
        NO_KNOWLEDGE_TOOLS,
    )
}

/// `GET /v1/ask`: the authenticated probe. `POST` is served by [`handle_post`].
pub(super) async fn handle(
    request: Request<Incoming>,
    service: Arc<Service>,
    access: KeyScope,
) -> Result<Value, ApiError> {
    if request.method() != hyper::Method::GET {
        return Err(ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "HTTP 方法不受支持",
        ));
    }
    access.validate(&service.store)?;
    let settings = service.store.settings().map_err(|_| ask_failed())?;
    Ok(json!({
        "sag_version": sag_protocol::BUILD_VERSION,
        "default_model": settings.answer.model,
        "available_models": model_metadata(&settings),
        "modes": [AskMode::Fast, AskMode::Standard, AskMode::Deep],
        "byok_enabled": byok_enabled(),
    }))
}

/// Cancellation sources a stream must keep watching after the response starts.
#[derive(Clone)]
pub(super) struct StreamTokens {
    pub(super) key: CancellationToken,
    pub(super) api_enabled: CancellationToken,
    pub(super) stop: CancellationToken,
    pub(super) disconnected: CancellationToken,
}

fn ask_timeout() -> ApiError {
    ApiError::new(StatusCode::GATEWAY_TIMEOUT, "ask_timeout", "SAG 问答超时")
}

/// `POST /v1/ask`. Everything that can fail before the answer starts (format,
/// limits, configuration, concurrency, scope) is decided first and returned as
/// JSON; only then does a `stream: true` request switch to server-sent events.
pub(super) async fn handle_post(
    request: Request<Incoming>,
    service: Arc<Service>,
    access: KeyScope,
    cancel: CancellationToken,
    started: Instant,
    id: &str,
    tokens: StreamTokens,
) -> Result<super::HttpResponse, ApiError> {
    let _cancel_on_drop = cancel.clone().drop_guard();
    let configured = std::env::var_os("SAG_ASK_TIMEOUT_SECS");
    let configured = configured.as_deref().map(|value| value.to_str().unwrap_or_default());
    // Keep the body-read deadline while the requested mode is still unknown.
    let mut input = tokio::time::timeout_at(started + parse_timeout(configured), read_request(request))
        .await
        .map_err(|_| ask_timeout())??;
    let mode = input.mode.take().map(serde_json::from_value::<AskMode>).transpose()
        .map_err(|_| bad_option("mode 需为 fast、standard 或 deep"))?;
    let deadline = started + timeout(configured, mode);
    let prepared = tokio::time::timeout_at(deadline, prepare(input, mode, &service, access, id))
        .await
        .map_err(|_| ask_timeout())??;
    if prepared.stream {
        return Ok(stream_answer(service, prepared, started, deadline, tokens));
    }
    let worker = spawn_worker(service, prepared, cancel.clone(), started);
    let value = tokio::time::timeout_at(deadline, worker)
        .await
        .map_err(|_| ask_timeout())?
        .map_err(|_| ask_failed())??;
    Ok(super::response(StatusCode::OK, value))
}

struct Prepared {
    stream: bool,
    query: Query,
    execution: ApiExecution,
    model: String,
    permit: tokio::sync::OwnedSemaphorePermit,
}

async fn read_request(request: Request<Incoming>) -> Result<AskRequest, ApiError> {
    let content_type = request
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.split(';').next());
    if !content_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json")) {
        return Err(ApiError::bad("Content-Type 必须为 application/json"));
    }
    let body = Limited::new(request.into_body(), 256 * 1024)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<http_body_util::LengthLimitError>() {
                ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request_too_large",
                    "请求体过大",
                )
            } else {
                ApiError::bad("无法读取请求体")
            }
        })?;
    let input: AskRequest = serde_json::from_slice(&body.to_bytes())
        .map_err(|_| ApiError::bad("问答请求格式不正确"))?;
    if input.scope.len() > 100 {
        return Err(ApiError::bad("scope 最多包含 100 个路径"));
    }
    Ok(input)
}

async fn prepare(
    mut input: AskRequest,
    mode: Option<AskMode>,
    service: &Service,
    access: KeyScope,
    id: &str,
) -> Result<Prepared, ApiError> {
    {
        let reasoning_effort = input.reasoning_effort.take()
            .map(serde_json::from_value::<ReasoningEffort>).transpose()
            .map_err(|_| bad_option("reasoning_effort 不受支持"))?;
        let max_output_tokens = parse_limit(
            input.max_output_tokens.take(), 32..=65536, "max_output_tokens 需为 32–65536 之间的整数",
        )?;
        let max_tool_calls = parse_limit(
            input.max_tool_calls.take(), 0..=20, "max_tool_calls 需为 0–20 之间的整数",
        )?;
        let settings = service.store.settings().map_err(|_| ask_failed())?;
        let model = if let Some(provider) = &input.provider_override {
            if !byok_enabled() {
                return Err(ApiError::new(StatusCode::FORBIDDEN, "byok_disabled", "自带模型密钥已关闭"));
            }
            &provider.model
        } else {
            if let Some(model) = &input.model {
                if model.trim().is_empty() ||
                    (model != &settings.answer.model && !settings.model_profiles.contains_key(model))
                {
                    return Err(bad_option("model 未在平台问答模型中配置"));
                }
            }
            input.model.as_ref().unwrap_or(&settings.answer.model)
        }.clone();
        let (query, history) = input.into_query(id, &model)?;
        if input.provider_override.is_none() {
            if model.trim().is_empty()
                || !models::has_secret(&service.data_dir, "answer").map_err(|_| ask_failed())?
            {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "answer_not_configured",
                    "请配置 SAG 问答模型",
                ));
            }
        }
        if max_tool_calls != Some(0)
            && settings.model_profiles.get(&model)
                .is_some_and(|profile| !knowledge_tools_available(profile))
        {
            return Err(knowledge_tools_not_configured());
        }
        let store = service.store.clone();
        let paths = input.scope;
        let permit = service
            .api
            .ask_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "ask_busy",
                    "SAG 问答并发已满，请稍后再试",
                )
            })?;
        let (tool_scope, permit) = tokio::task::spawn_blocking(move || {
            Ok::<_, ApiError>((ToolScope::new(access, &store, &paths)?, permit))
        })
        .await
        .map_err(|_| ask_failed())??;
        let byok = match input.provider_override {
            Some(provider) => Some(provider.prepare().await?),
            None => None,
        };
        if let Some(effort) = reasoning_effort {
            let mut config = byok.as_ref().map_or(settings.answer, |provider| provider.config.clone());
            config.model.clone_from(&model);
            if !models::supports_reasoning_effort(&config, effort) {
                return Err(bad_option("所选模型不支持此思考强度"));
            }
        }
        Ok(Prepared {
            stream: input.stream,
            query,
            execution: ApiExecution {
                history,
                tool_scope,
                events: None,
                mode,
                reasoning_effort,
                max_output_tokens,
                max_tool_calls,
                byok,
            },
            model,
            permit,
        })
    }
}

/// Runs the native query and builds the response body shared by JSON replies
/// and the stream's `done` event.
fn spawn_worker(
    service: Arc<Service>,
    prepared: Prepared,
    cancel: CancellationToken,
    started: Instant,
) -> JoinHandle<Result<Value, ApiError>> {
    let Prepared {
        query,
        execution,
        model,
        permit,
        ..
    } = prepared;
    // The worker retains the permit until cooperative cancellation has unwound RunQuery.
    tokio::spawn(async move {
        let _permit = permit;
        let output = service
            .run_api_query(query, &execution, cancel.clone())
            .await
            .map_err(|error| {
                if error == NO_KNOWLEDGE_TOOLS {
                    knowledge_tools_not_configured()
                } else {
                    ask_failed()
                }
            })?;
        if cancel.is_cancelled() {
            return Err(ApiError::stopped());
        }
        execution.tool_scope.access.validate(&service.store)?;
        let message = output
            .conversation
            .and_then(|mut c| c.messages.pop())
            .ok_or_else(ask_failed)?;
        let citations = message
            .evidence
            .iter()
            .enumerate()
            .map(|(index, item)| {
                execution
                    .tool_scope
                    .check_citation(&service.store, item)
                    .map_err(|_| {
                        ApiError::new(
                            StatusCode::FORBIDDEN,
                            "scope_unavailable",
                            "原文的访问范围已变化",
                        )
                    })?;
                let mut citation = json!({"n": index + 1, "title": item.title, "path": item.path,
                    "start_line": item.start_line, "end_line": item.end_line});
                if !item.heading.is_empty() {
                    citation["heading"] = json!(item.heading);
                }
                Ok(citation)
            })
            .collect::<Result<Vec<_>, ApiError>>()?;
        let mut response = json!({
            "answer": message.answer, "citations": citations, "model": model,
            "elapsed_ms": started.elapsed().as_millis() as u64, "sag_version": sag_protocol::BUILD_VERSION
        });
        if let Some(mode) = execution.mode {
            response["mode"] = json!(mode);
        }
        if let Some(context) = message.context {
            let mut usage = serde_json::Map::new();
            if let Some(input) = context.input_tokens {
                usage.insert("prompt_tokens".into(), json!(input));
            }
            if let Some(output) = context.output_tokens {
                usage.insert("completion_tokens".into(), json!(output));
            }
            if let Some(total) = context
                .input_tokens
                .zip(context.output_tokens)
                .and_then(|(a, b)| a.checked_add(b))
            {
                usage.insert("total_tokens".into(), json!(total));
            }
            if !usage.is_empty() {
                response["usage"] = Value::Object(usage);
            }
        }
        let redaction = execution.byok.as_ref().map(|byok| &byok.redaction);
        if let Some(redaction) = redaction {
            redaction.value(&mut response["answer"]);
            redaction.value(&mut response["citations"]);
            redaction.value(&mut response["model"]);
        }
        let excerpts: Vec<_> = message.evidence.iter().map(|item| {
            let text = item.content.as_str();
            redaction.map_or(std::borrow::Cow::Borrowed(text), |mask| mask.text(text))
        }).collect();
        add_excerpts(
            &mut response,
            excerpts.iter().map(|text| text.as_ref()),
            sag_protocol::MAX_RESPONSE as usize,
        )?;
        Ok(response)
    })
}

#[derive(Default)]
struct EventConverter {
    stage: Option<(String, usize)>,
    redaction: Option<StreamRedaction>,
}

struct StreamRedaction {
    mask: Redaction,
    answer: String,
    reasoning: String,
}

impl EventConverter {
    fn convert(&mut self, progress: Progress) -> Vec<String> {
        let mut frames = vec![];
        let stage = (progress.stage, progress.count);
        if self.stage.as_ref() != Some(&stage) {
            frames.push(event("stage", json!({"stage":stage.0,"count":stage.1})));
            self.stage = Some(stage);
        }
        if let Some(mut delta) = progress.reasoning_delta {
            if let Some(redaction) = &mut self.redaction {
                delta = redaction.mask.delta(&mut redaction.reasoning, &delta);
            }
            if !delta.is_empty() || self.redaction.is_none() {
                frames.push(event("reasoning", json!({"delta":delta})));
            }
        }
        // reasoning_block is a cumulative snapshot of reasoning_delta, so it is
        // deliberately ignored to avoid duplicating the reasoning text.
        if let Some(tool) = progress.tool {
            // No result, error chain or host path is forwarded. ProgressEvents
            // has already replaced the parameters with a sanitized summary.
            let mut value = json!({
                "id":tool.call.id,
                "name":tool.call.tool_name.unwrap_or_else(|| {
                    if tool.call.server_name.is_none() { "search".into() } else { "SAG".into() }
                }),
                "finished":tool.finished,
            });
            if !tool.call.query.is_empty() {
                value["summary"] = json!(tool.call.query);
            }
            if let Some(elapsed) = tool.call.elapsed_ms.filter(|_| tool.finished) {
                value["elapsed_ms"] = json!(elapsed);
            }
            if let Some(redaction) = &self.redaction {
                redaction.mask.value(&mut value);
            }
            frames.push(event("tool", value));
        }
        if let Some(mut delta) = progress.delta {
            if let Some(redaction) = &mut self.redaction {
                if progress.replace {
                    redaction.answer.clear();
                }
                delta = redaction.mask.delta(&mut redaction.answer, &delta);
                if delta.is_empty() && !progress.replace {
                    return frames;
                }
            }
            let mut value = json!({"delta":delta});
            if progress.replace {
                value["replace"] = json!(true);
            }
            frames.push(event("answer", value));
        }
        frames
    }

    fn finish(&mut self, frames: &mut std::collections::VecDeque<String>) {
        if let Some(redaction) = self.redaction.take() {
            for (kind, tail) in [("reasoning", redaction.reasoning), ("answer", redaction.answer)] {
                if !tail.is_empty() {
                    frames.push_back(event(kind, json!({"delta":redaction.mask.text(&tail)})));
                }
            }
        }
    }
}

fn event(name: &str, value: Value) -> String {
    format!(
        "event: {name}\ndata: {}\n\n",
        serde_json::to_string(&value).unwrap()
    )
}

fn stream_error(error: ApiError) -> String {
    // Authentication and availability can change after headers have been sent.
    // Streaming runtime failures use 5xx, with a distinct 504 for the deadline.
    let status = if error.status == StatusCode::GATEWAY_TIMEOUT {
        504
    } else if error.status.is_server_error() {
        error.status.as_u16()
    } else {
        503
    };
    event(
        "error",
        json!({"code":error.code,"message":error.message,"status":status}),
    )
}

struct StreamState {
    worker: JoinHandle<Result<Value, ApiError>>,
    progress: mpsc::Receiver<Progress>,
    overflow: CancellationToken,
    answer_too_large: CancellationToken,
    converter: EventConverter,
    pending: std::collections::VecDeque<String>,
    tokens: StreamTokens,
    idle: Instant,
    cancel: CancellationToken,
    _cancel_on_drop: tokio_util::sync::DropGuard,
    terminal: Option<String>,
    finished: bool,
    progress_open: bool,
}

impl StreamState {
    fn abort_reason(&self) -> Option<ApiError> {
        if self.tokens.key.is_cancelled() {
            Some(ApiError::unauthorized())
        } else if self.tokens.api_enabled.is_cancelled() || self.tokens.stop.is_cancelled() {
            Some(ApiError::stopped())
        } else if self.overflow.is_cancelled() {
            Some(backpressure_error())
        } else if self.answer_too_large.is_cancelled() {
            Some(response_too_large())
        } else {
            None
        }
    }

    async fn next(&mut self) -> Option<String> {
        loop {
            if self.finished || self.tokens.disconnected.is_cancelled() {
                return None;
            }
            if let Some(error) = self.abort_reason() {
                self.cancel.cancel();
                self.finished = true;
                return Some(stream_error(error));
            }
            if let Some(frame) = self.pending.pop_front() {
                self.idle = Instant::now() + Duration::from_secs(15);
                return Some(frame);
            }
            if let Some(frame) = self.terminal.take() {
                self.cancel.cancel();
                self.finished = true;
                return Some(frame);
            }
            let outcome = tokio::select! {
                biased;
                result = &mut self.worker => {
                    let result = result.unwrap_or_else(|_| Err(ask_failed()));
                    // On completion, progress precedes the terminal event. An
                    // interrupted worker can still be unwinding and sending.
                    if self.abort_reason().is_none()
                        && !self.tokens.disconnected.is_cancelled()
                        && !self.cancel.is_cancelled()
                    {
                        while let Ok(progress) = self.progress.try_recv() {
                            self.pending.extend(self.converter.convert(progress));
                        }
                    }
                    Some(result)
                },
                progress = self.progress.recv(), if self.progress_open => {
                    match progress {
                        Some(progress) => self.pending.extend(self.converter.convert(progress)),
                        None => self.progress_open = false,
                    }
                    None
                },
                _ = tokio::time::sleep_until(self.idle) => {
                    self.idle = Instant::now() + Duration::from_secs(15);
                    return Some(": ping\n\n".into());
                },
            };
            if let Some(result) = outcome {
                self.terminal = Some(match result {
                    Ok(value) => {
                        self.converter.finish(&mut self.pending);
                        event("done", value)
                    }
                    Err(error) => stream_error(error),
                });
            }
        }
    }
}

fn backpressure_error() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "ask_stream_backpressure",
        "问答事件积压，请重新提问",
    )
}

fn stream_answer(
    service: Arc<Service>,
    mut prepared: Prepared,
    started: Instant,
    deadline: Instant,
    tokens: StreamTokens,
) -> super::HttpResponse {
    let converter = EventConverter {
        redaction: prepared.execution.byok.as_ref().map(|byok| StreamRedaction {
            mask: byok.redaction.clone(), answer: String::new(), reasoning: String::new(),
        }),
        ..EventConverter::default()
    };
    stream_response(deadline, tokens, converter, |events, cancel| {
        prepared.execution.events = Some(events);
        spawn_worker(service, prepared, cancel, started)
    })
}

fn stream_response(
    deadline: Instant,
    tokens: StreamTokens,
    converter: EventConverter,
    spawn: impl FnOnce(ProgressEvents, CancellationToken) -> JoinHandle<Result<Value, ApiError>>,
) -> super::HttpResponse {
    // The response body owns this token independently of handle_http's guard.
    // Dropping the body cancels the native query even on a half-closed socket.
    let cancel = CancellationToken::new();
    let (sender, progress) = mpsc::channel(256);
    let overflow = CancellationToken::new();
    let answer_too_large = CancellationToken::new();
    let worker = spawn(
        ProgressEvents {
            sender,
            overflow: overflow.clone(),
            answer_too_large: answer_too_large.clone(),
            budget: Arc::new(Mutex::new(ProgressBudget {
                answer_bytes: 0,
                reasoning_bytes_left: MAX_REASONING_BYTES,
                stage: None,
            })),
        },
        cancel.clone(),
    );

    // Resolve the deadline independently of body polling. Like the JSON
    // response, a ready worker result wins when the deadline is also ready.
    let worker_cancel = cancel.clone();
    let worker_tokens = tokens.clone();
    let worker_overflow = overflow.clone();
    let worker_answer_too_large = answer_too_large.clone();
    let worker = tokio::spawn(async move {
        let error = tokio::select! {
            biased;
            result = worker => return result.unwrap_or_else(|_| Err(ask_failed())),
            _ = worker_cancel.cancelled() => ApiError::stopped(),
            _ = worker_tokens.disconnected.cancelled() => ApiError::stopped(),
            _ = worker_tokens.key.cancelled() => ApiError::unauthorized(),
            _ = worker_tokens.api_enabled.cancelled() => ApiError::stopped(),
            _ = worker_tokens.stop.cancelled() => ApiError::stopped(),
            _ = worker_overflow.cancelled() => backpressure_error(),
            _ = worker_answer_too_large.cancelled() => response_too_large(),
            _ = tokio::time::sleep_until(deadline) => ask_timeout(),
        };
        worker_cancel.cancel();
        Err(error)
    });
    let state = StreamState {
        worker,
        progress,
        overflow,
        answer_too_large,
        converter,
        pending: Default::default(),
        tokens,
        idle: Instant::now() + Duration::from_secs(15),
        _cancel_on_drop: cancel.clone().drop_guard(),
        cancel,
        terminal: None,
        finished: false,
        progress_open: true,
    };
    let frames = futures_util::stream::unfold(state, |mut state| async move {
        let frame = state.next().await?;
        Some((Ok::<_, Infallible>(Frame::data(Bytes::from(frame))), state))
    });
    hyper::Response::builder()
        .header(
            hyper::header::CONTENT_TYPE,
            "text/event-stream; charset=utf-8",
        )
        .header(hyper::header::CACHE_CONTROL, "no-cache")
        .header("X-Content-Type-Options", "nosniff")
        .body(StreamBody::new(frames).boxed())
        .unwrap()
}

#[cfg(test)]
#[path = "ask_stream_state_tests.rs"]
mod stream_state_tests;

#[cfg(test)]
pub(super) fn stream_fixture(service: Arc<Service>, deadline: Instant) -> super::HttpResponse {
    let input: AskRequest =
        serde_json::from_value(json!({"question":"hello","stream":true})).unwrap();
    let model = service.store.settings().unwrap().answer.model;
    let (query, history) = input.into_query("stream-fixture", &model).unwrap();
    let tool_scope = ToolScope::new(KeyScope::All, &service.store, &[]).unwrap();
    let permit = service.api.ask_slots.clone().try_acquire_owned().unwrap();
    let prepared = Prepared {
        stream: true,
        query,
        execution: ApiExecution {
            history,
            tool_scope,
            events: None,
            mode: None,
            reasoning_effort: None,
            max_output_tokens: None,
            max_tool_calls: None,
            byok: None,
        },
        model,
        permit,
    };
    let tokens = StreamTokens {
        key: CancellationToken::new(),
        api_enabled: CancellationToken::new(),
        stop: CancellationToken::new(),
        disconnected: CancellationToken::new(),
    };
    stream_answer(service, prepared, Instant::now(), deadline, tokens)
}

fn ask_failed() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "ask_failed",
        "SAG 原生问答失败，请检查模型配置",
    )
}

fn response_too_large() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "ask_response_too_large",
        "SAG 回答及引用信息超过响应大小限制",
    )
}

fn add_excerpts<'a>(
    response: &mut Value,
    excerpts: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Result<(), ApiError> {
    let base = serde_json::to_vec(response)
        .map_err(|_| ask_failed())?
        .len();
    let mut remaining = limit.checked_sub(base).ok_or_else(response_too_large)?;
    let citations = response["citations"]
        .as_array_mut()
        .ok_or_else(ask_failed)?;
    const FIELD_BYTES: usize = ",\"excerpt\":".len();
    for (citation, excerpt) in citations.iter_mut().zip(excerpts) {
        let mut allowance = remaining.saturating_sub(FIELD_BYTES + 2);
        let mut end = 0;
        // JSON adds one byte per ASCII escape, or five for a Unicode control escape.
        for (offset, character) in excerpt.char_indices() {
            let bytes = match character {
                '"' | '\\' | '\u{08}' | '\u{0C}' | '\n' | '\r' | '\t' => 2,
                '\u{00}'..='\u{1f}' => 6,
                _ => character.len_utf8(),
            };
            if bytes > allowance {
                break;
            }
            allowance -= bytes;
            end = offset + character.len_utf8();
        }
        if end > 0 {
            citation["excerpt"] = json!(&excerpt[..end]);
            remaining = allowance;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_limit_keeps_citation_numbers_and_counts_json_escaping() {
        let mut response = json!({"answer":"结论 [1]、[2]","citations":[{"n":1},{"n":2}]});
        let encoded = serde_json::to_vec(&response).unwrap().len();
        let cap = encoded + 13 + 13 + 1;
        add_excerpts(&mut response, ["文\"\\\u{01}再长一点", "x"], cap).unwrap();
        assert_eq!(response["citations"][0]["excerpt"], "文\"\\\u{01}");
        assert_eq!(response["citations"][1]["n"], 2);
        assert!(response["citations"][1].get("excerpt").is_none());
        assert!(serde_json::to_vec(&response).unwrap().len() <= cap);
    }

    #[test]
    fn response_limit_rejects_oversize_answer_even_without_excerpts() {
        let mut response = json!({"answer":"答".repeat(20),"citations":[]});
        let error = add_excerpts(&mut response, std::iter::empty(), 30).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_GATEWAY);
        assert_eq!(error.code, "ask_response_too_large");
    }

    #[test]
    fn tool_errors_hide_filesystem_and_ignore_diagnostics() {
        use anyhow::Context;
        let io: Result<()> =
            Err(std::io::Error::other("denied")).context(r"无法列出目录：C:\secret\outside");
        let message = tool_error(&io.unwrap_err());
        assert!(
            !message.contains("secret") && !message.contains("denied"),
            "{message}"
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".gitignore"),
            "ruletextsecret{a,b\nruletextsecret[z-a]\n",
        )
        .unwrap();
        let mut matcher = crate::ignore_rules::matcher(dir.path());
        let rule = crate::ignore_rules::is_ignored(&mut matcher, &dir.path().join("x.md"), false)
            .unwrap_err();
        let message = tool_error(&rule);
        assert!(
            !message.contains("ruletextsecret") && !message.contains("gitignore"),
            "{message}"
        );
        assert_eq!(tool_error(&denied()), "该路径不在 API Key 允许的索引范围内");
    }

    fn call(tool: Option<&str>, query: &str) -> ToolCallRecord {
        ToolCallRecord {
            id: "c".into(),
            answer_offset: None,
            query: query.into(),
            source_count: 0,
            elapsed_ms: None,
            tool_name: tool.map(Into::into),
            server_name: tool.map(|_| "SAG".into()),
            is_error: false,
            denied: false,
            skipped: false,
            result: None,
            error: None,
        }
    }

    fn summary(tool: Option<&str>, arguments: Value) -> Option<String> {
        tool_summary(&call(tool, &arguments.to_string()))
    }

    #[test]
    fn tool_summary_keeps_only_last_path_segment_for_list_and_read() {
        let cases = [
            (r"C:\Users\孙硕\kb\IEA\marker-full", "marker-full"),
            (r"D:\data\IEA\", "IEA"),
            (r"\\?\D:\pf\reports\report.pdf.md", "report.pdf.md"),
            ("/Users/alice/kb/reports", "reports"),
            ("IEA/marker-full", "marker-full"),
            ("//server/share/kb/IEA", "IEA"),
        ];
        for (path, name) in cases {
            assert_eq!(summary(Some("list"), json!({"path":path})).as_deref(), Some(name), "{path}");
            assert_eq!(summary(Some("read"), json!({"path":path})).as_deref(), Some(name), "{path}");
        }
        for root in ["", "/", "C:\\", r"\\?\C:\", ".", "~"] {
            assert_eq!(summary(Some("list"), json!({"path":root})).as_deref(), Some("文件夹"), "{root}");
            assert_eq!(summary(Some("read"), json!({"path":root})), None, "{root}");
        }
        assert_eq!(summary(Some("list"), json!({"pattern":"*.md"})).as_deref(), Some("文件夹"));
        assert_eq!(summary(Some("read"), json!({})), None);
        let long = "名".repeat(300);
        let name = summary(Some("read"), json!({"path":format!("C:/kb/{long}")})).unwrap();
        assert_eq!(name.chars().count(), MAX_NAME_CHARS);
        assert!(name.ends_with('…'));
    }

    #[test]
    fn tool_summary_strips_absolute_paths_from_queries() {
        let windows = summary(
            Some("search"),
            json!({"query":r"电力行业 清洁能源转型 C:\Users\孙硕\My Docs\IEA\report.pdf 对比","path":r"C:\Users\孙硕"}),
        )
        .unwrap();
        assert_eq!(windows, "电力行业 清洁能源转型");
        let unix = summary(Some("grep"), json!({"query":"needle /Users/alice/private/notes.md tail"})).unwrap();
        assert_eq!(unix, "needle");
        let verbatim = summary(Some("grep"), json!({"query":r"x \\?\D:\secret\a.md y file:///E:/kb/b.md"})).unwrap();
        assert_eq!(verbatim, "x");
        assert_eq!(strip_paths(r#"term path="/Users/alice/My Private Files/notes.md" tail"#), "term");
        assert_eq!(strip_paths("term (C:/Users/Alice/My Private Folder/notes.md) tail"), "term");
        assert_eq!(strip_paths("term encoded=%2FUsers%2Falice"), "term");
        assert_eq!(summary(Some("grep"), json!({"pattern":"*.pdf.md"})).as_deref(), Some("*.pdf.md"));
        for text in [&windows, &unix, &verbatim] {
            for leaked in ["C:", "D:", "E:", "Users", "孙硕", "alice", "secret", "private", "My Docs", "\\"] {
                assert!(!text.contains(leaked), "{text} leaked {leaked}");
            }
        }
        // The legacy built-in search records the plain query, not JSON.
        assert_eq!(
            tool_summary(&call(None, "电力行业\n清洁能源 D:\\kb\\x.md")).as_deref(),
            Some("电力行业 清洁能源")
        );
        let long = summary(Some("search"), json!({"query":"检".repeat(400)})).unwrap();
        assert_eq!(long.chars().count(), MAX_SUMMARY_CHARS);
        assert!(long.ends_with('…'));
        assert_eq!(summary(Some("search"), json!({"query":"   "})), None);
    }

    #[test]
    fn read_image_summary_hides_paths_and_uses_figure_number() {
        let vision = |arguments: Value| {
            let mut record = call(Some("read_image"), &arguments.to_string());
            record.server_name = Some("qbkb-vision".into());
            tool_summary(&record)
        };
        assert_eq!(vision(json!({"article":"研究笔记","figure":3})).as_deref(), Some("《研究笔记》Figure 3"));
        assert_eq!(vision(json!({"article":"研究笔记","figure":"Figure 3"})).as_deref(), Some("《研究笔记》Figure 3"));
        assert_eq!(vision(json!({"article":"研究笔记 D:/private title.md","figure":"/secret/3.jpg"})).as_deref(), Some("《研究笔记》"));
        assert_eq!(vision(json!({"article":r"C:\private title.md","figure":3})).as_deref(), Some("Figure 3"));
        assert_eq!(vision(json!({"article":"/secret/article.md","figure":"%2Fsecret"})), None);
        assert!(vision(json!({"article":"名".repeat(220),"figure":"图".repeat(220)})).unwrap().chars().count() <= MAX_SUMMARY_CHARS);
    }

    #[test]
    fn ask_timeout_accepts_420_secs_and_falls_back_on_invalid_values() {
        assert_eq!(parse_timeout(Some("420")), Duration::from_secs(420));
        for configured in [None, Some(""), Some("abc"), Some("0"), Some("3601")] {
            assert_eq!(parse_timeout(configured), Duration::from_secs(120));
        }
    }

    #[test]
    fn ask_timeout_defaults_by_mode_and_honors_environment_override() {
        assert_eq!(timeout(None, Some(AskMode::Deep)), Duration::from_secs(420));
        for mode in [Some(AskMode::Fast), Some(AskMode::Standard), None] {
            assert_eq!(timeout(None, mode), Duration::from_secs(120));
        }
        assert_eq!(timeout(Some("37"), Some(AskMode::Deep)), Duration::from_secs(37));
        assert_eq!(timeout(Some("invalid"), Some(AskMode::Deep)), Duration::from_secs(120));
    }

    #[test]
    fn tool_summary_omits_other_tools_and_unparsed_arguments() {
        let mut external = call(Some("search"), r#"{"query":"external arguments"}"#);
        external.server_name = Some("external".into());
        assert_eq!(tool_summary(&external), None);
        assert_eq!(summary(Some("read"), json!({"path":"C:relative.txt"})), None);
        assert_eq!(summary(Some("read"), json!({"path":"/secret/.."})), None);
        assert_eq!(summary(Some("calculate"), json!({"expression":"C:\\secret"})), None);
        assert_eq!(summary(Some("getTime"), json!({})), None);
        assert_eq!(tool_summary(&call(Some("search"), "not json C:\\secret")), None);
        assert_eq!(tool_summary(&call(Some("read"), "{\"path\":")), None);
        assert_eq!(tool_summary(&call(Some("list"), "garbage")).as_deref(), Some("文件夹"));
    }
}
