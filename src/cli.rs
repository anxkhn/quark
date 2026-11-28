use anyhow::Result;
use chrono::Utc;
use clap::{Parser, ValueEnum};
use reqwest::Client;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;

use crate::agent::{AgentEvent, run_agent_loop};
use crate::auth::{ContextMode, fetch_models, resolve_auth};
use crate::session::{Session, SessionMessage};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RunMode {
    Interactive,
    Text,
    Json,
    Rpc,
}

#[derive(Parser, Debug, Clone)]
#[command(name = "quark", version, about = "Quark: fast native Rust + GPUI coding agent")]
pub struct Cli {
    /// Non-interactive print mode (alias for --mode text)
    #[arg(short = 'p', long = "print")]
    pub print: bool,

    /// Execution mode: interactive (GPUI), text, json, or rpc
    #[arg(long, value_enum, default_value_t = RunMode::Interactive)]
    pub mode: RunMode,

    /// Model ID (e.g. gpt-4.1, claude-sonnet-4, gpt-5)
    #[arg(long, default_value = "gpt-4.1")]
    pub model: String,

    /// Provider override (github-copilot, openai, openrouter)
    #[arg(long)]
    pub provider: Option<String>,

    /// Thinking level: off, minimal, low, medium, high, xhigh, max
    #[arg(long, default_value = "medium")]
    pub thinking: String,

    /// Context window tier: short (cheaper default) or long (extended 1M context)
    #[arg(long, default_value = "short")]
    pub context: String,

    /// Theme: dark or light
    #[arg(long, default_value = "dark")]
    pub theme: String,

    /// Continue the most recent session for this directory
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,

    /// Open a specific JSONL session file
    #[arg(long)]
    pub session: Option<PathBuf>,

    /// Disable session persistence
    #[arg(long)]
    pub no_session: bool,

    /// Working directory
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Open an initial UI overlay (model, tree, resume, settings, hotkeys)
    #[arg(long)]
    pub overlay: Option<String>,

    /// Initial prompt text
    #[arg(trailing_var_arg = true)]
    pub prompt: Vec<String>,
}

impl Cli {
    pub fn effective_mode(&self) -> RunMode {
        if self.print { RunMode::Text } else { self.mode }
    }

