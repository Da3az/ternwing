//! read / write / edit. Edits are exact-match only and refuse to touch a file that
//! changed since the model last read it (no fuzzy fallback: it corrupts files).

use std::hash::{Hash, Hasher};
use std::path::Path;

use serde_json::Value;

use super::{Stamp, ToolCtx, ToolOutput, str_arg};
use crate::util::{display_path, resolve};

const DEFAULT_LIMIT: usize = 2_000;
const MAX_LINE_CHARS: usize = 2_000;

fn stamp_of(path: &Path, bytes: &[u8]) -> Stamp {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    Stamp {
        mtime,
        len: bytes.len() as u64,
        hash: h.finish(),
    }
}

fn remember(ctx: &ToolCtx, path: &Path, bytes: &[u8]) {
    if let Ok(mut s) = ctx.stamps.lock() {
        s.insert(path.to_path_buf(), stamp_of(path, bytes));
    }
}

/// Fails unless the file was read by the model and is unchanged since.
fn check_fresh(ctx: &ToolCtx, path: &Path, current: &[u8]) -> Result<(), String> {
    let known = ctx.stamps.lock().ok().and_then(|s| s.get(path).copied());
    match known {
        None => Err(format!(
            "{} has not been read yet; read it before modifying it",
            path.display()
        )),
        Some(k) => {
            let now = stamp_of(path, current);
            if k.hash != now.hash || k.len != now.len {
                Err(format!(
                    "{} changed since it was last read; read it again",
                    path.display()
                ))
            } else {
                Ok(())
            }
        }
    }
}

pub fn read(args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, str_arg(args, "path")?);
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.iter().take(8_000).any(|&b| b == 0) {
        return Err(format!("{} looks like a binary file", path.display()));
    }
    let text = String::from_utf8_lossy(&bytes);
    remember(ctx, &path, &bytes);

    let offset = args
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_LIMIT, |l| l as usize)
        .max(1);
    let total = text.lines().count();
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        let line = if line.chars().count() > MAX_LINE_CHARS {
            format!("{}…", crate::util::head_chars(line, MAX_LINE_CHARS))
        } else {
            line.to_string()
        };
        out.push_str(&format!("{:>6}\t{}\n", i + 1, line));
    }
    let shown_end = (offset - 1 + limit).min(total);
    if shown_end < total {
        out.push_str(&format!(
            "[lines {offset}-{shown_end} of {total}; use offset to read more]\n"
        ));
    }
    if total == 0 {
        out.push_str("[empty file]\n");
    }
    let summary = format!("{} lines", shown_end.saturating_sub(offset - 1));
    Ok(ToolOutput::ok(ctx.clip_for_model("read", out), summary))
}

pub fn write(args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, str_arg(args, "path")?);
    let content = str_arg(args, "content")?;
    let existed = path.exists();
    if existed {
        let current = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        check_fresh(ctx, &path, &current)?;
    }
    if let Ok(mut cp) = ctx.checkpoints.lock() {
        cp.backup(&path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::write(&path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    remember(ctx, &path, content.as_bytes());
    let lines = content.lines().count();
    let verb = if existed { "Overwrote" } else { "Created" };
    let shown = display_path(&ctx.cwd, &path);
    let mut out = ToolOutput::ok(
        format!("{verb} {shown} ({lines} lines)"),
        format!("{verb} ({lines} lines)"),
    );
    out.preview = content.lines().take(4).map(|l| format!("+ {l}")).collect();
    Ok(out)
}

pub fn edit(args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, str_arg(args, "path")?);
    let old = str_arg(args, "old_string")?;
    let new = str_arg(args, "new_string")?;
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if old.is_empty() {
        return Err("old_string is empty; use write to create a file".into());
    }
    if old == new {
        return Err("old_string and new_string are identical".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    check_fresh(ctx, &path, &bytes)?;
    let text =
        String::from_utf8(bytes).map_err(|_| format!("{} is not valid UTF-8", path.display()))?;
    let count = text.matches(old).count();
    if count == 0 {
        return Err("old_string not found (it must match exactly, including whitespace)".into());
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "old_string matches {count} times; add context to make it unique or set replace_all"
        ));
    }
    let updated = if replace_all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    };
    if let Ok(mut cp) = ctx.checkpoints.lock() {
        cp.backup(&path);
    }
    std::fs::write(&path, &updated).map_err(|e| format!("{}: {e}", path.display()))?;
    remember(ctx, &path, updated.as_bytes());

    let removed = old.lines().count().max(1);
    let added = new.lines().count();
    let mut out = ToolOutput::ok(
        format!(
            "Edited {} ({count} replacement{})",
            display_path(&ctx.cwd, &path),
            if count == 1 { "" } else { "s" }
        ),
        format!("-{removed} +{added} lines"),
    );
    out.preview = old
        .lines()
        .take(3)
        .map(|l| format!("- {l}"))
        .chain(new.lines().take(3).map(|l| format!("+ {l}")))
        .collect();
    Ok(out)
}
