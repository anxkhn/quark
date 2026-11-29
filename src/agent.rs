use anyhow::{Result, anyhow};
use chrono::Utc;
use futures::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::UnboundedSender;

use crate::auth::{ContextMode, ResolvedAuth, copilot_dynamic_headers};
use crate::session::{SessionMessage, TokenUsage, ToolCall};
use crate::tools::{execute_tool, openai_tool_definitions};

/// Everything one agent run needs besides the conversation itself.
#[derive(Clone)]
pub struct AgentConfig {
    pub client: Client,
    pub auth: ResolvedAuth,
    pub model: String,
    pub thinking: String,
    pub context: ContextMode,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug)]
pub enum AgentEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolStart(ToolCall),
    /// A finished assistant turn or tool result, ready to append to the session.
    Message(SessionMessage),
    Error(String),
    Done,
}

pub fn build_system_prompt(cwd: &Path) -> String {
    let mut prompt = format!(
        "You are Quark, a concise, expert coding agent operating in {}.\n\
        Available tools: read, write, edit, bash, grep, find, ls.\n\
        Guidelines:\n\
        - Use read to examine files before editing.\n\
        - Use edit for targeted replacements and write for new files.\n\
        - Use grep/find/ls or bash to explore the workspace.\n\
        - Keep answers direct, accurate, and grounded in tool output.\n\
        Current date: {}.",
        cwd.display(),
        Utc::now().format("%Y-%m-%d")
    );
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let path = cwd.join(name);
        if let Ok(content) = std::fs::read_to_string(&path) {
            let trimmed: String = content.chars().take(6000).collect();
            prompt += &format!(
                "\n\n<project_instructions path=\"{}\">\n{trimmed}\n</project_instructions>",
                path.display()
            );
        }
    }
    prompt
}

fn to_api_messages(system_prompt: &str, history: &[SessionMessage]) -> Vec<Value> {
    let mut out = vec![json!({ "role": "system", "content": system_prompt })];
    out.extend(history.iter().filter_map(|msg| {
        Some(match msg {
            SessionMessage::User { content, .. } => json!({ "role": "user", "content": content }),
            SessionMessage::Assistant { content, tool_calls, .. } if tool_calls.is_empty() => {
                json!({ "role": "assistant", "content": content })
            }
            SessionMessage::Assistant { content, tool_calls, .. } => json!({
                "role": "assistant",
                "content": if content.is_empty() { Value::Null } else { json!(content) },
                "tool_calls": tool_calls.iter().map(|tc| json!({
                    "id": tc.id, "type": "function",
                    "function": { "name": tc.name, "arguments": tc.arguments.to_string() }
                })).collect::<Vec<_>>()
            }),
            SessionMessage::ToolResult { tool_call_id, content, .. } => {
                json!({ "role": "tool", "tool_call_id": tool_call_id, "content": content })
            }
            SessionMessage::BashExecution { command, output, exit_code, .. } => json!({
                "role": "user",
                "content": format!("Ran `!{command}` (exit {exit_code}):\n```\n{output}\n```")
            }),
            SessionMessage::SystemNotice { .. } => return None,
        })
    }));
    out
}

/// Streams replies and runs the tools the model asks for until it stops calling them, at most
/// 16 rounds.
pub async fn run_agent_loop(
    cfg: AgentConfig,
    mut history: Vec<SessionMessage>,
    cancel: Arc<AtomicBool>,
    tx: UnboundedSender<AgentEvent>,
) {
    let system_prompt = build_system_prompt(&cfg.cwd);
    let tools = openai_tool_definitions();
    let send = |ev| {
        tx.send(ev).ok();
    };

    for _ in 0..16 {
        if cancel.load(Ordering::Relaxed) {
            send(AgentEvent::Error("Cancelled by user".into()));
            break;
        }
        let messages = to_api_messages(&system_prompt, &history);
        let reply = match stream_completion(&cfg, &messages, &tools, &cancel, &send).await {
            Ok(reply) => reply,
            Err(err) => {
                send(AgentEvent::Error(err.to_string()));
                break;
            }
        };
        let calls = match &reply {
            SessionMessage::Assistant { tool_calls, .. } => tool_calls.clone(),
            _ => Vec::new(),
        };
        history.push(reply.clone());
        send(AgentEvent::Message(reply));
        if calls.is_empty() {
            break;
        }
        for call in calls {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            send(AgentEvent::ToolStart(call.clone()));
            let outcome = execute_tool(&call.name, &call.arguments, &cfg.cwd).await;
            let result = SessionMessage::ToolResult {
                tool_call_id: call.id,
                tool_name: call.name,
                content: outcome.output,
                diff: outcome.diff,
                is_error: outcome.is_error,
                timestamp: Utc::now().timestamp_millis(),
            };
            history.push(result.clone());
            send(AgentEvent::Message(result));
        }
    }
    send(AgentEvent::Done);
}

