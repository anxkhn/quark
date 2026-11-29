use anyhow::{Result, anyhow, bail};
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};
use similar::TextDiff;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const MAX_OUTPUT_BYTES: usize = 48 * 1024;

#[derive(Clone, Debug)]
pub struct ToolOutcome {
    pub output: String,
    pub diff: Option<String>,
    pub is_error: bool,
}

fn ok(output: String) -> Result<ToolOutcome> {
    Ok(ToolOutcome { output, diff: None, is_error: false })
}

/// The seven tools as OpenAI function definitions. Parameters are `name:type`, where the type
/// defaults to string and a trailing `!` marks the parameter as required.
pub fn openai_tool_definitions() -> Value {
    let tools = [
        ("read", "path! offset:integer limit:integer", "Read a file. offset is 1-indexed."),
        ("write", "path! content!", "Create or overwrite a file, creating parent folders."),
        (
            "edit",
            "path! edits!:array",
            "Replace exact text in a file. Each oldText must be unique.",
        ),
        ("bash", "command! timeout:number", "Run a bash command. timeout is in seconds."),
        (
            "grep",
            "pattern! path glob ignoreCase:boolean literal:boolean limit:integer",
            "Search file contents with a regex, skipping files in .gitignore.",
        ),
        (
            "find",
            "pattern! path limit:integer",
            "Find files by glob, skipping files in .gitignore.",
        ),
        ("ls", "path limit:integer", "List a directory."),
    ];
    let edit = json!({ "type": "object", "required": ["oldText", "newText"],
        "properties": { "oldText": { "type": "string" }, "newText": { "type": "string" } } });
    let to_spec = |(name, params, description): (&str, &str, &str)| {
        let (mut properties, mut required) = (serde_json::Map::new(), Vec::new());
        for param in params.split(' ') {
            let (param, ty) = param.split_once(':').unwrap_or((param, "string"));
            let param = param.strip_suffix('!').inspect(|p| required.push(*p)).unwrap_or(param);
            let schema = json!({ "type": ty });
            let schema = if ty == "array" { json!({ "type": ty, "items": edit }) } else { schema };
            properties.insert(param.into(), schema);
        }
        let parameters =
            json!({ "type": "object", "properties": properties, "required": required });
        let function =
            json!({ "name": name, "description": description, "parameters": parameters });
        json!({ "type": "function", "function": function })
    };
    tools.into_iter().map(to_spec).collect()
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    cwd.join(raw.strip_prefix('@').unwrap_or(raw))
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key].as_str().ok_or_else(|| anyhow!("missing '{key}'"))
}

/// Keeps output under MAX_OUTPUT_BYTES: the end of command output, the start of anything else.
fn truncate(s: String, keep_tail: bool) -> String {
    if s.len() <= MAX_OUTPUT_BYTES {
        s
    } else if keep_tail {
        format!("...[truncated]...\n{}", &s[s.ceil_char_boundary(s.len() - MAX_OUTPUT_BYTES)..])
    } else {
        format!("{}\n...[truncated]...", &s[..s.floor_char_boundary(MAX_OUTPUT_BYTES)])
    }
}

/// One result per line, or a note when there are none.
fn list(items: Vec<String>, empty: &str) -> Result<ToolOutcome> {
    ok(truncate(if items.is_empty() { empty.into() } else { items.join("\n") }, false))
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
    res.unwrap_or_else(|e| ToolOutcome {
        output: format!("Error: {e}"),
        diff: None,
        is_error: true,
    })
}

pub async fn run_shell_command(
    command: &str,
    cwd: &Path,
    timeout: Option<f64>,
) -> Result<(String, i32)> {
    let secs = timeout.unwrap_or(120.0).max(1.0);
    let run = Command::new("bash").arg("-lc").arg(command).current_dir(cwd).output();
    let out = tokio::time::timeout(Duration::from_secs_f64(secs), run)
        .await
        .map_err(|_| anyhow!("command timed out after {secs}s"))??;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !text.is_empty() && !stderr.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&stderr);
    Ok((truncate(text, true), out.status.code().unwrap_or(-1)))
}

