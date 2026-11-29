use chrono::Utc;
use gpui::prelude::*;
use gpui::*;
use reqwest::Client;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

use crate::agent::{AgentConfig, AgentEvent, run_agent_loop};
use crate::auth::{ContextMode, ModelInfo, ResolvedAuth, fetch_models, resolve_auth};
use crate::cli::{Cli, load_or_create_session};
use crate::session::{EntryPayload, Session, SessionMessage, SessionSummary};
use crate::theme::Theme;
use crate::tools::run_shell_command;

const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
const MONO: &str = "Intel One Mono";

const SLASH_COMMANDS: [(&str, &str); 16] = [
    ("model", "Switch model, context window, and inspect AIC pricing"),
    ("context", "Switch context tier: /context short|long"),
    ("thinking", "Set reasoning effort (off..max)"),
    ("tree", "Inspect and switch session branches"),
    ("resume", "Resume a saved thread"),
    ("new", "Start a new thread"),
    ("name", "Rename the current thread"),
    ("session", "Show session stats and JSONL path"),
    ("export", "Export thread to standalone HTML"),
    ("compact", "Insert a context compaction boundary"),
    ("copy", "Copy last response to clipboard"),
    ("theme", "Switch dark or light appearance"),
    ("settings", "Open workspace settings"),
    ("hotkeys", "View keyboard shortcuts"),
    ("login", "Show provider authentication status"),
    ("quit", "Quit Quark"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Overlay {
    Model,
    Tree,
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
    workspace_name: String,
    git_branch: Option<String>,
    theme: Theme,
    auth: Option<ResolvedAuth>,
    auth_label: String,
    auth_connected: bool,
    models: Vec<ModelInfo>,
    model_id: String,
    thinking_level: String,
    context_mode: ContextMode,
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

    sidebar_open: bool,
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
        let workspace_name =
            cwd.file_name().and_then(|n| n.to_str()).unwrap_or("workspace").to_string();
        let git_branch = detect_git_branch(&cwd);
        let theme = Theme::by_name(&cli.theme);
        let session = load_or_create_session(&cli, &cwd)
            .unwrap_or_else(|_| Session::new(&cwd, false).expect("ephemeral session"));
        let saved_sessions = Session::list_for_cwd(&cwd);

        let initial_overlay = cli.overlay.as_deref().and_then(|o| match o {
            "model" => Some(Overlay::Model),
            "tree" => Some(Overlay::Tree),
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
            workspace_name,
            git_branch,
            theme,
            auth: None,
            auth_label: "Connecting...".into(),
            auth_connected: false,
            models: Vec::new(),
            model_id: cli.model,
            thinking_level: cli.thinking,
            context_mode: ContextMode::from_str(&cli.context),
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
            sidebar_open: true,
            show_thinking: true,
            expand_tools: true,
            overlay: initial_overlay,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        rt.spawn(async move {
            match resolve_auth(&client, preferred_provider.as_deref()).await {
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
                            this.auth_label = auth.provider.clone();
                            this.auth_connected = true;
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
                            this.auth_label = format!("Offline: {err}");
                            this.auth_connected = false;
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

    fn active_model(&self) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.id == self.model_id)
    }

    fn toggle_context_mode(&mut self, cx: &mut Context<Self>) {
        self.context_mode = match self.context_mode {
            ContextMode::Short => ContextMode::Long,
            ContextMode::Long => ContextMode::Short,
        };
        cx.notify();
    }

    fn cycle_thinking(&mut self, cx: &mut Context<Self>) {
        let levels: Vec<&str> = self
            .active_model()
            .filter(|m| !m.supported_efforts.is_empty())
            .map(|m| m.supported_efforts.iter().map(String::as_str).collect())
            .unwrap_or_else(|| THINKING_LEVELS.to_vec());
        let pos = levels.iter().position(|&l| l == self.thinking_level).unwrap_or(0);
        self.thinking_level = levels[(pos + 1) % levels.len()].to_string();
        let _ = self.session.append(EntryPayload::ThinkingLevelChange {
            thinking_level: self.thinking_level.clone(),
        });
        cx.notify();
    }

    fn cycle_model(&mut self, cx: &mut Context<Self>) {
        if self.models.is_empty() {
            return;
        }
        let pos = self.models.iter().position(|m| m.id == self.model_id).unwrap_or(0);
        let next = self.models[(pos + 1) % self.models.len()].clone();
        self.select_model(next.id, cx);
    }

    fn select_model(&mut self, id: String, cx: &mut Context<Self>) {
        self.model_id = id.clone();
        let provider =
            self.auth.as_ref().map_or_else(|| "github-copilot".into(), |a| a.provider.clone());
        let _ = self.session.append(EntryPayload::ModelChange { provider, model_id: id });
        self.overlay = None;
        cx.notify();
    }

    fn new_thread(&mut self, cx: &mut Context<Self>) {
        if let Ok(s) = Session::new(&self.cwd, true) {
            self.session = s;
            self.saved_sessions = Session::list_for_cwd(&self.cwd);
            self.overlay = None;
            cx.notify();
        }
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
            self.notice("Wait for the current response or press Esc to cancel.", false);
            cx.notify();
            return;
        }

        let Some(auth) = self.auth.clone() else {
            self.notice(format!("Not authenticated: {}", self.auth_label), true);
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
        let cfg = AgentConfig {
            client: self.client.clone(),
            auth,
            model: self.model_id.clone(),
            thinking: self.thinking_level.clone(),
            context: self.context_mode,
            cwd: self.cwd.clone(),
        };
        self.rt.spawn(run_agent_loop(cfg, history, self.cancel_flag.clone(), tx));

        cx.spawn(async move |this, cx| {
            while let Some(ev) = rx.recv().await {
                let done = matches!(ev, AgentEvent::Done);
                let _ = this.update(cx, |this, cx| {
                    match ev {
                        AgentEvent::TextDelta(t) => this.stream_text.push_str(&t),
                        AgentEvent::ThinkingDelta(t) => this.stream_thinking.push_str(&t),
                        AgentEvent::ToolStart(call) => {
                            let args_preview = compact_args(&call.arguments);
                            this.active_tool = Some(LiveTool { name: call.name, args_preview });
                        }
                        AgentEvent::Message(msg) => {
                            this.active_tool = None;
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
        self.active_tool = Some(LiveTool { name: "bash".into(), args_preview: command.clone() });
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
                        Err(err) => this.notice(format!("Shell error: {err}"), true),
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
                    self.select_model(arg.to_string(), cx);
                }
            }
            "context" => {
                if arg.is_empty() {
                    self.toggle_context_mode(cx);
                } else {
                    self.context_mode = ContextMode::from_str(arg);
                }
            }
            "thinking" => {
                if arg.is_empty() {
                    self.cycle_thinking(cx);
                } else if THINKING_LEVELS.contains(&arg) {
                    self.thinking_level = arg.to_string();
                    let _ = self.session.append(EntryPayload::ThinkingLevelChange {
                        thinking_level: self.thinking_level.clone(),
                    });
                } else {
                    self.notice("Valid levels: off, minimal, low, medium, high, xhigh, max", true);
                }
            }
            "tree" => self.overlay = Some(Overlay::Tree),
            "resume" => {
                self.saved_sessions = Session::list_for_cwd(&self.cwd);
                self.sidebar_open = true;
            }
            "new" => self.new_thread(cx),
            "name" => {
                if arg.is_empty() {
                    self.notice("Usage: /name <thread title>", true);
                } else {
                    let _ =
                        self.session.append(EntryPayload::SessionInfo { name: arg.to_string() });
                }
            }
            "session" => {
                let usage = self.session.usage_totals();
                let path = self
                    .session
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "ephemeral".into());
                let cost = self
                    .active_model()
                    .map(|m| {
                        format!(
                            ", {} AIC (${:.4})",
                            fmt_aic(m.cost_aic(usage.input, usage.output, self.context_mode)),
                            m.cost_aic(usage.input, usage.output, self.context_mode) / 100.0
                        )
                    })
                    .unwrap_or_default();
                self.notice(
                    format!(
                        "Thread {} ({} entries, {} tokens{cost})\n{}",
                        &self.session.header.id[..8],
                        self.session.entries.len(),
                        usage.total_tokens,
                        path
                    ),
                    false,
                );
            }
            "export" => {
                let out = if arg.is_empty() {
                    self.cwd.join(format!("quark-thread-{}.html", &self.session.header.id[..8]))
                } else {
                    PathBuf::from(arg)
                };
                match self.session.export_html(&out) {
                    Ok(()) => self.notice(format!("Exported HTML to {}", out.display()), false),
                    Err(e) => self.notice(format!("Export failed: {e}"), true),
                }
            }
            "compact" => {
                let usage = self.session.usage_totals();
                let first_kept = self.session.leaf_id.clone().unwrap_or_default();
                let _ = self.session.append(EntryPayload::Compaction {
                    summary: "Context compaction boundary".into(),
                    first_kept_entry_id: first_kept,
                    tokens_before: usage.total_tokens,
                });
                self.notice(
                    format!("Compaction boundary recorded at {} tokens.", usage.total_tokens),
                    false,
                );
            }
            "copy" => {
                let last = self.session.branch_messages().into_iter().rev().find_map(|m| match m {
                    SessionMessage::Assistant { content, .. } if !content.is_empty() => {
                        Some(content)
                    }
                    _ => None,
                });
                if let Some(text) = last {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.notice("Copied last response to clipboard.", false);
                } else {
                    self.notice("No assistant response to copy.", true);
                }
            }
            "theme" => {
                self.theme = match arg {
                    "light" => Theme::light(),
                    "dark" => Theme::dark(),
                    _ => {
                        if self.theme.is_dark {
                            Theme::light()
                        } else {
                            Theme::dark()
                        }
                    }
                };
            }
            "settings" => self.overlay = Some(Overlay::Settings),
            "hotkeys" => self.overlay = Some(Overlay::Hotkeys),
            "login" => self
                .notice(format!("Connected provider: {}", self.auth_label), !self.auth_connected),
            "quit" | "exit" => cx.quit(),
            other => self.notice(format!("Unknown command /{other}"), true),
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        if ks.modifiers.control || ks.modifiers.platform {
            match ks.key.as_str() {
                "b" => {
                    self.sidebar_open = !self.sidebar_open;
                    cx.notify();
                    return;
                }
                "n" => {
                    self.new_thread(cx);
                    return;
                }
                "p" => {
                    self.cycle_model(cx);
                    return;
                }
                "t" => {
                    self.cycle_thinking(cx);
                    return;
                }
                "w" => {
                    self.toggle_context_mode(cx);
                    return;
                }
                "k" | "l" => {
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
                    && let Some((name, _)) =
                        SLASH_COMMANDS.iter().find(|(n, _)| n.starts_with(prefix))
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

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let current_path = self.session.path.as_ref();

        div()
            .w(px(248.0))
            .h_full()
            .flex()
            .flex_col()
            .bg(t.sidebar)
            .border_r_1()
            .border_color(t.hairline)
            // Brand + collapse
            .child(
                div()
                    .h(px(46.0))
                    .px_3p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div().flex().items_center().gap_2().child(quark_mark(t, 18.0)).child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.ink)
                                .child("Quark"),
                        ),
                    )
                    .child(ghost_btn("sb-collapse", "«", t).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.sidebar_open = false;
                            cx.notify();
                        },
                    ))),
            )
            // New thread button
            .child(
                div().px_3().pb_3().child(
                    div()
                        .id("new-thread-btn")
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .py_1p5()
                        .rounded_lg()
                        .bg(t.surface)
                        .border_1()
                        .border_color(t.hairline)
                        .cursor_pointer()
                        .hover(move |s| s.bg(t.surface_hover).border_color(t.hairline_strong))
                        .active(move |s| s.bg(t.surface_active))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.ink)
                                .child("+  New thread"),
                        )
                        .child(keycap("^N", t))
                        .on_click(cx.listener(|this, _, _, cx| this.new_thread(cx))),
                ),
            )
            // Thread list
            .child(
                div()
                    .px_3p5()
                    .pb_1p5()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_muted)
                    .child("Threads"),
            )
            .child(
                div()
                    .flex_1()
                    .px_2()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .overflow_hidden()
                    .when(self.saved_sessions.is_empty(), |el| {
                        el.child(
                            div()
                                .px_2()
                                .py_2()
                                .text_xs()
                                .text_color(t.ink_muted)
                                .child("Active thread"),
                        )
                    })
                    .children(self.saved_sessions.iter().take(18).enumerate().map(|(i, s)| {
                        let is_active = current_path == Some(&s.path);
                        let path = s.path.clone();
                        let label = truncate_label(&s.name, 28);
                        div()
                            .id(ElementId::Name(format!("th-{i}").into()))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if is_active { t.surface_active } else { t.sidebar })
                            .hover(move |st| st.bg(t.surface_hover))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .when(is_active, |d| {
                                        d.child(
                                            div().w(px(5.0)).h(px(5.0)).rounded_full().bg(t.accent),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if is_active {
                                                t.ink
                                            } else {
                                                t.ink_secondary
                                            })
                                            .child(label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.ink_muted)
                                    .child(format!("{}", s.message_count)),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Ok(opened) = Session::open(&path) {
                                    this.session = opened;
                                    this.overlay = None;
                                    cx.notify();
                                }
                            }))
                    })),
            )
            // Bottom workspace & connection footer
            .child(
                div()
                    .p_3()
                    .border_t_1()
                    .border_color(t.hairline)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.ink)
                                    .child(self.workspace_name.clone()),
                            )
                            .when_some(self.git_branch.clone(), |el, br| {
                                el.child(div().text_xs().text_color(t.ink_muted).child(br))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded_full()
                                    .bg(if self.auth_connected { t.success } else { t.warning }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.ink_muted)
                                    .child(self.auth_label.clone()),
                            ),
                    ),
            )
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let title = self.session.name.clone().unwrap_or_else(|| {
            self.session
                .branch_messages()
                .iter()
                .find_map(|m| match m {
                    SessionMessage::User { content, .. } => Some(truncate_label(content, 56)),
                    _ => None,
                })
                .unwrap_or_else(|| "New thread".into())
        });

        div()
            .h(px(46.0))
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(t.hairline)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .when(!self.sidebar_open, |el| {
                        el.child(ghost_btn("sb-open", "»", t).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.sidebar_open = true;
                                cx.notify();
                            },
                        )))
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.ink)
                            .child(title),
                    )
                    .when_some(self.git_branch.clone(), |el, br| {
                        el.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(t.surface)
                                .text_xs()
                                .text_color(t.ink_muted)
                                .child(br),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(ghost_btn("tb-tree", "Branches", t).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.overlay = Some(Overlay::Tree);
                            cx.notify();
                        },
                    )))
                    .child(ghost_btn("tb-keys", "Shortcuts", t).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.overlay = Some(Overlay::Hotkeys);
                            cx.notify();
                        },
                    )))
                    .child(ghost_btn("tb-settings", "Settings", t).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.overlay = Some(Overlay::Settings);
                            cx.notify();
                        },
                    )))
                    .child(
                        ghost_btn("tb-theme", if t.is_dark { "Light" } else { "Dark" }, t)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.theme =
                                    if this.theme.is_dark { Theme::light() } else { Theme::dark() };
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let starters = [
            (
                "Inspect architecture",
                "Map modules and summarize how the codebase fits together.",
                "Use ls and read Cargo.toml, then summarize the architecture of this crate.",
            ),
            (
                "Run test suite",
                "Execute cargo test and diagnose any failures or warnings.",
                "Run cargo test using bash and report the results concisely.",
            ),
            (
                "Review dependencies",
                "Audit Cargo.toml crates and explain key runtime choices.",
                "Read Cargo.toml and explain the core dependencies in 3 short bullets.",
            ),
        ];

        let branch = self.git_branch.as_deref().unwrap_or("no-git");

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_5()
            .pt(px(110.0))
            .pb_8()
            .child(quark_mark(t, 44.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.ink)
                            .child("What are we building?"),
                    )
                    .child(div().text_xs().text_color(t.ink_muted).child(format!(
                        "{}  ·  {}  ·  {}",
                        self.workspace_name, branch, self.model_id
                    ))),
            )
            .child(div().flex().w_full().gap_3().mt_4().children(
                starters.into_iter().enumerate().map(|(i, (title, desc, prompt))| {
                    let prompt = prompt.to_string();
                    div()
                        .id(ElementId::Name(format!("card-{i}").into()))
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .p_3p5()
                        .cursor_pointer()
                        .child(squircle_backdrop(t.surface, Some(t.hairline), 16.0))
                        .hover(move |s| s.opacity(0.92))
                        .active(move |s| s.opacity(0.84))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.ink)
                                .child(title),
                        )
                        .child(div().text_xs().text_color(t.ink_muted).child(desc))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_text(prompt.clone(), cx);
                        }))
                }),
            ))
    }

    fn render_message(&self, msg: &SessionMessage) -> AnyElement {
        let t = self.theme;
        match msg {
            SessionMessage::User { content, .. } => div()
                .flex()
                .w_full()
                .justify_end()
                .child(
                    div()
                        .relative()
                        .max_w(px(600.0))
                        .px_4()
                        .py_2p5()
                        .child(squircle_backdrop(t.user_bubble, None, 18.0))
                        .text_sm()
                        .text_color(t.ink)
                        .child(content.clone()),
                )
                .into_any_element(),

            SessionMessage::Assistant { content, thinking, tool_calls, model, usage, .. } => {
                let mut col = div().flex().flex_col().gap_2p5().w_full().py_1();

                if self.show_thinking && !thinking.is_empty() {
                    col = col.child(
                        div()
                            .pl_3()
                            .py_0p5()
                            .border_l_1()
                            .border_color(t.hairline_strong)
                            .text_xs()
                            .text_color(t.ink_muted)
                            .child(thinking.clone()),
                    );
                }

                if !content.is_empty() {
                    col = col.child(render_markdown(content, t));
                }

                if !tool_calls.is_empty() {
                    col = col.child(div().flex().flex_wrap().gap_1p5().children(
                        tool_calls.iter().map(|tc| {
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(t.surface)
                                .border_1()
                                .border_color(t.hairline)
                                .text_xs()
                                .text_color(t.ink_muted)
                                .child(format!("{} {}", tc.name, compact_args(&tc.arguments)))
                        }),
                    ));
                }

                if usage.total_tokens > 0 && !content.is_empty() {
                    col =
                        col.child(div().pt_0p5().text_xs().text_color(t.ink_muted).child(format!(
                            "{model}  ·  {} in · {} out",
                            usage.input, usage.output
                        )));
                }

                col.into_any_element()
            }

            SessionMessage::ToolResult { tool_name, content, diff, is_error, .. } => {
                let dot_color = if *is_error { t.error } else { t.success };
                let line_count = content.lines().count();
                let mut card = div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .rounded_lg()
                    .bg(t.surface)
                    .border_1()
                    .border_color(t.hairline)
                    .overflow_hidden()
                    .child(
                        div()
                            .px_3()
                            .py_1p5()
                            .flex()
                            .items_center()
                            .justify_between()
                            .when(self.expand_tools, |el| el.border_b_1().border_color(t.hairline))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot_color))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(t.ink)
                                            .child(tool_title(tool_name)),
                                    ),
                            )
                            .child(div().text_xs().text_color(t.ink_muted).child(if *is_error {
                                "failed".into()
                            } else {
                                format!(
                                    "{line_count} {}",
                                    if line_count == 1 { "line" } else { "lines" }
                                )
                            })),
                    );

                if self.expand_tools {
                    if let Some(diff_text) = diff {
                        card = card.child(render_diff(diff_text, t));
                    } else {
                        let preview: String =
                            content.lines().take(14).collect::<Vec<_>>().join("\n");
                        card = card.child(
                            div()
                                .px_3()
                                .py_2()
                                .bg(t.code_bg)
                                .font_family(MONO)
                                .text_xs()
                                .text_color(t.ink_secondary)
                                .child(preview),
                        );
                    }
                }
                card.into_any_element()
            }

            SessionMessage::BashExecution { command, output, exit_code, .. } => div()
                .flex()
                .flex_col()
                .w_full()
                .rounded_lg()
                .bg(t.code_bg)
                .font_family(MONO)
                .border_1()
                .border_color(t.hairline)
                .overflow_hidden()
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .bg(t.surface)
                        .border_b_1()
                        .border_color(t.hairline)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.ink)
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
                        .px_3()
                        .py_2()
                        .text_xs()
                        .text_color(t.ink_secondary)
                        .child(output.lines().take(16).collect::<Vec<_>>().join("\n")),
                )
                .into_any_element(),

            SessionMessage::SystemNotice { text, is_error, .. } => div()
                .px_3()
                .py_2()
                .rounded_lg()
                .bg(if *is_error { t.diff_del_bg } else { t.surface })
                .border_1()
                .border_color(if *is_error { t.error } else { t.hairline })
                .text_xs()
                .text_color(if *is_error { t.error } else { t.ink_secondary })
                .child(text.clone())
                .into_any_element(),
        }
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let slash_matches: Vec<(&str, &str)> = if let Some(prefix) = self.input.strip_prefix('/')
            && !prefix.contains(' ')
        {
            SLASH_COMMANDS.iter().copied().filter(|(n, _)| n.starts_with(prefix)).take(6).collect()
        } else {
            Vec::new()
        };

        let is_shell = self.input.starts_with('!');
        let usage = self.session.usage_totals();
        let active_m = self.active_model();
        let ctx_window =
            active_m.map(|m| m.active_context_window(self.context_mode)).unwrap_or(200_000);
        let pct = ((usage.total_tokens as f64 / ctx_window.max(1) as f64) * 100.0).min(100.0);
        let has_long = active_m.map(|m| m.long_tier.is_some()).unwrap_or(false);
        let ctx_pill_label = format!(
            "{} · {}",
            if self.context_mode == ContextMode::Long { "Long" } else { "Short" },
            fmt_context_tokens(ctx_window)
        );
        let think_dot = t.thinking_color(&self.thinking_level);
        let composer_border = if is_shell {
            t.success
        } else if self.streaming {
            t.accent
        } else {
            t.hairline_strong
        };

        div().w_full().px_6().pb_5().pt_2().child(
            div()
                .w_full()
                .max_w(px(760.0))
                .mx_auto()
                .flex()
                .flex_col()
                .gap_2()
                // Anchored slash command popover
                .when(!slash_matches.is_empty(), |el| {
                    el.child(
                        div()
                            .relative()
                            .p_1p5()
                            .shadow_md()
                            .child(squircle_backdrop(t.surface, Some(t.hairline_strong), 16.0))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .children(slash_matches.into_iter().enumerate().map(
                                |(i, (name, desc))| {
                                    div()
                                        .id(ElementId::Name(format!("sc-{i}").into()))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded_lg()
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(t.surface_hover))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(t.ink)
                                                .child(format!("/{name}")),
                                        )
                                        .child(div().text_xs().text_color(t.ink_muted).child(desc))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.input = format!("/{name}");
                                            let text = std::mem::take(&mut this.input);
                                            this.submit_text(text, cx);
                                        }))
                                },
                            )),
                    )
                })
                // Composer with superellipse corners
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .shadow_md()
                        .child(squircle_backdrop(t.composer_bg, Some(composer_border), 20.0))
                        // Input text area
                        .child(
                            div()
                                .min_h(px(46.0))
                                .px_4()
                                .pt_3()
                                .pb_2()
                                .text_sm()
                                .text_color(if self.input.is_empty() { t.ink_muted } else { t.ink })
                                .child(if self.input.is_empty() {
                                    "Ask Quark to inspect, edit, or run commands...".to_string()
                                } else {
                                    format!("{}▎", self.input)
                                }),
                        )
                        // Bottom bar: model, context window, effort, live cost, send
                        .child(
                            div()
                                .px_3()
                                .pb_2p5()
                                .pt_1()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            ghost_btn(
                                                "cmp-model",
                                                &format!("{} ▾", self.model_id),
                                                t,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.overlay = Some(Overlay::Model);
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .id("cmp-ctx")
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .bg(
                                                    if self.context_mode == ContextMode::Long
                                                        && has_long
                                                    {
                                                        t.accent_soft
                                                    } else {
                                                        t.composer_bg
                                                    },
                                                )
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(t.surface_hover))
                                                .active(move |s| s.bg(t.surface_active))
                                                .text_xs()
                                                .text_color(
                                                    if self.context_mode == ContextMode::Long
                                                        && has_long
                                                    {
                                                        t.accent
                                                    } else {
                                                        t.ink_secondary
                                                    },
                                                )
                                                .child(ctx_pill_label)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_context_mode(cx)
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id("cmp-think")
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(t.surface_hover))
                                                .active(move |s| s.bg(t.surface_active))
                                                .child(
                                                    div()
                                                        .w(px(6.0))
                                                        .h(px(6.0))
                                                        .rounded_full()
                                                        .bg(think_dot),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(t.ink_secondary)
                                                        .child(self.thinking_level.clone()),
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.cycle_thinking(cx)
                                                })),
                                        )
                                        .when(is_shell, |el| {
                                            el.child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(t.diff_add_bg)
                                                    .text_xs()
                                                    .text_color(t.success)
                                                    .child("shell"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2p5()
                                        .when(usage.total_tokens > 0, |el| {
                                            el.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(t.ink_muted)
                                                    .child(format!("{pct:.1}% context")),
                                            )
                                        })
                                        .child(if self.streaming {
                                            div()
                                                .id("stop-btn")
                                                .relative()
                                                .px_3()
                                                .py_1()
                                                .cursor_pointer()
                                                .hover(move |s| s.opacity(0.9))
                                                .child(squircle_backdrop(
                                                    t.diff_del_bg,
                                                    Some(t.error),
                                                    10.0,
                                                ))
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(t.error)
                                                .child("Stop")
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.cancel_flag.store(true, Ordering::Relaxed);
                                                }))
                                        } else {
                                            div()
                                                .id("send-btn")
                                                .relative()
                                                .px_3()
                                                .py_1()
                                                .cursor_pointer()
                                                .hover(move |s| s.opacity(0.9))
                                                .active(move |s| s.opacity(0.8))
                                                .child(squircle_backdrop(t.accent, None, 10.0))
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(t.accent_ink)
                                                .child("Send ↵")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let text = std::mem::take(&mut this.input);
                                                    this.submit_text(text, cx);
                                                }))
                                        }),
                                ),
                        ),
                ),
        )
    }

    fn render_overlay(&self, overlay: Overlay, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let title = match overlay {
            Overlay::Model => "Select model",
            Overlay::Tree => "Session branches",
            Overlay::Settings => "Settings",
            Overlay::Hotkeys => "Keyboard shortcuts",
        };

        let mut body = div().flex().flex_col().gap_0p5().max_h(px(470.0)).overflow_hidden();

        match overlay {
            Overlay::Model => {
                // Short vs Long context tier segmented control
                let is_long = self.context_mode == ContextMode::Long;
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .pb_2()
                        .mb_1()
                        .border_b_1()
                        .border_color(t.hairline)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .p_0p5()
                                .rounded_lg()
                                .bg(t.canvas)
                                .border_1()
                                .border_color(t.hairline)
                                .child(
                                    div()
                                        .id("tier-short")
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if !is_long { t.surface_active } else { t.canvas })
                                        .text_xs()
                                        .font_weight(if !is_long {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if !is_long { t.ink } else { t.ink_muted })
                                        .child("Short context")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.context_mode = ContextMode::Short;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .id("tier-long")
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if is_long { t.accent_soft } else { t.canvas })
                                        .text_xs()
                                        .font_weight(if is_long {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if is_long { t.accent } else { t.ink_muted })
                                        .child("Long context (1M)")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.context_mode = ContextMode::Long;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(t.ink_muted)
                                .child("100 AIC = $1.00 / 1M tok"),
                        ),
                );

                let efforts: Vec<String> = self
                    .active_model()
                    .filter(|m| !m.supported_efforts.is_empty())
                    .map(|m| m.supported_efforts.clone())
                    .unwrap_or_else(|| THINKING_LEVELS.iter().map(|s| s.to_string()).collect());
                let active_rate = self
                    .active_model()
                    .map(|m| format_tier_rate(m, self.context_mode))
                    .unwrap_or_default();
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .pb_2()
                        .mb_1()
                        .border_b_1()
                        .border_color(t.hairline)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div().pr_1().text_xs().text_color(t.ink_muted).child("Effort"),
                                )
                                .children(efforts.into_iter().enumerate().map(|(i, level)| {
                                    let active = level == self.thinking_level;
                                    let dot = t.thinking_color(&level);
                                    div()
                                        .id(ElementId::Name(format!("eff-{i}").into()))
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if active { t.surface_active } else { t.surface })
                                        .hover(move |s| s.bg(t.surface_hover))
                                        .child(div().w(px(5.0)).h(px(5.0)).rounded_full().bg(dot))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(if active {
                                                    t.ink
                                                } else {
                                                    t.ink_muted
                                                })
                                                .child(level.clone()),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.thinking_level = level.clone();
                                            let _ = this.session.append(
                                                EntryPayload::ThinkingLevelChange {
                                                    thinking_level: level.clone(),
                                                },
                                            );
                                            cx.notify();
                                        }))
                                })),
                        )
                        .child(div().text_xs().text_color(t.ink_secondary).child(active_rate)),
                );

                for (i, m) in self.models.iter().take(16).enumerate() {
                    let active = m.id == self.model_id;
                    let id = m.id.clone();
                    let ctx_str = fmt_context_tokens(m.active_context_window(self.context_mode));
                    let rate_str = format_tier_rate(m, self.context_mode);
                    let ratio_badge = if is_long {
                        long_price_ratio(m).map(|r| format!("{r:.1}x"))
                    } else {
                        None
                    };
                    body =
                        body.child(
                            div()
                                .id(ElementId::Name(format!("m-{i}").into()))
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .cursor_pointer()
                                .bg(if active { t.surface_active } else { t.surface })
                                .hover(move |s| s.bg(t.surface_hover))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div().w(px(6.0)).h(px(6.0)).rounded_full().bg(
                                                if active { t.accent } else { t.hairline_strong },
                                            ),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(if active {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(t.ink)
                                                .child(m.id.clone()),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(t.canvas)
                                                .text_xs()
                                                .text_color(t.ink_muted)
                                                .child(ctx_str),
                                        )
                                        .when_some(ratio_badge, |el, badge| {
                                            el.child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(t.accent_soft)
                                                    .text_xs()
                                                    .text_color(t.accent)
                                                    .child(badge),
                                            )
                                        }),
                                )
                                .child(div().text_xs().text_color(t.ink_secondary).child(rate_str))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_model(id.clone(), cx);
                                })),
                        );
                }
            }
            Overlay::Tree => {
                let rows = self.session.tree_rows();
                if rows.is_empty() {
                    body = body.child(
                        div()
                            .px_3()
                            .py_4()
                            .text_xs()
                            .text_color(t.ink_muted)
                            .child("No entries in this thread yet."),
                    );
                } else {
                    for (i, row) in rows.into_iter().rev().take(18).enumerate() {
                        let id = row.id.clone();
                        let indent = "  ".repeat(row.depth.min(6));
                        body = body.child(
                            div()
                                .id(ElementId::Name(format!("tr-{i}").into()))
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_1p5()
                                .rounded_lg()
                                .cursor_pointer()
                                .bg(if row.is_active { t.surface_active } else { t.surface })
                                .hover(move |s| s.bg(t.surface_hover))
                                .text_xs()
                                .text_color(if row.is_active { t.ink } else { t.ink_secondary })
                                .child(format!(
                                    "{indent}{}  {}",
                                    if row.is_active { "●" } else { "○" },
                                    row.preview
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.session.switch_leaf(&id);
                                    this.overlay = None;
                                    cx.notify();
                                })),
                        );
                    }
                }
            }
            Overlay::Settings => {
                body = body
                    .child(setting_row("set-theme", "Appearance", t.name, t).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.theme =
                                if this.theme.is_dark { Theme::light() } else { Theme::dark() };
                            cx.notify();
                        },
                    )))
                    .child(
                        setting_row(
                            "set-think",
                            "Show reasoning trace",
                            if self.show_thinking { "On" } else { "Off" },
                            t,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_thinking = !this.show_thinking;
                            cx.notify();
                        })),
                    )
                    .child(
                        setting_row(
                            "set-tools",
                            "Expand tool output",
                            if self.expand_tools { "Expanded" } else { "Compact" },
                            t,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.expand_tools = !this.expand_tools;
                            cx.notify();
                        })),
                    );
            }
            Overlay::Hotkeys => {
                for (key, desc) in [
                    ("Enter", "Send prompt, /command, or !shell"),
                    ("Shift+Enter", "Insert newline"),
                    ("Tab", "Autocomplete /command"),
                    ("Ctrl+B", "Toggle sidebar"),
                    ("Ctrl+N", "New thread"),
                    ("Ctrl+K", "Model, context, and effort"),
                    ("Ctrl+W", "Toggle short / long context window"),
                    ("Ctrl+P", "Cycle active model"),
                    ("Ctrl+T", "Cycle reasoning effort"),
                    ("Ctrl+O", "Toggle tool output expansion"),
                    ("Esc", "Close dialog or stop streaming"),
                ] {
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .child(div().text_xs().text_color(t.ink_secondary).child(desc))
                            .child(keycap(key, t)),
                    );
                }
            }
        }

        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x00000077))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .relative()
                    .w(px(640.0))
                    .shadow_lg()
                    .child(squircle_backdrop(t.surface, Some(t.hairline_strong), 22.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(t.hairline)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.ink)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .id("ov-close")
                                    .cursor_pointer()
                                    .child(keycap("esc", t))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.overlay = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().p_2().child(body)),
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
            .font_family("Google Sans Flex")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .bg(t.canvas)
            .text_color(t.ink)
            .when(self.sidebar_open, |el| el.child(self.render_sidebar(cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(t.canvas)
                    .child(self.render_top_bar(cx))
                    .child(
                        div()
                            .id("chat-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .px_6()
                            .py_5()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_4()
                                    .w_full()
                                    .max_w(px(760.0))
                                    .mx_auto()
                                    .when(messages.is_empty() && !self.streaming, |el| {
                                        el.child(self.render_empty_state(cx))
                                    })
                                    .children(messages.iter().map(|m| self.render_message(m)))
                                    .when(self.streaming, |el| {
                                        el.child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .w_full()
                                                .py_1()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            div()
                                                                .w(px(7.0))
                                                                .h(px(7.0))
                                                                .rounded_full()
                                                                .bg(t.accent)
                                                                .with_animation(
                                                                    "stream-pulse",
                                                                    Animation::new(
                                                                        Duration::from_millis(900),
                                                                    )
                                                                    .repeat()
                                                                    .with_easing(bounce(
                                                                        ease_in_out,
                                                                    )),
                                                                    |el, delta| {
                                                                        el.opacity(
                                                                            0.35 + delta * 0.65,
                                                                        )
                                                                    },
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(t.ink_muted)
                                                                .child(
                                                                    if let Some(ref tool) =
                                                                        self.active_tool
                                                                    {
                                                                        format!(
                                                                            "Running {} {}",
                                                                            tool.name,
                                                                            tool.args_preview
                                                                        )
                                                                    } else {
                                                                        format!(
                                                                            "Thinking with {}...",
                                                                            self.model_id
                                                                        )
                                                                    },
                                                                ),
                                                        ),
                                                )
                                                .when(
                                                    self.show_thinking
                                                        && !self.stream_thinking.is_empty(),
                                                    |d| {
                                                        d.child(
                                                            div()
                                                                .pl_3()
                                                                .border_l_1()
                                                                .border_color(t.hairline_strong)
                                                                .text_xs()
                                                                .text_color(t.ink_muted)
                                                                .child(
                                                                    self.stream_thinking.clone(),
                                                                ),
                                                        )
                                                    },
                                                )
                                                .when(!self.stream_text.is_empty(), |d| {
                                                    d.child(render_markdown(&self.stream_text, t))
                                                }),
                                        )
                                    }),
                            ),
                    )
                    .child(self.render_composer(cx)),
            )
            .when_some(self.overlay, |el, ov| el.child(self.render_overlay(ov, cx)))
    }
}

