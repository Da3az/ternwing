//! Interactive frontend: inline (no alternate screen, no mouse capture), so scrollback,
//! search, selection and copy stay with the terminal.

mod input;
mod markdown;
mod render;
mod style;

use std::io::Stdout;
use std::time::{Duration, Instant};

use crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::agent::Agent;
use crate::cancel::{self, CancelHandle};
use crate::checkpoint::UndoReport;
use crate::events::{Answer, Event};
use crate::permissions::Mode;
use input::Editor;
use markdown::Markdown;
use render::Renderer;
use style::{CYAN, GRAY, GREEN, RED, Style, YELLOW, span, wrap, wrap_plain};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const HELP: &[&str] = &[
    "Enter send · Alt+Enter / Ctrl+J newline · Esc or Ctrl+C interrupt · Ctrl+D quit",
    "/undo        revert the last turn (files + conversation), prompt returns to the input",
    "/redo        re-apply what /undo reverted",
    "/rewind [N]  list turns, or go back to before turn N",
    "/context     what fills the context window",
    "/prompt      write the exact system prompt + tool schemas to a file",
    "/compact     summarize older turns now",
    "/mode [m]    show or set permissions: ask | auto-edit | auto | allow-all",
    "/model [m]   show or set the model",
    "/clear       start a new session",
    "/quit        exit",
];

type TurnResult = (Agent, Result<String, String>);

struct ActiveTool {
    name: String,
    detail: String,
    started: Instant,
}

struct Ask {
    tool: String,
    detail: String,
    reply: oneshot::Sender<Answer>,
}

struct App {
    agent: Option<Agent>,
    job: Option<JoinHandle<TurnResult>>,
    cancel: Option<CancelHandle>,
    editor: Editor,
    renderer: Renderer<Stdout>,
    md: Markdown,
    partial: String,
    pending: Vec<String>,
    tools: Vec<ActiveTool>,
    subs: Vec<String>,
    ask: Option<Ask>,
    queued: Option<String>,
    width: usize,
    height: usize,
    spin: usize,
    job_started: Instant,
    reasoning: usize,
    used: u64,
    window: u64,
    model: String,
    mode: Mode,
    color: bool,
    quit_armed: bool,
    quit: bool,
    text_started: bool,
}

pub async fn run(agent: Agent, mut events: mpsc::UnboundedReceiver<Event>, resumed: bool) -> i32 {
    let (w, h) = crossterm::terminal::size()
        .ok()
        .filter(|&(w, h)| w > 0 && h > 0)
        .unwrap_or((80, 24));
    let mut app = App {
        model: agent.client.model().to_string(),
        mode: agent.perms.lock().map(|p| p.mode).unwrap_or(Mode::Ask),
        window: agent.cfg.llm.context_window,
        used: agent.estimate_tokens(),
        agent: Some(agent),
        job: None,
        cancel: None,
        editor: Editor::default(),
        renderer: Renderer::new(std::io::stdout()),
        md: Markdown::default(),
        partial: String::new(),
        pending: Vec::new(),
        tools: Vec::new(),
        subs: Vec::new(),
        ask: None,
        queued: None,
        width: w as usize,
        height: h as usize,
        spin: 0,
        job_started: Instant::now(),
        reasoning: 0,
        color: std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        quit_armed: false,
        quit: false,
        text_started: false,
    };

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("ternwing: this terminal does not support raw mode; use -p for non-interactive use");
        return 1;
    }
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste);
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    app.banner(resumed);
    let (key_tx, mut keys) = mpsc::unbounded_channel::<TermEvent>();
    std::thread::spawn(move || {
        while let Ok(ev) = crossterm::event::read() {
            if key_tx.send(ev).is_err() {
                break;
            }
        }
    });

    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    app.draw();
    while !app.quit {
        let running = app.job.is_some();
        tokio::select! {
            Some(ev) = keys.recv() => app.on_term(ev),
            Some(ev) = events.recv() => app.on_agent(ev),
            done = wait_job(&mut app.job), if running => app.on_job_done(done),
            _ = ticker.tick(), if running => app.spin = (app.spin + 1) % SPINNER.len(),
        }
        app.draw();
    }
    if let Some(c) = &app.cancel {
        c.cancel();
    }
    let _ = app.renderer.finish();
    restore_terminal();
    0
}

