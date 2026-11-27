//! Public v1 contract. Existing fields and their meaning are stable; add fields only.
use super::{access::KeyScope, ApiError, Incoming, Request, StatusCode, Store};
use crate::{
    service::Service,
    types::{Candidate, Message},
};
use anyhow::{anyhow, ensure, Result};
use http_body_util::{BodyExt, Limited};
use sag_protocol::Query;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) struct ApiExecution {
    pub(crate) history: Vec<Message>,
    pub(crate) tool_scope: ToolScope,
}

#[derive(Clone)]
pub(crate) struct ToolScope {
    access: KeyScope,
    exact: Option<Arc<ExactScope>>,
}

struct ExactScope {
    files: BTreeMap<PathBuf, Source>,
    selection: Vec<Selection>,
}

struct Source {
    indexed: PathBuf,
    canonical: PathBuf,
}

enum Selection {
    Directory {
        indexed: PathBuf,
        canonical: PathBuf,
    },
    File(PathBuf),
}

impl Selection {
    fn matches(&self, file: &Path, source: &Source) -> bool {
        match self {
            Self::Directory { indexed, canonical } => {
                source.indexed.starts_with(indexed) && source.canonical.starts_with(canonical)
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
    fn new(access: KeyScope, store: &Store, requested: &[String]) -> Result<Self, ApiError> {
        let unrestricted = access.validate(store)?.is_none();
        if unrestricted && requested.is_empty() {
            return Ok(Self {
                access,
                exact: None,
            });
        }
        let paths = if unrestricted {
            store
                .files()
                .map_err(|_| ask_failed())?
                .into_iter()
                .map(|file| file.path)
                .collect()
        } else {
            access.search_scope(store, &[], &[])?.0
        };
        let mut exact = ExactScope {
            files: BTreeMap::new(),
            selection: vec![],
        };
        for path in paths {
            let path = PathBuf::from(path);
            if !path.is_file() || store.indexed_path(&path).ok().as_deref() != Some(&path) {
                continue;
            }
            let source = store
                .conversion_source(&path)
                .map_err(|_| ask_failed())?
                .unwrap_or_else(|| path.clone());
            let Ok(canonical) = store.authorize(&source) else {
                continue;
            };
            exact.files.insert(
                path,
                Source {
                    indexed: source,
                    canonical,
                },
            );
        }
        let selection = requested
            .iter()
            .map(|path| exact.select(&access, store, path))
            .collect::<Result<Vec<_>, _>>()?;
        if !selection.is_empty() {
            exact
                .files
                .retain(|path, source| selection.iter().any(|item| item.matches(path, source)));
            exact.selection = selection;
        }
        access.validate(store)?;
        Ok(Self {
            access,
            exact: Some(Arc::new(exact)),
        })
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
        let expected = exact.files.get(path).ok_or_else(denied)?;
        self.access.validate(store).map_err(|_| denied())?;
        exact.validate_directories(store)?;
        ensure!(
            path.is_file()
                && store
                    .indexed_path(path)
                    .is_ok_and(|current| current == path),
            denied()
        );
        let source = store.conversion_source(path).map_err(|_| denied())?;
        let source = source.as_deref().unwrap_or(path);
        ensure!(
            source == expected.indexed
                && store
                    .authorize(source)
                    .is_ok_and(|path| path == expected.canonical),
            denied()
        );
        self.access
            .check_document(store, source)
            .map_err(|_| denied())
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
    fn into_query(self, id: &str, model: &str) -> Result<(Query, Vec<Message>), ApiError> {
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
            },
            history,
        ))
    }
}

fn timeout() -> Duration {
    Duration::from_secs(
        std::env::var("SAG_ASK_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| (1..=3600).contains(seconds))
            .unwrap_or(120),
    )
}

pub(super) async fn handle(
    request: Request<Incoming>,
    service: Arc<Service>,
    access: KeyScope,
    cancel: CancellationToken,
    started: Instant,
    id: &str,
) -> Result<Value, ApiError> {
    if request.method() == hyper::Method::GET {
        access.validate(&service.store)?;
        return Ok(json!({"sag_version": sag_protocol::BUILD_VERSION}));
    }
    handle_with_timeout(request, service, access, cancel, started, id, timeout()).await
}

async fn handle_with_timeout(
    request: Request<Incoming>,
    service: Arc<Service>,
    access: KeyScope,
    cancel: CancellationToken,
    started: Instant,
    id: &str,
    timeout: Duration,
) -> Result<Value, ApiError> {
    let _cancel_on_drop = cancel.clone().drop_guard();
    let operation = async {
        let content_type = request
            .headers()
            .get(hyper::header::CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.split(';').next());
        if !content_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
        {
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
        let store = service.store.clone();
        let paths = input.scope.clone();
        let permit = service
            .requests
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::stopped())?;
        let (tool_scope, permit) = tokio::task::spawn_blocking(move || {
            Ok::<_, ApiError>((ToolScope::new(access, &store, &paths)?, permit))
        })
        .await
        .map_err(|_| ask_failed())??;
        let settings = service.store.settings().map_err(|_| ask_failed())?;
        let model = settings.answer.model.as_str();
        let (query, history) = input.into_query(id, model)?;
        if model.trim().is_empty()
            || !crate::models::has_secret(&service.data_dir, "answer").map_err(|_| ask_failed())?
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "answer_not_configured",
                "请配置 SAG 问答模型",
            ));
        }
        let execution = ApiExecution {
            history,
            tool_scope,
        };
        let cancel = cancel.clone();
        let model = model.to_owned();
        // The worker retains the permit until cooperative cancellation has unwound RunQuery.
        tokio::spawn(async move {
            let _permit = permit;
            let output = service.run_api_query(query, &execution, cancel.clone()).await.map_err(|_| ask_failed())?;
            if cancel.is_cancelled() {
                return Err(ApiError::stopped());
            }
            execution.tool_scope.access.validate(&service.store)?;
            let message = output.conversation.and_then(|mut c| c.messages.pop()).ok_or_else(ask_failed)?;
            let citations = message.evidence.iter().enumerate().map(|(index, item)| {
                execution.tool_scope.check_citation(&service.store, item).map_err(|_| {
                    ApiError::new(StatusCode::FORBIDDEN, "scope_unavailable", "原文的访问范围已变化")
                })?;
                let mut citation = json!({"n": index + 1, "title": item.title, "path": item.path,
                    "start_line": item.start_line, "end_line": item.end_line, "excerpt": item.content});
                if !item.heading.is_empty() {
                    citation["heading"] = json!(item.heading);
                }
                Ok(citation)
            }).collect::<Result<Vec<_>, ApiError>>()?;
            let mut response = json!({
                "answer": message.answer, "citations": citations, "model": model,
                "elapsed_ms": started.elapsed().as_millis() as u64, "sag_version": sag_protocol::BUILD_VERSION
            });
            if let Some(context) = message.context {
                let mut usage = serde_json::Map::new();
                if let Some(input) = context.input_tokens { usage.insert("prompt_tokens".into(), json!(input)); }
                if let Some(output) = context.output_tokens { usage.insert("completion_tokens".into(), json!(output)); }
                if let Some(total) = context.input_tokens.zip(context.output_tokens).and_then(|(a, b)| a.checked_add(b)) {
                    usage.insert("total_tokens".into(), json!(total));
                }
                if !usage.is_empty() { response["usage"] = Value::Object(usage); }
            }
            Ok(response)
        }).await.map_err(|_| ask_failed())?
    };
    tokio::time::timeout_at(started + timeout, operation)
        .await
        .map_err(|_| ApiError::new(StatusCode::GATEWAY_TIMEOUT, "ask_timeout", "SAG 问答超时"))?
}

fn ask_failed() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "ask_failed",
        "SAG 原生问答失败，请检查模型配置",
    )
}
