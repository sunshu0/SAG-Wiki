use super::ask::{knowledge_tools_available, ApiExecution, AskMode, NO_KNOWLEDGE_TOOLS};
use crate::{
    mcp::ExternalTool,
    models,
    store::Store,
    types::{McpCredentials, McpServer, ModelProfile, Settings},
};
use anyhow::Result;
use std::{collections::BTreeMap, path::Path};

const VISION_ALLOWED_DIRS: &str = "QBKB_VISION_ALLOWED_DIRS";

pub(crate) struct ApiVisionScope(pub(crate) Option<String>);

pub(crate) fn configure_stdio(
    command: &mut tokio::process::Command,
    credentials: &McpCredentials,
    vision_scope: Option<&ApiVisionScope>,
) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.envs(credentials.env.iter().filter(|(name, _)| {
        vision_scope.is_none() || !name.eq_ignore_ascii_case(VISION_ALLOWED_DIRS)
    }));
    if let Some(scope) = vision_scope {
        match &scope.0 {
            Some(paths) => {
                command.env(VISION_ALLOWED_DIRS, paths);
            }
            None => {
                command.env_remove(VISION_ALLOWED_DIRS);
            }
        }
    }
}

// API vision can use two 180-second attempts. The request deadline cancels it
// independently of the model timeout.
pub(crate) fn uses_request_deadline(tool: &ExternalTool) -> bool {
    !tool.builtin && tool.name == "read_image"
}

fn api_mcp_allowlist(raw: &str) -> Vec<(&str, &str)> {
    raw.split(',')
        .filter_map(|entry| {
            let (server, tool) = entry.split_once(':')?;
            let (server, tool) = (server.trim(), tool.trim());
            (!server.is_empty() && !tool.is_empty() && !tool.contains(':'))
                .then_some((server, tool))
        })
        .collect()
}

fn api_mcp_tools(
    server: &McpServer,
    configured: Option<&Vec<String>>,
    allowlist: &[(&str, &str)],
    scoped: bool,
) -> Vec<String> {
    let mut names = allowlist
        .iter()
        .filter(|(id, tool)| {
            (*id == server.id || *id == server.name)
                && configured.is_none_or(|tools| tools.iter().any(|name| name == tool))
                // Scoped vision must use a per-request process with the scope environment.
                && (!scoped || *tool != "read_image" || server.transport == "stdio")
        })
        .map(|(_, tool)| (*tool).to_owned())
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

pub(crate) struct VisionTools {
    pub(crate) servers: Vec<(McpServer, McpCredentials)>,
    pub(crate) selections: BTreeMap<String, Vec<String>>,
    pub(crate) scope: Option<ApiVisionScope>,
}

impl ApiExecution {
    pub(crate) fn vision_tools(
        &self,
        settings: &Settings,
        profile: &ModelProfile,
        data_dir: &Path,
        store: &Store,
    ) -> Result<VisionTools> {
        let mut selections = profile.mcp_tools.clone();
        let mut servers = Vec::new();
        let mut scope = None;
        if !self.tools_disabled() {
            anyhow::ensure!(knowledge_tools_available(profile), NO_KNOWLEDGE_TOOLS);
            let configured = std::env::var("SAG_API_MCP_TOOLS").unwrap_or_default();
            let mut allowlist = api_mcp_allowlist(&configured);
            if self.mode == Some(AskMode::Fast) {
                allowlist.retain(|(_, tool)| *tool != "read_image");
            }
            if !allowlist.is_empty() {
                let paths = self.tool_scope.vision_paths(store)?;
                for server in settings
                    .mcp_servers
                    .iter()
                    .filter(|server| profile.mcp_servers.contains(&server.id))
                {
                    let tools = api_mcp_tools(
                        server,
                        profile.mcp_tools.get(&server.id),
                        &allowlist,
                        paths.is_some(),
                    );
                    if !tools.is_empty() {
                        let credentials = models::mcp_credentials(data_dir, &server.id)?;
                        selections.insert(server.id.clone(), tools);
                        servers.push((server.clone(), credentials));
                    }
                }
                if !servers.is_empty() {
                    scope = Some(ApiVisionScope(
                        paths
                            .map(|paths| serde_json::to_string(&paths))
                            .transpose()?,
                    ));
                }
            }
        }
        Ok(VisionTools {
            servers,
            selections,
            scope,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::mcp::{tests::local_server, McpSession};
    #[cfg(windows)]
    use serde_json::json;
    #[cfg(windows)]
    use tokio_util::sync::CancellationToken;

    #[cfg(windows)]
    #[tokio::test]
    async fn stdio_mcp_runs_without_a_visible_console_window() {
        let mut server = local_server();
        server.args.splice(
            ..0,
            [
                "-c".into(),
                r#"
import ctypes
from ctypes import wintypes
import runpy
import sys

get_console_window = ctypes.windll.kernel32.GetConsoleWindow
get_console_window.restype = wintypes.HWND
window = get_console_window()
if window and ctypes.windll.user32.IsWindowVisible(wintypes.HWND(window)):
    sys.exit("stdio MCP child has a visible console window")
runpy.run_path(sys.argv[1], run_name="__main__")
"#
                .into(),
            ],
        );
        let token = CancellationToken::new();
        let session = McpSession::open(
            vec![(server, McpCredentials::default())],
            &reqwest::Client::new(),
            5,
            &token,
            &Default::default(),
        )
        .await
        .unwrap();
        let result = session
            .call("mcp_0_0", json!({"text": "hello"}), &token)
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "hello");
    }
    #[test]
    fn request_scope_replaces_credential_value_and_preserves_empty_json() {
        let mut credentials = McpCredentials::default();
        credentials
            .env
            .insert(VISION_ALLOWED_DIRS.into(), "configured".into());
        credentials.env.insert(
            VISION_ALLOWED_DIRS.to_ascii_lowercase(),
            "case variant".into(),
        );
        for (scope, expected) in [
            (None, Some("configured")),
            (Some(ApiVisionScope(None)), None),
            (Some(ApiVisionScope(Some("[]".into()))), Some("[]")),
        ] {
            let mut command = tokio::process::Command::new("mock");
            // Windows treats env keys case-insensitively. Desktop still honors its credentials.
            if scope.is_none() {
                credentials
                    .env
                    .remove(&VISION_ALLOWED_DIRS.to_ascii_lowercase());
            } else {
                credentials.env.insert(
                    VISION_ALLOWED_DIRS.to_ascii_lowercase(),
                    "case variant".into(),
                );
            }
            configure_stdio(&mut command, &credentials, scope.as_ref());
            let entries: Vec<_> = command
                .as_std()
                .get_envs()
                .filter(|(key, _)| {
                    key.to_string_lossy()
                        .eq_ignore_ascii_case(VISION_ALLOWED_DIRS)
                })
                .map(|(_, value)| value.and_then(|value| value.to_str()))
                .collect();
            assert_eq!(entries, [expected]);
        }
    }
}
