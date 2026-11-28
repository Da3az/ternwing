mod agent;
mod api;
mod cancel;
mod checkpoint;
mod config;
mod events;
mod headless;
mod message;
mod paths;
mod permissions;
mod prompt;
mod session;
mod tools;
mod tui;
mod util;

use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use agent::{Agent, AgentParts};
use config::Config;
use permissions::{Mode, Permissions};
use tokio::sync::mpsc;

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = "ternwing - a lightweight terminal coding agent

USAGE:
  ternwing [OPTIONS]                 interactive session
  ternwing -p PROMPT [OPTIONS]       run one prompt non-interactively
  ternwing sessions                  list saved sessions
  ternwing llms                      list configured LLMs

OPTIONS:
  -p, --print PROMPT   non-interactive: print the answer and exit
      --json           with -p: emit JSON lines
  -c, --continue       resume the latest session started in this directory
  -r, --resume ID      resume a session by id
      --mode MODE      ask (default) | auto-edit | auto | allow-all
      --allow-all      same as --mode allow-all: nothing asks (config ask/deny rules still apply)
  -l, --llm NAME|PATH  LLM to use: ~/.config/ternwing/llms/NAME.json, or a file path
  -m, --model ID       override the selected LLM's model id
  -s, --set KEY=VALUE  override one request parameter for this run (repeatable);
                       dotted keys nest, values parse as JSON else string:
                       -s reasoning_effort=max -s thinking.type=disabled
  -V, --version
  -h, --help

CONFIG:
  ~/.config/ternwing/config.json       tool settings (default_llm, mode, permissions, limits)
  ~/.config/ternwing/llms/NAME.json    one file per LLM (base_url, model, api_key_env, params)
  env: TERNWING_LLM, TERNWING_BASE_URL, TERNWING_MODEL, TERNWING_API_KEY";

#[derive(Default)]
struct Cli {
    print: Option<String>,
    json: bool,
    cont: bool,
    resume: Option<String>,
    mode: Option<Mode>,
    model: Option<String>,
    llm: Option<String>,
    sets: Vec<String>,
    idle_probe: bool,
}

enum Command {
    Run(Cli),
    Sessions,
    Llms,
    Exit(ExitCode),
}

fn parse_args() -> Command {
    match try_parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("ternwing: {msg} (try --help)");
            Command::Exit(ExitCode::from(2))
        }
    }
}