async fn run_bash(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let (output, code) =
        run_shell_command(arg(args, "command")?, cwd, args["timeout"].as_f64()).await?;
    let output = match (output.trim().is_empty(), code) {
        (true, _) => format!("(no output, exit code {code})"),
        (false, 0) => output,
        (false, _) => format!("{output}\n[exit code {code}]"),
    };
    Ok(ToolOutcome { output, diff: None, is_error: code != 0 })
}

fn run_read(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let content = fs::read_to_string(resolve_path(cwd, arg(args, "path")?))?;
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    let start = (args["offset"].as_u64().unwrap_or(1).max(1) as usize - 1).min(total);
    let end = (start + args["limit"].as_u64().unwrap_or(2000) as usize).min(total);
    let mut out: String = (start..end).map(|i| format!("{}: {}\n", i + 1, lines[i])).collect();
    if end < total {
        out += &format!(
            "[Showing lines {}-{end} of {total}. Use offset={} to continue.]",
            start + 1,
            end + 1
        );
    }
    ok(truncate(out, false))
}

fn run_write(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let (raw_path, content) = (arg(args, "path")?, arg(args, "content")?);
    let path = resolve_path(cwd, raw_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, content)?;
    ok(format!("Wrote {} bytes to {raw_path}", content.len()))
}

