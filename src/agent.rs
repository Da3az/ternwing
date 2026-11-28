//! The agent loop: one run at a time, every tool call answered, compaction before each
//! request, undo/redo per turn, and sub-agents with fresh context.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::oneshot;

use crate::api::{ApiError, Client, Delta, Usage};
use crate::cancel::Cancel;
use crate::checkpoint::UndoReport;
use crate::config::Config;
use crate::events::{Answer, Event, Events};
use crate::message::{Message, Role};
use crate::permissions::{Action, Permissions};
use crate::session::{Record, Replayed, Session};
use crate::tools::{self, ToolCtx, ToolOutput};
use crate::util::{clip_middle, estimate_tokens};

/// Tool results older than the last N messages may be thinned during compaction.
const KEEP_RECENT: usize = 8;
const THIN_ABOVE_CHARS: usize = 1_500;
const THIN_MARK: &str = "[thinned]";
const SUMMARY_MARK: &str = "[Conversation summary]";
/// Compaction starts when the estimate passes this share of the prompt budget.
const COMPACT_AT_PERCENT: u64 = 85;
const SUB_TOOLS: &[&str] = &["read", "bash", "grep", "glob"];

struct RedoEntry {
    start: usize,
    id: usize,
    removed: Vec<Message>,
}

pub struct Agent {
    pub client: Client,
    pub cfg: Arc<Config>,
    pub ctx: Arc<ToolCtx>,
    pub perms: Arc<Mutex<Permissions>>,
    pub messages: Vec<Message>,
    pub session: Session,
    events: Events,
    interactive: bool,
    tools: Vec<Value>,
    tools_chars: usize,
    turn_starts: Vec<usize>,
    turn_ids: Vec<usize>,
    next_turn_id: usize,
    redo: Vec<RedoEntry>,
    /// (prompt tokens reported by the API, message chars at that moment)
    last_usage: Option<(u64, usize)>,
    /// Token counts reported by the provider for the last request.
    pub last_api_usage: Option<Usage>,
    last_call: Option<(String, String, usize)>,
    /// Some(label) for sub-agents.
    sub_label: Option<String>,
    task_counter: Arc<AtomicUsize>,
}

pub struct AgentParts {
    pub client: Client,
    pub cfg: Arc<Config>,
    pub ctx: Arc<ToolCtx>,
    pub perms: Arc<Mutex<Permissions>>,
    pub session: Session,
    pub events: Events,
    pub interactive: bool,
}