async fn stream_completion(
    cfg: &AgentConfig,
    messages: &[Value],
    tools: &Value,
    cancel: &AtomicBool,
    send: &impl Fn(AgentEvent),
) -> Result<SessionMessage> {
    let mut body = json!({
        "model": cfg.model, "messages": messages, "tools": tools,
        "stream": true, "stream_options": { "include_usage": true }
    });
    if cfg.thinking != "off" && cfg.thinking != "none" {
        body["reasoning_effort"] = json!(cfg.thinking);
    }
    let url = format!("{}/chat/completions", cfg.auth.base_url.trim_end_matches('/'));
    let mut req = cfg.auth.authorize(cfg.client.post(url)).header("Accept", "text/event-stream");
    if cfg.auth.is_copilot {
        let last_role = messages.last().and_then(|m| m["role"].as_str()).unwrap_or("user");
        for (k, v) in copilot_dynamic_headers(last_role) {
            req = req.header(k, v);
        }
        if cfg.context == ContextMode::Long && cfg.model.starts_with("claude-") {
            req = req.header("anthropic-beta", "context-1m-2025-08-07");
        }
    }
    let resp = req.json(&body).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(anyhow!("API error {status}: {}", resp.text().await.unwrap_or_default()));
    }

    let (mut content, mut thinking, mut buf) = (String::new(), String::new(), String::new());
    let mut usage = TokenUsage::default();
    let mut calls: BTreeMap<u64, (String, String, String)> = BTreeMap::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Cancelled by user"));
        }
        buf.push_str(&String::from_utf8_lossy(&chunk?));
        while let Some(pos) = buf.find('\n') {
            let line: String = buf.drain(..=pos).collect();
            let data = line.trim().strip_prefix("data:").unwrap_or_default();
            let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else { continue };
            if let Some(u) = ev["usage"].as_object() {
                usage.input = u["prompt_tokens"].as_u64().unwrap_or(usage.input);
                usage.output = u["completion_tokens"].as_u64().unwrap_or(usage.output);
                usage.total_tokens =
                    u["total_tokens"].as_u64().unwrap_or(usage.input + usage.output);
            }
            let delta = &ev["choices"][0]["delta"];
            let reasoning = delta["reasoning_content"].as_str().or(delta["reasoning"].as_str());
            if let Some(t) = reasoning.filter(|t| !t.is_empty()) {
                thinking.push_str(t);
                send(AgentEvent::ThinkingDelta(t.into()));
            }
            if let Some(c) = delta["content"].as_str().filter(|c| !c.is_empty()) {
                content.push_str(c);
                send(AgentEvent::TextDelta(c.into()));
            }
            for tc in delta["tool_calls"].as_array().into_iter().flatten() {
                let (id, name, args) = calls.entry(tc["index"].as_u64().unwrap_or(0)).or_default();
                id.push_str(tc["id"].as_str().unwrap_or(""));
                name.push_str(tc["function"]["name"].as_str().unwrap_or(""));
                args.push_str(tc["function"]["arguments"].as_str().unwrap_or(""));
            }
        }
    }

    let tool_calls = calls
        .into_values()
        .filter(|(_, name, _)| !name.is_empty())
        .map(|(id, name, args)| ToolCall {
            id: if id.is_empty() { format!("call_{name}") } else { id },
            arguments: serde_json::from_str(&args).unwrap_or_else(|_| json!({})),
            name,
        })
        .collect();
    let (model, timestamp) = (cfg.model.clone(), Utc::now().timestamp_millis());
    Ok(SessionMessage::Assistant { content, thinking, tool_calls, model, usage, timestamp })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_system_prompt_with_cwd_and_tools() {
        let p = build_system_prompt(Path::new("/tmp"));
        assert!(p.contains("/tmp"));
        assert!(p.contains("read, write, edit, bash, grep, find, ls"));
    }
}
