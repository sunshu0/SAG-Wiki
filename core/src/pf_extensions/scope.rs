use super::ask::ask_failed;
use crate::{
    http_api::{ApiError, KeyScope},
    sag_mcp::SagTools,
    store::Store,
    text,
    types::Candidate,
};
use anyhow::{anyhow, bail, ensure, Context as _, Result};
use hyper::StatusCode;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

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
    pub(super) fn access(&self) -> &KeyScope {
        &self.access
    }

    pub(super) fn validate(&self, store: &Store) -> Result<(), ApiError> {
        self.access.validate(store).map(|_| ())
    }

    pub(crate) fn new(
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
            exact
                .roots
                .iter()
                .map(|root| store.authorize(root))
                .collect::<Result<Vec<_>>>()?
        } else {
            exact
                .selection
                .iter()
                .map(|item| match item {
                    Selection::Directory { canonical, .. } => Ok(canonical.clone()),
                    Selection::File(path) => {
                        let indexed = exact.display.get(path).unwrap_or(path);
                        self.check_member(exact, store, indexed)?;
                        store.authorize(path)
                    }
                })
                .collect::<Result<Vec<_>>>()?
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

    pub(super) fn check_citation(&self, store: &Store, candidate: &Candidate) -> Result<()> {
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

impl SagTools {
    fn with_api_scope<T>(&self, check: impl FnOnce(&ToolScope) -> Result<T>) -> Result<Option<T>> {
        self.api_scope.as_ref().map(check).transpose()
    }
    pub(crate) fn api_files(&self, requested: Option<&str>) -> Result<Option<Vec<String>>> {
        Ok(self
            .with_api_scope(|scope| scope.files(&self.store, requested))?
            .flatten())
    }
    pub(crate) fn walk_roots(&self, requested: Option<&str>) -> Result<Vec<PathBuf>> {
        match self
            .with_api_scope(|scope| scope.walk_roots(&self.store, requested))?
            .flatten()
        {
            Some(paths) => Ok(paths),
            None => self.selected_paths(requested),
        }
    }
    pub(crate) fn guard_file(&self, path: &Path) -> Result<()> {
        self.with_api_scope(|scope| scope.check_file(&self.store, path))?;
        Ok(())
    }
    // API scopes never walk the filesystem; see ToolScope::walk_entries.
    pub(crate) fn visit_api(
        &self,
        paths: &[PathBuf],
        recursive: bool,
        mut visit: impl FnMut(&Path, &Path, fs::Metadata) -> Result<bool>,
    ) -> Result<()> {
        let excluded = self.store.excluded_directories()?;
        let filter = WalkFilter {
            show_hidden: self.settings.show_hidden,
            excluded_names: &self.settings.excluded,
            excluded_directories: &excluded,
        };
        let scope = self.api_scope.as_ref().context("缺少 API 范围")?;
        let cancelled = || self.cancel.is_cancelled();
        let Some(entries) =
            scope.walk_entries(&self.store, paths, recursive, &filter, &cancelled)?
        else {
            // Unrestricted Keys without a scope see the whole library natively.
            let mut native = self.clone();
            native.api_scope = None;
            return native.visit(paths.to_vec(), recursive, visit);
        };
        // Authorization of an entry happens where it is returned or read (guard_entry),
        // so pattern, offset and page length filter first.
        for entry in entries {
            if self.cancel.is_cancelled() {
                bail!("已停止")
            }
            // The entry must still have the type it had in the exact set: a synthesized
            // directory replaced by a file (or a link) is skipped, never listed or read.
            let Ok(metadata) = fs::symlink_metadata(&entry.path) else {
                continue;
            };
            let expected = if entry.read.is_some() {
                metadata.is_file()
            } else {
                metadata.is_dir()
            };
            if !expected || metadata.file_type().is_symlink() {
                continue;
            }
            if !visit(&entry.path, &entry.base, metadata)? {
                return Ok(());
            }
        }
        Ok(())
    }
    pub(crate) fn scoped_grep_path(&self, path: &Path) -> Result<Option<PathBuf>> {
        let read = self
            .api_scope
            .as_ref()
            .map_or_else(|| Some(path.to_owned()), |scope| scope.read_path(path));
        let Some(read) = read.filter(|path| text::is_supported(path)) else {
            return Ok(None);
        };
        self.guard_entry(path, false)?;
        Ok(Some(read))
    }

    pub(crate) async fn scoped_search_files(
        &self,
        requested: Option<&str>,
    ) -> Result<Option<Vec<String>>> {
        if self.api_scope.is_none() {
            return Ok(None);
        }
        let tools = self.clone();
        let requested = requested.map(str::to_owned);
        tokio::task::spawn_blocking(move || tools.api_files(requested.as_deref())).await?
    }

    pub(crate) fn guard_entry(&self, path: &Path, directory: bool) -> Result<()> {
        self.with_api_scope(|scope| scope.check_entry(&self.store, path, directory))?;
        Ok(())
    }
    // The native Windows walk reads directory sizes from the listing, which are 0;
    // a direct metadata query reports allocation sizes instead.
    pub(crate) fn listed_size(&self, metadata: &fs::Metadata, size: u64) -> u64 {
        if cfg!(windows) && self.api_scope.is_some() && metadata.is_dir() {
            0
        } else {
            size
        }
    }

    pub(crate) fn scoped_read(&self, requested: &str) -> Result<Option<PathBuf>> {
        let Some(files) = self.api_files(Some(requested))? else {
            return Ok(None);
        };
        ensure!(!Path::new(requested).is_dir(), "read 需要文件路径");
        Ok(Some(PathBuf::from(
            files.into_iter().next().context("找不到可读文件")?,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