/// Apple continuous superellipse (squircle) rounded rectangle painted natively in GPUI.
/// Uses continuous G2 curvature control points matching macOS/iOS continuous corners.
fn squircle_backdrop(fill: Rgba, border: Option<Rgba>, radius: f32) -> AnyElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 1.0 || h <= 1.0 {
                return;
            }
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let x1 = x0 + w;
            let y1 = y0 + h;
            let r = radius.min(w * 0.48).min(h * 0.48);
            // Superellipse cubic Bezier approximation (Apple continuous corner smoothing)
            let c = r * 0.14;

            let build_path = |mut pb: PathBuilder| {
                pb.move_to(point(px(x0 + r), px(y0)));
                pb.line_to(point(px(x1 - r), px(y0)));
                pb.cubic_bezier_to(
                    point(px(x1), px(y0 + r)),
                    point(px(x1 - c), px(y0)),
                    point(px(x1), px(y0 + c)),
                );
                pb.line_to(point(px(x1), px(y1 - r)));
                pb.cubic_bezier_to(
                    point(px(x1 - r), px(y1)),
                    point(px(x1), px(y1 - c)),
                    point(px(x1 - c), px(y1)),
                );
                pb.line_to(point(px(x0 + r), px(y1)));
                pb.cubic_bezier_to(
                    point(px(x0), px(y1 - r)),
                    point(px(x0 + c), px(y1)),
                    point(px(x0), px(y1 - c)),
                );
                pb.line_to(point(px(x0), px(y0 + r)));
                pb.cubic_bezier_to(
                    point(px(x0 + r), px(y0)),
                    point(px(x0), px(y0 + c)),
                    point(px(x0 + c), px(y0)),
                );
                pb.close();
                pb.build().ok()
            };

            if let Some(fill_path) = build_path(PathBuilder::fill()) {
                window.paint_path(fill_path, fill);
            }
            if let Some(stroke_color) = border
                && let Some(stroke_path) = build_path(PathBuilder::stroke(px(1.0)))
            {
                window.paint_path(stroke_path, stroke_color);
            }
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

