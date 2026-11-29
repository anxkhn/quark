use anyhow::{Context, Result, bail};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const COPILOT_HEADERS: [(&str, &str); 5] = [
    ("User-Agent", "GitHubCopilotChat/0.35.0"),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
    ("X-GitHub-Api-Version", "2026-06-01"),
];
const COPILOT_API: &str = "https://api.individual.githubcopilot.com";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextMode {
    Short,
    Long,
}

impl ContextMode {
    pub fn from_str(s: &str) -> Self {
        if s.eq_ignore_ascii_case("long") { Self::Long } else { Self::Short }
    }
}

/// One pricing tier from `billing.token_prices` in Copilot's `/models`. Prices are AIC per
/// `batch_size` tokens, and 100 AIC is $1.00.
#[derive(Clone, Debug)]
pub struct ContextTier {
    pub context_max: usize,
    pub input_aic: f64,
    pub output_aic: f64,
}

#[derive(Clone, Debug)]
pub struct ModelInfo {
    pub id: String,
    pub batch_size: f64,
    pub default_tier: ContextTier,
    pub long_tier: Option<ContextTier>,
    pub supported_efforts: Vec<String>,
}

impl ModelInfo {
    pub fn active_tier(&self, mode: ContextMode) -> &ContextTier {
        match (mode, &self.long_tier) {
            (ContextMode::Long, Some(long)) => long,
            _ => &self.default_tier,
        }
    }

    pub fn active_context_window(&self, mode: ContextMode) -> usize {
        self.active_tier(mode).context_max.max(1)
    }

