use anyhow::{Result, anyhow};
use chrono::Utc;
use futures::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::UnboundedSender;

use crate::auth::{COPILOT_HEADERS, ContextMode, ResolvedAuth, copilot_dynamic_headers};
use crate::session::{SessionMessage, TokenUsage, ToolCall};
use crate::tools::{execute_tool, openai_tool_definitions};

#[derive(Clone, Debug)]
pub enum AgentEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolStart { id: String, name: String, args: Value },
    ToolDone { id: String, name: String, output: String, diff: Option<String>, is_error: bool },
    AssistantMessage(SessionMessage),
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
    for candidate in ["AGENTS.md", "CLAUDE.md"] {
        let p = cwd.join(candidate);
        if let Ok(content) = std::fs::read_to_string(&p) {
            let trimmed: String = content.chars().take(6000).collect();
            prompt.push_str(&format!(
                "\n\n<project_instructions path=\"{}\">\n{}\n</project_instructions>",
                p.display(),
                trimmed
            ));
        }
    }
    prompt
}

fn to_api_messages(system_prompt: &str, history: &[SessionMessage]) -> Vec<Value> {
    let mut out = vec![json!({ "role": "system", "content": system_prompt })];
    for msg in history {
        match msg {
            SessionMessage::User { content, .. } => {
                out.push(json!({ "role": "user", "content": content }));
            }
            SessionMessage::Assistant { content, tool_calls, .. } => {
                if tool_calls.is_empty() {
                    out.push(json!({ "role": "assistant", "content": content }));
                } else {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments.to_string()
                                }
                            })
                        })
                        .collect();
                    out.push(json!({
                        "role": "assistant",
                        "content": if content.is_empty() { Value::Null } else { json!(content) },
                        "tool_calls": calls
                    }));
                }
            }
            SessionMessage::ToolResult { tool_call_id, content, .. } => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content
                }));
            }
            SessionMessage::BashExecution { command, output, exit_code, .. } => {
                out.push(json!({
                    "role": "user",
                    "content": format!("Ran `!{command}` (exit {exit_code}):\n```\n{output}\n```")
                }));
            }
            SessionMessage::SystemNotice { .. } => {}
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub async fn run_agent_loop(
    client: Client,
    auth: ResolvedAuth,
    model: String,
    thinking_level: String,
    context_mode: ContextMode,
    cwd: std::path::PathBuf,
    mut history: Vec<SessionMessage>,
    cancel: Arc<AtomicBool>,
    tx: UnboundedSender<AgentEvent>,
) {
    let system_prompt = build_system_prompt(&cwd);
    let tools = openai_tool_definitions();

    for _step in 0..16 {
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(AgentEvent::Error("Cancelled by user".into()));
            break;
        }
        let messages = to_api_messages(&system_prompt, &history);
        let last_role = messages
            .last()
            .and_then(|m| m["role"].as_str())
            .unwrap_or("user");

        match stream_completion(
            &client,
            &auth,
            &model,
            &thinking_level,
            context_mode,
            &messages,
            &tools,
            last_role,
            &cancel,
            &tx,
        )
        .await
        {
            Ok(assistant_msg) => {
                let calls = match &assistant_msg {
                    SessionMessage::Assistant { tool_calls, .. } => tool_calls.clone(),
                    _ => Vec::new(),
                };
                history.push(assistant_msg.clone());
                let _ = tx.send(AgentEvent::AssistantMessage(assistant_msg));

                if calls.is_empty() {
                    break;
                }

                for call in calls {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = tx.send(AgentEvent::ToolStart {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        args: call.arguments.clone(),
                    });
                    let outcome = execute_tool(&call.name, &call.arguments, &cwd).await;
                    let result_msg = SessionMessage::ToolResult {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: outcome.output.clone(),
                        diff: outcome.diff.clone(),
                        is_error: outcome.is_error,
                        timestamp: Utc::now().timestamp_millis(),
                    };
                    history.push(result_msg);
                    let _ = tx.send(AgentEvent::ToolDone {
                        id: call.id,
                        name: call.name,
                        output: outcome.output,
                        diff: outcome.diff,
                        is_error: outcome.is_error,
                    });
                }
            }
            Err(err) => {
                let _ = tx.send(AgentEvent::Error(err.to_string()));
                break;
            }
        }
    }
    let _ = tx.send(AgentEvent::Done);
}