/// Minimal geometric 3-node strong-force mark for Quark inside an Apple squircle.
fn quark_mark(t: Theme, size_px: f32) -> Div {
    let dot = (size_px * 0.24).max(4.0);
    div()
        .relative()
        .w(px(size_px))
        .h(px(size_px))
        .child(squircle_backdrop(t.accent_soft, Some(t.hairline_strong), size_px * 0.28))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px((size_px * 0.1).max(2.0)))
        .child(div().w(px(dot)).h(px(dot)).rounded_full().bg(t.accent))
        .child(
            div()
                .flex()
                .gap(px((size_px * 0.14).max(2.5)))
                .child(div().w(px(dot)).h(px(dot)).rounded_full().bg(t.ink))
                .child(div().w(px(dot)).h(px(dot)).rounded_full().bg(t.ink_secondary)),
        )
}

fn ghost_btn(id: &'static str, label: &str, t: Theme) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .hover(move |s| s.bg(t.surface_hover))
        .active(move |s| s.bg(t.surface_active))
        .text_xs()
        .text_color(t.ink_secondary)
        .child(label.to_string())
}

fn keycap(label: &str, t: Theme) -> Div {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(t.canvas)
        .border_1()
        .border_color(t.hairline_strong)
        .text_xs()
        .text_color(t.ink_muted)
        .child(label.to_string())
}

