# tern

A very lightweight terminal coding agent for OpenAI-compatible APIs (OpenAI, DeepSeek,
OpenRouter, Ollama, LM Studio, …). One ~4 MB binary, ~5 MB RAM when idle, Linux.

The UI is inline: output goes into your terminal's normal scrollback, so scrolling, search,
selection and copy work as usual. Only the input box and status line at the bottom redraw.

## Build

```sh
cargo build --release                       # target/release/tern
# static binary:
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=gcc cargo build --release --target x86_64-unknown-linux-musl
```

## Configure

`~/.config/tern/config.json` (every key is optional except a model):

```json
{
  "base_url": "https://api.openai.com/v1",
  "model": "your-model-name",
  "api_key_env": "OPENAI_API_KEY",
  "context_window": 128000,
  "max_output_tokens": 8192,
  "max_tokens_field": "max_tokens",
  "mode": "ask",
  "permissions": [
    { "tool": "bash", "pattern": "cargo *", "action": "allow" },
    { "tool": "bash", "pattern": "git diff*", "action": "allow" }
  ]
}
```

Env overrides: `TERN_BASE_URL`, `TERN_MODEL`, `TERN_API_KEY`. Local servers can skip the key,
e.g. `TERN_BASE_URL=http://localhost:11434/v1 TERN_MODEL=qwen3 tern`.

Other keys: `idle_timeout_secs` (180), `turn_timeout_secs` (3600), `bash_timeout_secs` (120),
`max_steps_per_turn` (200), `subagent_max_steps` (40), `subagent_timeout_secs` (600),
`subagent_max_concurrent` (3), `scrub_env` (extra env var names hidden from bash),
`temperature`. Use `"max_tokens_field": "max_completion_tokens"` for providers that need it.

Project instructions are read from `AGENTS.md` (or `CLAUDE.md`) in the working directory and
`~/.config/tern/AGENTS.md`.

## Use

```sh
tern                       # interactive
tern -p "explain src/main.rs"          # one prompt, prints the answer
tern -p "..." --json       # JSON-lines events
tern -c                    # continue the last session in this directory
tern -r <id> / tern sessions
tern --mode auto-edit      # ask | auto-edit | auto
```

Keys: Enter send · Alt+Enter or Ctrl+J newline · Esc / Ctrl+C interrupt · Ctrl+D quit.
Commands: `/undo` `/redo` `/rewind [N]` `/context` `/prompt` `/compact` `/mode` `/model`
`/clear` `/help` `/quit`.

## Permissions

- `ask` (default): reads and read-only shell commands run; edits and other commands ask.
- `auto-edit`: edits inside the working directory also run without asking.
- `auto`: everything runs, except destructive commands (`rm -rf`, `sudo`, `git push --force`,
  `git reset --hard`, `… | sh`, …) and writes outside the working directory, which always ask.
- Command substitution (`$(…)`, backticks), `eval` and friends always ask.
- Config rules (`allow` / `ask` / `deny`, `*` and `?` wildcards) are checked in order; the
  last match wins. "Always" in a prompt adds a rule for the rest of the session.

## Undo

Each turn records the original contents of files that `write`/`edit` change. `/undo` restores
them and removes the turn from the conversation (your prompt comes back to the input box).
Changes made through `bash` are detected and reported, but cannot be restored.

## Data

- Sessions: `~/.local/share/tern/sessions/*.jsonl` (append-only)
- Checkpoints: `~/.local/share/tern/checkpoints/`
- Large outputs and prompt dumps: `~/.cache/tern/spill/`

Nothing else is written, no telemetry, no network calls besides the configured API.

## License

MIT