async fn wait_job(job: &mut Option<JoinHandle<TurnResult>>) -> Option<TurnResult> {
    match job {
        Some(h) => {
            let r = h.await.ok();
            *job = None;
            r
        }
        None => std::future::pending().await,
    }
}

fn restore_terminal() {
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableBracketedPaste,
        crossterm::cursor::Show
    );
    let _ = crossterm::terminal::disable_raw_mode();
}

impl App {
    fn w(&self) -> usize {
        self.width.saturating_sub(1).max(10)
    }

    fn commit_rows(&mut self, rows: Vec<String>) {
        self.pending.extend(rows);
    }

    fn commit(&mut self, text: &str, style: Style, hang: usize) {
        for l in text.split('\n') {
            let rows = wrap_plain(l, style, self.w(), hang, self.color);
            self.commit_rows(rows);
        }
    }

    fn notice(&mut self, text: &str) {
        self.commit(&format!("· {text}"), Style::fg(GRAY), 2);
    }

    fn warn(&mut self, text: &str) {
        self.commit(&format!("! {text}"), Style::fg(YELLOW), 2);
    }

    fn error(&mut self, text: &str) {
        self.commit(&format!("✗ {text}"), Style::fg(RED), 2);
    }

    fn banner(&mut self, resumed: bool) {
        let cwd = self
            .agent
            .as_ref()
            .map(|a| a.ctx.cwd.display().to_string())
            .unwrap_or_default();
        self.commit(
            &format!(
                "ternwing {} · {} · mode {} · {cwd}",
                env!("CARGO_PKG_VERSION"),
                self.model,
                self.mode.name()
            ),
            Style::fg(GRAY),
            0,
        );
        if resumed {
            let (id, turns) = self
                .agent
                .as_ref()
                .map(|a| (a.session.id.clone(), a.turns()))
                .unwrap_or_default();
            self.notice(&format!("resumed session {id} ({turns} turns)"));
        }
        self.commit("/help for commands", Style::fg(GRAY), 0);
    }

    // ---------------------------------------------------------------- drawing

    fn draw(&mut self) {
        let width = self.w();
        let max_rows = self.height.saturating_sub(1).max(3);
        let mut live: Vec<String> = Vec::new();

        if !self.partial.is_empty() {
            let (l, hang) = self.md.clone().render(&self.partial);
            let rows = wrap(&l, width, hang, self.color);
            let keep = rows.len().saturating_sub(6);
            live.extend(rows.into_iter().skip(keep));
        }
        for t in self.tools.iter().take(4) {
            let text = format!(
                "{} {} {}  ({}s)",
                SPINNER[self.spin],
                t.name,
                crate::util::head_chars(t.detail.lines().next().unwrap_or(""), 120),
                t.started.elapsed().as_secs()
            );
            live.extend(
                wrap_plain(&text, Style::fg(CYAN), width, 2, self.color)
                    .into_iter()
                    .take(2),
            );
        }
        for s in &self.subs {
            live.extend(
                wrap_plain(s, Style::fg(GRAY), width, 4, self.color)
                    .into_iter()
                    .take(1),
            );
        }

        let mut cursor_row;
        let mut cursor_col;
        if let Some(ask) = &self.ask {
            let head = format!("Allow {}?", ask.tool);
            live.extend(wrap_plain(
                &head,
                Style::fg(YELLOW).bold(),
                width,
                2,
                self.color,
            ));
            let detail: Vec<String> = ask
                .detail
                .lines()
                .flat_map(|l| wrap_plain(&format!("  {l}"), Style::default(), width, 2, self.color))
                .take(6)
                .collect();
            live.extend(detail);
            live.push(
                wrap_plain(
                    "[y] yes   [n] no   [a] always (this session)",
                    Style::fg(YELLOW),
                    width,
                    0,
                    self.color,
                )
                .join(""),
            );
            cursor_row = live.len() - 1;
            cursor_col = 0;
        } else {
            live.push(
                wrap_plain(&"─".repeat(width), Style::fg(GRAY), width, 0, self.color).join(""),
            );
            let (rows, (crow, ccol)) = self.editor.layout(width);
            let budget = (max_rows / 2).max(3);
            let skip = crow.saturating_sub(budget.saturating_sub(1));
            let base = live.len();
            for (i, r) in rows.iter().enumerate().skip(skip).take(budget) {
                let style = if i == 0 {
                    Style::fg(CYAN).bold()
                } else {
                    Style::default()
                };
                // Style only the prompt marker; keep typed text plain.
                let (marker, rest) =
                    r.split_at(r.char_indices().nth(2).map_or(r.len(), |(i, _)| i));
                let mut l = vec![span(marker, style)];
                l.push(span(rest, Style::default()));
                live.push(wrap(&l, width + 2, 0, self.color).join(""));
            }
            cursor_row = base + crow - skip;
            cursor_col = ccol;
        }
        live.push(self.status_line(width));

        // Keep the live region smaller than the screen: drop from the top.
        if live.len() > max_rows {
            let drop = live.len() - max_rows;
            live.drain(..drop);
            cursor_row = cursor_row.saturating_sub(drop);
            if self.ask.is_some() {
                cursor_col = 0;
            }
        }
        let pending = std::mem::take(&mut self.pending);
        let _ = self
            .renderer
            .frame(&pending, &live, (cursor_row, cursor_col));
    }