fn setting_row(id: &'static str, label: &str, value: &str, t: Theme) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_between()
        .px_3()
        .py_2()
        .rounded_lg()
        .cursor_pointer()
        .hover(move |s| s.bg(t.surface_hover))
        .active(move |s| s.bg(t.surface_active))
        .child(div().text_sm().text_color(t.ink).child(label.to_string()))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.accent)
                .child(value.to_string()),
        )
}

/// Copilot rates are AIC per 1M tokens; 100 AIC is $1.00.
fn fmt_aic(v: f64) -> String {
    if (v - v.round()).abs() < 0.005 {
        format!("{}", v.round() as i64)
    } else if v < 1.0 {
        format!("{v:.3}")
    } else {
        format!("{v:.2}")
    }
}

fn fmt_context_tokens(tokens: usize) -> String {
    if tokens < 1_000_000 {
        return format!("{}k", tokens / 1000);
    }
    let m = tokens as f64 / 1_000_000.0;
    if (m - m.round()).abs() < 0.01 {
        format!("{}M", m.round() as usize)
    } else {
        format!("{m:.2}M")
    }
}

fn format_tier_rate(m: &ModelInfo, mode: ContextMode) -> String {
    let tier = m.active_tier(mode);
    if tier.input_aic == 0.0 && tier.output_aic == 0.0 {
        return "included".into();
    }
    let (i, o) = (tier.input_aic, tier.output_aic);
    format!("{}/{} AIC (${:.2}/${:.2})", fmt_aic(i), fmt_aic(o), i / 100.0, o / 100.0)
}

