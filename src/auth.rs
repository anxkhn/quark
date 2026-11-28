use anyhow::{Context, Result, anyhow};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[allow(dead_code)]
pub const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";

pub const COPILOT_HEADERS: [(&str, &str); 5] = [
    ("User-Agent", "GitHubCopilotChat/0.35.0"),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
    ("X-GitHub-Api-Version", "2026-06-01"),
];

/// 100 AIC (AI Credits) = $1.00 USD.
pub const AIC_PER_USD: f64 = 100.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextMode {
    Short,
    Long,
}

impl ContextMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Short => "Short",
            Self::Long => "Long",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "long" | "extended" | "1m" => Self::Long,
            _ => Self::Short,
        }
    }
}

/// Token pricing tier from GitHub Copilot `/models` (`billing.token_prices.{default,long_context}`).
/// Prices are in AIC per `batch_size` (typically 1,000,000 tokens), where 100 AIC = $1.00.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContextTier {
    pub context_max: usize,
    pub input_aic: f64,
    pub output_aic: f64,
    pub cache_aic: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub context_window: usize,
    pub reasoning: bool,
    pub batch_size: f64,
    pub default_tier: ContextTier,
    pub long_tier: Option<ContextTier>,
    pub supported_efforts: Vec<String>,
}

impl ModelInfo {
    pub fn has_long_context(&self) -> bool {
        self.long_tier.is_some()
    }

    pub fn active_tier(&self, mode: ContextMode) -> &ContextTier {
        match mode {
            ContextMode::Long => self.long_tier.as_ref().unwrap_or(&self.default_tier),
            ContextMode::Short => &self.default_tier,
        }
    }

    pub fn active_context_window(&self, mode: ContextMode) -> usize {
        self.active_tier(mode).context_max.max(1)
    }

    /// Exact AI Credit (AIC) cost for `(input_tokens, output_tokens)` under `mode`.
    pub fn cost_aic(&self, input_tokens: u64, output_tokens: u64, mode: ContextMode) -> f64 {
        let tier = self.active_tier(mode);
        let batch = self.batch_size.max(1.0);
        (input_tokens as f64 * tier.input_aic + output_tokens as f64 * tier.output_aic) / batch
    }

    /// Exact USD cost (`100 AIC = $1.00`).
    pub fn cost_usd(&self, input_tokens: u64, output_tokens: u64, mode: ContextMode) -> f64 {
        self.cost_aic(input_tokens, output_tokens, mode) / AIC_PER_USD
    }

    pub fn format_tier_rate(&self, mode: ContextMode) -> String {
        let tier = self.active_tier(mode);
        if tier.input_aic == 0.0 && tier.output_aic == 0.0 {
            return "included".into();
        }
        format!(
            "{}/{} AIC (${:.2}/${:.2})",
            fmt_aic(tier.input_aic),
            fmt_aic(tier.output_aic),
            tier.input_aic / AIC_PER_USD,
            tier.output_aic / AIC_PER_USD,
        )
    }

    pub fn long_price_ratio(&self) -> Option<f64> {
        let lt = self.long_tier.as_ref()?;
        if self.default_tier.input_aic <= 0.0 {
            return None;
        }
        let ratio = lt.input_aic / self.default_tier.input_aic;
        if (ratio - 1.0).abs() > 0.05 { Some(ratio) } else { None }
    }
}

pub fn fmt_aic(v: f64) -> String {
    if (v - v.round()).abs() < 0.005 {
        format!("{}", v.round() as i64)
    } else if v < 1.0 {
        format!("{v:.3}")
    } else {
        format!("{v:.2}")
    }
}

