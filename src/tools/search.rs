//! grep / glob on top of the `ignore` walker (respects .gitignore, skips .git).

use std::io::BufRead;

use serde_json::Value;

use super::{ToolCtx, ToolOutput, str_arg};
use crate::util::{display_path, resolve};

const MAX_MATCHES: usize = 300;
const MAX_FILES: usize = 500;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

fn walker(root: &std::path::Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .max_filesize(Some(MAX_FILE_BYTES))
        .filter_entry(|e| e.file_name() != ".git")
        .build()
}

/// Converts a simple glob (`*`, `**`, `?`) into an anchored regex.
fn glob_regex(glob: &str) -> Result<regex::Regex, String> {
    let mut re = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                if chars.get(i + 2) == Some(&'/') {
                    re.push_str("(?:.*/)?");
                    i += 2;
                } else {
                    re.push_str(".*");
                    i += 1;
                }
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '{' => re.push_str("(?:"),
            '}' => re.push(')'),
            ',' => re.push('|'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    re.push('$');
    regex::Regex::new(&re).map_err(|e| format!("bad glob: {e}"))
}

pub fn grep(args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, String> {
    let pattern = str_arg(args, "pattern")?;
    let ci = args
        .get("case_insensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(ci)
        .build()
        .map_err(|e| format!("bad regex: {e}"))?;
    let root = args
        .get("path")
        .and_then(Value::as_str)
        .map_or(ctx.cwd.clone(), |p| resolve(&ctx.cwd, p));
    let name_filter = match args.get("glob").and_then(Value::as_str) {
        Some(g) => Some(glob_regex(g)?),
        None => None,
    };

    let mut out = String::new();
    let mut matches = 0usize;
    let mut truncated = false;
    'files: for entry in walker(&root).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if let Some(f) = &name_filter {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let rel = display_path(&root, path);
            if !f.is_match(&name) && !f.is_match(&rel) {
                continue;
            }
        }
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        let reader = std::io::BufReader::new(file);
        for (n, line) in reader.split(b'\n').enumerate() {
            let Ok(line) = line else { break };
            if n == 0 && line.iter().take(1_000).any(|&b| b == 0) {
                break; // binary
            }
            let line = String::from_utf8_lossy(&line);
            if re.is_match(&line) {
                matches += 1;
                if matches > MAX_MATCHES {
                    truncated = true;
                    break 'files;
                }
                let text = crate::util::head_chars(line.trim_end(), 300);
                out.push_str(&format!(
                    "{}:{}:{}\n",
                    display_path(&ctx.cwd, path),
                    n + 1,
                    text
                ));
            }
        }
    }
    if matches == 0 {
        return Ok(ToolOutput::ok("No matches.".into(), "no matches".into()));
    }
    if truncated {
        out.push_str(&format!(
            "[stopped after {MAX_MATCHES} matches; narrow the pattern or path]\n"
        ));
    }
    let summary = format!("{} matches", matches.min(MAX_MATCHES));
    Ok(ToolOutput::ok(ctx.clip_for_model("grep", out), summary))
}

pub fn glob(args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, String> {
    let pattern = str_arg(args, "pattern")?;
    let root = args
        .get("path")
        .and_then(Value::as_str)
        .map_or(ctx.cwd.clone(), |p| resolve(&ctx.cwd, p));
    let re = glob_regex(pattern)?;
    let mut found: Vec<String> = Vec::new();
    let mut truncated = false;
    for entry in walker(&root).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = display_path(&root, entry.path());
        if re.is_match(&rel) {
            if found.len() >= MAX_FILES {
                truncated = true;
                break;
            }
            found.push(display_path(&ctx.cwd, entry.path()));
        }
    }
    found.sort();
    if found.is_empty() {
        return Ok(ToolOutput::ok(
            "No files matched.".into(),
            "no files".into(),
        ));
    }
    let mut out = found.join("\n");
    if truncated {
        out.push_str(&format!(
            "\n[stopped after {MAX_FILES} files; narrow the pattern]"
        ));
    }
    let summary = format!("{} files", found.len());
    Ok(ToolOutput::ok(out, summary))
}
