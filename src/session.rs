use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::auth::pi_agent_dir;

pub const SESSION_VERSION: u32 = 3;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default, rename = "totalTokens")]
    pub total_tokens: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum SessionMessage {
    User {
        content: String,
        timestamp: i64,
    },
    Assistant {
        #[serde(default)]
        content: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        thinking: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        model: String,
        #[serde(default)]
        usage: TokenUsage,
        timestamp: i64,
    },
    ToolResult {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        #[serde(default, rename = "isError")]
        is_error: bool,
        timestamp: i64,
    },
    BashExecution {
        command: String,
        output: String,
        #[serde(rename = "exitCode")]
        exit_code: i32,
        timestamp: i64,
    },
    SystemNotice {
        text: String,
        #[serde(default)]
        is_error: bool,
        timestamp: i64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionHeader {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default = "default_version")]
    pub version: u32,
    pub id: String,
    pub timestamp: String,
    pub cwd: String,
    #[serde(default, rename = "parentSession", skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
}

fn default_version() -> u32 {
    SESSION_VERSION
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryPayload {
    Message {
        message: SessionMessage,
    },
    ModelChange {
        provider: String,
        #[serde(rename = "modelId")]
        model_id: String,
    },
    ThinkingLevelChange {
        #[serde(rename = "thinkingLevel")]
        thinking_level: String,
    },
    Compaction {
        summary: String,
        #[serde(rename = "firstKeptEntryId")]
        first_kept_entry_id: String,
        #[serde(rename = "tokensBefore")]
        tokens_before: u64,
    },
    SessionInfo {
        name: String,
    },
    Label {
        #[serde(rename = "targetId")]
        target_id: String,
        label: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: String,
    #[serde(rename = "parentId")]
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(flatten)]
    pub payload: EntryPayload,
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub path: PathBuf,
    pub id: String,
    pub name: String,
    pub timestamp: String,
    pub message_count: usize,
}

#[derive(Clone, Debug)]
pub struct TreeRow {
    pub id: String,
    pub depth: usize,
    pub preview: String,
    pub is_active: bool,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub header: SessionHeader,
    pub entries: Vec<SessionEntry>,
    pub leaf_id: Option<String>,
    pub name: Option<String>,
    pub path: Option<PathBuf>,
}

fn short_id() -> String {
    Uuid::new_v4().simple().to_string()[..8].to_string()
}

pub fn encode_cwd_dir(cwd: &Path) -> PathBuf {
    let encoded = cwd
        .to_string_lossy()
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    pi_agent_dir().join("sessions").join(format!("--{encoded}--"))
}

impl Session {
    pub fn new(cwd: &Path, persist: bool) -> Result<Self> {
        let id = Uuid::now_v7().to_string();
        let timestamp = Utc::now().to_rfc3339();
        let header = SessionHeader {
            kind: "session".into(),
            version: SESSION_VERSION,
            id: id.clone(),
            timestamp: timestamp.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
            parent_session: None,
        };
        let path = if persist {
            let dir = encode_cwd_dir(cwd);
            fs::create_dir_all(&dir)?;
            let safe_ts = timestamp.replace([':', '.'], "-");
            let file = dir.join(format!("{safe_ts}_{id}.jsonl"));
            let mut fh = OpenOptions::new().create(true).append(true).open(&file)?;
            writeln!(fh, "{}", serde_json::to_string(&header)?)?;
            Some(file)
        } else {
            None
        };
        Ok(Self {
            header,
            entries: Vec::new(),
            leaf_id: None,
            name: None,
            path,
        })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
        let first = lines.next().ok_or_else(|| anyhow!("empty session file"))?;
        let header: SessionHeader = serde_json::from_str(first)?;
        let mut entries = Vec::new();
        let mut name = None;
        for line in lines {
            if let Ok(entry) = serde_json::from_str::<SessionEntry>(line) {
                if let EntryPayload::SessionInfo { name: ref n } = entry.payload {
                    name = Some(n.clone());
                }
                entries.push(entry);
            }
        }
        let leaf_id = entries.last().map(|e| e.id.clone());
        Ok(Self {
            header,
            entries,
            leaf_id,
            name,
            path: Some(path.to_path_buf()),
        })
    }

    pub fn list_for_cwd(cwd: &Path) -> Vec<SessionSummary> {
        let dir = encode_cwd_dir(cwd);
        let Ok(rd) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Ok(sess) = Self::open(&p) {
                let first_user = sess.entries.iter().find_map(|e| match &e.payload {
                    EntryPayload::Message {
                        message: SessionMessage::User { content, .. },
                    } => Some(content.chars().take(60).collect::<String>()),
                    _ => None,
                });
                let msg_count = sess
                    .entries
                    .iter()
                    .filter(|e| matches!(e.payload, EntryPayload::Message { .. }))
                    .count();
                out.push(SessionSummary {
                    path: p,
                    id: sess.header.id,
                    name: sess
                        .name
                        .or(first_user)
                        .unwrap_or_else(|| "(empty session)".into()),
                    timestamp: sess.header.timestamp,
                    message_count: msg_count,
                });
            }
        }
        out.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        out
    }

    pub fn append(&mut self, payload: EntryPayload) -> Result<String> {
        let id = short_id();
        if let EntryPayload::SessionInfo { name: ref n } = payload {
            self.name = Some(n.clone());
        }
        let entry = SessionEntry {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp: Utc::now().to_rfc3339(),
            payload,
        };
        if let Some(ref path) = self.path {
            let mut fh = OpenOptions::new().create(true).append(true).open(path)?;
            writeln!(fh, "{}", serde_json::to_string(&entry)?)?;
        }
        self.entries.push(entry);
        self.leaf_id = Some(id.clone());
        Ok(id)
    }

    pub fn append_message(&mut self, message: SessionMessage) -> Result<String> {
        self.append(EntryPayload::Message { message })
    }

    pub fn branch_entries(&self) -> Vec<&SessionEntry> {
        let by_id: HashMap<&str, &SessionEntry> =
            self.entries.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut seen = std::collections::HashSet::new();
        let mut chain = Vec::new();
        let mut cur = self.leaf_id.as_deref();
        while let Some(id) = cur {
            if !seen.insert(id) {
                break;
            }
            let Some(entry) = by_id.get(id) else { break };
            chain.push(*entry);
            cur = entry.parent_id.as_deref();
        }
        chain.reverse();
        chain
    }

    pub fn branch_messages(&self) -> Vec<SessionMessage> {
        self.branch_entries()
            .into_iter()
            .filter_map(|e| match &e.payload {
                EntryPayload::Message { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn switch_leaf(&mut self, id: &str) -> bool {
        if self.entries.iter().any(|e| e.id == id) {
            self.leaf_id = Some(id.to_string());
            true
        } else {
            false
        }
    }

    pub fn tree_rows(&self) -> Vec<TreeRow> {
        let mut children: HashMap<Option<&str>, Vec<&SessionEntry>> = HashMap::new();
        for e in &self.entries {
            children.entry(e.parent_id.as_deref()).or_default().push(e);
        }
        let mut rows = Vec::new();
        fn walk<'a>(
            parent: Option<&'a str>,
            depth: usize,
            children: &HashMap<Option<&'a str>, Vec<&'a SessionEntry>>,
            active_leaf: Option<&str>,
            rows: &mut Vec<TreeRow>,
        ) {
            if let Some(list) = children.get(&parent) {
                for e in list {
                    let preview = match &e.payload {
                        EntryPayload::Message { message } => match message {
                            SessionMessage::User { content, .. } => {
                                format!("user: {}", content.lines().next().unwrap_or("").chars().take(64).collect::<String>())
                            }
                            SessionMessage::Assistant { content, tool_calls, .. } => {
                                if !content.is_empty() {
                                    format!("assistant: {}", content.lines().next().unwrap_or("").chars().take(64).collect::<String>())
                                } else {
                                    format!("assistant: {} tool call(s)", tool_calls.len())
                                }
                            }
                            SessionMessage::ToolResult { tool_name, is_error, .. } => {
                                format!("tool({tool_name}): {}", if *is_error { "error" } else { "ok" })
                            }
                            SessionMessage::BashExecution { command, exit_code, .. } => {
                                format!("!{command} (exit {exit_code})")
                            }
                            SessionMessage::SystemNotice { text, .. } => {
                                format!("notice: {}", text.chars().take(50).collect::<String>())
                            }
                        },
                        EntryPayload::ModelChange { provider, model_id } => {
                            format!("model -> {provider}/{model_id}")
                        }
                        EntryPayload::ThinkingLevelChange { thinking_level } => {
                            format!("thinking -> {thinking_level}")
                        }
                        EntryPayload::Compaction { tokens_before, .. } => {
                            format!("compaction ({tokens_before} tokens)")
                        }
                        EntryPayload::SessionInfo { name } => format!("name: {name}"),
                        EntryPayload::Label { label, .. } => {
                            format!("label: {}", label.as_deref().unwrap_or("(cleared)"))
                        }
                    };
                    rows.push(TreeRow {
                        id: e.id.clone(),
                        depth,
                        preview,
                        is_active: active_leaf == Some(e.id.as_str()),
                    });
                    walk(Some(e.id.as_str()), depth + 1, children, active_leaf, rows);
                }
            }
        }
        walk(None, 0, &children, self.leaf_id.as_deref(), &mut rows);
        rows
    }

    pub fn usage_totals(&self) -> TokenUsage {
        let mut total = TokenUsage::default();
        for msg in self.branch_messages() {
            if let SessionMessage::Assistant { usage, .. } = msg {
                total.input += usage.input;
                total.output += usage.output;
                total.total_tokens += usage.total_tokens.max(usage.input + usage.output);
            }
        }
        total
    }

    pub fn export_html(&self, out_path: &Path) -> Result<()> {
        let mut body = String::new();
        for msg in self.branch_messages() {
            let (role, text) = match msg {
                SessionMessage::User { content, .. } => ("User", content),
                SessionMessage::Assistant { content, .. } => ("Assistant", content),
                SessionMessage::ToolResult { tool_name, content, .. } => {
                    body.push_str(&format!(
                        "<section class='tool'><h3>Tool: {}</h3><pre>{}</pre></section>",
                        html_escape(&tool_name),
                        html_escape(&content)
                    ));
                    continue;
                }
                SessionMessage::BashExecution { command, output, .. } => {
                    body.push_str(&format!(
                        "<section class='tool'><h3>$ {}</h3><pre>{}</pre></section>",
                        html_escape(&command),
                        html_escape(&output)
                    ));
                    continue;
                }
                SessionMessage::SystemNotice { text, .. } => ("Notice", text),
            };
            body.push_str(&format!(
                "<section class='msg'><h3>{role}</h3><pre>{}</pre></section>",
                html_escape(&text)
            ));
        }
        let html = format!(
            "<!doctype html><html><head><meta charset='utf-8'><title>Quark Session {}</title>\
            <style>body{{background:#161520;color:#e3e4e8;font-family:system-ui,sans-serif;max-width:900px;margin:2rem auto;padding:0 1rem;}}\
            section{{background:#1c1b28;border:1px solid #3a3b4a;border-radius:10px;padding:1rem;margin:1rem 0;}}\
            pre{{white-space:pre-wrap;font-family:ui-monospace,monospace;}}</style></head><body><h1>Quark Session</h1>{body}</body></html>",
            html_escape(&self.header.id)
        );
        fs::write(out_path, html)?;
        Ok(())
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_v3_roundtrip_and_branching() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("quark-sess-{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp)?;
        let mut s = Session::new(&tmp, false)?;
        let file = tmp.join("test.jsonl");
        s.path = Some(file.clone());
        fs::write(&file, format!("{}\n", serde_json::to_string(&s.header)?))?;

        let u1 = s.append_message(SessionMessage::User {
            content: "hello".into(),
            timestamp: 1,
        })?;
        let _a1 = s.append_message(SessionMessage::Assistant {
            content: "branch A".into(),
            thinking: String::new(),
            tool_calls: vec![],
            model: "gpt-4.1".into(),
            usage: TokenUsage { input: 10, output: 5, total_tokens: 15 },
            timestamp: 2,
        })?;
        assert!(s.switch_leaf(&u1));
        let _a2 = s.append_message(SessionMessage::Assistant {
            content: "branch B".into(),
            thinking: String::new(),
            tool_calls: vec![],
            model: "gpt-4.1".into(),
            usage: TokenUsage { input: 10, output: 8, total_tokens: 18 },
            timestamp: 3,
        })?;

        let msgs = s.branch_messages();
        assert_eq!(msgs.len(), 2);
        assert_eq!(s.tree_rows().len(), 3);
        let reopened = Session::open(&file)?;
        assert_eq!(reopened.header.version, 3);
        assert_eq!(reopened.entries.len(), 3);
        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    }
}
