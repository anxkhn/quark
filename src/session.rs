use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::auth::pi_agent_dir;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub total_tokens: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase", rename_all_fields = "camelCase")]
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
        #[serde(default, rename = "tool_calls", skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        model: String,
        #[serde(default)]
        usage: TokenUsage,
        timestamp: i64,
    },
    ToolResult {
        tool_call_id: String,
        tool_name: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        #[serde(default)]
        is_error: bool,
        timestamp: i64,
    },
    BashExecution {
        command: String,
        output: String,
        exit_code: i32,
        timestamp: i64,
    },
    SystemNotice {
        text: String,
        #[serde(default, alias = "is_error")]
        is_error: bool,
        timestamp: i64,
    },
}

/// First line of every session file (pi's JSONL format, version 3).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionHeader {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub version: u32,
    pub id: String,
    pub timestamp: String,
    pub cwd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum EntryPayload {
    Message { message: SessionMessage },
    ModelChange { provider: String, model_id: String },
    ThinkingLevelChange { thinking_level: String },
    Compaction { summary: String, first_kept_entry_id: String, tokens_before: u64 },
    SessionInfo { name: String },
    Label { target_id: String, label: Option<String> },
}

/// Every entry points at its parent, so a session is a tree and the current branch is the path
/// to `leaf_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(flatten)]
    pub payload: EntryPayload,
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub path: PathBuf,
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

fn sessions_dir(cwd: &Path) -> PathBuf {
    let encoded =
        cwd.to_string_lossy().trim_start_matches(['/', '\\']).replace(['/', '\\', ':'], "-");
    pi_agent_dir().join("sessions").join(format!("--{encoded}--"))
}

fn first_line(text: &str, max: usize) -> String {
    text.lines().next().unwrap_or("").chars().take(max).collect()
}

fn append_line(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    Ok(writeln!(file, "{}", serde_json::to_string(value)?)?)
}

impl Session {
    pub fn new(cwd: &Path, persist: bool) -> Result<Self> {
        let id = Uuid::now_v7().to_string();
        let timestamp = Utc::now().to_rfc3339();
        let file_name = format!("{}_{id}.jsonl", timestamp.replace([':', '.'], "-"));
        let header = SessionHeader {
            kind: "session".into(),
            version: 3,
            id,
            timestamp,
            cwd: cwd.to_string_lossy().into(),
        };
        let path = if persist {
            fs::create_dir_all(sessions_dir(cwd))?;
            let path = sessions_dir(cwd).join(file_name);
            append_line(&path, &header)?;
            Some(path)
        } else {
            None
        };
        Ok(Self { header, entries: Vec::new(), leaf_id: None, name: None, path })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let raw =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
        let header: SessionHeader =
            serde_json::from_str(lines.next().ok_or_else(|| anyhow!("empty session file"))?)?;
        let entries: Vec<SessionEntry> =
            lines.filter_map(|line| serde_json::from_str(line).ok()).collect();
        let name = entries.iter().rev().find_map(|e| match &e.payload {
            EntryPayload::SessionInfo { name } => Some(name.clone()),
            _ => None,
        });
        let leaf_id = entries.last().map(|e| e.id.clone());
        Ok(Self { header, entries, leaf_id, name, path: Some(path.to_path_buf()) })
    }

    /// Saved sessions for a folder, newest first, named by their title or first message.
    pub fn list_for_cwd(cwd: &Path) -> Vec<SessionSummary> {
        let Ok(dir) = fs::read_dir(sessions_dir(cwd)) else {
            return Vec::new();
        };
        let mut out: Vec<SessionSummary> = dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .filter_map(|path| {
                let s = Self::open(&path).ok()?;
                let messages = s.entries.iter().filter_map(|e| match &e.payload {
                    EntryPayload::Message { message } => Some(message),
                    _ => None,
                });
                let first_user = messages.clone().find_map(|m| match m {
                    SessionMessage::User { content, .. } => Some(first_line(content, 60)),
                    _ => None,
                });
                let name = s.name.or(first_user).unwrap_or_else(|| "(empty session)".into());
                let (timestamp, message_count) = (s.header.timestamp, messages.count());
                Some(SessionSummary { path, name, timestamp, message_count })
            })
            .collect();
        out.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        out
    }

    pub fn append(&mut self, payload: EntryPayload) -> Result<String> {
        let id = Uuid::new_v4().simple().to_string()[..8].to_string();
        if let EntryPayload::SessionInfo { name } = &payload {
            self.name = Some(name.clone());
        }
        let (parent_id, timestamp) = (self.leaf_id.clone(), Utc::now().to_rfc3339());
        let entry = SessionEntry { id: id.clone(), parent_id, timestamp, payload };
        if let Some(path) = &self.path {
            append_line(path, &entry)?;
        }
        self.entries.push(entry);
        self.leaf_id = Some(id.clone());
        Ok(id)
    }

    pub fn append_message(&mut self, message: SessionMessage) -> Result<String> {
        self.append(EntryPayload::Message { message })
    }

