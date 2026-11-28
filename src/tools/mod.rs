//! Tool definitions and dispatch.

pub mod bash;
pub mod fs;
pub mod search;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::cancel::Cancel;
use crate::checkpoint::Checkpoints;
use crate::config::Config;
use crate::permissions::Request;

/// Max chars of a tool result sent to the model; the rest is spilled to a file.
pub const MAX_RESULT_CHARS: usize = 30_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub mtime: Option<SystemTime>,
    pub len: u64,
    pub hash: u64,
}

pub struct ToolCtx {
    pub cwd: PathBuf,
    pub cfg: Arc<Config>,
    /// Files the model has read (or written) this session, with what they looked like then.
    pub stamps: Mutex<HashMap<PathBuf, Stamp>>,
    pub checkpoints: Arc<Mutex<Checkpoints>>,
    pub spill_dir: PathBuf,
}

pub struct ToolOutput {
    /// Sent to the model.
    pub content: String,
    /// One-line summary for the transcript.
    pub summary: String,
    /// A few preview lines for the transcript (e.g. a diff).
    pub preview: Vec<String>,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: String, summary: String) -> ToolOutput {
        ToolOutput {
            content,
            summary,
            preview: Vec::new(),
            is_error: false,
        }
    }

    pub fn err(msg: impl Into<String>) -> ToolOutput {
        let msg = msg.into();
        ToolOutput {
            content: format!("Error: {msg}"),
            summary: msg,
            preview: Vec::new(),
            is_error: true,
        }
    }
}

impl ToolCtx {
    /// Writes `text` to a spill file and returns its path.
    pub fn spill(&self, label: &str, text: &str) -> Option<PathBuf> {
        std::fs::create_dir_all(&self.spill_dir).ok()?;
        let name = format!("{}-{}-{}.txt", crate::util::now_secs(), label, text.len());
        let path = self.spill_dir.join(name);
        std::fs::write(&path, text).ok()?;
        Some(path)
    }

    /// Clips long output for the model, keeping the full text in a spill file.
    pub fn clip_for_model(&self, label: &str, text: String) -> String {
        if text.chars().count() <= MAX_RESULT_CHARS {
            return text;
        }
        let clipped = crate::util::clip_middle(&text, MAX_RESULT_CHARS);
        match self.spill(label, &text) {
            Some(p) => format!(
                "{clipped}\n[full output saved to {} — use read with offset/limit]",
                p.display()
            ),
            None => clipped,
        }
    }
}

pub fn schemas(include_task: bool) -> Vec<Value> {
    let mut tools = vec![
        tool(
            "read",
            "Read a text file. Returns numbered lines. Use offset/limit for large files.",
            json!({
                "path": {"type": "string", "description": "File path (relative to the workspace or absolute)"},
                "offset": {"type": "integer", "description": "1-based line to start at"},
                "limit": {"type": "integer", "description": "Max lines to return (default 2000)"}
            }),
            &["path"],
        ),
        tool(
            "write",
            "Create or overwrite a file. Existing files must be read first.",
            json!({
                "path": {"type": "string"},
                "content": {"type": "string"}
            }),
            &["path", "content"],
        ),
        tool(
            "edit",
            "Replace an exact string in a file. old_string must match exactly once unless replace_all is true. The file must be read first.",
            json!({
                "path": {"type": "string"},
                "old_string": {"type": "string"},
                "new_string": {"type": "string"},
                "replace_all": {"type": "boolean"}
            }),
            &["path", "old_string", "new_string"],
        ),
        tool(
            "bash",
            "Run a bash command in the workspace. No stdin. Output is captured and clipped.",
            json!({
                "command": {"type": "string"},
                "timeout_secs": {"type": "integer", "description": "Default 120, max 600"}
            }),
            &["command"],
        ),
        tool(
            "grep",
            "Search file contents with a regex (respects .gitignore). Returns path:line:text.",
            json!({
                "pattern": {"type": "string"},
                "path": {"type": "string", "description": "Directory or file to search (default: workspace)"},
                "glob": {"type": "string", "description": "Only files whose name matches, e.g. *.rs"},
                "case_insensitive": {"type": "boolean"}
            }),
            &["pattern"],
        ),
        tool(
            "glob",
            "List files matching a glob pattern, e.g. src/**/*.rs (respects .gitignore).",
            json!({
                "pattern": {"type": "string"},
                "path": {"type": "string", "description": "Base directory (default: workspace)"}
            }),
            &["pattern"],
        ),
    ];
    if include_task {
        tools.push(tool("task", "Delegate a self-contained research or exploration task to a sub-agent with a fresh context. It can read, search and run commands but not edit files. Returns its final report. Use for broad searches whose details you do not need.", json!({
            "description": {"type": "string", "description": "3-6 word label"},
            "prompt": {"type": "string", "description": "Complete instructions; the sub-agent sees nothing else"}
        }), &["description", "prompt"]));
    }
    tools
}

fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {"type": "object", "properties": props, "required": required}
        }
    })
}

pub fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument '{key}'"))
}

/// What the permission system should evaluate for this call.
pub fn permission_request<'a>(
    name: &str,
    args: &'a Value,
    cwd: &Path,
) -> Result<Request<'a>, String> {
    match name {
        "read" => Ok(Request::Read {
            paths: vec![crate::permissions::expand_path(cwd, str_arg(args, "path")?)],
        }),
        "grep" | "glob" => Ok(Request::Read {
            paths: vec![crate::permissions::expand_path(
                cwd,
                args.get("path").and_then(Value::as_str).unwrap_or("."),
            )],
        }),
        "task" => Ok(Request::Read { paths: Vec::new() }),
        "write" | "edit" => Ok(Request::Write {
            path: crate::util::resolve(cwd, str_arg(args, "path")?),
        }),
        "bash" => Ok(Request::Bash {
            command: str_arg(args, "command")?,
        }),
        other => Err(format!("unknown tool '{other}'")),
    }
}

/// Short description of a call for the transcript and approval prompts.
pub fn describe(name: &str, args: &Value, cwd: &Path) -> String {
    let path = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .map(|p| crate::util::display_path(cwd, &crate::util::resolve(cwd, p)))
            .unwrap_or_default()
    };
    match name {
        "read" | "write" | "edit" => path("path"),
        "bash" => args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "grep" => format!(
            "{} {}",
            args.get("pattern").and_then(Value::as_str).unwrap_or(""),
            path("path")
        )
        .trim()
        .to_string(),
        "glob" => args
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "task" => args
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

pub async fn run(name: &str, args: &Value, ctx: &ToolCtx, cancel: &Cancel) -> ToolOutput {
    let result = match name {
        "read" => fs::read(args, ctx),
        "write" => fs::write(args, ctx),
        "edit" => fs::edit(args, ctx),
        "bash" => bash::run(args, ctx, cancel).await,
        "grep" => search::grep(args, ctx),
        "glob" => search::glob(args, ctx),
        other => Err(format!("unknown tool '{other}'")),
    };
    result.unwrap_or_else(ToolOutput::err)
}