pub fn fmt_context_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        let m = tokens as f64 / 1_000_000.0;
        if (m - m.round()).abs() < 0.01 {
            format!("{}M", m.round() as usize)
        } else {
            format!("{m:.2}M")
        }
    } else {
        format!("{}k", tokens / 1000)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedAuth {
    pub provider: String,
    pub api_key: String,
    pub base_url: String,
    pub is_copilot: bool,
    pub source: String,
    pub expires_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredOAuth {
    #[serde(rename = "type")]
    kind: Option<String>,
    refresh: Option<String>,
    access: Option<String>,
    expires: Option<u64>,
    key: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn pi_agent_dir() -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            home.join(".pi").join("agent")
        })
}

pub fn base_url_from_copilot_token(token: &str) -> Option<String> {
    let ep = token
        .split(';')
        .find_map(|part| part.strip_prefix("proxy-ep="))?;
    let host = ep
        .strip_prefix("proxy.")
        .map(|rest| format!("api.{rest}"))
        .unwrap_or_else(|| ep.to_string());
    Some(format!("https://{host}"))
}

fn load_stored_entry(path: &PathBuf, provider: &str) -> Option<StoredOAuth> {
    let raw = std::fs::read_to_string(path).ok()?;
    let map: HashMap<String, StoredOAuth> = serde_json::from_str(&raw).ok()?;
    map.get(provider).cloned()
}

