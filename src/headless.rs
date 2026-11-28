//! Non-interactive mode: `ternwing -p "prompt"`. Text goes to stdout, activity to stderr.
//! With `--json`, every event is one JSON line on stdout.

use std::io::Write;

use serde_json::json;
use tokio::sync::mpsc;

use crate::agent::Agent;
use crate::events::{Answer, Event};

fn print_event(ev: Event, json: bool) {
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    if json {
        let v = match ev {
            Event::Text(t) => json!({"type": "text", "text": t}),
            Event::Reasoning(_) | Event::StepDone | Event::Usage { .. } => return,
            Event::ToolStart { name, detail } => {
                json!({"type": "tool_start", "tool": name, "detail": detail})
            }
            Event::ToolEnd {
                name,
                detail,
                summary,
                is_error,
                ..
            } => {
                json!({"type": "tool_end", "tool": name, "detail": detail, "summary": summary, "is_error": is_error})
            }
            Event::Ask { reply, .. } => {
                let _ = reply.send(Answer::No);
                return;
            }
            Event::Sub { label, line } => json!({"type": "subagent", "label": label, "line": line}),
            Event::Notice(n) => json!({"type": "notice", "text": n}),
            Event::Warn(w) => json!({"type": "warning", "text": w}),
        };
        let _ = writeln!(out, "{v}");
        return;
    }
    match ev {
        Event::Text(t) => {
            let _ = write!(out, "{t}");
            let _ = out.flush();
        }
        Event::StepDone => {}
        Event::ToolStart { name, detail } => {
            let _ = writeln!(err, "● {name} {}", crate::util::head_chars(&detail, 120));
        }
        Event::ToolEnd {
            name,
            detail,
            summary,
            is_error,
            ..
        } => {
            if is_error {
                let detail = crate::util::head_chars(&detail, 120);
                let _ = writeln!(err, "  ✗ {name} {detail}: {summary}");
            } else {
                let _ = writeln!(err, "  ⎿ {summary}");
            }
        }
        Event::Ask {
            tool,
            detail,
            reply,
        } => {
            let _ = writeln!(err, "  denied (needs approval): {tool} {detail}");
            let _ = reply.send(Answer::No);
        }
        Event::Sub { label, line } => {
            let _ = writeln!(err, "  ↳ [{label}] {line}");
        }
        Event::Notice(n) => {
            let _ = writeln!(err, "· {n}");
        }
        Event::Warn(w) => {
            let _ = writeln!(err, "! {w}");
        }
        Event::Reasoning(_) | Event::Usage { .. } => {}
    }
}

pub async fn run(
    mut agent: Agent,
    mut rx: mpsc::UnboundedReceiver<Event>,
    prompt: String,
    json: bool,
) -> i32 {
    let (handle, cancel) = crate::cancel::pair();
    let session_id = agent.session.id.clone();
    let turn = agent.run_turn(prompt, cancel);
    tokio::pin!(turn);
    let mut interrupted = false;
    let result = loop {
        tokio::select! {
            r = &mut turn => break r,
            Some(ev) = rx.recv() => print_event(ev, json),
            _ = tokio::signal::ctrl_c(), if !interrupted => {
                interrupted = true;
                handle.cancel();
            }
        }
    };
    while let Ok(ev) = rx.try_recv() {
        print_event(ev, json);
    }
    match result {
        Ok(text) => {
            if json {
                println!(
                    "{}",
                    json!({"type": "result", "text": text, "session": session_id})
                );
            } else if !text.ends_with('\n') {
                println!();
            }
            0
        }
        Err(e) => {
            if json {
                println!(
                    "{}",
                    json!({"type": "error", "error": e, "session": session_id})
                );
            } else {
                eprintln!("\ntern: {e}");
            }
            1
        }
    }
}