    /// Messages on the path from the root to the current leaf.
    pub fn branch_messages(&self) -> Vec<SessionMessage> {
        let by_id: HashMap<&str, &SessionEntry> =
            self.entries.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut seen = HashSet::new();
        let mut chain = Vec::new();
        let mut cur = self.leaf_id.as_deref();
        while let Some(entry) = cur.filter(|id| seen.insert(*id)).and_then(|id| by_id.get(id)) {
            if let EntryPayload::Message { message } = &entry.payload {
                chain.push(message.clone());
            }
            cur = entry.parent_id.as_deref();
        }
        chain.reverse();
        chain
    }

    pub fn switch_leaf(&mut self, id: &str) -> bool {
        let found = self.entries.iter().any(|e| e.id == id);
        if found {
            self.leaf_id = Some(id.to_string());
        }
        found
    }

    /// The whole tree, depth first, with a one-line preview of each entry.
    pub fn tree_rows(&self) -> Vec<TreeRow> {
        let mut children: HashMap<Option<&str>, Vec<&SessionEntry>> = HashMap::new();
        for e in &self.entries {
            children.entry(e.parent_id.as_deref()).or_default().push(e);
        }
        let kids =
            |id, depth| children.get(&id).into_iter().flatten().rev().map(move |c| (*c, depth));
        let (mut rows, mut stack): (_, Vec<_>) = (Vec::new(), kids(None, 0).collect());
        while let Some((e, depth)) = stack.pop() {
            let is_active = self.leaf_id == Some(e.id.clone());
            let (id, preview) = (e.id.clone(), preview(&e.payload));
            rows.push(TreeRow { id, depth, preview, is_active });
            stack.extend(kids(Some(e.id.as_str()), depth + 1));
        }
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
        use SessionMessage as M;
        let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let mut html =
            format!("<!doctype html><meta charset='utf-8'><title>{}</title>", self.header.id);
        html += "<style>body{background:#0c0d10;color:#eef0f4;font-family:system-ui;\
            max-width:860px;margin:2rem auto}\
            pre{white-space:pre-wrap;background:#14161c;padding:1rem}</style>";
        for msg in self.branch_messages() {
            let (title, text) = match msg {
                M::User { content, .. } => ("User".into(), content),
                M::Assistant { content, .. } => ("Assistant".into(), content),
                M::ToolResult { tool_name, content, .. } => (format!("Tool: {tool_name}"), content),
                M::BashExecution { command, output, .. } => (format!("$ {command}"), output),
                M::SystemNotice { text, .. } => ("Notice".into(), text),
            };
            html += &format!("<h3>{}</h3><pre>{}</pre>", esc(&title), esc(&text));
        }
        Ok(fs::write(out_path, html)?)
    }
}

fn preview(payload: &EntryPayload) -> String {
    use {EntryPayload as E, SessionMessage as M};
    let message = match payload {
        E::Message { message } => message,
        E::ModelChange { provider, model_id } => return format!("model -> {provider}/{model_id}"),
        E::ThinkingLevelChange { thinking_level } => {
            return format!("thinking -> {thinking_level}");
        }
        E::Compaction { tokens_before, .. } => {
            return format!("compaction ({tokens_before} tokens)");
        }
        E::SessionInfo { name } => return format!("name: {name}"),
        E::Label { label, .. } => {
            return format!("label: {}", label.as_deref().unwrap_or("(cleared)"));
        }
    };
    match message {
        M::User { content, .. } => format!("user: {}", first_line(content, 64)),
        M::Assistant { content, tool_calls, .. } if content.is_empty() => {
            format!("assistant: {} tool call(s)", tool_calls.len())
        }
        M::Assistant { content, .. } => format!("assistant: {}", first_line(content, 64)),
        M::ToolResult { tool_name, is_error, .. } => {
            format!("tool({tool_name}): {}", if *is_error { "error" } else { "ok" })
        }
        M::BashExecution { command, exit_code, .. } => format!("!{command} (exit {exit_code})"),
        M::SystemNotice { text, .. } => format!("notice: {}", first_line(text, 50)),
    }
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

        let assistant = |content: &str, output| SessionMessage::Assistant {
            content: content.into(),
            thinking: String::new(),
            tool_calls: vec![],
            model: "gpt-4.1".into(),
            usage: TokenUsage { input: 10, output, total_tokens: 10 + output },
            timestamp: 2,
        };
        let u1 =
            s.append_message(SessionMessage::User { content: "hello".into(), timestamp: 1 })?;
        s.append_message(assistant("branch A", 5))?;
        assert!(s.switch_leaf(&u1));
        s.append_message(assistant("branch B", 8))?;

        assert_eq!(s.branch_messages().len(), 2);
        assert_eq!(s.tree_rows().len(), 3);
        assert_eq!(s.tree_rows()[2].depth, 1);
        let reopened = Session::open(&file)?;
        assert_eq!(reopened.header.version, 3);
        assert_eq!(reopened.entries.len(), 3);
        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    }
}