    pub fn cost_aic(&self, input_tokens: u64, output_tokens: u64, mode: ContextMode) -> f64 {
        let tier = self.active_tier(mode);
        (input_tokens as f64 * tier.input_aic + output_tokens as f64 * tier.output_aic)
            / self.batch_size.max(1.0)
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedAuth {
    pub provider: String,
    pub api_key: String,
    pub base_url: String,
    pub is_copilot: bool,
}

impl ResolvedAuth {
    fn new(provider: &str, key: &str, url: &str, is_copilot: bool) -> Self {
        Self { provider: provider.into(), api_key: key.into(), base_url: url.into(), is_copilot }
    }

    /// Adds the bearer token and, for Copilot, the editor headers it expects.
    pub fn authorize(&self, req: RequestBuilder) -> RequestBuilder {
        let req = req.bearer_auth(&self.api_key);
        if !self.is_copilot {
            return req;
        }
        COPILOT_HEADERS.iter().fold(req, |req, (k, v)| req.header(*k, *v))
    }
}

#[derive(Clone, Deserialize)]
struct StoredOAuth {
    refresh: Option<String>,
    access: Option<String>,
    expires: Option<u64>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub fn pi_agent_dir() -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR").map_or_else(|| home().join(".pi/agent"), PathBuf::from)
}

/// A Copilot token names its API host as `proxy-ep=proxy.<host>`; requests go to `api.<host>`.
pub fn base_url_from_copilot_token(token: &str) -> Option<String> {
    let ep = token.split(';').find_map(|part| part.strip_prefix("proxy-ep="))?;
    let host = ep.strip_prefix("proxy.").map_or(ep.to_string(), |rest| format!("api.{rest}"));
    Some(format!("https://{host}"))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn load_stored_entry(path: &Path) -> Option<StoredOAuth> {
    read_json::<HashMap<String, StoredOAuth>>(path)?.remove("github-copilot")
}

fn save_pi_auth(refresh: &str, access: &str, expires_ms: u64) -> Result<()> {
    let path = pi_agent_dir().join("auth.json");
    std::fs::create_dir_all(pi_agent_dir())?;
    let mut root: serde_json::Map<String, Value> = read_json(&path).unwrap_or_default();
    root.insert(
        "github-copilot".into(),
        json!({ "type": "oauth", "refresh": refresh, "access": access, "expires": expires_ms }),
    );
    std::fs::write(&path, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

pub async fn resolve_auth(client: &Client, provider: Option<&str>) -> Result<ResolvedAuth> {
    if provider.is_none_or(|p| p == "github-copilot") {
        let stored = load_stored_entry(&pi_agent_dir().join("auth.json"))
            .or_else(|| load_stored_entry(&home().join(".local/share/opencode/auth.json")));
        if let Some(entry) = stored {
            if let Some(access) = entry.access.as_deref()
                && entry.expires.unwrap_or(0) > now_ms() + 60_000
                && let Some(base) = base_url_from_copilot_token(access)
            {
                return Ok(ResolvedAuth::new("github-copilot", access, &base, true));
            }
            if let Some(github_token) = entry.refresh.or(entry.access) {
                return exchange_token(client, &github_token, true).await;
            }
        }
        if let Some(token) = std::env::var("COPILOT_GITHUB_TOKEN").ok().filter(|t| !t.is_empty()) {
            return exchange_token(client, &token, false).await;
        }
    }
    let openai_base =
        std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into());
    for (var, provider, base) in [
        ("OPENAI_API_KEY", "openai", openai_base.as_str()),
        ("OPENROUTER_API_KEY", "openrouter", "https://openrouter.ai/api/v1"),
    ] {
        if let Some(key) = std::env::var(var).ok().filter(|k| !k.is_empty()) {
            return Ok(ResolvedAuth::new(provider, &key, base, false));
        }
    }
    bail!(
        "No credentials found. Sign in through pi or OpenCode, \
        or set OPENAI_API_KEY or OPENROUTER_API_KEY."
    )
}

/// Trades a GitHub token for a short-lived Copilot token. Some OAuth tokens work directly, so a
/// failed exchange falls back to using the GitHub token as is.
async fn exchange_token(client: &Client, github_token: &str, save: bool) -> Result<ResolvedAuth> {
    let direct =
        ResolvedAuth::new("github-copilot", github_token, "https://api.githubcopilot.com", true);
    let req = direct.authorize(client.get("https://api.github.com/copilot_internal/v2/token"));
    let resp = req.send().await.context("failed to reach the GitHub token endpoint")?;
    let body: Value = resp.json().await.unwrap_or_default();
    let Some(token) = body["token"].as_str() else { return Ok(direct) };
    if save {
        let expires_ms = body["expires_at"].as_u64().unwrap_or(0).saturating_mul(1000);
        save_pi_auth(github_token, token, expires_ms.saturating_sub(300_000)).ok();
    }
    let base = base_url_from_copilot_token(token).unwrap_or_else(|| COPILOT_API.into());
    Ok(ResolvedAuth::new("github-copilot", token, &base, true))
}

fn parse_tier(obj: &Value, fallback_ctx: usize) -> ContextTier {
    ContextTier {
        context_max: obj["context_max"].as_u64().map_or(fallback_ctx, |v| v as usize),
        input_aic: obj["input_price"].as_f64().unwrap_or(0.0),
        output_aic: obj["output_price"].as_f64().unwrap_or(0.0),
    }
}

fn parse_model(item: &Value, is_copilot: bool) -> Option<ModelInfo> {
    let caps = &item["capabilities"];
    let hidden = caps["supports"]["tool_calls"] == false
        || (is_copilot && item["model_picker_enabled"] == false)
        || item["policy"]["state"] == "disabled";
    if hidden {
        return None;
    }
    let limits = &caps["limits"];
    let max_prompt =
        limits["max_prompt_tokens"].as_u64().or(limits["max_context_window_tokens"].as_u64());
    let max_prompt = max_prompt.unwrap_or(128_000) as usize;
    let prices = &item["billing"]["token_prices"];
    let long = &prices["long_context"];
    let efforts = caps["supports"]["reasoning_effort"].as_array().into_iter().flatten();
    Some(ModelInfo {
        id: item["id"].as_str()?.to_string(),
        batch_size: prices["batch_size"].as_f64().unwrap_or(1_000_000.0),
        default_tier: parse_tier(&prices["default"], max_prompt.min(200_000)),
        long_tier: long.is_object().then(|| parse_tier(long, max_prompt)),
        supported_efforts: efforts.filter_map(|v| v.as_str().map(String::from)).collect(),
    })
}

pub async fn fetch_models(client: &Client, auth: &ResolvedAuth) -> Vec<ModelInfo> {
    let url = format!("{}/models", auth.base_url.trim_end_matches('/'));
    let Ok(resp) = auth.authorize(client.get(url)).send().await else {
        return Vec::new();
    };
    let json: Value = resp.json().await.unwrap_or_default();
    let data = json["data"].as_array().into_iter().flatten();
    let mut models: Vec<_> = data.filter_map(|m| parse_model(m, auth.is_copilot)).collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models
}

/// Copilot wants to know whether the user or the agent started a request.
pub fn copilot_dynamic_headers(last_role: &str) -> [(&'static str, &'static str); 2] {
    let initiator = if last_role == "user" { "user" } else { "agent" };
    [("X-Initiator", initiator), ("Openai-Intent", "conversation-edits")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proxy_ep_into_api_url() {
        let token = "tid=abc;exp=1799999999;proxy-ep=proxy.individual.githubcopilot.com;st=dotcom";
        assert_eq!(
            base_url_from_copilot_token(token).as_deref(),
            Some("https://api.individual.githubcopilot.com")
        );
    }

    #[test]
    fn infers_copilot_initiator_like_pi() {
        assert_eq!(copilot_dynamic_headers("user")[0], ("X-Initiator", "user"));
        assert_eq!(copilot_dynamic_headers("tool")[0], ("X-Initiator", "agent"));
    }

    #[test]
    fn reads_tiers_and_prices_from_the_model_list() {
        let item = json!({
            "id": "claude-haiku-5.5",
            "capabilities": {
                "limits": { "max_prompt_tokens": 936000 },
                "supports": { "reasoning_effort": ["low", "high"] }
            },
            "billing": { "token_prices": {
                "batch_size": 1000000,
                "default": { "context_max": 100000, "input_price": 10, "output_price": 50 },
                "long_context": { "context_max": 936000, "input_price": 50, "output_price": 250 }
            } }
        });
        let model = parse_model(&item, true).unwrap();
        assert_eq!(model.active_context_window(ContextMode::Short), 100_000);
        assert_eq!(model.active_context_window(ContextMode::Long), 936_000);
        assert_eq!(model.supported_efforts, ["low", "high"]);
        // 1M in + 1M out: 60 AIC ($0.60) short, 300 AIC ($3.00) long.
        assert!((model.cost_aic(1_000_000, 1_000_000, ContextMode::Short) - 60.0).abs() < 1e-6);
        assert!((model.cost_aic(1_000_000, 1_000_000, ContextMode::Long) - 300.0).abs() < 1e-6);
        assert!(parse_model(&json!({ "id": "x", "model_picker_enabled": false }), true).is_none());
    }
}
