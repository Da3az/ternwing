//! Per-turn file checkpoints for undo/redo.
//!
//! Before a tool first writes a file in a turn, its original bytes (or "absent") are
//! copied to `checkpoints/<session>/<turn>/`. Changes made by bash cannot be backed up
//! in advance; they are detected afterwards (mtime scan) and reported as not restorable.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Files larger than this are not backed up (reported instead).
const MAX_BACKUP_BYTES: u64 = 8 * 1024 * 1024;
/// Workspace scan limit for detecting bash changes.
const MAX_SCAN_FILES: usize = 20_000;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Entry {
    path: PathBuf,
    /// Blob file name inside the turn dir; None means the file did not exist.
    blob: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
struct Manifest {
    entries: Vec<Entry>,
    /// Files bash changed that we could not back up beforehand.
    bash_changed: Vec<PathBuf>,
    too_large: Vec<PathBuf>,
}

pub struct UndoReport {
    pub restored: Vec<PathBuf>,
    pub not_restorable: Vec<PathBuf>,
}

pub struct Checkpoints {
    root: PathBuf,
    workspace: PathBuf,
    turn: usize,
    backed: HashSet<PathBuf>,
    manifest: Manifest,
    /// mtimes at the start of the current turn, captured lazily before the first bash call.
    baseline: Option<HashMap<PathBuf, SystemTime>>,
}

impl Checkpoints {
    pub fn new(session_id: &str, workspace: &Path) -> Checkpoints {
        Checkpoints {
            root: crate::paths::checkpoints_dir().join(session_id),
            workspace: workspace.to_path_buf(),
            turn: 0,
            backed: HashSet::new(),
            manifest: Manifest::default(),
            baseline: None,
        }
    }

    fn turn_dir(&self, turn: usize) -> PathBuf {
        self.root.join(turn.to_string())
    }

    /// Starts tracking a new turn (1-based turn numbers).
    pub fn begin_turn(&mut self, turn: usize) {
        self.turn = turn;
        self.backed.clear();
        self.manifest = Manifest::default();
        self.baseline = None;
        // A turn number can be reused after an undo; drop stale data.
        let _ = std::fs::remove_dir_all(self.turn_dir(turn));
    }

    /// Call before a tool writes `path`.
    pub fn backup(&mut self, path: &Path) {
        if self.turn == 0 || !self.backed.insert(path.to_path_buf()) {
            return;
        }
        let dir = self.turn_dir(self.turn);
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let blob = match std::fs::metadata(path) {
            Ok(meta) if meta.len() > MAX_BACKUP_BYTES => {
                self.manifest.too_large.push(path.to_path_buf());
                self.save();
                return;
            }
            Ok(_) => {
                let name = format!("{}.blob", self.manifest.entries.len());
                if std::fs::copy(path, dir.join(&name)).is_err() {
                    return;
                }
                Some(name)
            }
            Err(_) => None,
        };
        self.manifest.entries.push(Entry {
            path: path.to_path_buf(),
            blob,
        });
        self.save();
    }

    /// Call before running a bash command.
    pub fn before_bash(&mut self) {
        if self.baseline.is_none() {
            self.baseline = Some(scan(&self.workspace));
        }
    }

    /// Call after a bash command; returns files it changed (for the transcript).
    pub fn after_bash(&mut self) -> Vec<PathBuf> {
        let Some(base) = &self.baseline else {
            return Vec::new();
        };
        let now = scan(&self.workspace);
        let mut changed: Vec<PathBuf> = now
            .iter()
            .filter(|(p, t)| base.get(*p) != Some(t))
            .map(|(p, _)| p.clone())
            .chain(base.keys().filter(|p| !now.contains_key(*p)).cloned())
            .filter(|p| !self.backed.contains(p))
            .collect();
        changed.sort();
        changed.dedup();
        let mut fresh = Vec::new();
        for p in changed {
            if !self.manifest.bash_changed.contains(&p) {
                self.manifest.bash_changed.push(p.clone());
                fresh.push(p);
            }
        }
        if !fresh.is_empty() {
            let _ = std::fs::create_dir_all(self.turn_dir(self.turn));
            self.save();
        }
        // Later bash calls in this turn compare against the new state.
        self.baseline = Some(now);
        fresh
    }

    fn save(&self) {
        let path = self.turn_dir(self.turn).join("manifest.json");
        if let Ok(json) = serde_json::to_vec(&self.manifest) {
            let _ = std::fs::write(path, json);
        }
    }

    fn load(&self, turn: usize) -> Manifest {
        std::fs::read(self.turn_dir(turn).join("manifest.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Restores files to their state before `turn`. Current versions are saved so
    /// `redo` can put them back.
    pub fn undo(&mut self, turn: usize) -> UndoReport {
        let dir = self.turn_dir(turn);
        let manifest = self.load(turn);
        let redo_dir = dir.join("redo");
        let _ = std::fs::remove_dir_all(&redo_dir);
        let _ = std::fs::create_dir_all(&redo_dir);
        let mut redo = Manifest::default();
        let mut report = UndoReport {
            restored: Vec::new(),
            not_restorable: Vec::new(),
        };

        for (i, e) in manifest.entries.iter().enumerate().rev() {
            // Save the current state for redo.
            let redo_blob = if e.path.exists() {
                let name = format!("{i}.blob");
                std::fs::copy(&e.path, redo_dir.join(&name))
                    .ok()
                    .map(|_| name)
            } else {
                None
            };
            redo.entries.push(Entry {
                path: e.path.clone(),
                blob: redo_blob,
            });
            let ok = match &e.blob {
                Some(b) => std::fs::copy(dir.join(b), &e.path).is_ok(),
                None => !e.path.exists() || std::fs::remove_file(&e.path).is_ok(),
            };
            if ok {
                report.restored.push(e.path.clone());
            } else {
                report.not_restorable.push(e.path.clone());
            }
        }
        report
            .not_restorable
            .extend(manifest.bash_changed.iter().cloned());
        report
            .not_restorable
            .extend(manifest.too_large.iter().cloned());
        if let Ok(json) = serde_json::to_vec(&redo) {
            let _ = std::fs::write(redo_dir.join("manifest.json"), json);
        }
        report
    }

    /// Re-applies what `undo(turn)` reverted.
    pub fn redo(&mut self, turn: usize) -> UndoReport {
        let redo_dir = self.turn_dir(turn).join("redo");
        let manifest: Manifest = std::fs::read(redo_dir.join("manifest.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut report = UndoReport {
            restored: Vec::new(),
            not_restorable: Vec::new(),
        };
        for e in manifest.entries.iter().rev() {
            if let Some(parent) = e.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let ok = match &e.blob {
                Some(b) => std::fs::copy(redo_dir.join(b), &e.path).is_ok(),
                None => !e.path.exists() || std::fs::remove_file(&e.path).is_ok(),
            };
            if ok {
                report.restored.push(e.path.clone());
            } else {
                report.not_restorable.push(e.path.clone());
            }
        }
        report
    }
}

fn scan(root: &Path) -> HashMap<PathBuf, SystemTime> {
    let mut out = HashMap::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .build();
    for entry in walker.flatten() {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        let path = entry.path();
        if path.components().any(|c| c.as_os_str() == ".git") {
            continue;
        }
        if entry.file_type().is_some_and(|t| t.is_file())
            && let Ok(m) = entry
                .metadata()
                .and_then(|m| m.modified().map_err(Into::into))
        {
            out.insert(path.to_path_buf(), m);
        }
    }
    out
}
