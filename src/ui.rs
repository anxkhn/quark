use chrono::Utc;
use gpui::prelude::*;
use gpui::*;
use reqwest::Client;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

use crate::agent::{AgentEvent, run_agent_loop};
use crate::auth::{ModelInfo, ResolvedAuth, default_models, fetch_models, resolve_auth};
use crate::cli::{Cli, load_or_create_session};
use crate::session::{EntryPayload, Session, SessionMessage, SessionSummary};
use crate::theme::Theme;
use crate::tools::run_shell_command;

const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

const SLASH_COMMANDS: [(&str, &str); 15] = [
    ("model", "Open model selector or set model: /model <id>"),
    ("thinking", "Set thinking level: off|minimal|low|medium|high|xhigh|max"),
    ("tree", "Navigate session tree and switch branches"),
    ("resume", "Resume a saved session in this directory"),
    ("new", "Start a fresh JSONL v3 session"),
    ("name", "Set session display name: /name <title>"),
    ("session", "Show session info, path, and token stats"),
    ("export", "Export session to HTML: /export [path]"),
    ("compact", "Compact session context with a summary marker"),
    ("copy", "Copy last assistant response to clipboard"),
    ("theme", "Toggle or select theme: /theme dark|light"),
    ("settings", "Open settings panel"),
    ("hotkeys", "Show keyboard shortcuts"),
    ("login", "Show authentication status and Copilot source"),
    ("quit", "Quit Quark"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Overlay {
    Model,
    Tree,
    Resume,
    Settings,
    Hotkeys,
}

#[derive(Clone, Debug)]
struct LiveTool {
    name: String,
    args_preview: String,
}

pub struct QuarkView {
    rt: Arc<tokio::runtime::Runtime>,
    client: Client,
    cwd: PathBuf,
    git_branch: Option<String>,
    theme: Theme,
    auth: Option<ResolvedAuth>,
    auth_status: String,
    models: Vec<ModelInfo>,
    model_id: String,
    thinking_level: String,
    session: Session,
    saved_sessions: Vec<SessionSummary>,

    input: String,
    history: Vec<String>,
    history_idx: Option<usize>,

    streaming: bool,
    stream_text: String,
    stream_thinking: String,
    active_tool: Option<LiveTool>,
    cancel_flag: Arc<AtomicBool>,

    show_thinking: bool,
    expand_tools: bool,
    overlay: Option<Overlay>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
}

fn detect_git_branch(cwd: &std::path::Path) -> Option<String> {
    let out = StdCommand::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

impl QuarkView {
    pub fn new(cli: Cli, cx: &mut Context<Self>) -> Self {
        let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
        let client = Client::new();
        let cwd = cli.resolved_cwd();
        let git_branch = detect_git_branch(&cwd);
        let theme = Theme::by_name(&cli.theme);
        let session = load_or_create_session(&cli, &cwd)
            .unwrap_or_else(|_| Session::new(&cwd, false).expect("ephemeral session"));
        let saved_sessions = Session::list_for_cwd(&cwd);

        let initial_overlay = cli.overlay.as_deref().and_then(|o| match o {
            "model" => Some(Overlay::Model),
            "tree" => Some(Overlay::Tree),
            "resume" => Some(Overlay::Resume),
            "settings" => Some(Overlay::Settings),
            "hotkeys" => Some(Overlay::Hotkeys),
            _ => None,
        });
        let initial_prompt = cli.initial_prompt();
        let preferred_provider = cli.provider.clone();

        let view = Self {
            rt: rt.clone(),
            client: client.clone(),
            cwd,
            git_branch,
            theme,
            auth: None,
            auth_status: "Connecting to GitHub Copilot...".into(),
            models: default_models("github-copilot"),
            model_id: cli.model,
            thinking_level: cli.thinking,
            session,
            saved_sessions,
            input: String::new(),
            history: Vec::new(),
            history_idx: None,
            streaming: false,
            stream_text: String::new(),
            stream_thinking: String::new(),
            active_tool: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            show_thinking: true,
            expand_tools: true,
            overlay: initial_overlay,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
        };

        // Resolve auth + model catalog asynchronously, then auto-submit initial prompt if provided.
        let (tx, mut rx) = mpsc::unbounded_channel();
        rt.spawn(async move {
            let auth_res = resolve_auth(&client, preferred_provider.as_deref()).await;
            match auth_res {
                Ok(auth) => {
                    let models = fetch_models(&client, &auth).await;
                    let _ = tx.send(Ok((auth, models)));
                }
                Err(err) => {
                    let _ = tx.send(Err(err.to_string()));
                }
            }
        });

        cx.spawn(async move |this, cx| {
            if let Some(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok((auth, models)) => {
                            this.auth_status = format!("{} ({})", auth.provider, auth.source);
                            if !models.is_empty() && !models.iter().any(|m| m.id == this.model_id) {
                                this.model_id = models[0].id.clone();
                            }
                            this.models = models;
                            this.auth = Some(auth);
                            if let Some(prompt) = initial_prompt {
                                this.submit_text(prompt, cx);
                            }
                        }
                        Err(err) => {
                            this.auth_status = format!("Auth error: {err}");
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();

        view.scroll_handle.scroll_to_bottom();
        view
    }

    fn notice(&mut self, text: impl Into<String>, is_error: bool) {
        let _ = self.session.append_message(SessionMessage::SystemNotice {
            text: text.into(),
            is_error,
            timestamp: Utc::now().timestamp_millis(),
        });
        self.scroll_handle.scroll_to_bottom();
    }

    fn cycle_thinking(&mut self, cx: &mut Context<Self>) {
        let pos = THINKING_LEVELS
            .iter()
            .position(|&l| l == self.thinking_level)
            .unwrap_or(0);
        self.thinking_level = THINKING_LEVELS[(pos + 1) % THINKING_LEVELS.len()].to_string();
        let _ = self.session.append(EntryPayload::ThinkingLevelChange {
            thinking_level: self.thinking_level.clone(),
        });
        cx.notify();
    }

    fn cycle_model(&mut self, cx: &mut Context<Self>) {
        if self.models.is_empty() {
            return;
        }
        let pos = self
            .models
            .iter()
            .position(|m| m.id == self.model_id)
            .unwrap_or(0);
        let next = self.models[(pos + 1) % self.models.len()].clone();
        self.select_model(next.provider, next.id, cx);
    }

    fn select_model(&mut self, provider: String, id: String, cx: &mut Context<Self>) {
        self.model_id = id.clone();
        let _ = self.session.append(EntryPayload::ModelChange {
            provider,
            model_id: id,
        });
        self.overlay = None;
        cx.notify();
    }

    fn submit_text(&mut self, raw: String, cx: &mut Context<Self>) {
        let text = raw.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.history.push(text.clone());
        self.history_idx = None;
        self.overlay = None;

        if let Some(rest) = text.strip_prefix('/') {
            self.handle_slash_command(rest.trim(), cx);
            return;
        }

        if let Some(cmd) = text.strip_prefix('!') {
            let cmd = cmd.trim().to_string();
            if !cmd.is_empty() {
                self.run_inline_bash(cmd, cx);
            }
            return;
        }

        if self.streaming {
            self.notice("Wait for the active response or press Esc to cancel.", false);
            cx.notify();
            return;
        }

        let Some(auth) = self.auth.clone() else {
            self.notice(format!("Not authenticated: {}", self.auth_status), true);
            cx.notify();
            return;
        };

        let _ = self.session.append_message(SessionMessage::User {
            content: text,
            timestamp: Utc::now().timestamp_millis(),
        });
        self.streaming = true;
        self.stream_text.clear();
        self.stream_thinking.clear();
        self.active_tool = None;
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        self.scroll_handle.scroll_to_bottom();
        cx.notify();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let history = self.session.branch_messages();
        self.rt.spawn(run_agent_loop(
            self.client.clone(),
            auth,
            self.model_id.clone(),
            self.thinking_level.clone(),
            self.cwd.clone(),
            history,
            self.cancel_flag.clone(),
            tx,
        ));

        cx.spawn(async move |this, cx| {
            while let Some(ev) = rx.recv().await {
                let done = matches!(ev, AgentEvent::Done);
                let _ = this.update(cx, |this, cx| {
                    match ev {
                        AgentEvent::TextDelta(t) => this.stream_text.push_str(&t),
                        AgentEvent::ThinkingDelta(t) => this.stream_thinking.push_str(&t),
                        AgentEvent::ToolStart { name, args, .. } => {
                            this.active_tool = Some(LiveTool {
                                name,
                                args_preview: compact_args(&args),
                            });
                        }
                        AgentEvent::ToolDone { id, name, output, diff, is_error } => {
                            this.active_tool = None;
                            let _ = this.session.append_message(SessionMessage::ToolResult {
                                tool_call_id: id,
                                tool_name: name,
                                content: output,
                                diff,
                                is_error,
                                timestamp: Utc::now().timestamp_millis(),
                            });
                        }
                        AgentEvent::AssistantMessage(msg) => {
                            this.stream_text.clear();
                            this.stream_thinking.clear();
                            let _ = this.session.append_message(msg);
                        }
                        AgentEvent::Error(err) => {
                            this.notice(err, true);
                        }
                        AgentEvent::Done => {
                            this.streaming = false;
                            this.active_tool = None;
                            this.saved_sessions = Session::list_for_cwd(&this.cwd);
                        }
                    }
                    this.scroll_handle.scroll_to_bottom();
                    cx.notify();
                });
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    fn run_inline_bash(&mut self, command: String, cx: &mut Context<Self>) {
        let cwd = self.cwd.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.active_tool = Some(LiveTool {
            name: "bash".into(),
            args_preview: command.clone(),
        });
        cx.notify();

        let cmd_clone = command.clone();
        self.rt.spawn(async move {
            let res = run_shell_command(&cmd_clone, &cwd, Some(60.0)).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Some(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.active_tool = None;
                    match res {
                        Ok((output, exit_code)) => {
                            let _ = this.session.append_message(SessionMessage::BashExecution {
                                command,
                                output,
                                exit_code,
                                timestamp: Utc::now().timestamp_millis(),
                            });
                        }
                        Err(err) => this.notice(format!("Bash error: {err}"), true),
                    }
                    this.scroll_handle.scroll_to_bottom();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn handle_slash_command(&mut self, raw: &str, cx: &mut Context<Self>) {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").to_lowercase();
        let arg = parts.next().unwrap_or("").trim();

        match cmd.as_str() {
            "model" => {
                if arg.is_empty() {
                    self.overlay = Some(Overlay::Model);
                } else {
                    let prov = self.auth.as_ref().map(|a| a.provider.clone()).unwrap_or_else(|| "github-copilot".into());
                    self.select_model(prov, arg.to_string(), cx);
                    self.notice(format!("Switched model to {arg}"), false);
                }
            }
            "thinking" => {
                if arg.is_empty() {
                    self.cycle_thinking(cx);
                    self.notice(format!("Thinking level: {}", self.thinking_level), false);
                } else if THINKING_LEVELS.contains(&arg) {
                    self.thinking_level = arg.to_string();
                    let _ = self.session.append(EntryPayload::ThinkingLevelChange {
                        thinking_level: self.thinking_level.clone(),
                    });
                    self.notice(format!("Thinking level set to {arg}"), false);
                } else {
                    self.notice("Valid levels: off, minimal, low, medium, high, xhigh, max", true);
                }
            }
            "tree" => self.overlay = Some(Overlay::Tree),
            "resume" => {
                self.saved_sessions = Session::list_for_cwd(&self.cwd);
                self.overlay = Some(Overlay::Resume);
            }
            "new" => {
                if let Ok(s) = Session::new(&self.cwd, true) {
                    self.session = s;
                    self.saved_sessions = Session::list_for_cwd(&self.cwd);
                }
            }
            "name" => {
                if arg.is_empty() {
                    self.notice("Usage: /name <session title>", true);
                } else {
                    let _ = self.session.append(EntryPayload::SessionInfo { name: arg.to_string() });
                    self.notice(format!("Session named \"{arg}\""), false);
                }
            }
            "session" => {
                let usage = self.session.usage_totals();
                let path = self.session.path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(ephemeral)".into());
                self.notice(
                    format!(
                        "Session {} | {} entries | tokens: {} in / {} out ({} total)\nFile: {}",
                        self.session.header.id,
                        self.session.entries.len(),
                        usage.input,
                        usage.output,
                        usage.total_tokens,
                        path
                    ),
                    false,
                );
            }
            "export" => {
                let out = if arg.is_empty() {
                    self.cwd.join(format!("quark-session-{}.html", &self.session.header.id[..8]))
                } else {
                    PathBuf::from(arg)
                };
                match self.session.export_html(&out) {
                    Ok(()) => self.notice(format!("Exported session to {}", out.display()), false),
                    Err(e) => self.notice(format!("Export failed: {e}"), true),
                }
            }
            "compact" => {
                let usage = self.session.usage_totals();
                let first_kept = self.session.leaf_id.clone().unwrap_or_default();
                let _ = self.session.append(EntryPayload::Compaction {
                    summary: "Manual context compaction boundary".into(),
                    first_kept_entry_id: first_kept,
                    tokens_before: usage.total_tokens,
                });
                self.notice(format!("Compaction marker recorded ({} tokens).", usage.total_tokens), false);
            }
            "copy" => {
                let last = self.session.branch_messages().into_iter().rev().find_map(|m| match m {
                    SessionMessage::Assistant { content, .. } if !content.is_empty() => Some(content),
                    _ => None,
                });
                if let Some(text) = last {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.notice("Copied last assistant message to clipboard.", false);
                } else {
                    self.notice("No assistant message to copy.", true);
                }
            }
            "theme" => {
                self.theme = match arg {
                    "light" => Theme::light(),
                    "dark" => Theme::dark(),
                    _ => if self.theme.is_dark { Theme::light() } else { Theme::dark() },
                };
                self.notice(format!("Theme switched to {}", self.theme.name), false);
            }
            "settings" => self.overlay = Some(Overlay::Settings),
            "hotkeys" => self.overlay = Some(Overlay::Hotkeys),
            "login" => self.notice(format!("Auth: {}", self.auth_status), false),
            "quit" | "exit" => cx.quit(),
            other => self.notice(format!("Unknown command /{other}. Type / to see commands."), true),
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        if ks.modifiers.control {
            match ks.key.as_str() {
                "p" => {
                    self.cycle_model(cx);
                    return;
                }
                "t" => {
                    self.cycle_thinking(cx);
                    return;
                }
                "l" => {
                    self.overlay = Some(Overlay::Model);
                    cx.notify();
                    return;
                }
                "o" => {
                    self.expand_tools = !self.expand_tools;
                    cx.notify();
                    return;
                }
                "u" => {
                    self.input.clear();
                    cx.notify();
                    return;
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(text) = item.text()
                    {
                        self.input.push_str(&text);
                        cx.notify();
                    }
                    return;
                }
                "c" if self.streaming => {
                    self.cancel_flag.store(true, Ordering::Relaxed);
                    return;
                }
                _ => {}
            }
        }

        match ks.key.as_str() {
            "escape" => {
                if self.overlay.is_some() {
                    self.overlay = None;
                } else if self.streaming {
                    self.cancel_flag.store(true, Ordering::Relaxed);
                }
            }
            "enter" => {
                if ks.modifiers.shift {
                    self.input.push('\n');
                } else {
                    let text = std::mem::take(&mut self.input);
                    self.submit_text(text, cx);
                }
            }
            "backspace" => {
                self.input.pop();
            }
            "tab" => {
                if let Some(prefix) = self.input.strip_prefix('/')
                    && let Some((name, _)) = SLASH_COMMANDS.iter().find(|(n, _)| n.starts_with(prefix))
                {
                    self.input = format!("/{name} ");
                }
            }
            "up" if self.input.is_empty() || self.history_idx.is_some() => {
                if !self.history.is_empty() {
                    let next = match self.history_idx {
                        None => self.history.len() - 1,
                        Some(i) => i.saturating_sub(1),
                    };
                    self.history_idx = Some(next);
                    self.input = self.history[next].clone();
                }
            }
            "down" if self.history_idx.is_some() => {
                if let Some(i) = self.history_idx {
                    if i + 1 < self.history.len() {
                        self.history_idx = Some(i + 1);
                        self.input = self.history[i + 1].clone();
                    } else {
                        self.history_idx = None;
                        self.input.clear();
                    }
                }
            }
            _ => {
                if !ks.modifiers.control
                    && !ks.modifiers.alt
                    && !ks.modifiers.platform
                    && let Some(ref ch) = ks.key_char
                {
                    self.input.push_str(ch);
                }
            }
        }
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let title = self
            .session
            .name
            .clone()
            .unwrap_or_else(|| format!("session {}", &self.session.header.id[..8]));
        let think_color = t.thinking_color(&self.thinking_level);

        div()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .py_2()
            .bg(t.surface)
            .border_b_1()
            .border_color(t.border_muted)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(t.surface_elevated)
                            .border_1()
                            .border_color(t.border_accent)
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.accent)
                            .child("π Quark"),
                    )
                    .child(div().text_sm().text_color(t.text).child(title))
                    .when_some(self.git_branch.clone(), |el, br| {
                        el.child(
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .bg(t.surface_elevated)
                                .text_xs()
                                .text_color(t.success)
                                .child(format!("git:{br}")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        pill_button("model-btn", &self.model_id, t.surface_elevated, t.border, t.text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay = Some(Overlay::Model);
                                cx.notify();
                            })),
                    )
                    .child(
                        pill_button(
                            "think-btn",
                            &format!("think:{}", self.thinking_level),
                            t.surface_elevated,
                            think_color,
                            think_color,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.cycle_thinking(cx))),
                    )
                    .child(
                        pill_button("tree-btn", "Tree", t.surface_elevated, t.border_muted, t.muted)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay = Some(Overlay::Tree);
                                cx.notify();
                            })),
                    )
                    .child(
                        pill_button("resume-btn", "Sessions", t.surface_elevated, t.border_muted, t.muted)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.saved_sessions = Session::list_for_cwd(&this.cwd);
                                this.overlay = Some(Overlay::Resume);
                                cx.notify();
                            })),
                    )
                    .child(
                        pill_button(
                            "theme-btn",
                            if t.is_dark { "Light" } else { "Dark" },
                            t.surface_elevated,
                            t.border_muted,
                            t.muted,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.theme = if this.theme.is_dark { Theme::light() } else { Theme::dark() };
                            cx.notify();
                        })),
                    )
                    .child(
                        pill_button("new-btn", "+ New", t.surface_elevated, t.border_accent, t.accent)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Ok(s) = Session::new(&this.cwd, true) {
                                    this.session = s;
                                    this.overlay = None;
                                    cx.notify();
                                }
                            })),
                    ),
            )
    }

    fn render_welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let starters = [
            "Inspect this repository with ls and summarize its architecture",
            "Run cargo test using bash and report the results",
            "Read Cargo.toml and list all dependencies",
        ];

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .py_12()
            .px_6()
            .child(
                div()
                    .w(px(64.0))
                    .h(px(64.0))
                    .rounded_xl()
                    .bg(t.surface_elevated)
                    .border_2()
                    .border_color(t.border_accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_3xl()
                    .font_weight(FontWeight::BOLD)
                    .text_color(t.accent)
                    .child("π"),
            )
            .child(
                div()
                    .text_2xl()
                    .font_weight(FontWeight::BOLD)
                    .text_color(t.text)
                    .child("Quark"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(t.muted)
                    .child("A coding agent inspired by pi"),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(t.surface)
                            .border_1()
                            .border_color(t.border_muted)
                            .text_xs()
                            .text_color(t.success)
                            .child(format!("Auth: {}", self.auth_status)),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(t.surface)
                            .border_1()
                            .border_color(t.border_muted)
                            .text_xs()
                            .text_color(t.muted)
                            .child(format!("CWD: {}", self.cwd.display())),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .w(px(560.0))
                    .mt_2()
                    .children(starters.into_iter().enumerate().map(|(idx, prompt)| {
                        let prompt_owned = prompt.to_string();
                        div()
                            .id(ElementId::Name(format!("starter-{idx}").into()))
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(t.surface)
                            .border_1()
                            .border_color(t.border_muted)
                            .cursor_pointer()
                            .text_sm()
                            .text_color(t.text)
                            .child(format!("→ {prompt}"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.submit_text(prompt_owned.clone(), cx);
                            }))
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(t.dim)
                    .child("Type a prompt, /command for slash commands, or !cmd for inline bash  |  Ctrl+P model  |  Ctrl+T thinking  |  Esc cancel"),
            )
    }

    fn render_message(&self, msg: &SessionMessage) -> AnyElement {
        let t = self.theme;
        match msg {
            SessionMessage::User { content, .. } => div()
                .flex()
                .flex_col()
                .gap_1()
                .p_3()
                .rounded_lg()
                .bg(t.user_msg_bg)
                .border_1()
                .border_color(t.border)
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(t.md_link)
                        .child("USER"),
                )
                .child(div().text_sm().text_color(t.text).child(content.clone()))
                .into_any_element(),

            SessionMessage::Assistant {
                content,
                thinking,
                tool_calls,
                model,
                usage,
                ..
            } => {
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(t.surface)
                    .border_1()
                    .border_color(t.border_muted)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(t.accent)
                                    .child(format!("ASSISTANT  •  {model}")),
                            )
                            .when(usage.total_tokens > 0, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(t.dim)
                                        .child(format!("{} in / {} out", usage.input, usage.output)),
                                )
                            }),
                    );

                if self.show_thinking && !thinking.is_empty() {
                    card = card.child(
                        div()
                            .pl_3()
                            .py_1()
                            .border_l_2()
                            .border_color(t.border_accent)
                            .text_xs()
                            .text_color(t.thinking_text)
                            .child(thinking.clone()),
                    );
                }
                if !content.is_empty() {
                    card = card.child(render_markdown(content, t));
                }
                if !tool_calls.is_empty() {
                    card = card.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1p5()
                            .children(tool_calls.iter().map(|tc| {
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(t.tool_pending_bg)
                                    .text_xs()
                                    .text_color(t.muted)
                                    .child(format!("{}({})", tc.name, compact_args(&tc.arguments)))
                            })),
                    );
                }
                card.into_any_element()
            }

            SessionMessage::ToolResult {
                tool_name,
                content,
                diff,
                is_error,
                ..
            } => {
                let bg = if *is_error { t.tool_error_bg } else { t.tool_success_bg };
                let badge = if *is_error { t.error } else { t.success };
                let mut box_el = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2p5()
                    .rounded_md()
                    .bg(bg)
                    .border_1()
                    .border_color(badge)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(badge)
                                    .child(format!("TOOL  {tool_name}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.dim)
                                    .child(if *is_error { "error" } else { "ok" }),
                            ),
                    );

                if self.expand_tools {
                    if let Some(diff_text) = diff {
                        box_el = box_el.child(render_diff(diff_text, t));
                    } else {
                        let preview: String = content.lines().take(18).collect::<Vec<_>>().join("\n");
                        box_el = box_el.child(
                            div()
                                .text_xs()
                                .text_color(t.muted)
                                .child(preview),
                        );
                    }
                }
                box_el.into_any_element()
            }

            SessionMessage::BashExecution {
                command,
                output,
                exit_code,
                ..
            } => div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2p5()
                .rounded_md()
                .bg(t.surface_elevated)
                .border_l_4()
                .border_color(t.bash_mode)
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.bash_mode)
                                .child(format!("$ {command}")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(if *exit_code == 0 { t.success } else { t.error })
                                .child(format!("exit {exit_code}")),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(t.muted)
                        .child(output.lines().take(20).collect::<Vec<_>>().join("\n")),
                )
                .into_any_element(),

            SessionMessage::SystemNotice { text, is_error, .. } => div()
                .p_2p5()
                .rounded_md()
                .bg(t.custom_msg_bg)
                .border_1()
                .border_color(if *is_error { t.error } else { t.border_accent })
                .text_xs()
                .text_color(if *is_error { t.error } else { t.text })
                .child(text.clone())
                .into_any_element(),
        }
    }

    fn render_overlay(&self, overlay: Overlay, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let title = match overlay {
            Overlay::Model => "Select Model (/model)",
            Overlay::Tree => "Session Tree Navigator (/tree)",
            Overlay::Resume => "Resume Session (/resume)",
            Overlay::Settings => "Settings (/settings)",
            Overlay::Hotkeys => "Keyboard Shortcuts (/hotkeys)",
        };

        let mut body = div().flex().flex_col().gap_1p5().max_h(px(420.0)).overflow_hidden();

        match overlay {
            Overlay::Model => {
                for (i, m) in self.models.iter().take(18).enumerate() {
                    let active = m.id == self.model_id;
                    let prov = m.provider.clone();
                    let id = m.id.clone();
                    body = body.child(
                        div()
                            .id(ElementId::Name(format!("m-{i}").into()))
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if active { t.selected_bg } else { t.surface })
                            .border_1()
                            .border_color(if active { t.border_accent } else { t.border_muted })
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(if active { t.accent } else { t.text })
                                    .child(format!("{}  ({})", m.id, m.name)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.dim)
                                    .child(format!("{}k ctx{}", m.context_window / 1000, if m.reasoning { " • reasoning" } else { "" })),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_model(prov.clone(), id.clone(), cx);
                            })),
                    );
                }
            }
            Overlay::Tree => {
                let rows = self.session.tree_rows();
                if rows.is_empty() {
                    body = body.child(div().text_sm().text_color(t.muted).child("No entries in current session yet."));
                } else {
                    for (i, row) in rows.into_iter().rev().take(20).enumerate() {
                        let id = row.id.clone();
                        let indent = "  ".repeat(row.depth.min(8));
                        body = body.child(
                            div()
                                .id(ElementId::Name(format!("tr-{i}").into()))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(if row.is_active { t.selected_bg } else { t.surface })
                                .text_xs()
                                .text_color(if row.is_active { t.accent } else { t.text })
                                .child(format!("{indent}{} [{}] {}", if row.is_active { "●" } else { "○" }, row.id, row.preview))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.session.switch_leaf(&id);
                                    this.overlay = None;
                                    cx.notify();
                                })),
                        );
                    }
                }
            }
            Overlay::Resume => {
                if self.saved_sessions.is_empty() {
                    body = body.child(div().text_sm().text_color(t.muted).child("No saved sessions for this directory."));
                } else {
                    for (i, s) in self.saved_sessions.iter().take(15).enumerate() {
                        let path = s.path.clone();
                        body = body.child(
                            div()
                                .id(ElementId::Name(format!("rs-{i}").into()))
                                .flex()
                                .justify_between()
                                .px_3()
                                .py_1p5()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(t.surface)
                                .border_1()
                                .border_color(t.border_muted)
                                .child(div().text_sm().text_color(t.text).child(s.name.clone()))
                                .child(div().text_xs().text_color(t.dim).child(format!("{} msgs", s.message_count)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Ok(opened) = Session::open(&path) {
                                        this.session = opened;
                                        this.overlay = None;
                                        cx.notify();
                                    }
                                })),
                        );
                    }
                }
            }
            Overlay::Settings => {
                body = body
                    .child(
                        div()
                            .id("set-theme")
                            .flex()
                            .justify_between()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(t.surface)
                            .cursor_pointer()
                            .child(div().text_sm().text_color(t.text).child("Theme"))
                            .child(div().text_sm().text_color(t.accent).child(t.name))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.theme = if this.theme.is_dark { Theme::light() } else { Theme::dark() };
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("set-think")
                            .flex()
                            .justify_between()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(t.surface)
                            .cursor_pointer()
                            .child(div().text_sm().text_color(t.text).child("Show Thinking Blocks"))
                            .child(div().text_sm().text_color(t.accent).child(if self.show_thinking { "on" } else { "off" }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_thinking = !this.show_thinking;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("set-tools")
                            .flex()
                            .justify_between()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(t.surface)
                            .cursor_pointer()
                            .child(div().text_sm().text_color(t.text).child("Expand Tool Output (Ctrl+O)"))
                            .child(div().text_sm().text_color(t.accent).child(if self.expand_tools { "expanded" } else { "collapsed" }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.expand_tools = !this.expand_tools;
                                cx.notify();
                            })),
                    );
            }
            Overlay::Hotkeys => {
                for (key, desc) in [
                    ("Enter", "Submit prompt / slash command / !bash"),
                    ("Shift+Enter", "Insert newline in composer"),
                    ("Tab", "Autocomplete /slash command"),
                    ("Up / Down", "Navigate prompt history"),
                    ("Ctrl+P", "Cycle active model"),
                    ("Ctrl+L", "Open model selector"),
                    ("Ctrl+T", "Cycle thinking level (off -> max)"),
                    ("Ctrl+O", "Toggle tool output expansion"),
                    ("Ctrl+U", "Clear composer input"),
                    ("Ctrl+V", "Paste from clipboard"),
                    ("Esc", "Close overlay or abort streaming"),
                ] {
                    body = body.child(
                        div()
                            .flex()
                            .justify_between()
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .bg(t.surface)
                            .child(div().text_xs().font_weight(FontWeight::BOLD).text_color(t.accent).child(key))
                            .child(div().text_xs().text_color(t.muted).child(desc)),
                    );
                }
            }
        }

        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x090810cc))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(620.0))
                    .p_4()
                    .rounded_xl()
                    .bg(t.surface_elevated)
                    .border_1()
                    .border_color(t.border_accent)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(t.accent)
                                    .child(title),
                            )
                            .child(
                                pill_button("close-ov", "Esc", t.surface, t.border_muted, t.muted)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.overlay = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(body),
            )
    }

    fn render_composer_and_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let slash_matches: Vec<(&str, &str)> = if let Some(prefix) = self.input.strip_prefix('/')
            && !prefix.contains(' ')
        {
            SLASH_COMMANDS
                .iter()
                .copied()
                .filter(|(n, _)| n.starts_with(prefix))
                .take(6)
                .collect()
        } else {
            Vec::new()
        };

        let is_bash = self.input.starts_with('!');
        let border_col = if is_bash {
            t.bash_mode
        } else if self.streaming {
            t.border_accent
        } else {
            t.border
        };

        let usage = self.session.usage_totals();
        let ctx_window = self
            .models
            .iter()
            .find(|m| m.id == self.model_id)
            .map(|m| m.context_window)
            .unwrap_or(128_000);
        let pct = ((usage.total_tokens as f64 / ctx_window.max(1) as f64) * 100.0).min(100.0);

        div()
            .flex()
            .flex_col()
            .bg(t.surface)
            .border_t_1()
            .border_color(t.border_muted)
            .when(!slash_matches.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .px_4()
                        .py_2()
                        .bg(t.surface_elevated)
                        .border_b_1()
                        .border_color(t.border_muted)
                        .children(slash_matches.into_iter().enumerate().map(|(i, (name, desc))| {
                            div()
                                .id(ElementId::Name(format!("sc-{i}").into()))
                                .flex()
                                .justify_between()
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .child(div().text_xs().font_weight(FontWeight::BOLD).text_color(t.accent).child(format!("/{name}")))
                                .child(div().text_xs().text_color(t.muted).child(desc))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.input = format!("/{name}");
                                    let text = std::mem::take(&mut this.input);
                                    this.submit_text(text, cx);
                                }))
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(40.0))
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(t.bg)
                            .border_1()
                            .border_color(border_col)
                            .text_sm()
                            .text_color(if self.input.is_empty() { t.dim } else { t.text })
                            .child(if self.input.is_empty() {
                                "Ask Quark anything, /command, or !bash...".to_string()
                            } else {
                                format!("{}▎", self.input)
                            }),
                    )
                    .child(if self.streaming {
                        pill_button("stop-btn", "Stop", t.tool_error_bg, t.error, t.error)
                            .on_click(cx.listener(|this, _, _, _| {
                                this.cancel_flag.store(true, Ordering::Relaxed);
                            }))
                    } else {
                        pill_button("send-btn", "Send ↵", t.selected_bg, t.border_accent, t.text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = std::mem::take(&mut this.input);
                                this.submit_text(text, cx);
                            }))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .pb_2()
                    .text_xs()
                    .text_color(t.dim)
                    .child(format!(
                        "{}  |  {}",
                        self.cwd.display(),
                        if self.streaming {
                            if let Some(ref tool) = self.active_tool {
                                format!("running {}({})...", tool.name, tool.args_preview)
                            } else {
                                "streaming...".into()
                            }
                        } else {
                            self.auth_status.clone()
                        }
                    ))
            .child(div().text_xs().text_color(t.md_code).child(format!("ctx {:.1}% ({} tok)  •  {}  •  think:{}", pct, usage.total_tokens, self.model_id, self.thinking_level)))
            )
    }
}