fn try_parse_args() -> Result<Command, String> {
    let mut cli = Cli::default();
    let mut args = std::env::args().skip(1);
    let mut value = |flag: &str| args.next().ok_or_else(|| format!("{flag} needs a value"));
    while let Ok(arg) = value("") {
        match arg.as_str() {
            "-V" | "--version" => {
                println!("ternwing {VERSION}");
                return Ok(Command::Exit(ExitCode::SUCCESS));
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(Command::Exit(ExitCode::SUCCESS));
            }
            "sessions" => return Ok(Command::Sessions),
            "llms" => return Ok(Command::Llms),
            "-l" | "--llm" => cli.llm = Some(value("--llm")?),
            "-s" | "--set" => cli.sets.push(value("--set")?),
            "-p" | "--print" => cli.print = Some(value("--print")?),
            "--json" => cli.json = true,
            "-c" | "--continue" => cli.cont = true,
            "-r" | "--resume" => cli.resume = Some(value("--resume")?),
            "-m" | "--model" => cli.model = Some(value("--model")?),
            "--allow-all" => cli.mode = Some(Mode::AllowAll),
            "--mode" => {
                let v = value("--mode")?;
                cli.mode = Some(Mode::parse(&v).ok_or_else(|| {
                    format!("unknown mode '{v}' (ask | auto-edit | auto | allow-all)")
                })?);
            }
            // Hidden: blocks until stdin closes, so scripts/budget.sh can sample baseline RSS.
            "--idle-probe" => cli.idle_probe = true,
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Command::Run(cli))
}

fn list_sessions() -> ExitCode {
    let sessions = session::list();
    if sessions.is_empty() {
        println!("no sessions yet");
    }
    for s in sessions.iter().take(30) {
        let age = s.modified.elapsed().map(|d| d.as_secs()).unwrap_or(0);
        let age = match age {
            a if a < 3_600 => format!("{}m", a / 60),
            a if a < 86_400 => format!("{}h", a / 3_600),
            a => format!("{}d", a / 86_400),
        };
        println!("{:<18} {:>4} ago  {}  {}", s.id, age, s.cwd, s.first_prompt);
    }
    ExitCode::SUCCESS
}

fn list_llms() -> ExitCode {
    let default = match Config::load_tool() {
        Ok(c) => c.default_llm,
        Err(e) => {
            eprintln!("ternwing: config error: {e}");
            return ExitCode::from(2);
        }
    };
    let names = config::llm_names();
    if names.is_empty() {
        println!("no LLMs in {}", config::llms_dir().display());
    }
    for name in names {
        let mark = if name == default { "*" } else { " " };
        match config::Llm::load(&name) {
            Ok(l) => {
                let key = if l.api_key_env.is_empty() {
                    "no key".to_string()
                } else if std::env::var(&l.api_key_env).is_ok_and(|v| !v.is_empty()) {
                    format!("{} set", l.api_key_env)
                } else {
                    format!("{} MISSING", l.api_key_env)
                };
                let problem = l
                    .validate()
                    .err()
                    .map(|e| format!("  ! {e}"))
                    .unwrap_or_default();
                println!(
                    "{mark} {name:<14} {:<22} {}  [{key}]{problem}",
                    l.model,
                    l.url()
                );
                if !l.description.is_empty() {
                    println!("  {:<14} {}", "", l.description);
                }
            }
            Err(e) => println!("{mark} {name:<14} ! {e}"),
        }
    }
    ExitCode::SUCCESS
}

/// Builds an agent, optionally resuming a session.
pub fn build_agent(
    cfg: Arc<Config>,
    cwd: &std::path::Path,
    mode: Mode,
    resume: Option<&str>,
    interactive: bool,
    events: events::Events,
) -> Result<Agent, String> {
    let client = api::Client::new(&cfg.llm)?;
    let (session, replayed) = match resume {
        Some(id) => {
            let (s, r) = session::Session::open(id)?;
            (s, Some(r))
        }
        None => (session::Session::create(cwd, &cfg.llm.model, None), None),
    };
    let ctx = Arc::new(tools::ToolCtx {
        cwd: cwd.to_path_buf(),
        cfg: cfg.clone(),
        stamps: Mutex::new(HashMap::new()),
        checkpoints: Arc::new(Mutex::new(checkpoint::Checkpoints::new(&session.id, cwd))),
        spill_dir: paths::spill_dir().join(&session.id),
    });
    let read_paths = cfg
        .read_paths
        .iter()
        .map(|p| permissions::expand_path(cwd, p))
        .collect();
    let perms = Arc::new(Mutex::new(Permissions::new(
        mode,
        cfg.permissions.clone(),
        read_paths,
    )));
    Ok(Agent::new(
        AgentParts {
            client,
            cfg: cfg.clone(),
            ctx,
            perms,
            session,
            events,
            interactive,
        },
        prompt::main_prompt(cwd, cfg.max_instruction_chars),
        replayed,
    ))
}

fn main() -> ExitCode {
    let cli = match parse_args() {
        Command::Run(cli) => cli,
        Command::Sessions => return list_sessions(),
        Command::Llms => return list_llms(),
        Command::Exit(code) => return code,
    };
    if cli.idle_probe {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        return ExitCode::SUCCESS;
    }

    let mut cfg = match Config::load(cli.llm.as_deref(), &cli.sets) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ternwing: config error: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some(m) = &cli.model {
        cfg.llm.model = m.clone();
    }
    if let Err(e) = cfg.validate() {
        eprintln!("ternwing: {e}");
        return ExitCode::from(2);
    }
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("ternwing: cannot read current directory: {e}");
            return ExitCode::from(1);
        }
    };
    let resume = if cli.cont {
        let here = cwd.display().to_string();
        match session::list().into_iter().find(|s| s.cwd == here) {
            Some(s) => Some(s.id),
            None => {
                eprintln!("ternwing: no previous session in this directory");
                return ExitCode::from(1);
            }
        }
    } else {
        cli.resume.clone()
    };
    let mode = cli.mode.unwrap_or(cfg.mode);
    let cfg = Arc::new(cfg);

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ternwing: runtime: {e}");
            return ExitCode::from(1);
        }
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let interactive = cli.print.is_none();
    let agent = match build_agent(cfg.clone(), &cwd, mode, resume.as_deref(), interactive, tx) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ternwing: {e}");
            return ExitCode::from(1);
        }
    };
    let code = match cli.print {
        Some(prompt) => runtime.block_on(headless::run(agent, rx, prompt, cli.json)),
        None => runtime.block_on(tui::run(agent, rx, resume.is_some())),
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
