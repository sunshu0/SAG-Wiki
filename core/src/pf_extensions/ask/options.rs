use super::{ApiError, StatusCode};
use crate::{
    models,
    types::{ModelConfig, ReasoningEffort, Settings},
};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    ops::RangeInclusive,
    sync::Arc,
};

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AskMode {
    Fast,
    Standard,
    Deep,
}

impl AskMode {
    pub(crate) fn tool_limit(self, configured: usize) -> usize {
        match self {
            Self::Fast => 4,
            Self::Standard => configured,
            Self::Deep => 20,
        }
    }

    pub(crate) fn reasoning(self, config: &ModelConfig) -> Option<ReasoningEffort> {
        use ReasoningEffort::*;
        let preferred: &[_] = match self {
            Self::Fast => &[None, Low],
            Self::Standard => return config.reasoning_effort,
            Self::Deep => &[High, Max],
        };
        let levels = models::reasoning_efforts(config);
        preferred
            .iter()
            .copied()
            .find(|level| levels.contains(level))
            .or(config.reasoning_effort.filter(|_| self == Self::Deep))
    }
}

pub(super) fn bad_option(message: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "bad_request", message)
}

pub(super) fn parse_limit(
    value: Option<Value>,
    bounds: RangeInclusive<usize>,
    message: &str,
) -> Result<Option<usize>, ApiError> {
    value.map(|value| {
        serde_json::from_value::<usize>(value)
            .ok()
            .filter(|limit| bounds.contains(limit))
            .ok_or_else(|| bad_option(message))
    }).transpose()
}

pub(super) fn byok_enabled() -> bool {
    std::env::var("SAG_API_ALLOW_BYOK").is_ok_and(|value| {
        let value = value.trim();
        value == "1" || value.eq_ignore_ascii_case("true")
    })
}

pub(super) fn model_metadata(settings: &Settings) -> Vec<Value> {
    let default = &settings.answer.model;
    std::iter::once(default)
        .chain(settings.model_profiles.keys().filter(|id| *id != default))
        .filter(|id| !id.trim().is_empty())
        .map(|id| {
            let mut config = settings.answer.clone();
            config.model.clone_from(id);
            let levels = models::reasoning_efforts(&config);
            json!({
                "id": id,
                "supports_reasoning_effort": !levels.is_empty(),
                "reasoning_efforts": levels,
                "default_reasoning_effort": settings.model_profiles.get(id).and_then(|p| p.reasoning_effort),
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderOverride {
    protocol: String,
    base_url: String,
    api_key: String,
    pub(super) model: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProviderProtocol {
    #[serde(alias = "openai")]
    OpenaiCompatible,
    Anthropic,
    Gemini,
}

impl ProviderProtocol {
    fn normalize_base(self, url: &mut Url) {
        // SAG's answer agent speaks OpenAI Chat Completions or Responses.
        // Use the OpenAI-compatible endpoint offered by each provider.
        match (self, url.path().trim_end_matches('/')) {
            (Self::Anthropic, "") => url.set_path("/v1"),
            (Self::Gemini, "") => url.set_path("/v1beta/openai"),
            (Self::Gemini, "/v1beta") => url.set_path("/v1beta/openai"),
            _ => {}
        }
    }
}

pub(crate) struct Byok {
    pub(crate) config: ModelConfig,
    pub(crate) client: Client,
    pub(crate) api_key: String,
    pub(super) redaction: Redaction,
}

impl ProviderOverride {
    pub(super) async fn prepare(self) -> Result<Byok, ApiError> {
        let protocol: ProviderProtocol = serde_json::from_value(json!(self.protocol))
            .map_err(|_| bad_option("provider_override.protocol 不受支持"))?;
        if self.api_key.trim().is_empty()
            || self.api_key.chars().count() > 512
            || reqwest::header::HeaderValue::from_str(&self.api_key).is_err()
        {
            return Err(bad_option(
                "provider_override.api_key 需为 1–512 个字符且可用作 HTTP 密钥",
            ));
        }
        if self.model.trim().is_empty() || self.model.chars().count() > 200 {
            return Err(bad_option("provider_override.model 需为 1–200 个字符"));
        }
        let mut url = Url::parse(&self.base_url).map_err(|_| invalid_url())?;
        let local = std::env::var("SAG_API_BYOK_ALLOW_INSECURE_LOCAL").as_deref() == Ok("1");
        let client = direct_client(&url, local).await?;
        let parsed_url = url.to_string();
        protocol.normalize_base(&mut url);
        let config = ModelConfig {
            url: url.into(),
            model: self.model,
            models: vec![],
            ..ModelConfig::default()
        };
        let redaction = Redaction::new(vec![
            self.api_key.clone(),
            self.base_url,
            parsed_url,
            config.url.clone(),
            models::endpoint(&config, false),
        ]);
        Ok(Byok {
            config,
            client,
            api_key: self.api_key,
            redaction,
        })
    }
}

impl Byok {
    pub(crate) fn redact(&self, text: &str) -> String {
        self.redaction.text(text).into_owned()
    }
}

fn invalid_url() -> ApiError {
    bad_option("provider_override.base_url 必须指向允许访问的 HTTPS 地址")
}

async fn direct_client(url: &Url, allow_local: bool) -> Result<Client, ApiError> {
    let host = url.host_str().ok_or_else(invalid_url)?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(invalid_url());
    }
    let local = allow_local && url.scheme() == "http" && matches!(host, "localhost" | "127.0.0.1");
    if url.scheme() != "https" && !local {
        return Err(invalid_url());
    }
    // Redirects and proxies could bypass the checked peer. Pin the complete
    // vetted DNS result, retaining the host name for TLS verification.
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(RejectDns));
    let port = url.port_or_known_default().ok_or_else(invalid_url)?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if !local && !public_ip(ip) {
            return Err(invalid_url());
        }
    } else {
        if local {
            builder = builder.resolve(host, SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        } else {
            let name_without_dot = host.trim_end_matches('.');
            if name_without_dot == "localhost" || name_without_dot.ends_with(".localhost") {
                return Err(invalid_url());
            }
            let addresses = tokio::net::lookup_host((host, port))
                .await
                .map_err(|_| invalid_url())?
                .collect::<Vec<_>>();
            if addresses.is_empty() || addresses.iter().any(|address| !public_ip(address.ip())) {
                return Err(invalid_url());
            }
            builder = builder.resolve_to_addrs(host, &addresses);
        }
    }
    builder.build().map_err(|_| super::ask_failed())
}

struct RejectDns;

impl reqwest::dns::Resolve for RejectDns {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            Err(std::io::Error::other("provider host was not resolved during validation").into())
        })
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            !ip.is_loopback()
                && !ip.is_private()
                && !ip.is_link_local()
                && first != 0
                && first < 224
                && !(first == 100 && (64..=127).contains(&second))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return public_ip(v4.into());
            }
            let [first, second, ..] = ip.segments();
            // Exclude non-global unicast and transition ranges with embedded IPv4 peers.
            first & 0xe000 == 0x2000 && first != 0x2002 && (first, second) != (0x2001, 0)
        }
    }
}