    fn status_line(&self, width: usize) -> String {
        let left = if self.job.is_some() {
            let what = if self.ask.is_some() {
                "waiting for approval".to_string()
            } else if let Some(t) = self.tools.first() {
                format!("running {}", t.name)
            } else if self.partial.is_empty() && !self.text_started {
                if self.reasoning > 0 {
                    format!("thinking ({} chars)", self.reasoning)
                } else {
                    "waiting for model".into()
                }
            } else {
                "writing".into()
            };
            format!(
                "{} {what} · {}s · Esc to interrupt",
                SPINNER[self.spin],
                self.job_started.elapsed().as_secs()
            )
        } else if self.quit_armed {
            "press Ctrl+C again to exit".into()
        } else {
            String::new()
        };
        let pct = self.used * 100 / self.window.max(1);
        let right = format!("{} · ctx {pct}% · {}", self.model, self.mode.name());
        let gap = width
            .saturating_sub(style::width_of(&left) + style::width_of(&right))
            .max(1);
        let text = format!("{left}{}{right}", " ".repeat(gap));
        wrap_plain(
            crate::util::head_chars(&text, width),
            Style::fg(GRAY),
            width + 1,
            0,
            self.color,
        )
        .into_iter()
        .next()
        .unwrap_or_default()
    }

    // ---------------------------------------------------------------- terminal input

