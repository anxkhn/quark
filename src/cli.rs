use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, ValueEnum};
use reqwest::Client;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;

use crate::agent::{AgentConfig, AgentEvent, run_agent_loop};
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
#[command(name = "quark", version, about = "Quark: a native Rust + GPUI coding agent")]
pub struct Cli {
    /// Non-interactive print mode (alias for --mode text)
    #[arg(short = 'p', long = "print")]
    pub print: bool,
    /// Execution mode: interactive (GPUI), text, json, or rpc
    #[arg(long, value_enum, default_value_t = RunMode::Interactive)]
    pub mode: RunMode,
    /// Model ID
    #[arg(long, default_value = "gpt-4.1")]
    pub model: String,
    /// Provider override (github-copilot, openai, openrouter)
    #[arg(long)]
    pub provider: Option<String>,
    /// Thinking level: off, minimal, low, medium, high, xhigh, max
    #[arg(long, default_value = "medium")]
    pub thinking: String,
    /// Context window: short or long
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
    /// Open a dialog on start (model, tree, settings, hotkeys)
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
        self.cwd.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_else(|| ".".into())
    }

    pub fn initial_prompt(&self) -> Option<String> {
        Some(self.prompt.join(" ").trim().to_string()).filter(|p| !p.is_empty())
    }
}

pub fn load_or_create_session(cli: &Cli, cwd: &Path) -> Result<Session> {
    if let Some(path) = &cli.session {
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
    let client = Client::new();
    let mut cfg = AgentConfig {
        auth: resolve_auth(&client, cli.provider.as_deref()).await?,
        client,
        model: cli.model.clone(),
        thinking: cli.thinking.clone(),
        context: ContextMode::from_str(&cli.context),
        cwd: cli.resolved_cwd(),
    };
    let models = fetch_models(&cfg.client, &cfg.auth).await;
    if !models.is_empty()
        && !models.iter().any(|m| m.id == cfg.model && !m.supported_efforts.is_empty())
    {
        cfg.thinking = "off".into();
    }
    let mut session = load_or_create_session(&cli, &cfg.cwd)?;
    match cli.effective_mode() {
        RunMode::Rpc => run_rpc(&cli, &cfg, session, models.len()).await,
        mode => {
            let prompt = cli.initial_prompt().context("no prompt given")?;
            run_prompt(&cfg, &mut session, &prompt, mode == RunMode::Json).await
        }
    }
}

/// Runs one prompt and saves each message to the session. Prints the reply text, or one JSON
/// event per line.
async fn run_prompt(
    cfg: &AgentConfig,
    session: &mut Session,
    prompt: &str,
    json: bool,
) -> Result<()> {
    let timestamp = Utc::now().timestamp_millis();
    session.append_message(SessionMessage::User { content: prompt.into(), timestamp })?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run_agent_loop(cfg.clone(), session.branch_messages(), cancel, tx));
    let mut out = io::stdout();
    while let Some(ev) = rx.recv().await {
        let event = match &ev {
            AgentEvent::TextDelta(t) => json!({ "type": "text_delta", "delta": t }),
            AgentEvent::ThinkingDelta(t) => json!({ "type": "thinking_delta", "delta": t }),
            AgentEvent::ToolStart(call) => json!({
                "type": "tool_start", "id": call.id, "name": call.name, "args": call.arguments
            }),
            AgentEvent::Message(msg) => {
                session.append_message(msg.clone())?;
                let SessionMessage::ToolResult {
                    tool_call_id, tool_name, content, is_error, ..
                } = msg
                else {
                    continue;
                };
                json!({
                    "type": "tool_done", "id": tool_call_id, "name": tool_name,
                    "isError": is_error, "output": content
                })
            }
            AgentEvent::Error(err) => json!({ "type": "error", "message": err }),
            AgentEvent::Done => json!({ "type": "done" }),
        };
        match (&ev, json) {
            (_, true) => writeln!(out, "{event}")?,
            (AgentEvent::TextDelta(t), false) => write!(out, "{t}")?,
            (AgentEvent::Error(err), false) => eprintln!("\nError: {err}"),
            (AgentEvent::Done, false) => writeln!(out)?,
            _ => {}
        }
        out.flush()?;
        if matches!(ev, AgentEvent::Done) {
            break;
        }
    }
    task.await?;
    Ok(())
}

/// Reads one JSON command per line on stdin: get_state, new_session, or prompt.
async fn run_rpc(cli: &Cli, cfg: &AgentConfig, mut session: Session, models: usize) -> Result<()> {
    for line in io::stdin().lock().lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()) {
        let cmd: Value = serde_json::from_str(&line).unwrap_or_default();
        let reply = match cmd["type"].as_str() {
            Some("get_state") => json!({
                "type": "state", "sessionId": session.header.id, "model": cfg.model,
                "provider": cfg.auth.provider, "thinking": cfg.thinking, "modelsCount": models,
                "messages": session.branch_messages().len(),
            }),
            Some("new_session") => {
                session = Session::new(&cfg.cwd, !cli.no_session)?;
                json!({ "type": "session_created", "sessionId": session.header.id })
            }
            Some("prompt") => {
                if let Some(msg) = cmd["message"].as_str() {
                    run_prompt(cfg, &mut session, msg, true).await?;
                }
                continue;
            }
            None if cmd.is_null() => json!({ "type": "error", "message": "invalid json" }),
            _ => {
                json!({ "type": "error", "message": format!("unknown command {}", cmd["type"]) })
            }
        };
        println!("{reply}");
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