pub fn save_pi_auth(provider: &str, refresh: &str, access: &str, expires_ms: u64) -> Result<()> {
    let dir = pi_agent_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("auth.json");
    let mut root: serde_json::Map<String, Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    root.insert(
        provider.to_string(),
        serde_json::json!({
            "type": "oauth",
            "refresh": refresh,
            "access": access,
            "expires": expires_ms,
        }),
    );
    std::fs::write(&path, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

pub async fn resolve_auth(client: &Client, preferred_provider: Option<&str>) -> Result<ResolvedAuth> {
    let pi_auth = pi_agent_dir().join("auth.json");
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let opencode_auth = home.join(".local/share/opencode/auth.json");

    let want_copilot = preferred_provider.is_none() || preferred_provider == Some("github-copilot");

    if want_copilot {
        let candidate = load_stored_entry(&pi_auth, "github-copilot")
            .map(|e| (e, "~/.pi/agent/auth.json".to_string()))
            .or_else(|| {
                load_stored_entry(&opencode_auth, "github-copilot")
                    .map(|e| (e, "~/.local/share/opencode/auth.json".to_string()))
            });

        if let Some((entry, source)) = candidate {
            let now = now_ms();
            if let Some(access) = entry.access.as_deref()
                && access.contains("proxy-ep=")
                && entry.expires.unwrap_or(0) > now + 60_000
            {
                let base_url = base_url_from_copilot_token(access)
                    .unwrap_or_else(|| "https://api.individual.githubcopilot.com".into());
                return Ok(ResolvedAuth {
                    provider: "github-copilot".into(),
                    api_key: access.to_string(),
                    base_url,
                    is_copilot: true,
                    source,
                    expires_ms: entry.expires.unwrap_or(0),
                });
            }

            if let Some(github_token) = entry.refresh.or(entry.access) {
                let exchanged = exchange_copilot_token(client, &github_token, &source).await?;
                let _ = save_pi_auth(
                    "github-copilot",
                    &github_token,
                    &exchanged.api_key,
                    exchanged.expires_ms,
                );
                return Ok(exchanged);
            }
        }

        if let Ok(token) = std::env::var("COPILOT_GITHUB_TOKEN")
            && !token.is_empty()
        {
            return exchange_copilot_token(client, &token, "env:COPILOT_GITHUB_TOKEN").await;
        }
    }

    if let Ok(key) = std::env::var("OPENAI_API_KEY")
        && !key.is_empty()
    {
        return Ok(ResolvedAuth {
            provider: "openai".into(),
            api_key: key,
            base_url: std::env::var("OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".into()),
            is_copilot: false,
            source: "env:OPENAI_API_KEY".into(),
            expires_ms: u64::MAX,
        });
    }

    if let Ok(key) = std::env::var("OPENROUTER_API_KEY")
        && !key.is_empty()
    {
        return Ok(ResolvedAuth {
            provider: "openrouter".into(),
            api_key: key,
            base_url: "https://openrouter.ai/api/v1".into(),
            is_copilot: false,
            source: "env:OPENROUTER_API_KEY".into(),
            expires_ms: u64::MAX,
        });
    }

    Err(anyhow!(
        "No credentials found. Run /login github-copilot or set COPILOT_GITHUB_TOKEN / OPENAI_API_KEY."
    ))
}

async fn exchange_copilot_token(
    client: &Client,
    github_token: &str,
    source: &str,
) -> Result<ResolvedAuth> {
    let mut req = client
        .get("https://api.github.com/copilot_internal/v2/token")
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {github_token}"));
    for (k, v) in COPILOT_HEADERS {
        req = req.header(k, v);
    }
    let resp = req
        .send()
        .await
        .context("failed to reach GitHub Copilot token endpoint")?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if status.is_success()
        && let Ok(body) = serde_json::from_str::<Value>(&text)
        && let Some(token) = body["token"].as_str()
    {
        let expires_sec = body["expires_at"].as_u64().unwrap_or(0);
        let expires_ms = expires_sec.saturating_mul(1000).saturating_sub(300_000);
        let base_url = base_url_from_copilot_token(token)
            .unwrap_or_else(|| "https://api.individual.githubcopilot.com".into());

        return Ok(ResolvedAuth {
            provider: "github-copilot".into(),
            api_key: token.to_string(),
            base_url,
            is_copilot: true,
            source: source.to_string(),
            expires_ms,
        });
    }

    Ok(ResolvedAuth {
        provider: "github-copilot".into(),
        api_key: github_token.to_string(),
        base_url: "https://api.githubcopilot.com".into(),
        is_copilot: true,
        source: source.to_string(),
        expires_ms: now_ms() + 3_600_000,
    })
}

fn parse_tier(obj: &Value, fallback_ctx: usize) -> ContextTier {
    ContextTier {
        context_max: obj["context_max"]
            .as_u64()
            .map(|v| v as usize)
            .unwrap_or(fallback_ctx),
        input_aic: obj["input_price"].as_f64().unwrap_or(0.0),
        output_aic: obj["output_price"].as_f64().unwrap_or(0.0),
        cache_aic: obj["cache_price"].as_f64().unwrap_or(0.0),
    }
}

pub async fn fetch_models(client: &Client, auth: &ResolvedAuth) -> Vec<ModelInfo> {
    let url = format!("{}/models", auth.base_url.trim_end_matches('/'));
    let mut req = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", auth.api_key))
        .header("Accept", "application/json");
    if auth.is_copilot {
        for (k, v) in COPILOT_HEADERS {
            req = req.header(k, v);
        }
    }
    if let Ok(resp) = req.send().await
        && resp.status().is_success()
        && let Ok(json) = resp.json::<Value>().await
        && let Some(arr) = json["data"].as_array()
    {
        let mut models: Vec<ModelInfo> = arr
            .iter()
            .filter_map(|item| {
                let id = item["id"].as_str()?.to_string();
                let caps = &item["capabilities"];
                if caps["supports"]["tool_calls"].as_bool() == Some(false) {
                    return None;
                }
                if auth.is_copilot && item["model_picker_enabled"].as_bool() == Some(false) {
                    return None;
                }
                if item["policy"]["state"].as_str() == Some("disabled") {
                    return None;
                }
                let name = item["name"].as_str().unwrap_or(&id).to_string();
                let max_ctx = caps["limits"]["max_context_window_tokens"]
                    .as_u64()
                    .unwrap_or(128_000) as usize;
                let max_prompt = caps["limits"]["max_prompt_tokens"]
                    .as_u64()
                    .map(|v| v as usize)
                    .unwrap_or(max_ctx);

                let tp = &item["billing"]["token_prices"];
                let batch_size = tp["batch_size"].as_f64().unwrap_or(1_000_000.0);
                let default_tier = parse_tier(&tp["default"], max_prompt.min(200_000));
                let long_tier = tp
                    .get("long_context")
                    .filter(|v| v.is_object())
                    .map(|v| parse_tier(v, max_prompt));

                let supported_efforts: Vec<String> = caps["supports"]["reasoning_effort"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                let reasoning = !supported_efforts.is_empty()
                    || caps["supports"]["adaptive_thinking"].as_bool().unwrap_or(false);

                Some(ModelInfo {
                    id,
                    name,
                    provider: auth.provider.clone(),
                    context_window: max_ctx,
                    reasoning,
                    batch_size,
                    default_tier,
                    long_tier,
                    supported_efforts,
                })
            })
            .collect();
        if !models.is_empty() {
            models.sort_by(|a, b| a.id.cmp(&b.id));
            return models;
        }
    }

    default_models(&auth.provider)
}

pub fn default_models(provider: &str) -> Vec<ModelInfo> {
    [
        ("gpt-6.2-sol", "GPT-6.2 Sol", 272_000, 200.0, 1000.0, Some((1_050_000, 400.0, 1500.0))),
        ("claude-haiku-5.5", "Claude Haiku 5.5", 100_000, 10.0, 50.0, Some((936_000, 50.0, 250.0))),
        ("claude-sonnet-5.5", "Claude Sonnet 5.5", 200_000, 200.0, 1000.0, Some((936_000, 200.0, 1000.0))),
    ]
    .into_iter()
    .map(|(id, name, def_ctx, in_aic, out_aic, long)| ModelInfo {
        id: id.into(),
        name: name.into(),
        provider: provider.into(),
        context_window: long.map(|l| l.0).unwrap_or(def_ctx),
        reasoning: true,
        batch_size: 1_000_000.0,
        default_tier: ContextTier {
            context_max: def_ctx,
            input_aic: in_aic,
            output_aic: out_aic,
            cache_aic: in_aic * 0.1,
        },
        long_tier: long.map(|(ctx, lin, lout)| ContextTier {
            context_max: ctx,
            input_aic: lin,
            output_aic: lout,
            cache_aic: lin * 0.1,
        }),
        supported_efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into()],
    })
    .collect()
}

pub fn copilot_dynamic_headers(last_role: &str, has_images: bool) -> Vec<(&'static str, &'static str)> {
    let initiator = if last_role == "user" { "user" } else { "agent" };
    let mut headers = vec![
        ("X-Initiator", initiator),
        ("Openai-Intent", "conversation-edits"),
    ];
    if has_images {
        headers.push(("Copilot-Vision-Request", "true"));
    }
    headers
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
        assert_eq!(copilot_dynamic_headers("user", false)[0], ("X-Initiator", "user"));
        assert_eq!(copilot_dynamic_headers("tool", false)[0], ("X-Initiator", "agent"));
        assert_eq!(copilot_dynamic_headers("user", true).len(), 3);
    }

    #[test]
    fn calculates_aic_and_usd_for_short_and_long_context() {
        let model = &default_models("github-copilot")[1]; // claude-haiku-5.5: 10/50 short, 50/250 long
        // 1M input + 1M output -> 60 AIC ($0.60) short, 300 AIC ($3.00) long
        assert!((model.cost_aic(1_000_000, 1_000_000, ContextMode::Short) - 60.0).abs() < 1e-6);
        assert!((model.cost_usd(1_000_000, 1_000_000, ContextMode::Short) - 0.60).abs() < 1e-6);
        assert!((model.cost_aic(1_000_000, 1_000_000, ContextMode::Long) - 300.0).abs() < 1e-6);
        assert!((model.cost_usd(1_000_000, 1_000_000, ContextMode::Long) - 3.00).abs() < 1e-6);
        assert_eq!(model.long_price_ratio(), Some(5.0));
    }
}