    fn on_term(&mut self, ev: TermEvent) {
        match ev {
            TermEvent::Resize(w, h) => {
                self.width = if w > 0 { w as usize } else { 80 };
                self.height = if h > 0 { h as usize } else { 24 };
                self.renderer.invalidate();
            }
            TermEvent::Paste(text) => {
                if self.ask.is_none() {
                    self.editor.insert(&text);
                }
            }
            TermEvent::Key(k) if k.kind == KeyEventKind::Press => self.on_key(k),
            _ => {}
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        if !(ctrl && k.code == KeyCode::Char('c')) {
            self.quit_armed = false;
        }
        if let Some(ask) = self.ask.take() {
            let answer = match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(Answer::Yes),
                KeyCode::Char('a') | KeyCode::Char('A') => Some(Answer::Always),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(Answer::No),
                KeyCode::Char('c') if ctrl => Some(Answer::No),
                _ => None,
            };
            match answer {
                Some(a) => {
                    let label = match a {
                        Answer::Yes => "allowed",
                        Answer::Always => "allowed for session",
                        Answer::No => "declined",
                    };
                    self.commit(
                        &format!(
                            "  {label}: {} {}",
                            ask.tool,
                            ask.detail.lines().next().unwrap_or("")
                        ),
                        Style::fg(GRAY),
                        4,
                    );
                    let _ = ask.reply.send(a);
                }
                None => self.ask = Some(ask),
            }
            return;
        }
        match k.code {
            KeyCode::Char('c') if ctrl => {
                if self.job.is_some() {
                    self.interrupt();
                } else if !self.editor.is_empty() {
                    self.editor.clear();
                } else if self.quit_armed {
                    self.quit = true;
                } else {
                    self.quit_armed = true;
                }
            }
            KeyCode::Char('d') if ctrl && self.editor.is_empty() && self.job.is_none() => {
                self.quit = true
            }
            KeyCode::Esc => {
                if self.job.is_some() {
                    self.interrupt();
                }
            }
            KeyCode::Enter if alt || k.modifiers.contains(KeyModifiers::SHIFT) => {
                self.editor.insert("\n")
            }
            KeyCode::Char('j') if ctrl => self.editor.insert("\n"),
            KeyCode::Enter => self.submit(),
            KeyCode::Char('a') if ctrl => self.editor.home(),
            KeyCode::Char('e') if ctrl => self.editor.end(),
            KeyCode::Char('u') if ctrl => self.editor.kill_to_start(),
            KeyCode::Char('k') if ctrl => self.editor.kill_to_end(),
            KeyCode::Char('w') if ctrl => self.editor.delete_word(),
            KeyCode::Char('l') if ctrl => self.renderer.invalidate(),
            KeyCode::Backspace if alt => self.editor.delete_word(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Up => self.editor.up(),
            KeyCode::Down => self.editor.down(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Tab => self.editor.insert("    "),
            KeyCode::Char(c) if !ctrl => {
                let mut b = [0u8; 4];
                self.editor.insert(c.encode_utf8(&mut b));
            }
            _ => {}
        }
    }

    fn interrupt(&mut self) {
        if let Some(c) = &self.cancel {
            c.cancel();
        }
        if let Some(ask) = self.ask.take() {
            let _ = ask.reply.send(Answer::No);
        }
    }

    fn submit(&mut self) {
        let text = self.editor.take();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.starts_with('/') {
            self.command(trimmed);
            return;
        }
        if self.job.is_some() {
            self.queued = Some(text.clone());
            self.notice("queued; it will be sent when the current turn finishes");
            return;
        }
        self.start_turn(text);
    }

    fn start_turn(&mut self, text: String) {
        let Some(mut agent) = self.agent.take() else {
            return;
        };
        self.commit_rows(vec![String::new()]);
        let mut first = true;
        for l in text.split('\n') {
            let prefix = if first { "› " } else { "  " };
            first = false;
            let rows = wrap(
                &vec![
                    span(prefix, Style::fg(CYAN).bold()),
                    span(l, Style::default().bold()),
                ],
                self.w(),
                2,
                self.color,
            );
            self.commit_rows(rows);
        }
        let (handle, token) = cancel::pair();
        self.cancel = Some(handle);
        self.job_started = Instant::now();
        self.reasoning = 0;
        self.text_started = false;
        self.job = Some(tokio::spawn(async move {
            let r = agent.run_turn(text, token).await;
            (agent, r)
        }));
    }

    fn on_job_done(&mut self, done: Option<TurnResult>) {
        self.flush_partial();
        self.tools.clear();
        self.subs.clear();
        if let Some(ask) = self.ask.take() {
            let _ = ask.reply.send(Answer::No);
        }
        self.cancel = None;
        match done {
            Some((agent, result)) => {
                self.used = agent.estimate_tokens();
                self.agent = Some(agent);
                if let Err(e) = result {
                    if e == "cancelled" {
                        self.warn("interrupted");
                    } else {
                        self.error(&e);
                    }
                }
            }
            None => {
                self.error("the agent task crashed; start a new session with /clear");
            }
        }
        if let Some(q) = self.queued.take()
            && self.agent.is_some()
        {
            self.start_turn(q);
        }
    }

    // ---------------------------------------------------------------- agent events

    fn flush_partial(&mut self) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            let (l, hang) = self.md.render(&line);
            let rows = wrap(&l, self.w(), hang, self.color);
            self.commit_rows(rows);
        }
    }

