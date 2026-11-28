//! Configuration.
//!
//! - `~/.config/ternwing/config.json`: tool settings (permissions, timeouts, limits, default LLM).
//! - `~/.config/ternwing/llms/<name>.json`: one self-contained file per LLM (endpoint, model, key,
//!   limits, and every provider-specific request parameter under `params`).
//!
//! Both files accept `//` and `/* */` comments. Unknown keys are errors, so typos surface.
//! Env overrides on top of the selected LLM: TERNWING_BASE_URL, TERNWING_MODEL, TERNWING_API_KEY.
//! LLM selection: `-l NAME|PATH`, else TERNWING_LLM, else `default_llm`, else the only file in llms/.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::permissions::{Mode, Rule};

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// LLM used when no `-l` / TERNWING_LLM is given: a file name in llms/ without `.json`.
    pub default_llm: String,
    pub mode: Mode,
    pub permissions: Vec<Rule>,
    /// Folders outside the working directory that read/grep/glob and shell commands may
    /// access without asking (`~` allowed). Everything else outside asks, except in allow-all.
    pub read_paths: Vec<String>,
    /// Cap per instruction file (~/.config/ternwing/AGENTS.md, ./AGENTS.md or ./CLAUDE.md).
    pub max_instruction_chars: usize,
    /// Upper bound for a whole turn (all steps).
    pub turn_timeout_secs: u64,
    pub bash_timeout_secs: u64,
    pub max_steps_per_turn: usize,
    pub subagent_max_steps: usize,
    pub subagent_timeout_secs: u64,
    pub subagent_max_concurrent: usize,
    /// Extra env var names stripped from tool subprocesses (on top of *KEY*/*TOKEN*/*SECRET*/*PASSWORD*).
    pub scrub_env: Vec<String>,

    #[serde(skip)]
    pub llm: Llm,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            default_llm: String::new(),
            mode: Mode::Ask,
            permissions: Vec::new(),
            read_paths: Vec::new(),
            max_instruction_chars: 64_000,
            turn_timeout_secs: 3_600,
            bash_timeout_secs: 120,
            max_steps_per_turn: 200,
            subagent_max_steps: 40,
            subagent_timeout_secs: 600,
            subagent_max_concurrent: 3,
            scrub_env: Vec::new(),
            llm: Llm::default(),
        }
    }
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningHistory {
    /// Send every earlier `reasoning_content` back unchanged (DeepSeek with tools and GLM
    /// preserved thinking need this).
    #[default]
    Keep,
    /// Send back reasoning only for the current turn (since the last user message).
    CurrentTurn,
    /// Never send reasoning back.
    Drop,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Llm {
    /// Free text shown by `ternwing llms`.
    pub description: String,
    /// OpenAI-compatible base URL, without the endpoint path.
    pub base_url: String,
    /// Path appended to `base_url`.
    pub endpoint: String,
    pub model: String,
    /// Env var holding the API key, sent as `Authorization: Bearer`. Empty = no key.
    pub api_key_env: String,
    /// Extra HTTP headers. `${VAR}` in a value is replaced by that env var.
    pub headers: BTreeMap<String, String>,
    /// Total tokens the model accepts (prompt + output). Drives compaction.
    pub context_window: u64,
    /// Sent as `max_tokens_field`. Also reserved out of the prompt budget.
    pub max_output_tokens: u64,
    pub max_tokens_field: String,
    /// Merged into every request body as-is (objects merge deeply, `null` removes a key).
    /// Put every provider-specific setting here: thinking, reasoning_effort, temperature, ...
    pub params: Map<String, Value>,
    pub reasoning_history: ReasoningHistory,
    /// Sends `stream_options.include_usage` so real token counts come back.
    pub stream_usage: bool,
    pub connect_timeout_secs: u64,
    /// Abort a stream when no bytes arrive for this long.
    pub idle_timeout_secs: u64,
    /// Retries on 429 / 5xx / network errors before the first byte.
    pub max_retries: u32,

    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub source: Option<PathBuf>,
    #[serde(skip)]
    pub api_key: Option<String>,
}

impl Default for Llm {
    fn default() -> Self {
        Llm {
            description: String::new(),
            base_url: String::new(),
            endpoint: "/chat/completions".into(),
            model: String::new(),
            api_key_env: String::new(),
            headers: BTreeMap::new(),
            context_window: 128_000,
            max_output_tokens: 8_192,
            max_tokens_field: "max_tokens".into(),
            params: Map::new(),
            reasoning_history: ReasoningHistory::Keep,
            stream_usage: true,
            connect_timeout_secs: 15,
            idle_timeout_secs: 180,
            max_retries: 4,
            name: String::new(),
            source: None,
            api_key: None,
        }
    }
}

/// Body keys ternwing owns; setting them in `params` would break the agent loop.
const RESERVED_PARAMS: [&str; 4] = ["model", "messages", "stream", "tools"];

pub fn llms_dir() -> PathBuf {
    crate::paths::config_dir().join("llms")
}

/// Removes `//` and `/* */` comments outside strings, keeping line numbers intact.
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_str = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                    }
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<T>(&strip_comments(&text))
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Names of `llms/*.json`, sorted.
pub fn llm_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(llms_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (p.extension()? == "json")
                .then(|| p.file_stem()?.to_str().map(str::to_string))
                .flatten()
        })
        .collect();
    names.sort();
    names
}

