//! System prompts. Kept short and byte-stable for a session (no date, no git status),
//! so the provider's prompt cache keeps hitting.

use std::path::Path;

const BASE: &str = "You are ternwing, a coding agent working in the user's terminal.

Work style:
- Do what was asked; keep changes minimal and focused. Do not add features nobody requested.
- Read files before editing them. Use `edit` with an exact, unique old_string; use `write` only for new files or full rewrites.
- Prefer `grep`/`glob`/`read` over bash for searching and reading.
- Run builds/tests with `bash` when it helps verify a change.
- If a tool call fails, read the error and change approach; do not repeat the same call.
- Use `task` for broad exploration whose details you do not need in this conversation.
- Never run destructive commands (rm -rf, git reset --hard, force push) unless the user asked for exactly that.
- When done, reply with a short summary of what changed and anything the user must do. No filler.";

const SUB: &str = "You are a sub-agent of ternwing. You received one self-contained task.
- You can read, search and run read-only commands. You cannot edit files.
- Be efficient: search narrowly, read only what you need.
- Finish with a concise report of findings with file paths and line numbers. That report is all the caller sees.";

/// Instruction files picked up from the workspace (first match per directory).
const INSTRUCTION_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

pub fn main_prompt(cwd: &Path, max_chars: usize) -> String {
    let mut p = String::from(BASE);
    p.push_str(&environment(cwd));
    let global = crate::paths::config_dir().join("AGENTS.md");
    if let Ok(text) = std::fs::read_to_string(&global) {
        push_instructions(
            &mut p,
            "User instructions",
            &global.display().to_string(),
            &text,
            max_chars,
        );
    }
    for name in INSTRUCTION_FILES {
        let path = cwd.join(name);
        if let Ok(text) = std::fs::read_to_string(&path) {
            push_instructions(&mut p, "Project instructions", name, &text, max_chars);
            break;
        }
    }
    p
}

pub fn sub_prompt(cwd: &Path) -> String {
    format!("{SUB}{}", environment(cwd))
}

fn environment(cwd: &Path) -> String {
    format!(
        "\n\nEnvironment:\n- Working directory: {}\n- Platform: {} ({})\n- Shell for the bash tool: bash\n",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn push_instructions(p: &mut String, kind: &str, name: &str, text: &str, max_chars: usize) {
    let full = text.trim();
    let text = crate::util::head_chars(full, max_chars);
    if !text.is_empty() {
        p.push_str(&format!("\n{kind} from {name}:\n{text}\n"));
        if text.len() < full.len() {
            p.push_str(&format!(
                "[truncated at {max_chars} characters; raise max_instruction_chars in config.json]\n"
            ));
        }
    }
}

pub const SUMMARY_PROMPT: &str = "Summarize the conversation below so the work can continue without it.
Keep: the user's goals and constraints, decisions made, files touched (paths), current state, open problems, and next steps.
Drop: pleasantries, superseded attempts, raw tool output (keep only conclusions).
Write compact bullet points. Do not invent anything.";