/// Accepts the argument shapes models actually send, matching pi's edit normalizer: `edits` as
/// an array, a single object, or a JSON string, plus a top-level oldText/newText pair.
fn edit_pairs(args: &Value) -> Result<Vec<(String, String)>> {
    let pair =
        |item: &Value| Some((item["oldText"].as_str()?.into(), item["newText"].as_str()?.into()));
    let edits = match &args["edits"] {
        Value::String(raw) => serde_json::from_str(raw).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let mut pairs: Vec<_> = match &edits {
        Value::Array(items) => items.iter().filter_map(pair).collect(),
        _ => pair(&edits).into_iter().collect(),
    };
    pairs.extend(pair(args));
    if pairs.is_empty() {
        bail!("Edit tool input is invalid. edits needs at least one oldText/newText pair.");
    }
    Ok(pairs)
}

fn run_edit(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let raw_path = arg(args, "path")?;
    let path = resolve_path(cwd, raw_path);
    let original = fs::read_to_string(&path)?;
    let mut updated = original.clone();
    for (old, new) in edit_pairs(args)? {
        match updated.matches(old.as_str()).count() {
            0 => bail!("oldText not found in {raw_path}"),
            1 => updated = updated.replacen(old.as_str(), &new, 1),
            n => bail!("oldText matched {n} times in {raw_path}; it must be unique"),
        }
    }
    fs::write(&path, &updated)?;
    let diff = TextDiff::from_lines(&original, &updated)
        .unified_diff()
        .header(raw_path, raw_path)
        .to_string();
    let output = format!("Edited {raw_path}");
    Ok(ToolOutcome { output, diff: Some(truncate(diff, false)), is_error: false })
}

/// A glob without `/` matches file names at any depth, like `*.rs`. One with `/` matches the
/// path relative to the search root.
fn glob(pattern: &str) -> Result<(GlobMatcher, bool)> {
    let matcher = GlobBuilder::new(pattern).literal_separator(true).build()?.compile_matcher();
    Ok((matcher, pattern.contains('/')))
}

fn glob_matches((matcher, whole_path): &(GlobMatcher, bool), rel: &Path) -> bool {
    matcher.is_match(if *whole_path {
        rel.as_os_str()
    } else {
        rel.file_name().unwrap_or_default()
    })
}

fn search_root(args: &Value, cwd: &Path) -> PathBuf {
    args["path"].as_str().map_or_else(|| cwd.to_path_buf(), |p| resolve_path(cwd, p))
}

fn run_grep(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let pattern = arg(args, "pattern")?;
    let pattern = if args["literal"] == true { regex::escape(pattern) } else { pattern.into() };
    let re = RegexBuilder::new(&pattern).case_insensitive(args["ignoreCase"] == true).build()?;
    let filter = args["glob"].as_str().map(glob).transpose()?;
    let limit = args["limit"].as_u64().unwrap_or(100) as usize;
    let mut matches = Vec::new();
    for entry in WalkBuilder::new(search_root(args, cwd)).build().flatten() {
        let rel = entry.path().strip_prefix(cwd).unwrap_or(entry.path());
        let wanted = filter.as_ref().is_none_or(|g| glob_matches(g, rel));
        let Some(text) = wanted.then(|| fs::read_to_string(entry.path()).ok()).flatten() else {
            continue;
        };
        for (i, line) in text.lines().enumerate().filter(|(_, line)| re.is_match(line)) {
            let line: String = line.chars().take(240).collect();
            matches.push(format!("{}:{}: {line}", rel.display(), i + 1));
        }
        if matches.len() >= limit {
            matches.truncate(limit);
            break;
        }
    }
    list(matches, "No matches found.")
}

fn run_find(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let matcher = glob(arg(args, "pattern")?)?;
    let root = search_root(args, cwd);
    let mut found = Vec::new();
    for entry in WalkBuilder::new(&root).build().flatten().filter(|e| e.depth() > 0) {
        let rel = entry.path().strip_prefix(&root).unwrap_or(entry.path());
        if glob_matches(&matcher, rel) {
            let slash = if entry.file_type().is_some_and(|t| t.is_dir()) { "/" } else { "" };
            found.push(format!("{}{slash}", rel.display()));
        }
    }
    found.sort();
    found.truncate(args["limit"].as_u64().unwrap_or(500) as usize);
    list(found, "No files found.")
}

fn run_ls(args: &Value, cwd: &Path) -> Result<ToolOutcome> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(search_root(args, cwd))?.flatten() {
        let slash = if entry.file_type().is_ok_and(|t| t.is_dir()) { "/" } else { "" };
        entries.push(format!("{}{slash}", entry.file_name().to_string_lossy()));
    }
    entries.sort_by_key(|a| a.to_lowercase());
    entries.truncate(args["limit"].as_u64().unwrap_or(500) as usize);
    list(entries, "(empty)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn all_seven_tools_work_end_to_end() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("quark-tools-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;

        let w = execute_tool(
            "write",
            &json!({"path": "hello.txt", "content": "alpha\nbeta\ngamma\n"}),
            &dir,
        )
        .await;
        assert!(!w.is_error);

        let r = execute_tool("read", &json!({"path": "hello.txt", "offset": 2, "limit": 1}), &dir)
            .await;
        assert!(r.output.contains("2: beta"));

        let e = execute_tool(
            "edit",
            &json!({"path": "hello.txt", "edits": [{"oldText": "beta", "newText": "BETA"}]}),
            &dir,
        )
        .await;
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
        assert_eq!(
            edit_pairs(&json!({"edits": "[{\"oldText\":\"a\",\"newText\":\"b\"}]"}))?.len(),
            1
        );
        assert_eq!(edit_pairs(&json!({"edits": [one], "oldText": "c", "newText": "d"}))?.len(), 2);
        assert!(edit_pairs(&json!({"edits": "not json"})).is_err());
        Ok(())
    }

    #[test]
    fn globs_match_names_anywhere_and_paths_from_the_root() -> Result<()> {
        assert!(glob_matches(&glob("*.rs")?, Path::new("src/deep/main.rs")));
        assert!(glob_matches(&glob("src/**/*.rs")?, Path::new("src/deep/main.rs")));
        assert!(!glob_matches(&glob("src/*.rs")?, Path::new("src/deep/main.rs")));
        Ok(())
    }
}
