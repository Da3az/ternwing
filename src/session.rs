//! Append-only JSONL session log. Nothing is ever rewritten or deleted: undo, compaction
//! and output thinning are recorded as new lines and replayed on load.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::message::Message;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Meta {
        cwd: String,
        model: String,
        created: u64,
    },
    /// `turn_id` is set on the user message that starts a turn.
    Msg {
        msg: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<usize>,
    },
    /// Keep only the first `len` messages (system prompt counts as index 0).
    Truncate { len: usize },
    /// Messages `1..until` were replaced by one summary message.
    Compact { until: usize, summary: String },
    /// Message `index` content replaced (old tool output thinned).
    Thin { index: usize, content: String },
}

pub struct Session {
    pub id: String,
    pub path: PathBuf,
    file: Option<File>,
}

/// State rebuilt from a session file.
#[derive(Default)]
pub struct Replayed {
    /// Without the system prompt; the caller prepends a fresh one.
    pub messages: Vec<Message>,
    pub turn_starts: Vec<usize>,
    pub turn_ids: Vec<usize>,
}

fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{:04x}",
        crate::util::now_secs(),
        (nanos as u64 ^ std::process::id() as u64) & 0xffff
    )
}

impl Session {
    pub fn create(cwd: &Path, model: &str, id: Option<String>) -> Session {
        let id = id.unwrap_or_else(new_id);
        let dir = crate::paths::sessions_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{id}.jsonl"));
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        let mut s = Session { id, path, file };
        s.append(&Record::Meta {
            cwd: cwd.display().to_string(),
            model: model.to_string(),
            created: crate::util::now_secs(),
        });
        s
    }

    pub fn open(id: &str) -> Result<(Session, Replayed), String> {
        let path = crate::paths::sessions_dir().join(format!("{id}.jsonl"));
        let replayed = replay(&path)?;
        let file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok((
            Session {
                id: id.to_string(),
                path,
                file: Some(file),
            },
            replayed,
        ))
    }

    pub fn append(&mut self, rec: &Record) {
        if let Some(f) = &mut self.file
            && let Ok(mut line) = serde_json::to_vec(rec)
        {
            line.push(b'\n');
            let _ = f.write_all(&line);
        }
    }
}

fn replay(path: &Path) -> Result<Replayed, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // Indices in records count the system prompt as 0, so keep a placeholder there.
    let mut msgs: Vec<Message> = vec![Message::system("")];
    let mut starts: Vec<usize> = Vec::new();
    let mut ids: Vec<usize> = Vec::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        let Ok(rec) = serde_json::from_str::<Record>(&line) else {
            continue;
        };
        match rec {
            Record::Meta { .. } => {}
            Record::Msg { msg, turn_id } => {
                if let Some(id) = turn_id {
                    starts.push(msgs.len());
                    ids.push(id);
                }
                msgs.push(msg);
            }
            Record::Truncate { len } => {
                msgs.truncate(len.max(1));
                while starts.last().is_some_and(|&s| s >= msgs.len()) {
                    starts.pop();
                    ids.pop();
                }
            }
            Record::Compact { until, summary } => {
                let until = until.clamp(1, msgs.len());
                msgs.splice(1..until, [Message::user(summary)]);
                let shift = until.saturating_sub(2);
                let mut ns = Vec::new();
                let mut ni = Vec::new();
                for (s, id) in starts.iter().zip(ids.iter()) {
                    if *s >= until {
                        ns.push(s - shift);
                        ni.push(*id);
                    }
                }
                starts = ns;
                ids = ni;
            }
            Record::Thin { index, content } => {
                if let Some(m) = msgs.get_mut(index) {
                    m.content = Some(content);
                }
            }
        }
    }
    msgs.remove(0);
    Ok(Replayed {
        messages: msgs,
        turn_starts: starts,
        turn_ids: ids,
    })
}

pub struct SessionInfo {
    pub id: String,
    pub cwd: String,
    pub modified: std::time::SystemTime,
    pub first_prompt: String,
}

/// Sessions, newest first. Reads only the first lines of each file.
pub fn list() -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir(crate::paths::sessions_dir()) else {
        return out;
    };
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(id) = path.file_stem().map(|s| s.to_string_lossy().to_string()) else {
            continue;
        };
        if path.extension().is_none_or(|e| e != "jsonl") || id.contains("-task-") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut cwd = String::new();
        let mut first_prompt = String::new();
        for line in BufReader::new(file).lines().take(50).map_while(Result::ok) {
            match serde_json::from_str::<Record>(&line) {
                Ok(Record::Meta { cwd: c, .. }) => cwd = c,
                Ok(Record::Msg {
                    msg,
                    turn_id: Some(_),
                }) => {
                    first_prompt =
                        crate::util::head_chars(msg.text().lines().next().unwrap_or(""), 60)
                            .to_string();
                    break;
                }
                _ => {}
            }
        }
        out.push(SessionInfo {
            id,
            cwd,
            modified,
            first_prompt,
        });
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.modified));
    out
}
