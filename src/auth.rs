use anyhow::{Context, Result, anyhow};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[allow(dead_code)]
pub const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";

pub const COPILOT_HEADERS: [(&str, &str); 4] = [
    ("User-Agent", "GitHubCopilotChat/0.35.0"),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub context_window: usize,
    pub reasoning: bool,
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
    let host = ep.strip_prefix("proxy.").map(|rest| format!("api.{rest}")).unwrap_or_else(|| ep.to_string());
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

/// Resolve credentials in Pi priority order:
/// 1. ~/.pi/agent/auth.json
/// 2. ~/.local/share/opencode/auth.json (existing Copilot OAuth on host)
/// 3. Environment variables (COPILOT_GITHUB_TOKEN, OPENAI_API_KEY, OPENROUTER_API_KEY)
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

    // Direct OAuth tokens (e.g. OpenCode GitHub Copilot OAuth) authenticate directly against api.githubcopilot.com.
    Ok(ResolvedAuth {
        provider: "github-copilot".into(),
        api_key: github_token.to_string(),
        base_url: "https://api.githubcopilot.com".into(),
        is_copilot: true,
        source: source.to_string(),
        expires_ms: now_ms() + 3_600_000,
    })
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
                let ctx = caps["limits"]["max_context_window_tokens"]
                    .as_u64()
                    .unwrap_or(128_000) as usize;
                let reasoning = caps["supports"]["adaptive_thinking"].as_bool().unwrap_or(false)
                    || id.contains("o3")
                    || id.contains("o4")
                    || id.contains("claude")
                    || id.contains("gemini")
                    || id.contains("gpt-5");
                Some(ModelInfo {
                    id,
                    name,
                    provider: auth.provider.clone(),
                    context_window: ctx,
                    reasoning,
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
        ("gpt-4.1", "GPT-4.1", 128_000, false),
        ("gpt-4o", "GPT-4o", 128_000, false),
        ("claude-sonnet-4", "Claude Sonnet 4", 200_000, true),
        ("gpt-5", "GPT-5", 200_000, true),
        ("gemini-2.5-pro", "Gemini 2.5 Pro", 1_000_000, true),
    ]
    .into_iter()
    .map(|(id, name, context_window, reasoning)| ModelInfo {
        id: id.into(),
        name: name.into(),
        provider: provider.into(),
        context_window,
        reasoning,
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
}
