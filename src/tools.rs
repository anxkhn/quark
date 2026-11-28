use anyhow::{Result, anyhow};
use regex::RegexBuilder;
use serde_json::{Value, json};
use similar::TextDiff;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use walkdir::WalkDir;

const MAX_OUTPUT_BYTES: usize = 48 * 1024;
const DEFAULT_READ_LINES: usize = 2000;

#[derive(Clone, Debug)]
pub struct ToolOutcome {
    pub output: String,
    pub diff: Option<String>,
    pub is_error: bool,
}

impl ToolOutcome {
    fn ok(output: String) -> Self {
        Self { output, diff: None, is_error: false }
    }
    fn ok_diff(output: String, diff: String) -> Self {
        Self { output, diff: Some(diff), is_error: false }
    }
    fn err(msg: impl Into<String>) -> Self {
        Self { output: msg.into(), diff: None, is_error: true }
    }
}

pub fn openai_tool_definitions() -> Value {
    json!([
        tool_spec("read", "Read file contents with optional 1-indexed line offset and limit.", json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to read (relative or absolute)" },
                "offset": { "type": "integer", "description": "1-indexed starting line number" },
                "limit": { "type": "integer", "description": "Maximum number of lines to read" }
            },
            "required": ["path"]
        })),
        tool_spec("write", "Create or overwrite a file, creating parent directories if needed.", json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to write (relative or absolute)" },
                "content": { "type": "string", "description": "File contents" }
            },
            "required": ["path", "content"]
        })),
        tool_spec("edit", "Make precise targeted text replacements in a file.", json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to edit" },
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": { "type": "string" },
                            "newText": { "type": "string" }
                        },
                        "required": ["oldText", "newText"]
                    }
                }
            },
            "required": ["path", "edits"]
        })),
        tool_spec("bash", "Execute a bash command in the current working directory.", json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command to execute" },
                "timeout": { "type": "number", "description": "Optional timeout in seconds" }
            },
            "required": ["command"]
        })),
        tool_spec("grep", "Search file contents with regex or literal pattern.", json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "glob": { "type": "string" },
                "ignoreCase": { "type": "boolean" },
                "literal": { "type": "boolean" },
                "limit": { "type": "integer" }
            },
            "required": ["pattern"]
        })),
        tool_spec("find", "Find files matching a pattern under a directory.", json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["pattern"]
        })),
        tool_spec("ls", "List directory contents.", json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "limit": { "type": "integer" }
            }
        }))
    ])
}

fn tool_spec(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters
        }
    })
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let clean = raw.strip_prefix('@').unwrap_or(raw);
    let p = Path::new(clean);
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

fn truncate_bytes(s: String, from_tail: bool) -> String {
    if s.len() <= MAX_OUTPUT_BYTES {
        return s;
    }
    if from_tail {
        let mut start = s.len() - MAX_OUTPUT_BYTES;
        while !s.is_char_boundary(start) {
            start += 1;
        }
        format!("...[truncated]...\n{}", &s[start..])
    } else {
        let mut end = MAX_OUTPUT_BYTES;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\n...[truncated]...", &s[..end])
    }
}

pub async fn execute_tool(name: &str, args: &Value, cwd: &Path) -> ToolOutcome {
    let res = match name {
        "read" => run_read(args, cwd),
        "write" => run_write(args, cwd),
        "edit" => run_edit(args, cwd),
        "bash" => run_bash(args, cwd).await,
        "grep" => run_grep(args, cwd),
        "find" => run_find(args, cwd),
        "ls" => run_ls(args, cwd),
        other => Err(anyhow!("unknown tool: {other}")),
    };
    match res {
        Ok(outcome) => outcome,
        Err(err) => ToolOutcome::err(format!("Error: {err}")),
    }
}

pub async fn run_shell_command(command: &str, cwd: &Path, timeout_secs: Option<f64>) -> Result<(String, i32)> {
    let mut cmd = Command::new("bash");
    cmd.arg("-lc").arg(command).current_dir(cwd);
    let fut = cmd.output();
    let out = if let Some(secs) = timeout_secs {
        tokio::time::timeout(Duration::from_secs_f64(secs.max(1.0)), fut)
            .await
            .map_err(|_| anyhow!("command timed out after {secs}s"))??
    } else {
        tokio::time::timeout(Duration::from_secs(120), fut)
            .await
            .map_err(|_| anyhow!("command timed out after 120s"))??
    };
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    Ok((truncate_bytes(combined, true), out.status.code().unwrap_or(-1)))
}