#[allow(clippy::too_many_arguments)]
async fn stream_completion(
    client: &Client,
    auth: &ResolvedAuth,
    model: &str,
    thinking_level: &str,
    context_mode: ContextMode,
    messages: &[Value],
    tools: &Value,
    last_role: &str,
    cancel: &Arc<AtomicBool>,
    tx: &UnboundedSender<AgentEvent>,
) -> Result<SessionMessage> {
    let url = format!("{}/chat/completions", auth.base_url.trim_end_matches('/'));
    let mut body = json!({
        "model": model,
        "messages": messages,
        "tools": tools,
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    if thinking_level != "off" && thinking_level != "none" {
        body["reasoning_effort"] = json!(thinking_level);
    }

    let mut req = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", auth.api_key))
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    if auth.is_copilot {
        for (k, v) in COPILOT_HEADERS {
            req = req.header(k, v);
        }
        for (k, v) in copilot_dynamic_headers(last_role, false) {
            req = req.header(k, v);
        }
        if context_mode == ContextMode::Long && model.starts_with("claude-") {
            req = req.header("anthropic-beta", "context-1m-2025-08-07");
        }
    }

    let resp = req.json(&body).send().await?;
    let status = resp.status();
    if !status.is_success() {
        let err_text = resp.text().await.unwrap_or_default();
        return Err(anyhow!("API error {status}: {err_text}"));
    }

    let mut content = String::new();
    let mut thinking = String::new();
    let mut usage = TokenUsage::default();
    let mut pending_calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    let mut buf = String::new();
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Cancelled by user"));
        }
        let bytes = chunk?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim().to_string();
            buf.drain(..=pos);
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Value>(data) else { continue };
            if let Some(u) = ev.get("usage").and_then(|v| v.as_object()) {
                usage.input = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(usage.input);
                usage.output = u.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(usage.output);
                usage.total_tokens = u
                    .get("total_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(usage.input + usage.output);
            }
            let Some(delta) = ev["choices"].get(0).and_then(|c| c.get("delta")) else {
                continue;
            };
            if let Some(t) = delta["reasoning_content"]
                .as_str()
                .or_else(|| delta["reasoning"].as_str())
                && !t.is_empty()
            {
                thinking.push_str(t);
                let _ = tx.send(AgentEvent::ThinkingDelta(t.to_string()));
            }
            if let Some(c) = delta["content"].as_str()
                && !c.is_empty()
            {
                content.push_str(c);
                let _ = tx.send(AgentEvent::TextDelta(c.to_string()));
            }
            if let Some(tcs) = delta["tool_calls"].as_array() {
                for tc in tcs {
                    let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                    let entry = pending_calls.entry(idx).or_default();
                    if let Some(id) = tc["id"].as_str() {
                        entry.0.push_str(id);
                    }
                    if let Some(name) = tc["function"]["name"].as_str() {
                        entry.1.push_str(name);
                    }
                    if let Some(args) = tc["function"]["arguments"].as_str() {
                        entry.2.push_str(args);
                    }
                }
            }
        }
    }

    let tool_calls: Vec<ToolCall> = pending_calls
        .into_values()
        .filter(|(_, name, _)| !name.is_empty())
        .map(|(id, name, raw_args)| ToolCall {
            id: if id.is_empty() { format!("call_{name}") } else { id },
            name,
            arguments: serde_json::from_str(&raw_args).unwrap_or_else(|_| json!({})),
        })
        .collect();

    Ok(SessionMessage::Assistant {
        content,
        thinking,
        tool_calls,
        model: model.to_string(),
        usage,
        timestamp: Utc::now().timestamp_millis(),
    })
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