    fn on_agent(&mut self, ev: Event) {
        match ev {
            Event::Text(t) => {
                if !self.text_started {
                    self.text_started = true;
                    self.commit_rows(vec![String::new()]);
                }
                self.partial.push_str(&t);
                while let Some(pos) = self.partial.find('\n') {
                    let rest = self.partial.split_off(pos + 1);
                    let mut line = std::mem::replace(&mut self.partial, rest);
                    line.pop();
                    let (l, hang) = self.md.render(&line);
                    let rows = wrap(&l, self.w(), hang, self.color);
                    self.commit_rows(rows);
                }
            }
            Event::Reasoning(n) => self.reasoning += n,
            Event::StepDone => {
                self.flush_partial();
                self.md = Markdown::default();
                self.text_started = false;
                self.reasoning = 0;
            }
            Event::ToolStart { name, detail } => {
                self.commit_tool_header(&name, &detail);
                self.tools.push(ActiveTool {
                    name,
                    detail,
                    started: Instant::now(),
                });
            }
            Event::ToolEnd {
                name,
                detail,
                summary,
                preview,
                is_error,
            } => {
                match self
                    .tools
                    .iter()
                    .position(|t| t.name == name && t.detail == detail)
                {
                    Some(i) => {
                        self.tools.remove(i);
                    }
                    None => self.commit_tool_header(&name, &detail),
                }
                if name == "task" {
                    self.subs.clear();
                }
                let (mark, st) = if is_error {
                    ("✗", Style::fg(RED))
                } else {
                    ("⎿", Style::fg(GRAY))
                };
                self.commit(&format!("  {mark} {summary}"), st, 4);
                for p in preview.iter().take(6) {
                    let st = if p.starts_with("+ ") {
                        Style::fg(GREEN)
                    } else if p.starts_with("- ") {
                        Style::fg(RED)
                    } else {
                        Style::fg(GRAY)
                    };
                    let rows = wrap_plain(&format!("    {p}"), st, self.w(), 4, self.color);
                    self.commit_rows(rows.into_iter().take(2).collect());
                }
            }
            Event::Ask {
                tool,
                detail,
                reply,
            } => {
                if let Some(old) = self.ask.replace(Ask {
                    tool,
                    detail,
                    reply,
                }) {
                    let _ = old.reply.send(Answer::No);
                }
            }
            Event::Sub { label, line } => {
                self.subs.push(format!("    ↳ [{label}] {line}"));
                if self.subs.len() > 3 {
                    self.subs.remove(0);
                }
            }
            Event::Usage { used, window } => {
                self.used = used;
                self.window = window;
            }
            Event::Notice(n) => self.notice(&n),
            Event::Warn(w) => self.warn(&w),
        }
    }

    fn commit_tool_header(&mut self, name: &str, detail: &str) {
        let first = detail.lines().next().unwrap_or("");
        let more = if detail.lines().count() > 1 {
            " …"
        } else {
            ""
        };
        let l = vec![
            span("● ", Style::fg(GREEN)),
            span(format!("{name} "), Style::default().bold()),
            span(
                format!("{}{more}", crate::util::head_chars(first, 300)),
                Style::default(),
            ),
        ];
        let rows = wrap(&l, self.w(), 2, self.color);
        self.commit_rows(rows.into_iter().take(3).collect());
    }

    // ---------------------------------------------------------------- slash commands

    fn report_undo(&mut self, what: &str, r: &UndoReport) {
        let mut msg = format!("{what}: {} file(s) restored", r.restored.len());
        if !r.not_restorable.is_empty() {
            let cwd = self
                .agent
                .as_ref()
                .map(|a| a.ctx.cwd.clone())
                .unwrap_or_default();
            let names: Vec<String> = r
                .not_restorable
                .iter()
                .take(5)
                .map(|p| crate::util::display_path(&cwd, p))
                .collect();
            msg.push_str(&format!(
                "; not restorable (changed by bash or too large): {}",
                names.join(", ")
            ));
        }
        self.notice(&msg);
    }

