//! Configuration: `$XDG_CONFIG_HOME/tern/config.json`, overridable by env vars.
//!
//! Env overrides: TERN_BASE_URL, TERN_MODEL, TERN_API_KEY (or the variable named by
//! `api_key_env`, default OPENAI_API_KEY).

use serde::Deserialize;

use crate::permissions::{Mode, Rule};

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// OpenAI-compatible base URL, e.g. https://api.openai.com/v1 or http://localhost:11434/v1
    pub base_url: String,
    pub model: String,
    /// Name of the env var holding the API key. Local servers may need none.
    pub api_key_env: String,
    pub context_window: u64,
    pub max_output_tokens: u64,
    /// Some providers want `max_completion_tokens` instead of `max_tokens`.
    pub max_tokens_field: String,
    pub temperature: Option<f32>,
    pub mode: Mode,
    pub permissions: Vec<Rule>,
    /// Abort a stream when no bytes arrive for this long.
    pub idle_timeout_secs: u64,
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
    pub api_key: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            base_url: "https://api.openai.com/v1".into(),
            model: String::new(),
            api_key_env: "OPENAI_API_KEY".into(),
            context_window: 128_000,
            max_output_tokens: 8_192,
            max_tokens_field: "max_tokens".into(),
            temperature: None,
            mode: Mode::Ask,
            permissions: Vec::new(),
            idle_timeout_secs: 180,
            turn_timeout_secs: 3_600,
            bash_timeout_secs: 120,
            max_steps_per_turn: 200,
            subagent_max_steps: 40,
            subagent_timeout_secs: 600,
            subagent_max_concurrent: 3,
            scrub_env: Vec::new(),
            api_key: None,
        }
    }
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let path = crate::paths::config_dir().join("config.json");
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Config>(&text)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if let Ok(v) = std::env::var("TERN_BASE_URL") {
            cfg.base_url = v;
        }
        if let Ok(v) = std::env::var("TERN_MODEL") {
            cfg.model = v;
        }
        cfg.api_key = std::env::var("TERN_API_KEY")
            .ok()
            .or_else(|| std::env::var(&cfg.api_key_env).ok())
            .filter(|k| !k.is_empty());
        cfg.base_url = cfg.base_url.trim_end_matches('/').to_string();
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.model.is_empty() {
            return Err(format!(
                "no model configured. Set TERN_MODEL or \"model\" in {}",
                crate::paths::config_dir().join("config.json").display()
            ));
        }
        if self.context_window <= self.max_output_tokens + 2_000 {
            return Err("context_window must be larger than max_output_tokens + 2000".into());
        }
        Ok(())
    }

    /// Token budget available for the prompt before compaction kicks in.
    pub fn prompt_budget(&self) -> u64 {
        self.context_window
            .saturating_sub(self.max_output_tokens)
            .saturating_sub(1_000)
    }
}
