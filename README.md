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

Two kinds of files under `~/.config/tern/`, both JSON with `//` comments allowed. Unknown keys
are errors, so typos don't silently do nothing.

**`llms/<name>.json`: one self-contained file per LLM.** Nothing is shared or inherited
between them:

```jsonc
{
  "description": "DeepSeek V4.1 Flash, thinking on",
  "base_url": "https://api.deepseek.com",
  "endpoint": "/chat/completions",          // default
  "model": "deepseek-flash",
  "api_key_env": "DEEPSEEK_API_KEY",        // env var NAME; "" = no key (local servers)
  "headers": { "X-Org": "${MY_ORG}" },      // extra headers, ${VAR} expands from env
  "context_window": 1000000,
  "max_output_tokens": 65536,
  "max_tokens_field": "max_tokens",         // or "max_completion_tokens"
  "params": {                               // merged into every request body as-is
    "thinking": { "type": "enabled" },
    "reasoning_effort": "high"
  },
  "reasoning_history": "keep",              // keep | current-turn | drop
  "stream_usage": true,                     // send stream_options.include_usage
  "connect_timeout_secs": 15,
  "idle_timeout_secs": 180,
  "max_retries": 4
}
```

`params` takes any provider parameter (temperature, top_p, stop, thinking, …). Objects
merge deeply, and `null` removes a key tern would send, e.g. `"stream_options": null`. tern
owns `model`, `messages`, `stream` and `tools`, and the max-tokens field comes from
`max_output_tokens`.

`reasoning_history` controls which earlier `reasoning_content` is sent back. DeepSeek with
tools and GLM preserved thinking both need `keep`.

**`config.json`: tool settings only.** `default_llm`, `mode`, `permissions`,
`turn_timeout_secs` (3600), `bash_timeout_secs` (120), `max_steps_per_turn` (200),
`subagent_max_steps` (40), `subagent_timeout_secs` (600), `subagent_max_concurrent` (3),
`scrub_env` (extra env var names hidden from bash).

**Choosing the LLM:** `-l NAME` (or `-l path/to/file.json`), else `TERN_LLM`, else
`default_llm`, else the only file in `llms/`. `tern llms` lists them and shows whether each
key is set.

**Per-run overrides:**
- `-m ID` changes the model id.
- `-s KEY=VALUE` (repeatable) sets one param. Dotted keys nest, and values parse as JSON,
  else as a string. Example: `tern -l glm -s reasoning_effort=high -s thinking.clear_thinking=true`.
- Env `TERN_BASE_URL`, `TERN_MODEL` and `TERN_API_KEY` override the selected file.
- With no LLM files at all, `TERN_BASE_URL=http://localhost:11434/v1 TERN_MODEL=qwen3 tern`
  works on its own.

Instructions are read from `~/.config/tern/AGENTS.md` (your global rules; a symlink to another
file works) and from `AGENTS.md` (or `CLAUDE.md`) in the working directory.

## Use

```sh
tern                       # interactive
tern -p "explain src/main.rs"          # one prompt, prints the answer
tern -p "..." --json       # JSON-lines events
tern -c                    # continue the last session in this directory
tern -r <id> / tern sessions
tern --mode auto-edit      # ask | auto-edit | auto | allow-all
tern --allow-all           # nothing asks
```

Keys: Enter send · Alt+Enter or Ctrl+J newline · Esc / Ctrl+C interrupt · Ctrl+D quit.
Commands: `/undo` `/redo` `/rewind [N]` `/context` `/prompt` `/compact` `/mode` `/model`
`/clear` `/help` `/quit`.

## Permissions

- Outside the working directory, reads ask too in every mode except `allow-all`. That covers
  `read`/`grep`/`glob` paths and shell commands naming a path outside (`/…`, `~`, `$HOME`,
  `..`, `cd`, redirects). Folders listed in `read_paths` are exempt. Answering "always" to a
  `read` prompt allows that folder for the session; shell commands outside ask every time.
  The check can't see paths built at runtime or written inside scripts (`python3 - <<EOF`), but
  those commands aren't read-only, so they ask anyway in `ask`/`auto-edit`.
- `ask` (default): reads and read-only shell commands run; edits and other commands ask.
- `auto-edit`: edits inside the working directory also run without asking.
- `auto`: everything runs, except destructive commands (`rm -rf`, `sudo`, `git push --force`,
  `git reset --hard`, `… | sh`, …) and writes outside the working directory, which always ask.
- `allow-all`: nothing asks, including destructive commands and writes outside the working
  directory. Only explicit `ask` / `deny` rules in config still apply, e.g.
  `{ "tool": "bash", "pattern": "git push*", "action": "ask" }`.
- Command substitution (`$(…)`, backticks), `eval` and friends ask, except in `allow-all`.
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