/// How much more the long tier costs per input token, when it differs.
fn long_price_ratio(m: &ModelInfo) -> Option<f64> {
    let ratio = m.long_tier.as_ref()?.input_aic / m.default_tier.input_aic;
    (ratio.is_finite() && (ratio - 1.0).abs() > 0.05).then_some(ratio)
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max_chars {
        return line.to_string();
    }
    let cut: String = line.chars().take(max_chars - 1).collect();
    let cut = cut.rsplit_once(' ').map(|(head, _)| head).unwrap_or(&cut);
    format!("{}…", cut.trim_end_matches([',', '.', ';', ':']))
}

fn tool_title(name: &str) -> &'static str {
    match name {
        "read" => "Read file",
        "write" => "Write file",
        "edit" => "Edit file",
        "bash" => "Run command",
        "grep" => "Search text",
        "find" => "Find files",
        "ls" => "List directory",
        _ => "Tool",
    }
}

fn compact_args(args: &Value) -> String {
    if let Some(obj) = args.as_object() {
        let parts: Vec<String> = obj
            .iter()
            .take(2)
            .map(|(k, v)| {
                let s = match v.as_str() {
                    Some(st) => st.to_string(),
                    None => v.to_string(),
                };
                format!("{k}={}", s.chars().take(32).collect::<String>())
            })
            .collect();
        return parts.join(" ");
    }
    args.to_string().chars().take(48).collect()
}