#[derive(Clone)]
pub(super) struct Redaction(Vec<String>);

impl Redaction {
    fn new(mut secrets: Vec<String>) -> Self {
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Self(secrets)
    }

    pub(super) fn text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.0.iter().any(|secret| text.contains(secret)) {
            Cow::Owned(self.consume(text, false).0)
        } else {
            Cow::Borrowed(text)
        }
    }

    pub(super) fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if let Cow::Owned(masked) = self.text(text) {
                    *text = masked;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(fields) => fields.values_mut().for_each(|value| self.value(value)),
            _ => {}
        }
    }

    pub(super) fn delta(&self, pending: &mut String, delta: &str) -> String {
        pending.push_str(delta);
        let (safe, consumed) = self.consume(pending, true);
        pending.drain(..consumed);
        safe
    }

    fn consume(&self, text: &str, keep_prefix: bool) -> (String, usize) {
        let mut output = String::new();
        let mut offset = 0;
        while let Some(character) = text[offset..].chars().next() {
            let rest = &text[offset..];
            if keep_prefix
                && self
                    .0
                    .iter()
                    .any(|secret| secret.len() > rest.len() && secret.starts_with(rest))
            {
                break;
            }
            if let Some(secret) = self
                .0
                .iter()
                .find(|secret| rest.starts_with(secret.as_str()))
            {
                output.push_str("***");
                offset += secret.len();
            } else {
                output.push(character);
                offset += character.len_utf8();
            }
        }
        (output, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_reuse_the_models_supported_reasoning_levels() {
        let mut config = ModelConfig::default();
        config.reasoning_effort = Some(ReasoningEffort::Medium);
        assert_eq!(
            AskMode::Fast.reasoning(&config),
            Some(ReasoningEffort::None)
        );
        assert_eq!(
            AskMode::Standard.reasoning(&config),
            Some(ReasoningEffort::Medium)
        );
        assert_eq!(
            AskMode::Deep.reasoning(&config),
            Some(ReasoningEffort::High)
        );

        config.model = "uncatalogued".into();
        config.reasoning_effort = None;
        assert!(AskMode::Fast.reasoning(&config).is_none());
        assert!(AskMode::Deep.reasoning(&config).is_none());
    }
}