    fn command(&mut self, cmd: &str) {
        let (name, arg) = match cmd.split_once(char::is_whitespace) {
            Some((n, a)) => (n, a.trim()),
            None => (cmd, ""),
        };
        let busy = self.job.is_some();
        if busy && !matches!(name, "/help" | "/context" | "/quit" | "/exit") {
            self.warn("busy: interrupt (Esc) first");
            return;
        }
        match name {
            "/help" => {
                for h in HELP {
                    self.commit(h, Style::fg(GRAY), 13);
                }
            }
            "/quit" | "/exit" => self.quit = true,
            "/undo" => {
                let r = self.agent.as_mut().and_then(Agent::undo);
                match r {
                    Some((prompt, report)) => {
                        self.report_undo("undid last turn", &report);
                        self.editor.set(&prompt);
                        self.used = self.agent.as_ref().map_or(0, Agent::estimate_tokens);
                    }
                    None => self.notice("nothing to undo"),
                }
            }
            "/redo" => {
                let r = self.agent.as_mut().and_then(Agent::redo);
                match r {
                    Some(report) => {
                        self.report_undo("redid turn", &report);
                        self.editor.clear();
                        self.used = self.agent.as_ref().map_or(0, Agent::estimate_tokens);
                    }
                    None => self.notice("nothing to redo"),
                }
            }
            "/rewind" => self.rewind(arg),
            "/context" => {
                let lines = self
                    .agent
                    .as_ref()
                    .map(Agent::context_report)
                    .unwrap_or_default();
                for l in lines {
                    self.commit(&l, Style::fg(GRAY), 2);
                }
            }
            "/prompt" => match self.agent.as_ref().and_then(Agent::dump_prompt) {
                Some(p) => {
                    self.notice(&format!("system prompt + tools written to {}", p.display()))
                }
                None => self.error("could not write the prompt file"),
            },
            "/compact" => {
                let Some(mut agent) = self.agent.take() else {
                    return;
                };
                let (handle, token) = cancel::pair();
                self.cancel = Some(handle);
                self.job_started = Instant::now();
                self.job = Some(tokio::spawn(async move {
                    let r = agent.compact_now(&token).await.map(|_| String::new());
                    (agent, r)
                }));
            }
            "/mode" => {
                if arg.is_empty() {
                    self.notice(&format!(
                        "mode: {} (ask | auto-edit | auto | allow-all)",
                        self.mode.name()
                    ));
                } else if let Some(m) = Mode::parse(arg) {
                    if let Some(a) = &self.agent
                        && let Ok(mut p) = a.perms.lock()
                    {
                        p.mode = m;
                    }
                    self.mode = m;
                    self.notice(&format!("mode set to {}", m.name()));
                } else {
                    self.error("unknown mode (ask | auto-edit | auto | allow-all)");
                }
            }
            "/model" => {
                if arg.is_empty() {
                    self.notice(&format!("model: {}", self.model));
                } else if let Some(a) = self.agent.as_mut() {
                    a.client.set_model(arg);
                    self.model = arg.to_string();
                    self.notice(&format!("model set to {arg} (this session)"));
                }
            }
            "/clear" => self.new_session(),
            _ => self.error(&format!("unknown command {name} (try /help)")),
        }
    }

    fn rewind(&mut self, arg: &str) {
        let Some(agent) = self.agent.as_mut() else {
            return;
        };
        let titles = agent.turn_titles();
        if titles.is_empty() {
            self.notice("no turns to rewind");
            return;
        }
        let Ok(n) = arg.parse::<usize>() else {
            for (i, t) in titles.iter().enumerate() {
                self.commit(&format!("  {:>3}. {t}", i + 1), Style::fg(GRAY), 7);
            }
            self.notice("/rewind N goes back to before turn N (files + conversation)");
            return;
        };
        if n == 0 || n > titles.len() {
            self.error(&format!("turn must be between 1 and {}", titles.len()));
            return;
        }
        let mut restored = 0;
        let mut lost = Vec::new();
        let mut prompt = String::new();
        while agent.turns() >= n {
            match agent.undo() {
                Some((p, r)) => {
                    restored += r.restored.len();
                    lost.extend(r.not_restorable);
                    prompt = p;
                }
                None => break,
            }
        }
        let report = UndoReport {
            restored: (0..restored).map(|_| std::path::PathBuf::new()).collect(),
            not_restorable: lost,
        };
        self.report_undo(&format!("rewound to before turn {n}"), &report);
        self.editor.set(&prompt);
        self.used = self.agent.as_ref().map_or(0, Agent::estimate_tokens);
    }

    fn new_session(&mut self) {
        let Some(old) = self.agent.take() else { return };
        let cwd = old.ctx.cwd.clone();
        let cfg = old.cfg.clone();
        let mode = self.mode;
        let events = old_events(&old);
        drop(old);
        match crate::build_agent(cfg, &cwd, mode, None, true, events) {
            Ok(mut a) => {
                a.client.set_model(&self.model);
                self.used = a.estimate_tokens();
                self.notice(&format!("new session {}", a.session.id));
                self.agent = Some(a);
            }
            Err(e) => self.error(&e),
        }
    }
}

fn old_events(agent: &Agent) -> crate::events::Events {
    agent.events_sender()
}