impl Llm {
    /// Loads `llms/<name>.json`, or a file path when `name` contains `/` or ends in `.json`.
    pub fn load(name: &str) -> Result<Llm, String> {
        let path = if name.contains('/') || name.ends_with(".json") {
            PathBuf::from(name)
        } else {
            llms_dir().join(format!("{name}.json"))
        };
        let mut llm: Llm = read_json(&path)?.ok_or_else(|| {
            let known = llm_names();
            let known = if known.is_empty() {
                format!("{} has no LLM files", llms_dir().display())
            } else {
                format!("available: {}", known.join(", "))
            };
            format!("no LLM '{name}' ({} not found; {known})", path.display())
        })?;
        llm.name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(name)
            .to_string();
        llm.source = Some(path);
        Ok(llm)
    }

    /// Applies env overrides and resolves the API key.
    fn finish(&mut self) {
        if let Ok(v) = std::env::var("TERNWING_BASE_URL") {
            self.base_url = v;
        }
        if let Ok(v) = std::env::var("TERNWING_MODEL") {
            self.model = v;
        }
        self.base_url = self.base_url.trim_end_matches('/').to_string();
        self.api_key = std::env::var("TERNWING_API_KEY")
            .ok()
            .or_else(|| {
                (!self.api_key_env.is_empty())
                    .then(|| std::env::var(&self.api_key_env).ok())
                    .flatten()
            })
            .filter(|k| !k.is_empty());
    }

    pub fn url(&self) -> String {
        format!(
            "{}/{}",
            self.base_url,
            self.endpoint.trim_start_matches('/')
        )
    }

    /// Header values with `${VAR}` expanded from the environment.
    pub fn resolved_headers(&self) -> Result<Vec<(String, String)>, String> {
        let re = regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for (k, v) in &self.headers {
            let mut missing = None;
            let value = re.replace_all(v, |c: &regex::Captures| {
                std::env::var(&c[1]).unwrap_or_else(|_| {
                    missing = Some(c[1].to_string());
                    String::new()
                })
            });
            if let Some(var) = missing {
                return Err(format!(
                    "header '{k}' needs env var {var}, which is not set"
                ));
            }
            out.push((k.clone(), value.into_owned()));
        }
        Ok(out)
    }