impl Focusable for QuarkView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for QuarkView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let messages = self.session.branch_messages();

        div()
            .id("quark-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg)
            .text_color(t.text)
            .child(self.render_header(cx))
            .child(
                div()
                    .id("chat-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .px_6()
                    .py_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .w_full()
                            .max_w(px(960.0))
                            .mx_auto()
                            .when(messages.is_empty() && !self.streaming, |el| {
                                el.child(self.render_welcome(cx))
                            })
                            .children(messages.iter().map(|m| self.render_message(m)))
                            .when(self.streaming, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .p_3()
                                        .rounded_lg()
                                        .bg(t.surface)
                                        .border_1()
                                        .border_color(t.border_accent)
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(t.accent)
                                                .child(format!("ASSISTANT  •  {}  •  streaming...", self.model_id)),
                                        )
                                        .when(self.show_thinking && !self.stream_thinking.is_empty(), |d| {
                                            d.child(
                                                div()
                                                    .pl_3()
                                                    .border_l_2()
                                                    .border_color(t.border_accent)
                                                    .text_xs()
                                                    .text_color(t.thinking_text)
                                                    .child(self.stream_thinking.clone()),
                                            )
                                        })
                                        .when(!self.stream_text.is_empty(), |d| {
                                            d.child(render_markdown(&self.stream_text, t))
                                        })
                                        .when_some(self.active_tool.clone(), |d, tool| {
                                            d.child(
                                                div()
                                                    .p_2()
                                                    .rounded_md()
                                                    .bg(t.tool_pending_bg)
                                                    .text_xs()
                                                    .text_color(t.warning)
                                                    .child(format!("Running {}({})...", tool.name, tool.args_preview)),
                                            )
                                        }),
                                )
                            }),
                    ),
            )
            .child(self.render_composer_and_footer(cx))
            .when_some(self.overlay, |el, ov| el.child(self.render_overlay(ov, cx)))
    }
}