impl Agent {
    pub fn new(parts: AgentParts, system: String, replayed: Option<Replayed>) -> Agent {
        let tools = tools::schemas(true);
        let tools_chars = serde_json::to_string(&tools).map_or(0, |s| s.len());
        let mut messages = vec![Message::system(system)];
        let (mut turn_starts, mut turn_ids) = (Vec::new(), Vec::new());
        if let Some(r) = replayed {
            messages.extend(r.messages);
            turn_starts = r.turn_starts;
            turn_ids = r.turn_ids;
        }
        let next_turn_id = turn_ids.iter().max().map_or(1, |m| m + 1);
        Agent {
            client: parts.client,
            cfg: parts.cfg,
            ctx: parts.ctx,
            perms: parts.perms,
            messages,
            session: parts.session,
            events: parts.events,
            interactive: parts.interactive,
            tools,
            tools_chars,
            turn_starts,
            turn_ids,
            next_turn_id,
            redo: Vec::new(),
            last_usage: None,
            last_api_usage: None,
            last_call: None,
            sub_label: None,
            task_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn emit(&self, ev: Event) {
        let ev = match (&self.sub_label, ev) {
            (None, ev) => ev,
            (Some(label), Event::ToolStart { name, detail }) => Event::Sub {
                label: label.clone(),
                line: format!("{name} {}", crate::util::head_chars(&detail, 80)),
            },
            (
                Some(_),
                Event::Ask {
                    tool,
                    detail,
                    reply,
                },
            ) => Event::Ask {
                tool,
                detail,
                reply,
            },
            (Some(label), Event::Warn(w)) => Event::Sub {
                label: label.clone(),
                line: w,
            },
            // Sub-agent text, usage and notices stay out of the main transcript.
            (Some(_), _) => return,
        };
        let _ = self.events.send(ev);
    }

    fn push(&mut self, msg: Message, turn_id: Option<usize>) {
        self.session.append(&Record::Msg {
            msg: msg.clone(),
            turn_id,
        });
        self.messages.push(msg);
    }

    pub fn turns(&self) -> usize {
        self.turn_starts.len()
    }

    /// First line of each turn's prompt, for `/rewind`.
    pub fn turn_titles(&self) -> Vec<String> {
        self.turn_starts
            .iter()
            .map(|&i| {
                let t = self.messages.get(i).map(Message::text).unwrap_or("");
                crate::util::head_chars(t.lines().next().unwrap_or(""), 70).to_string()
            })
            .collect()
    }

    pub fn estimate_tokens(&self) -> u64 {
        let chars: usize = self.messages.iter().map(Message::char_len).sum();
        match self.last_usage {
            Some((tokens, at)) if chars >= at => tokens + estimate_tokens(chars - at),
            _ => estimate_tokens(chars + self.tools_chars),
        }
    }

    pub fn context_report(&self) -> Vec<String> {
        let system = self.messages.first().map_or(0, Message::char_len);
        let (mut user, mut assistant, mut tool) = (0usize, 0usize, 0usize);
        for m in self.messages.iter().skip(1) {
            match m.role {
                Role::User => user += m.char_len(),
                Role::Assistant => assistant += m.char_len(),
                Role::Tool => tool += m.char_len(),
                Role::System => {}
            }
        }
        let est = self.estimate_tokens();
        let llm = self.client.llm();
        let source = llm
            .source
            .as_ref()
            .map_or_else(|| "env".to_string(), |p| p.display().to_string());
        let last = self.last_api_usage.map_or_else(
            || "last request: no usage reported yet".to_string(),
            |u| {
                format!(
                    "last request: prompt {} (cached {}) · output {} (reasoning {})",
                    u.prompt_tokens, u.cached_tokens, u.completion_tokens, u.reasoning_tokens
                )
            },
        );
        vec![
            format!("llm {} ({source}) · {}", llm.name, llm.url()),
            format!(
                "model {} · window {} · budget {} (window − max output − margin)",
                self.client.model(),
                self.cfg.llm.context_window,
                self.cfg.prompt_budget()
            ),
            format!(
                "estimated prompt: ~{} tokens ({}%)",
                est,
                est * 100 / self.cfg.llm.context_window.max(1)
            ),
            format!("  system prompt  ~{} tokens", estimate_tokens(system)),
            format!(
                "  tool schemas   ~{} tokens",
                estimate_tokens(self.tools_chars)
            ),
            format!("  user           ~{} tokens", estimate_tokens(user)),
            format!("  assistant      ~{} tokens", estimate_tokens(assistant)),
            format!("  tool results   ~{} tokens", estimate_tokens(tool)),
            last,
            format!(
                "messages {} · turns {}",
                self.messages.len() - 1,
                self.turn_starts.len()
            ),
        ]
    }

    /// Writes the exact system prompt and tool schemas to a file; returns its path.
    pub fn dump_prompt(&self) -> Option<PathBuf> {
        let mut text = String::from("=== system prompt ===\n");
        text.push_str(self.messages.first().map_or("", Message::text));
        text.push_str("\n\n=== tools ===\n");
        text.push_str(&serde_json::to_string_pretty(&self.tools).unwrap_or_default());
        self.ctx.spill("prompt", &text)
    }

    // ---------------------------------------------------------------- turns

    pub async fn run_turn(&mut self, input: String, cancel: Cancel) -> Result<String, String> {
        let started = Instant::now();
        let deadline = Duration::from_secs(self.cfg.turn_timeout_secs.max(60));
        if self.sub_label.is_none() {
            self.redo.clear();
            let id = self.next_turn_id;
            self.next_turn_id += 1;
            if let Ok(mut cp) = self.ctx.checkpoints.lock() {
                cp.begin_turn(id);
            }
            self.turn_starts.push(self.messages.len());
            self.turn_ids.push(id);
            self.push(Message::user(input), Some(id));
        } else {
            self.push(Message::user(input), None);
        }
        self.last_call = None;
        let max_steps = if self.sub_label.is_some() {
            self.cfg.subagent_max_steps
        } else {
            self.cfg.max_steps_per_turn
        };

        for _ in 0..max_steps {
            if cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            if started.elapsed() > deadline {
                return Err(format!("turn exceeded {}s", deadline.as_secs()));
            }
            self.ensure_context(&cancel).await?;

            let events = self.events.clone();
            let is_sub = self.sub_label.is_some();
            let mut on_delta = move |d: Delta<'_>| {
                if is_sub {
                    return;
                }
                let _ = events.send(match d {
                    Delta::Text(t) => Event::Text(t.to_string()),
                    Delta::Reasoning(t) => Event::Reasoning(t.len()),
                });
            };
            let tools = if is_sub {
                self.sub_tools()
            } else {
                self.tools.clone()
            };
            let result = self
                .client
                .complete(&self.messages, &tools, &cancel, &mut on_delta)
                .await;
            self.emit(Event::StepDone);
            let completion = match result {
                Ok(c) => c,
                Err(ApiError::Cancelled) => return Err("cancelled".into()),
                Err(e) => return Err(e.to_string()),
            };
            let chars_before: usize = self.messages.iter().map(Message::char_len).sum();
            self.record_usage(completion.usage, chars_before);
            let msg = completion.message;
            let calls = msg.tool_calls.clone();
            let text = msg.text().to_string();
            self.push(msg, None);
            self.emit(Event::Usage {
                used: self.estimate_tokens(),
                window: self.cfg.llm.context_window,
            });

            if calls.is_empty() {
                if completion.finish_reason.as_deref() == Some("length") {
                    self.emit(Event::Warn(
                        "response hit max_output_tokens and was cut off".into(),
                    ));
                }
                return Ok(text);
            }
            self.run_calls(calls, &cancel).await;
            if cancel.is_cancelled() {
                return Err("cancelled".into());
            }
        }
        self.emit(Event::Warn(format!("stopped after {max_steps} steps")));
        Ok(String::new())
    }

    fn sub_tools(&self) -> Vec<Value> {
        self.tools
            .iter()
            .filter(|t| {
                t["function"]["name"]
                    .as_str()
                    .is_some_and(|n| SUB_TOOLS.contains(&n))
            })
            .cloned()
            .collect()
    }

    fn record_usage(&mut self, usage: Option<Usage>, chars_before: usize) {
        if usage.is_some() {
            self.last_api_usage = usage;
        }
        if let Some(u) = usage.filter(|u| u.prompt_tokens > 0) {
            // The prompt covered everything before the new assistant message.
            self.last_usage = Some((u.prompt_tokens, chars_before));
        }
    }

    async fn run_calls(&mut self, calls: Vec<crate::message::ToolCall>, cancel: &Cancel) {
        let all_tasks = self.sub_label.is_none()
            && calls.len() > 1
            && calls.iter().all(|c| c.function.name == "task");
        if all_tasks {
            self.run_tasks_concurrently(calls, cancel).await;
            return;
        }
        for (i, call) in calls.iter().enumerate() {
            if cancel.is_cancelled() {
                // Every tool call must get a result, or the next request is rejected.
                for rest in calls.iter().skip(i) {
                    self.push(
                        Message::tool_result(&rest.id, "Cancelled by user before running."),
                        None,
                    );
                }
                return;
            }
            let out = self
                .run_one(&call.function.name, &call.function.arguments, cancel)
                .await;
            self.push(Message::tool_result(&call.id, out.content), None);
        }
    }

    async fn run_one(&mut self, name: &str, raw_args: &str, cancel: &Cancel) -> ToolOutput {
        let args: Value = match serde_json::from_str(raw_args) {
            Ok(v) => v,
            Err(e) => {
                return ToolOutput::err(format!(
                    "arguments are not valid JSON ({e}); resend the call"
                ));
            }
        };
        if self.sub_label.is_some() && !SUB_TOOLS.contains(&name) {
            return ToolOutput::err(format!("tool '{name}' is not available here"));
        }
        // Block the same call repeated back to back (a common loop).
        let key = (name.to_string(), raw_args.to_string());
        let repeats = match &self.last_call {
            Some((n, a, c)) if *n == key.0 && *a == key.1 => c + 1,
            _ => 1,
        };
        self.last_call = Some((key.0, key.1, repeats));
        if repeats >= 3 {
            return ToolOutput::err(
                "identical call repeated 3 times; it was blocked. Change approach.",
            );
        }

        let detail = tools::describe(name, &args, &self.ctx.cwd);
        if let Err(reason) = self.authorize(name, &args, &detail, cancel).await {
            let out = ToolOutput::err(reason);
            self.emit(Event::ToolEnd {
                name: name.into(),
                detail,
                summary: out.summary.clone(),
                preview: vec![],
                is_error: true,
            });
            return out;
        }
        self.emit(Event::ToolStart {
            name: name.into(),
            detail: detail.clone(),
        });
        let out = if name == "task" {
            match self.spawn_task(&args, cancel.clone()) {
                Ok(fut) => fut.await,
                Err(e) => ToolOutput::err(e),
            }
        } else {
            tools::run(name, &args, &self.ctx, cancel).await
        };
        self.emit(Event::ToolEnd {
            name: name.into(),
            detail,
            summary: out.summary.clone(),
            preview: out.preview.clone(),
            is_error: out.is_error,
        });
        out
    }

    async fn authorize(
        &self,
        name: &str,
        args: &Value,
        detail: &str,
        cancel: &Cancel,
    ) -> Result<(), String> {
        let req = tools::permission_request(name, args, &self.ctx.cwd)?;
        let action = match self.perms.lock() {
            Ok(p) => p.decide(name, &req, &self.ctx.cwd),
            Err(_) => Action::Ask,
        };
        match action {
            Action::Allow => Ok(()),
            Action::Deny => Err("denied by a permission rule".into()),
            Action::Ask if !self.interactive => Err(
                "needs approval, which is unavailable in non-interactive mode (rerun with --mode auto or --allow-all, or add an allow rule)".into(),
            ),
            Action::Ask => {
                let (tx, rx) = oneshot::channel();
                let label = match &self.sub_label {
                    Some(l) => format!("{name} (sub-agent: {l})"),
                    None => name.to_string(),
                };
                let _ = self.events.send(Event::Ask { tool: label, detail: detail.to_string(), reply: tx });
                let answer = tokio::select! {
                    a = rx => a.unwrap_or(Answer::No),
                    _ = cancel.cancelled() => Answer::No,
                };
                match answer {
                    Answer::Yes => Ok(()),
                    Answer::Always => {
                        if let Ok(mut p) = self.perms.lock() {
                            let rule = p.allow_for_session(name, &req);
                            self.emit(Event::Notice(format!("allowed for this session: {rule}")));
                        }
                        Ok(())
                    }
                    Answer::No => Err("the user declined this action; ask them how to proceed if unsure".into()),
                }
            }
        }
    }

    // ------------------------------------------------------------ sub-agents

    fn spawn_task(
        &self,
        args: &Value,
        cancel: Cancel,
    ) -> Result<
        std::pin::Pin<Box<dyn std::future::Future<Output = ToolOutput> + Send + 'static>>,
        String,
    > {
        if self.sub_label.is_some() {
            return Err("sub-agents cannot start sub-agents".into());
        }
        let prompt = tools::str_arg(args, "prompt")?.to_string();
        let label = tools::str_arg(args, "description")
            .unwrap_or("task")
            .to_string();
        let n = self.task_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let session = Session::create(
            &self.ctx.cwd,
            self.client.model(),
            Some(format!("{}-task-{n}", self.session.id)),
        );
        let transcript = session.path.clone();
        let mut child = Agent::new(
            AgentParts {
                client: self.client.clone(),
                cfg: self.cfg.clone(),
                ctx: self.ctx.clone(),
                perms: self.perms.clone(),
                session,
                events: self.events.clone(),
                interactive: self.interactive,
            },
            crate::prompt::sub_prompt(&self.ctx.cwd),
            None,
        );
        child.sub_label = Some(label);
        let limit = Duration::from_secs(self.cfg.subagent_timeout_secs.max(30));
        Ok(Box::pin(async move {
            let result = tokio::time::timeout(limit, child.run_turn(prompt, cancel)).await;
            let note = format!("\n[sub-agent transcript: {}]", transcript.display());
            match result {
                Ok(Ok(text)) if !text.trim().is_empty() => {
                    let lines = text.lines().count();
                    ToolOutput::ok(
                        format!("{}{note}", clip_middle(&text, 12_000)),
                        format!("report · {lines} lines"),
                    )
                }
                Ok(Ok(_)) => ToolOutput::err(format!("sub-agent finished without a report{note}")),
                Ok(Err(e)) => ToolOutput::err(format!("sub-agent failed: {e}{note}")),
                Err(_) => ToolOutput::err(format!(
                    "sub-agent timed out after {}s{note}",
                    limit.as_secs()
                )),
            }
        }))
    }

    async fn run_tasks_concurrently(
        &mut self,
        calls: Vec<crate::message::ToolCall>,
        cancel: &Cancel,
    ) {
        let limit = self.cfg.subagent_max_concurrent.max(1);
        let mut results: Vec<Option<String>> = vec![None; calls.len()];
        for chunk_start in (0..calls.len()).step_by(limit) {
            let mut set = tokio::task::JoinSet::new();
            for (i, call) in calls.iter().enumerate().skip(chunk_start).take(limit) {
                let args: Value = match serde_json::from_str(&call.function.arguments) {
                    Ok(v) => v,
                    Err(e) => {
                        results[i] = Some(format!("Error: invalid JSON arguments ({e})"));
                        continue;
                    }
                };
                let detail = tools::describe("task", &args, &self.ctx.cwd);
                self.emit(Event::ToolStart {
                    name: "task".into(),
                    detail: detail.clone(),
                });
                match self.spawn_task(&args, cancel.clone()) {
                    Ok(fut) => {
                        set.spawn(async move { (i, detail, fut.await) });
                    }
                    Err(e) => results[i] = Some(format!("Error: {e}")),
                }
            }
            while let Some(joined) = set.join_next().await {
                if let Ok((i, detail, out)) = joined {
                    self.emit(Event::ToolEnd {
                        name: "task".into(),
                        detail,
                        summary: out.summary.clone(),
                        preview: out.preview.clone(),
                        is_error: out.is_error,
                    });
                    results[i] = Some(out.content);
                }
            }
        }
        for (call, result) in calls.iter().zip(results) {
            let content = result.unwrap_or_else(|| "Error: sub-agent did not return".into());
            self.push(Message::tool_result(&call.id, content), None);
        }
    }

    // ------------------------------------------------------------ compaction

    pub async fn ensure_context(&mut self, cancel: &Cancel) -> Result<(), String> {
        let limit = self.cfg.prompt_budget() * COMPACT_AT_PERCENT / 100;
        if self.estimate_tokens() <= limit {
            return Ok(());
        }
        let thinned = self.thin_old_outputs();
        if thinned > 0 {
            self.emit(Event::Notice(format!(
                "context: thinned {thinned} old tool outputs (full text kept on disk)"
            )));
        }
        if self.estimate_tokens() <= limit {
            return Ok(());
        }
        self.summarize(cancel).await?;
        if self.estimate_tokens() > self.cfg.prompt_budget() {
            return Err(
                "context is still too large after compaction; start a new session (/clear)".into(),
            );
        }
        Ok(())
    }

    /// Step 1: replace large old tool outputs with a head + a pointer to the full text.
    fn thin_old_outputs(&mut self) -> usize {
        let end = self.messages.len().saturating_sub(KEEP_RECENT);
        let mut count = 0;
        for i in 1..end {
            let m = &self.messages[i];
            if m.role != Role::Tool
                || m.text().len() <= THIN_ABOVE_CHARS
                || m.text().starts_with(THIN_MARK)
            {
                continue;
            }
            let full = m.text().to_string();
            let pointer = match self.ctx.spill("thinned", &full) {
                Some(p) => format!("full output saved at {}", p.display()),
                None => "full output not saved".into(),
            };
            let content = format!(
                "{THIN_MARK} {}\n…[{} chars removed to save context; {pointer}]",
                crate::util::head_chars(&full, 400),
                full.chars().count().saturating_sub(400)
            );
            self.session.append(&Record::Thin {
                index: i,
                content: content.clone(),
            });
            self.messages[i].content = Some(content);
            count += 1;
        }
        if count > 0 {
            self.last_usage = None;
        }
        count
    }

    /// Step 2: summarise older turns. Prefers keeping the last two turns verbatim, falls
    /// back to keeping only the current one. Never re-summarises a lone summary.
    async fn summarize(&mut self, cancel: &Cancel) -> Result<(), String> {
        let n = self.turn_starts.len();
        let candidates = [n.checked_sub(2), n.checked_sub(1)];
        let has_unsummarized = |split: usize| {
            self.messages
                .iter()
                .take(split)
                .skip(1)
                .any(|m| !m.text().starts_with(SUMMARY_MARK))
        };
        let split = candidates
            .iter()
            .flatten()
            .map(|&i| self.turn_starts[i])
            .find(|&s| s > 1 && has_unsummarized(s));
        let Some(split) = split else {
            return Err("context window is full and nothing older can be compacted; start a new session (/clear) or raise context_window".into());
        };
        self.emit(Event::Notice("context: summarizing older turns…".into()));

        let mut transcript = String::new();
        for m in self.messages.iter().take(split).skip(1) {
            let who = match m.role {
                Role::User => "USER",
                Role::Assistant => "ASSISTANT",
                Role::Tool => "TOOL RESULT",
                Role::System => continue,
            };
            transcript.push_str(&format!("## {who}\n{}\n", clip_middle(m.text(), 2_000)));
            for c in &m.tool_calls {
                transcript.push_str(&format!(
                    "(called {} {})\n",
                    c.function.name,
                    crate::util::head_chars(&c.function.arguments, 300)
                ));
            }
        }
        let max_chars = (self.cfg.prompt_budget() as usize).saturating_mul(3);
        let transcript = crate::util::tail_chars(&transcript, max_chars).to_string();
        let request = vec![
            Message::system(crate::prompt::SUMMARY_PROMPT),
            Message::user(transcript),
        ];
        let mut ignore = |_: Delta<'_>| {};
        let completion = self
            .client
            .complete(&request, &[], cancel, &mut ignore)
            .await
            .map_err(|e| format!("compaction failed: {e}"))?;
        let summary = format!("{SUMMARY_MARK}\n{}", completion.message.text().trim());

        self.session.append(&Record::Compact {
            until: split,
            summary: summary.clone(),
        });
        self.messages.splice(1..split, [Message::user(summary)]);
        let shift = split - 2;
        let mut starts = Vec::new();
        let mut ids = Vec::new();
        for (s, id) in self.turn_starts.iter().zip(&self.turn_ids) {
            if *s >= split {
                starts.push(s - shift);
                ids.push(*id);
            }
        }
        self.turn_starts = starts;
        self.turn_ids = ids;
        self.redo.clear();
        self.last_usage = None;
        self.emit(Event::Notice(
            "context: older turns summarized (originals kept in the session log)".into(),
        ));
        Ok(())
    }

    pub async fn compact_now(&mut self, cancel: &Cancel) -> Result<(), String> {
        self.thin_old_outputs();
        self.summarize(cancel).await
    }

    // ------------------------------------------------------------ undo / redo

    /// Reverts the last turn: files and conversation. Returns the prompt text.
    pub fn undo(&mut self) -> Option<(String, UndoReport)> {
        let start = self.turn_starts.pop()?;
        let id = self.turn_ids.pop()?;
        let removed = self.messages.split_off(start);
        let prompt = removed
            .first()
            .map(|m| m.text().to_string())
            .unwrap_or_default();
        let report = match self.ctx.checkpoints.lock() {
            Ok(mut cp) => cp.undo(id),
            Err(_) => UndoReport {
                restored: Vec::new(),
                not_restorable: Vec::new(),
            },
        };
        self.session.append(&Record::Truncate { len: start });
        self.redo.push(RedoEntry { start, id, removed });
        self.last_usage = None;
        Some((prompt, report))
    }

    pub fn redo(&mut self) -> Option<UndoReport> {
        let entry = self.redo.pop()?;
        if self.messages.len() != entry.start {
            return None;
        }
        let report = match self.ctx.checkpoints.lock() {
            Ok(mut cp) => cp.redo(entry.id),
            Err(_) => UndoReport {
                restored: Vec::new(),
                not_restorable: Vec::new(),
            },
        };
        self.turn_starts.push(entry.start);
        self.turn_ids.push(entry.id);
        for (i, m) in entry.removed.into_iter().enumerate() {
            let turn_id = (i == 0).then_some(entry.id);
            self.push(m, turn_id);
        }
        self.last_usage = None;
        Some(report)
    }

    pub fn events_sender(&self) -> Events {
        self.events.clone()
    }
}