    /// Sets `params[a.b.c] = value`. The value is parsed as JSON, or taken as a string.
    pub fn set_param(&mut self, assignment: &str) -> Result<(), String> {
        let (key, raw) = assignment
            .split_once('=')
            .ok_or_else(|| format!("--set needs KEY=VALUE, got '{assignment}'"))?;
        let value = serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()));
        let parts: Vec<&str> = key.split('.').collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(format!("--set: bad key '{key}'"));
        }
        let mut map = &mut self.params;
        for (i, part) in parts.iter().enumerate() {
            if i + 1 == parts.len() {
                map.insert((*part).to_string(), value);
                break;
            }
            let slot = map
                .entry((*part).to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !slot.is_object() {
                *slot = Value::Object(Map::new());
            }
            match slot {
                Value::Object(m) => map = m,
                _ => return Err(format!("--set: '{part}' is not an object")),
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        let src = self
            .source
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "env".into());
        if self.base_url.is_empty() {
            return Err(format!("{src}: \"base_url\" is empty"));
        }
        if self.model.is_empty() {
            return Err(format!("{src}: \"model\" is empty"));
        }
        if self.max_tokens_field.is_empty() {
            return Err(format!("{src}: \"max_tokens_field\" is empty"));
        }
        for key in RESERVED_PARAMS {
            if self.params.contains_key(key) {
                return Err(format!(
                    "{src}: params.{key} is set by ternwing itself; remove it"
                ));
            }
        }
        if self.params.contains_key(&self.max_tokens_field) {
            return Err(format!(
                "{src}: params.{0} duplicates max_output_tokens; set \"max_output_tokens\" instead",
                self.max_tokens_field
            ));
        }
        if self.context_window <= self.max_output_tokens + 2_000 {
            return Err(format!(
                "{src}: context_window must be larger than max_output_tokens + 2000"
            ));
        }
        self.resolved_headers().map(|_| ())
    }
}

/// Picks the LLM name: explicit choice, then TERNWING_LLM, then `default_llm`, then the only file.
fn choose_llm(cfg: &Config, explicit: Option<&str>) -> Result<Option<String>, String> {
    if let Some(n) = explicit {
        return Ok(Some(n.to_string()));
    }
    if let Ok(n) = std::env::var("TERNWING_LLM").map(|n| n.trim().to_string())
        && !n.is_empty()
    {
        return Ok(Some(n));
    }
    if !cfg.default_llm.is_empty() {
        return Ok(Some(cfg.default_llm.clone()));
    }
    let names = llm_names();
    match names.len() {
        0 => Ok(None),
        1 => Ok(names.into_iter().next()),
        _ => Err(format!(
            "several LLMs configured ({}); pick one with -l NAME or set \"default_llm\" in {}",
            names.join(", "),
            config_path().display()
        )),
    }
}

pub fn config_path() -> PathBuf {
    crate::paths::config_dir().join("config.json")
}

impl Config {
    /// Loads only the tool settings (no LLM).
    pub fn load_tool() -> Result<Config, String> {
        Ok(read_json::<Config>(&config_path())?.unwrap_or_default())
    }

    /// Loads tool settings plus the selected LLM, with `--set` overrides applied.
    pub fn load(llm: Option<&str>, sets: &[String]) -> Result<Config, String> {
        let mut cfg = Config::load_tool()?;
        cfg.llm = match choose_llm(&cfg, llm)? {
            Some(name) => Llm::load(&name)?,
            // No LLM files: env-only setup, e.g. TERNWING_BASE_URL=... TERNWING_MODEL=... ternwing
            None => Llm {
                name: "env".into(),
                api_key_env: "OPENAI_API_KEY".into(),
                ..Llm::default()
            },
        };
        for s in sets {
            cfg.llm.set_param(s)?;
        }
        cfg.llm.finish();
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.llm.name == "env" && self.llm.base_url.is_empty() && self.llm.model.is_empty() {
            return Err(format!(
                "no LLM configured. Add a file to {} (see README), or set TERNWING_BASE_URL and TERNWING_MODEL",
                llms_dir().display()
            ));
        }
        self.llm.validate()
    }

    /// Token budget available for the prompt before compaction kicks in.
    pub fn prompt_budget(&self) -> u64 {
        self.llm
            .context_window
            .saturating_sub(self.llm.max_output_tokens)
            .saturating_sub(1_000)
    }
}