fn pill_button(id: &'static str, label: &str, bg: Rgba, border: Rgba, fg: Rgba) -> Stateful<Div> {
    div()
        .id(id)
        .px_2p5()
        .py_1()
        .rounded_md()
        .bg(bg)
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(label.to_string())
}

fn compact_args(args: &Value) -> String {
    if let Some(obj) = args.as_object() {
        let parts: Vec<String> = obj
            .iter()
            .take(3)
            .map(|(k, v)| {
                let s = match v.as_str() {
                    Some(st) => st.to_string(),
                    None => v.to_string(),
                };
                format!("{k}={}", s.chars().take(36).collect::<String>())
            })
            .collect();
        return parts.join(", ");
    }
    args.to_string().chars().take(60).collect()
}

fn render_diff(diff: &str, t: Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .children(diff.lines().take(24).map(|line| {
            let color = if line.starts_with('+') && !line.starts_with("+++") {
                t.diff_added
            } else if line.starts_with('-') && !line.starts_with("---") {
                t.diff_removed
            } else {
                t.muted
            };
            div().text_xs().text_color(color).child(line.to_string())
        }))
}

fn render_markdown(md: &str, t: Theme) -> Div {
    let mut col = div().flex().flex_col().gap_1p5();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_buf = Vec::new();

    for line in md.lines() {
        if let Some(rest) = line.strip_prefix("```") {
            if in_code {
                col = col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_2p5()
                        .rounded_md()
                        .bg(t.bg)
                        .border_1()
                        .border_color(t.border_muted)
                        .when(!code_lang.is_empty(), |el| {
                            el.child(div().text_xs().text_color(t.dim).child(code_lang.clone()))
                        })
                        .child(div().text_xs().text_color(t.md_code_block).child(code_buf.join("\n"))),
                );
                code_buf.clear();
                code_lang.clear();
                in_code = false;
            } else {
                in_code = true;
                code_lang = rest.trim().to_string();
            }
            continue;
        }
        if in_code {
            code_buf.push(line.to_string());
            continue;
        }
        if let Some(h) = line.strip_prefix("### ").or_else(|| line.strip_prefix("## ")).or_else(|| line.strip_prefix("# ")) {
            col = col.child(div().text_base().font_weight(FontWeight::BOLD).text_color(t.md_heading).child(h.to_string()));
        } else if let Some(q) = line.strip_prefix("> ") {
            col = col.child(div().pl_3().border_l_2().border_color(t.border_muted).text_sm().text_color(t.muted).child(q.to_string()));
        } else if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            col = col.child(
                div()
                    .flex()
                    .w_full()
                    .gap_2()
                    .child(div().text_sm().text_color(t.accent).child("•"))
                    .child(div().flex_1().min_w_0().text_sm().text_color(t.text).child(item.replace("**", ""))),
            );
        } else if !line.trim().is_empty() {
            col = col.child(div().w_full().min_w_0().text_sm().text_color(t.text).child(line.replace("**", "")));
        }
    }
    if in_code && !code_buf.is_empty() {
        col = col.child(div().p_2p5().rounded_md().bg(t.bg).text_xs().text_color(t.md_code_block).child(code_buf.join("\n")));
    }
    col
}