async fn run_bash(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let command = args["command"].as_str().ok_or_else(|| anyhow!("missing 'command'"))?;
    let timeout = args["timeout"].as_f64();
    let (output, code) = run_shell_command(command, cwd, timeout).await?;
    let text = if output.trim().is_empty() {
        format!("(no output, exit code {code})")
    } else if code == 0 {
        output
    } else {
        format!("{output}\n[exit code {code}]")
    };
    Ok(ToolOutcome {
        output: text,
        diff: None,
        is_error: code != 0,
    })
}

fn run_read(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let path = resolve_path(cwd, args["path"].as_str().ok_or_else(|| anyhow!("missing 'path'"))?);
    let content = fs::read_to_string(&path)?;
    let lines: Vec<&str> = content.lines().collect();
    let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(DEFAULT_READ_LINES as u64) as usize;
    let start = (offset - 1).min(lines.len());
    let end = (start + limit).min(lines.len());
    let mut out = String::new();
    for (idx, line) in lines[start..end].iter().enumerate() {
        out.push_str(&format!("{}: {}\n", start + idx + 1, line));
    }
    if end < lines.len() {
        out.push_str(&format!("[Showing lines {}-{} of {}. Use offset={} to continue.]", start + 1, end, lines.len(), end + 1));
    }
    Ok(ToolOutcome::ok(truncate_bytes(out, false)))
}

fn run_write(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let raw_path = args["path"].as_str().ok_or_else(|| anyhow!("missing 'path'"))?;
    let content = args["content"].as_str().ok_or_else(|| anyhow!("missing 'content'"))?;
    let path = resolve_path(cwd, raw_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, content)?;
    Ok(ToolOutcome::ok(format!("Wrote {} bytes to {}", content.len(), raw_path)))
}

/// Accepts the argument shapes models actually send, matching pi's edit normalizer:
/// `edits` as an array, a single object, or a JSON string, plus a top-level oldText/newText pair.
fn edit_pairs(args: &Value) -> Result<Vec<(String, String)>> {
    let pair = |item: &Value| -> Option<(String, String)> {
        Some((item["oldText"].as_str()?.to_string(), item["newText"].as_str()?.to_string()))
    };
    let edits = match &args["edits"] {
        Value::String(raw) => serde_json::from_str::<Value>(raw).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let mut pairs: Vec<(String, String)> = match &edits {
        Value::Array(items) => items.iter().filter_map(pair).collect(),
        Value::Object(_) => pair(&edits).into_iter().collect(),
        _ => Vec::new(),
    };
    pairs.extend(pair(args));
    if pairs.is_empty() {
        return Err(anyhow!("Edit tool input is invalid. edits must contain at least one replacement."));
    }
    Ok(pairs)
}

fn run_edit(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let raw_path = args["path"].as_str().ok_or_else(|| anyhow!("missing 'path'"))?;
    let path = resolve_path(cwd, raw_path);
    let original = fs::read_to_string(&path)?;

    let mut updated = original.clone();
    for (old, new) in edit_pairs(args)? {
        let count = updated.matches(old.as_str()).count();
        if count == 0 {
            return Err(anyhow!("oldText not found in {raw_path}"));
        }
        if count > 1 {
            return Err(anyhow!("oldText matched {count} times in {raw_path}; must be unique"));
        }
        updated = updated.replacen(old.as_str(), &new, 1);
    }

    fs::write(&path, &updated)?;
    let diff = TextDiff::from_lines(&original, &updated)
        .unified_diff()
        .header(raw_path, raw_path)
        .to_string();
    Ok(ToolOutcome::ok_diff(format!("Edited {raw_path}"), truncate_bytes(diff, false)))
}

fn run_grep(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let pattern = args["pattern"].as_str().ok_or_else(|| anyhow!("missing 'pattern'"))?;
    let root = args["path"].as_str().map(|p| resolve_path(cwd, p)).unwrap_or_else(|| cwd.to_path_buf());
    let ignore_case = args["ignoreCase"].as_bool().unwrap_or(false);
    let literal = args["literal"].as_bool().unwrap_or(false);
    let limit = args["limit"].as_u64().unwrap_or(100) as usize;
    let glob_filter = args["glob"].as_str();

    let pat = if literal { regex::escape(pattern) } else { pattern.to_string() };
    let re = RegexBuilder::new(&pat).case_insensitive(ignore_case).build()?;

    let mut matches = Vec::new();
    for entry in WalkDir::new(&root).into_iter().filter_entry(|e| !is_ignored_dir(e.path())).flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(cwd).unwrap_or(entry.path());
        if let Some(g) = glob_filter
            && !simple_glob_match(g, &rel.to_string_lossy())
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else { continue };
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                matches.push(format!("{}:{}: {}", rel.display(), i + 1, line.chars().take(240).collect::<String>()));
                if matches.len() >= limit {
                    break;
                }
            }
        }
        if matches.len() >= limit {
            break;
        }
    }
    let out = if matches.is_empty() { "No matches found.".into() } else { matches.join("\n") };
    Ok(ToolOutcome::ok(truncate_bytes(out, false)))
}