    pub fn resolved_cwd(&self) -> PathBuf {
        self.cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    pub fn initial_prompt(&self) -> Option<String> {
        let joined = self.prompt.join(" ").trim().to_string();
        if joined.is_empty() { None } else { Some(joined) }
    }
}

pub fn load_or_create_session(cli: &Cli, cwd: &std::path::Path) -> Result<Session> {
    if let Some(ref path) = cli.session {
        return Session::open(path);
    }
    if cli.continue_session
        && let Some(latest) = Session::list_for_cwd(cwd).into_iter().next()
    {
        return Session::open(&latest.path);
    }
    Session::new(cwd, !cli.no_session)
}

pub async fn run_headless(cli: Cli) -> Result<()> {
    let cwd = cli.resolved_cwd();
    let client = Client::new();
    let auth = resolve_auth(&client, cli.provider.as_deref()).await?;
    let mut session = load_or_create_session(&cli, &cwd)?;
    let mode = cli.effective_mode();

    if mode == RunMode::Rpc {
        return run_rpc_loop(cli, client, auth, cwd, session).await;
    }

    let prompt = cli
        .initial_prompt()
        .ok_or_else(|| anyhow::anyhow!("No prompt provided for {:?} mode", mode))?;

    run_single_prompt(
        &client,
        &auth,
        &cli.model,
        &cli.thinking,
        ContextMode::from_str(&cli.context),
        &cwd,
        &mut session,
        prompt,
        mode == RunMode::Json,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_single_prompt(
    client: &Client,
    auth: &crate::auth::ResolvedAuth,
    model: &str,
    thinking: &str,
    context_mode: ContextMode,
    cwd: &std::path::Path,
    session: &mut Session,
    prompt: String,
    json_mode: bool,
) -> Result<()> {
    session.append_message(SessionMessage::User {
        content: prompt,
        timestamp: Utc::now().timestamp_millis(),
    })?;
    let history = session.branch_messages();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let handle = tokio::spawn(run_agent_loop(
        client.clone(),
        auth.clone(),
        model.to_string(),
        thinking.to_string(),
        context_mode,
        cwd.to_path_buf(),
        history,
        cancel,
        tx,
    ));

    let mut stdout = io::stdout();
    while let Some(ev) = rx.recv().await {
        match ev {
            AgentEvent::TextDelta(t) => {
                if json_mode {
                    writeln!(stdout, "{}", json!({"type": "text_delta", "delta": t}))?;
                } else {
                    write!(stdout, "{t}")?;
                }
                stdout.flush()?;
            }
            AgentEvent::ThinkingDelta(t) => {
                if json_mode {
                    writeln!(stdout, "{}", json!({"type": "thinking_delta", "delta": t}))?;
                    stdout.flush()?;
                }
            }
            AgentEvent::ToolStart { id, name, args } => {
                if json_mode {
                    writeln!(stdout, "{}", json!({"type": "tool_start", "id": id, "name": name, "args": args}))?;
                    stdout.flush()?;
                }
            }
            AgentEvent::ToolDone { id, name, output, diff, is_error } => {
                let _ = session.append_message(SessionMessage::ToolResult {
                    tool_call_id: id.clone(),
                    tool_name: name.clone(),
                    content: output.clone(),
                    diff: diff.clone(),
                    is_error,
                    timestamp: Utc::now().timestamp_millis(),
                });
                if json_mode {
                    writeln!(stdout, "{}", json!({"type": "tool_done", "id": id, "name": name, "isError": is_error, "output": output}))?;
                    stdout.flush()?;
                }
            }
            AgentEvent::AssistantMessage(msg) => {
                let _ = session.append_message(msg);
            }
            AgentEvent::Error(err) => {
                if json_mode {
                    writeln!(stdout, "{}", json!({"type": "error", "message": err}))?;
                } else {
                    eprintln!("\nError: {err}");
                }
            }
            AgentEvent::Done => {
                if json_mode {
                    writeln!(stdout, "{}", json!({"type": "done"}))?;
                } else {
                    writeln!(stdout)?;
                }
                stdout.flush()?;
                break;
            }
        }
    }
    let _ = handle.await;
    Ok(())
}

async fn run_rpc_loop(
    cli: Cli,
    client: Client,
    auth: crate::auth::ResolvedAuth,
    cwd: PathBuf,
    mut session: Session,
) -> Result<()> {
    let models = fetch_models(&client, &auth).await;
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(cmd) = serde_json::from_str::<Value>(&line) else {
            writeln!(stdout, "{}", json!({"type": "error", "message": "invalid json"}))?;
            continue;
        };
        match cmd["type"].as_str().unwrap_or("") {
            "get_state" => {
                writeln!(
                    stdout,
                    "{}",
                    json!({
                        "type": "state",
                        "sessionId": session.header.id,
                        "model": cli.model,
                        "provider": auth.provider,
                        "thinking": cli.thinking,
                        "modelsCount": models.len(),
                        "messages": session.branch_messages().len(),
                    })
                )?;
                stdout.flush()?;
            }
            "new_session" => {
                session = Session::new(&cwd, !cli.no_session)?;
                writeln!(stdout, "{}", json!({"type": "session_created", "sessionId": session.header.id}))?;
                stdout.flush()?;
            }
            "prompt" => {
                if let Some(msg) = cmd["message"].as_str() {
                    run_single_prompt(
                        &client,
                        &auth,
                        &cli.model,
                        &cli.thinking,
                        ContextMode::from_str(&cli.context),
                        &cwd,
                        &mut session,
                        msg.to_string(),
                        true,
                    )
                    .await?;
                }
            }
            other => {
                writeln!(stdout, "{}", json!({"type": "error", "message": format!("unknown rpc command: {other}")}))?;
                stdout.flush()?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_print_and_json_flags() {
        let cli = Cli::parse_from(["quark", "-p", "--model", "gpt-4.1", "hello", "world"]);
        assert_eq!(cli.effective_mode(), RunMode::Text);
        assert_eq!(cli.initial_prompt().as_deref(), Some("hello world"));
    }
}
