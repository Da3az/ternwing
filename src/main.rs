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

const HELP: &str = "tern - a lightweight terminal coding agent

USAGE:
  tern [OPTIONS]                 interactive session
  tern -p PROMPT [OPTIONS]       run one prompt non-interactively
  tern sessions                  list saved sessions

OPTIONS:
  -p, --print PROMPT   non-interactive: print the answer and exit
      --json           with -p: emit JSON lines
  -c, --continue       resume the latest session started in this directory
  -r, --resume ID      resume a session by id
      --mode MODE      ask (default) | auto-edit | auto
  -m, --model NAME     override the configured model
  -V, --version
  -h, --help

CONFIG:
  ~/.config/tern/config.json  (base_url, model, api_key_env, context_window, ...)
  env: TERN_BASE_URL, TERN_MODEL, TERN_API_KEY (or OPENAI_API_KEY)";

#[derive(Default)]
struct Cli {
    print: Option<String>,
    json: bool,
    cont: bool,
    resume: Option<String>,
    mode: Option<Mode>,
    model: Option<String>,
    idle_probe: bool,
}

enum Command {
    Run(Cli),
    Sessions,
    Exit(ExitCode),
}

fn parse_args() -> Command {
    match try_parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("tern: {msg} (try --help)");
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
                println!("tern {VERSION}");
                return Ok(Command::Exit(ExitCode::SUCCESS));
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(Command::Exit(ExitCode::SUCCESS));
            }
            "sessions" => return Ok(Command::Sessions),
            "-p" | "--print" => cli.print = Some(value("--print")?),
            "--json" => cli.json = true,
            "-c" | "--continue" => cli.cont = true,
            "-r" | "--resume" => cli.resume = Some(value("--resume")?),
            "-m" | "--model" => cli.model = Some(value("--model")?),
            "--mode" => {
                let v = value("--mode")?;
                cli.mode = Some(
                    Mode::parse(&v)
                        .ok_or_else(|| format!("unknown mode '{v}' (ask | auto-edit | auto)"))?,
                );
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

/// Builds an agent, optionally resuming a session.
pub fn build_agent(
    cfg: Arc<Config>,
    cwd: &std::path::Path,
    mode: Mode,
    resume: Option<&str>,
    interactive: bool,
    events: events::Events,
) -> Result<Agent, String> {
    let client = api::Client::new(&cfg)?;
    let (session, replayed) = match resume {
        Some(id) => {
            let (s, r) = session::Session::open(id)?;
            (s, Some(r))
        }
        None => (session::Session::create(cwd, &cfg.model, None), None),
    };
    let ctx = Arc::new(tools::ToolCtx {
        cwd: cwd.to_path_buf(),
        cfg: cfg.clone(),
        stamps: Mutex::new(HashMap::new()),
        checkpoints: Arc::new(Mutex::new(checkpoint::Checkpoints::new(&session.id, cwd))),
        spill_dir: paths::spill_dir().join(&session.id),
    });
    let perms = Arc::new(Mutex::new(Permissions::new(mode, cfg.permissions.clone())));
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
        prompt::main_prompt(cwd),
        replayed,
    ))
}

fn main() -> ExitCode {
    let cli = match parse_args() {
        Command::Run(cli) => cli,
        Command::Sessions => return list_sessions(),
        Command::Exit(code) => return code,
    };
    if cli.idle_probe {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        return ExitCode::SUCCESS;
    }

    let mut cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tern: config error: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some(m) = &cli.model {
        cfg.model = m.clone();
    }
    if let Err(e) = cfg.validate() {
        eprintln!("tern: {e}");
        return ExitCode::from(2);
    }
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("tern: cannot read current directory: {e}");
            return ExitCode::from(1);
        }
    };
    let resume = if cli.cont {
        let here = cwd.display().to_string();
        match session::list().into_iter().find(|s| s.cwd == here) {
            Some(s) => Some(s.id),
            None => {
                eprintln!("tern: no previous session in this directory");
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
            eprintln!("tern: runtime: {e}");
            return ExitCode::from(1);
        }
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let interactive = cli.print.is_none();
    let agent = match build_agent(cfg.clone(), &cwd, mode, resume.as_deref(), interactive, tx) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("tern: {e}");
            return ExitCode::from(1);
        }
    };
    let code = match cli.print {
        Some(prompt) => runtime.block_on(headless::run(agent, rx, prompt, cli.json)),
        None => runtime.block_on(tui::run(agent, rx, resume.is_some())),
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