fn render_diff(diff: &str, t: Theme) -> Div {
    div().flex().flex_col().bg(t.code_bg).font_family(MONO).py_1().children(
        diff.lines().take(24).map(|line| {
            let (bg, fg) = if line.starts_with('+') && !line.starts_with("+++") {
                (t.diff_add_bg, t.diff_add_fg)
            } else if line.starts_with('-') && !line.starts_with("---") {
                (t.diff_del_bg, t.diff_del_fg)
            } else {
                (t.code_bg, t.ink_muted)
            };
            div().px_3().py_0p5().bg(bg).text_xs().text_color(fg).child(line.to_string())
        }),
    )
}

fn render_markdown(md: &str, t: Theme) -> Div {
    let mut col = div().flex().flex_col().gap_2().w_full();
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
                        .w_full()
                        .rounded_lg()
                        .bg(t.code_bg)
                        .font_family(MONO)
                        .border_1()
                        .border_color(t.hairline)
                        .overflow_hidden()
                        .when(!code_lang.is_empty(), |el| {
                            el.child(
                                div()
                                    .px_3()
                                    .py_1()
                                    .bg(t.surface)
                                    .border_b_1()
                                    .border_color(t.hairline)
                                    .text_xs()
                                    .text_color(t.ink_muted)
                                    .child(code_lang.clone()),
                            )
                        })
                        .child(
                            div()
                                .px_3()
                                .py_2p5()
                                .text_xs()
                                .text_color(t.ink)
                                .child(code_buf.join("\n")),
                        ),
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
        if let Some(h) = line
            .strip_prefix("### ")
            .or_else(|| line.strip_prefix("## "))
            .or_else(|| line.strip_prefix("# "))
        {
            col = col.child(
                div()
                    .pt_1()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink)
                    .child(h.replace("**", "")),
            );
        } else if let Some(q) = line.strip_prefix("> ") {
            col = col.child(
                div()
                    .pl_3()
                    .border_l_1()
                    .border_color(t.hairline_strong)
                    .text_sm()
                    .text_color(t.ink_secondary)
                    .child(q.replace("**", "")),
            );
        } else if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            col = col.child(
                div()
                    .flex()
                    .w_full()
                    .gap_2()
                    .child(div().text_sm().text_color(t.ink_muted).child("•"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(t.ink)
                            .child(item.replace("**", "")),
                    ),
            );
        } else if !line.trim().is_empty() {
            col = col.child(
                div().w_full().min_w_0().text_sm().text_color(t.ink).child(line.replace("**", "")),
            );
        }
    }
    if in_code && !code_buf.is_empty() {
        col = col.child(
            div()
                .px_3()
                .py_2p5()
                .rounded_lg()
                .bg(t.code_bg)
                .font_family(MONO)
                .border_1()
                .border_color(t.hairline)
                .text_xs()
                .text_color(t.ink)
                .child(code_buf.join("\n")),
        );
    }
    col
}
