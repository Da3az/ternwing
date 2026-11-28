//! bash tool: own process group, capped capture, timeout + cancel kill the whole group,
//! secrets stripped from the environment, no stdin.

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::{ToolCtx, ToolOutput, str_arg};
use crate::cancel::Cancel;

/// Bytes kept per stream; the rest is drained and dropped.
const CAPTURE_LIMIT: usize = 2 * 1024 * 1024;

fn is_secret(name: &str, ctx: &ToolCtx) -> bool {
    let upper = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"]
        .iter()
        .any(|s| upper.contains(s))
        || name == ctx.cfg.llm.api_key_env
        || ctx.cfg.scrub_env.iter().any(|s| s == name)
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut r: R) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    let mut dropped = false;
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = CAPTURE_LIMIT.saturating_sub(kept.len());
                if room > 0 {
                    kept.extend_from_slice(buf.get(..n.min(room)).unwrap_or(&[]));
                }
                if n > room {
                    dropped = true;
                }
            }
        }
    }
    (kept, dropped)
}

async fn kill_group(pid: u32) {
    let _ = Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

enum End {
    Exited(Option<i32>),
    TimedOut(u64),
    Cancelled,
}

pub async fn run(args: &Value, ctx: &ToolCtx, cancel: &Cancel) -> Result<ToolOutput, String> {
    let command = str_arg(args, "command")?;
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(ctx.cfg.bash_timeout_secs)
        .clamp(1, 600);
    if let Ok(mut cp) = ctx.checkpoints.lock() {
        cp.before_bash();
    }

    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0");
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if is_secret(&name, ctx) {
            cmd.env_remove(&k);
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start bash: {e}"))?;
    let pid = child.id();
    let out_task = child.stdout.take().map(|s| tokio::spawn(read_capped(s)));
    let err_task = child.stderr.take().map(|s| tokio::spawn(read_capped(s)));

    let end = tokio::select! {
        s = child.wait() => End::Exited(s.ok().and_then(|s| s.code())),
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs)) => End::TimedOut(timeout_secs),
        _ = cancel.cancelled() => End::Cancelled,
    };
    // Kill whatever is left in the group (background jobs, timed-out trees) and reap.
    if let Some(pid) = pid {
        kill_group(pid).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;

    let collect = |t: Option<tokio::task::JoinHandle<(Vec<u8>, bool)>>| async move {
        match t {
            Some(t) => tokio::time::timeout(Duration::from_secs(2), t)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default(),
            None => (Vec::new(), false),
        }
    };
    let (stdout, out_dropped) = collect(out_task).await;
    let (stderr, err_dropped) = collect(err_task).await;
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);

    let mut text = stdout.trim_end().to_string();
    if !stderr.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(stderr.trim_end());
    }
    if out_dropped || err_dropped {
        text.push_str("\n[output exceeded capture limit; later bytes dropped]");
    }
    let (status, is_error) = match end {
        End::Exited(Some(0)) => ("exit 0".to_string(), false),
        End::Exited(Some(c)) => (format!("exit {c}"), true),
        End::Exited(None) => ("killed by signal".to_string(), true),
        End::TimedOut(s) => (format!("timed out after {s}s; process group killed"), true),
        End::Cancelled => ("cancelled by user".to_string(), true),
    };
    text.push_str(&format!("\n[{status}]"));

    let changed = ctx
        .checkpoints
        .lock()
        .map(|mut cp| cp.after_bash())
        .unwrap_or_default();
    let lines = stdout.lines().count() + stderr.lines().count();
    let mut out = ToolOutput::ok(
        ctx.clip_for_model("bash", text),
        format!("{status} · {lines} lines"),
    );
    out.is_error = is_error;
    let all: Vec<&str> = stdout.lines().chain(stderr.lines()).collect();
    out.preview = all
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(|l| crate::util::head_chars(l, 200).to_string())
        .collect();
    if !changed.is_empty() {
        let names: Vec<String> = changed
            .iter()
            .take(5)
            .map(|p| crate::util::display_path(&ctx.cwd, p))
            .collect();
        out.preview.push(format!(
            "changed by bash (undo cannot restore): {}{}",
            names.join(", "),
            if changed.len() > 5 { " …" } else { "" }
        ));
    }
    Ok(out)
}