fn run_find(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let pattern = args["pattern"].as_str().ok_or_else(|| anyhow!("missing 'pattern'"))?;
    let root = args["path"].as_str().map(|p| resolve_path(cwd, p)).unwrap_or_else(|| cwd.to_path_buf());
    let limit = args["limit"].as_u64().unwrap_or(500) as usize;
    let mut found = Vec::new();
    for entry in WalkDir::new(&root).into_iter().filter_entry(|e| !is_ignored_dir(e.path())).flatten() {
        let rel = entry.path().strip_prefix(&root).unwrap_or(entry.path());
        let rel_str = rel.to_string_lossy();
        if rel_str.is_empty() {
            continue;
        }
        if simple_glob_match(pattern, &rel_str) {
            found.push(if entry.file_type().is_dir() { format!("{rel_str}/") } else { rel_str.into_owned() });
            if found.len() >= limit {
                break;
            }
        }
    }
    found.sort();
    let out = if found.is_empty() { "No files found.".into() } else { found.join("\n") };
    Ok(ToolOutcome::ok(truncate_bytes(out, false)))
}

fn run_ls(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let dir = args["path"].as_str().map(|p| resolve_path(cwd, p)).unwrap_or_else(|| cwd.to_path_buf());
    let limit = args["limit"].as_u64().unwrap_or(500) as usize;
    let mut entries = Vec::new();
    for item in fs::read_dir(&dir)?.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        let suffix = if item.file_type().map(|t| t.is_dir()).unwrap_or(false) { "/" } else { "" };
        entries.push(format!("{name}{suffix}"));
    }
    entries.sort_by_key(|a| a.to_lowercase());
    entries.truncate(limit);
    Ok(ToolOutcome::ok(entries.join("\n")))
}

fn is_ignored_dir(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(".git" | "node_modules" | "target" | ".next" | "dist")
    )
}

fn simple_glob_match(pattern: &str, text: &str) -> bool {
    let pat = if !pattern.contains('/') {
        let name = text.rsplit('/').next().unwrap_or(text);
        return glob_to_regex(pattern).is_match(name);
    } else {
        pattern
    };
    glob_to_regex(pat).is_match(text)
}

fn glob_to_regex(glob: &str) -> regex::Regex {
    let mut re = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                re.push_str(".*");
                i += 2;
                if chars.get(i) == Some(&'/') {
                    i += 1;
                }
            }
            '*' => {
                re.push_str("[^/]*");
                i += 1;
            }
            '?' => {
                re.push('.');
                i += 1;
            }
            c => {
                re.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }
    re.push('$');
    regex::Regex::new(&re).unwrap_or_else(|_| regex::Regex::new(".*").unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn all_seven_tools_work_end_to_end() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("quark-tools-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;

        let w = execute_tool("write", &json!({"path": "hello.txt", "content": "alpha\nbeta\ngamma\n"}), &dir).await;
        assert!(!w.is_error);

        let r = execute_tool("read", &json!({"path": "hello.txt", "offset": 2, "limit": 1}), &dir).await;
        assert!(r.output.contains("2: beta"));

        let e = execute_tool("edit", &json!({"path": "hello.txt", "edits": [{"oldText": "beta", "newText": "BETA"}]}), &dir).await;
        assert!(!e.is_error);
        assert!(e.diff.as_deref().unwrap_or("").contains("+BETA"));

        let g = execute_tool("grep", &json!({"pattern": "BETA"}), &dir).await;
        assert!(g.output.contains("hello.txt:2: BETA"));

        let f = execute_tool("find", &json!({"pattern": "*.txt"}), &dir).await;
        assert!(f.output.contains("hello.txt"));

        let l = execute_tool("ls", &json!({}), &dir).await;
        assert!(l.output.contains("hello.txt"));

        let b = execute_tool("bash", &json!({"command": "echo hi-pi"}), &dir).await;
        assert!(!b.is_error && b.output.contains("hi-pi"));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn edit_accepts_loose_argument_shapes() -> Result<()> {
        let one = json!({"oldText": "a", "newText": "b"});
        assert_eq!(edit_pairs(&json!({"edits": [one.clone()]}))?.len(), 1);
        assert_eq!(edit_pairs(&json!({"edits": one.clone()}))?.len(), 1);
        assert_eq!(edit_pairs(&json!({"edits": "[{\"oldText\":\"a\",\"newText\":\"b\"}]"}))?.len(), 1);
        assert_eq!(edit_pairs(&json!({"edits": [one], "oldText": "c", "newText": "d"}))?.len(), 2);
        assert!(edit_pairs(&json!({"edits": "not json"})).is_err());
        Ok(())
    }
}
