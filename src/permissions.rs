//! Permission decisions for tool calls.
//!
//! Order: mode default -> config rules (last match wins) -> session allowlist.
//! Destructive bash commands and writes outside the workspace always ask unless an
//! explicit config rule matches them. Unparseable shell (command substitution etc.) asks.

use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Reads are free; edits and non-read-only shell commands ask.
    Ask,
    /// Edits inside the workspace are free; shell as in `ask`.
    AutoEdit,
    /// Everything is free except destructive commands and writes outside the workspace.
    Auto,
    /// Everything is free. Only explicit `ask` / `deny` rules from config still apply.
    AllowAll,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "ask" => Some(Mode::Ask),
            "auto-edit" => Some(Mode::AutoEdit),
            "auto" => Some(Mode::Auto),
            "allow-all" => Some(Mode::AllowAll),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Ask => "ask",
            Mode::AutoEdit => "auto-edit",
            Mode::Auto => "auto",
            Mode::AllowAll => "allow-all",
        }
    }
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    Ask,
    Deny,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Rule {
    /// Tool name or "*".
    pub tool: String,
    /// Wildcard pattern (`*`, `?`) over the bash sub-command or the file path.
    pub pattern: String,
    pub action: Action,
}

/// What a tool call wants to do, as seen by the permission system.
pub enum Request<'a> {
    /// Paths the tool will read (empty for tools that read nothing by path).
    Read {
        paths: Vec<std::path::PathBuf>,
    },
    Write {
        path: std::path::PathBuf,
    },
    Bash {
        command: &'a str,
    },
}

pub struct Permissions {
    pub mode: Mode,
    rules: Vec<Rule>,
    session: Vec<Rule>,
    /// Folders outside the workspace that may be read without asking.
    read_paths: Vec<PathBuf>,
}

/// Device files that are never a privacy or safety concern.
const HARMLESS_PATHS: [&str; 6] = [
    "/dev/null",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/tty",
    "/dev/zero",
];

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Expands `~`, `$HOME`, `${HOME}` and resolves against `cwd`, lexically.
pub fn expand_path(cwd: &Path, word: &str) -> PathBuf {
    let home = home_dir();
    for prefix in ["~", "$HOME", "${HOME}"] {
        if let Some(rest) = word.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with('/'))
            && let Some(h) = &home
        {
            return crate::util::normalize(&h.join(rest.trim_start_matches('/')));
        }
    }
    crate::util::resolve(cwd, word)
}

/// Shell words that name a path which may leave the workspace.
fn path_like(word: &str) -> Option<&str> {
    let w = match word.split_once('=') {
        Some((flag, value)) if flag.starts_with('-') => value,
        _ => word,
    };
    let escapes = w == ".." || w.starts_with("../") || w.contains("/../") || w.ends_with("/..");
    let rooted = w.starts_with('/')
        || w.starts_with('~')
        || w.starts_with("$HOME")
        || w.starts_with("${HOME}");
    (escapes || rooted).then_some(w)
}

impl Permissions {
    pub fn new(mode: Mode, rules: Vec<Rule>, read_paths: Vec<PathBuf>) -> Permissions {
        Permissions {
            mode,
            rules,
            session: Vec::new(),
            read_paths,
        }
    }

    pub fn decide(&self, tool: &str, req: &Request<'_>, workspace: &Path) -> Action {
        match req {
            Request::Read { paths } => self.decide_read(tool, paths, workspace),
            Request::Write { path } => self.decide_write(tool, path, workspace),
            Request::Bash { command } => self.decide_bash(command, workspace),
        }
    }

    /// True when `path` is outside the workspace and the `read_paths` allowlist.
    fn is_outside(&self, path: &Path, workspace: &Path) -> bool {
        !(path.starts_with(workspace)
            || self.read_paths.iter().any(|r| path.starts_with(r))
            || HARMLESS_PATHS.iter().any(|h| path == Path::new(h)))
    }

    fn decide_read(&self, tool: &str, paths: &[PathBuf], workspace: &Path) -> Action {
        let mut worst = Action::Allow;
        for path in paths {
            let a = if let Some(a) = self.rule_for(tool, &path.display().to_string()) {
                a
            } else if self.mode != Mode::AllowAll
                && self.is_outside(path, workspace)
                && !self.session_allows(tool, &path.display().to_string())
            {
                Action::Ask
            } else {
                Action::Allow
            };
            worst = worst.max(a);
        }
        worst
    }

    /// Paths a simple command names that fall outside the workspace.
    fn outside_paths(&self, cmd: &SimpleCommand, workspace: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let first = cmd.words.first().map(String::as_str).unwrap_or("");
        // The first positional argument of these is a pattern or script, not a path.
        let skip_pattern = matches!(
            first,
            "grep"
                | "egrep"
                | "fgrep"
                | "rg"
                | "ag"
                | "sed"
                | "awk"
                | "gawk"
                | "jq"
                | "echo"
                | "printf"
        );
        let mut skipped = false;
        let mut words: Vec<&str> = Vec::new();
        for w in cmd.words.iter().skip(1) {
            if skip_pattern && !skipped && !w.starts_with('-') {
                skipped = true;
                continue;
            }
            words.push(w);
        }
        if first == "cd" && words.is_empty() {
            words.push("~");
        }
        let cd_relative = first == "cd";
        for w in words
            .into_iter()
            .chain(cmd.redirects.iter().map(String::as_str))
        {
            let candidate = if cd_relative && !w.starts_with('-') {
                Some(w)
            } else {
                path_like(w)
            };
            if let Some(p) = candidate {
                let path = expand_path(workspace, p);
                if self.is_outside(&path, workspace) {
                    out.push(path);
                }
            }
        }
        out
    }

    /// Adds a session-scoped allow rule and returns a description of it.
    pub fn allow_for_session(&mut self, tool: &str, req: &Request<'_>) -> String {
        let pattern = match req {
            Request::Bash { command } => {
                let words: Vec<String> = parse_shell(command)
                    .commands
                    .first()
                    .map(|c| c.words.clone())
                    .unwrap_or_default();
                match words.as_slice() {
                    [first, second, ..] if takes_subcommand(first) => format!("{first} {second}*"),
                    [first, ..] => format!("{first}*"),
                    [] => (*command).to_string(),
                }
            }
            // Reads outside the workspace: allow that folder for the session.
            Request::Read { paths } => match paths.first() {
                Some(p) => {
                    let dir = if p.is_dir() {
                        p.as_path()
                    } else {
                        p.parent().unwrap_or(p)
                    };
                    format!(
                        "{}*",
                        dir.display().to_string().trim_end_matches('/').to_owned() + "/"
                    )
                }
                None => "*".to_string(),
            },
            Request::Write { .. } => "*".to_string(),
        };
        self.session.push(Rule {
            tool: tool.to_string(),
            pattern: pattern.clone(),
            action: Action::Allow,
        });
        format!("{tool}: {pattern}")
    }

    fn rule_for(&self, tool: &str, subject: &str) -> Option<Action> {
        let mut found = None;
        for r in &self.rules {
            if (r.tool == "*" || r.tool == tool) && wildcard(&r.pattern, subject) {
                found = Some(r.action);
            }
        }
        found
    }

    fn session_allows(&self, tool: &str, subject: &str) -> bool {
        self.session
            .iter()
            .any(|r| r.tool == tool && wildcard(&r.pattern, subject))
    }

    fn decide_write(&self, tool: &str, path: &Path, workspace: &Path) -> Action {
        let subject = path.display().to_string();
        if let Some(a) = self.rule_for(tool, &subject) {
            return a;
        }
        if self.mode == Mode::AllowAll {
            return Action::Allow;
        }
        let inside = path.starts_with(workspace);
        if !inside {
            return Action::Ask;
        }
        if self.session_allows(tool, &subject) {
            return Action::Allow;
        }
        match self.mode {
            Mode::Ask => Action::Ask,
            Mode::AutoEdit | Mode::Auto | Mode::AllowAll => Action::Allow,
        }
    }

    fn decide_bash(&self, command: &str, workspace: &Path) -> Action {
        let parsed = parse_shell(command);
        let all = self.mode == Mode::AllowAll;
        if parsed.commands.is_empty() {
            return if all { Action::Allow } else { Action::Ask };
        }
        let mut worst = Action::Allow;
        for cmd in &parsed.commands {
            let subject = cmd.words.join(" ");
            let a = if let Some(a) = self.rule_for("bash", &subject) {
                a
            } else if all {
                Action::Allow
            } else if cmd.is_destructive() || parsed.pipes_into_shell {
                Action::Ask
            } else if !self.outside_paths(cmd, workspace).is_empty() {
                // Outside the workspace asks every time; "always" must not widen to it.
                Action::Ask
            } else if self.session_allows("bash", &subject) {
                Action::Allow
            } else {
                match self.mode {
                    Mode::Auto | Mode::AllowAll => Action::Allow,
                    Mode::Ask | Mode::AutoEdit => {
                        if cmd.is_read_only() && !cmd.writes_file {
                            Action::Allow
                        } else {
                            Action::Ask
                        }
                    }
                }
            };
            worst = worst.max(a);
        }
        if parsed.opaque && worst == Action::Allow && !all {
            // Command substitution / process substitution / eval can hide anything.
            worst = Action::Ask;
        }
        worst
    }
}

fn takes_subcommand(word: &str) -> bool {
    matches!(
        word,
        "git"
            | "cargo"
            | "npm"
            | "pnpm"
            | "yarn"
            | "go"
            | "docker"
            | "kubectl"
            | "make"
            | "uv"
            | "pip"
            | "bun"
    )
}

/// `*` matches any run of chars, `?` one char. Everything else is literal.
pub fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Default)]
pub struct SimpleCommand {
    pub words: Vec<String>,
    /// `> file` / `>> file` to something other than /dev/null.
    pub writes_file: bool,
    pub has_env_assignment: bool,
    /// Targets of `>`, `>>` and `<` redirects.
    pub redirects: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub commands: Vec<SimpleCommand>,
    /// Contains `$(`, backticks, `<(`, `>(`, `eval`, `source` or similar.
    pub opaque: bool,
    /// Something like `curl … | sh`.
    pub pipes_into_shell: bool,
}

/// Splits a shell command line into simple commands on unquoted `; && || | & newline`.
/// This is a conservative approximation: anything it cannot see through sets `opaque`.
pub fn parse_shell(input: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let mut cur = SimpleCommand::default();
    let mut word = String::new();
    let mut in_word = false;
    let mut pending_redirect = false;
    let mut prev_was_pipe = false;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;

    let flush_word = |word: &mut String,
                      in_word: &mut bool,
                      cur: &mut SimpleCommand,
                      pending_redirect: &mut bool| {
        if *in_word {
            if *pending_redirect {
                if word != "/dev/null" && !word.starts_with('&') {
                    cur.writes_file = true;
                }
                cur.redirects.push(std::mem::take(word));
                *pending_redirect = false;
            } else if cur.words.is_empty() && is_assignment(word) {
                cur.has_env_assignment = true;
            } else {
                cur.words.push(std::mem::take(word));
            }
            word.clear();
            *in_word = false;
        }
    };

    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                if let Some(&n) = chars.get(i + 1) {
                    word.push(n);
                    in_word = true;
                    i += 1;
                }
            }
            '\'' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    } else if chars[i] == '`' || (chars[i] == '$' && chars.get(i + 1) == Some(&'('))
                    {
                        parsed.opaque = true;
                    }
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '`' => {
                parsed.opaque = true;
                word.push(c);
                in_word = true;
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                parsed.opaque = true;
                word.push(c);
                in_word = true;
            }
            '<' | '>' if chars.get(i + 1) == Some(&'(') => {
                parsed.opaque = true;
                i += 1;
            }
            '>' => {
                flush_word(&mut word, &mut in_word, &mut cur, &mut pending_redirect);
                // `2>&1`, `>&2`: fd duplication, not a file write.
                if chars.get(i + 1) == Some(&'&') {
                    i += 2;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    continue;
                }
                if chars.get(i + 1) == Some(&'>') {
                    i += 1;
                }
                // A leading fd digit (e.g. `2>`) was pushed as a word; drop it.
                if let Some(last) = cur.words.last()
                    && last.chars().all(|ch| ch.is_ascii_digit())
                    && !last.is_empty()
                {
                    cur.words.pop();
                }
                pending_redirect = true;
            }
            '<' => {
                flush_word(&mut word, &mut in_word, &mut cur, &mut pending_redirect);
                // Input redirect: the next word is a file to read.
                i += 1;
                while i < chars.len() && chars[i] == ' ' {
                    i += 1;
                }
                let mut target = String::new();
                while i < chars.len() && !chars[i].is_whitespace() {
                    target.push(chars[i]);
                    i += 1;
                }
                // `<<EOF` heredocs and `<<<` strings are not files.
                if !target.starts_with('<') && !target.is_empty() {
                    cur.redirects.push(target);
                }
                continue;
            }
            ';' | '&' | '|' | '\n' => {
                flush_word(&mut word, &mut in_word, &mut cur, &mut pending_redirect);
                let is_pipe = c == '|' && chars.get(i + 1) != Some(&'|');
                if !cur.words.is_empty() || cur.has_env_assignment {
                    if prev_was_pipe && is_shell(&cur.words) {
                        parsed.pipes_into_shell = true;
                    }
                    parsed.commands.push(std::mem::take(&mut cur));
                }
                prev_was_pipe = is_pipe;
                if matches!(chars.get(i + 1), Some('&') | Some('|')) && c != '\n' && c != ';' {
                    i += 1;
                }
            }
            c if c.is_whitespace() => {
                flush_word(&mut word, &mut in_word, &mut cur, &mut pending_redirect);
            }
            _ => {
                word.push(c);
                in_word = true;
            }
        }
        i += 1;
    }
    flush_word(&mut word, &mut in_word, &mut cur, &mut pending_redirect);
    if !cur.words.is_empty() || cur.has_env_assignment {
        if prev_was_pipe && is_shell(&cur.words) {
            parsed.pipes_into_shell = true;
        }
        parsed.commands.push(cur);
    }
    for cmd in &parsed.commands {
        if let Some(first) = cmd.words.first()
            && matches!(first.as_str(), "eval" | "source" | "." | "exec" | "xargs")
        {
            parsed.opaque = true;
        }
    }
    parsed
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !name.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

fn is_shell(words: &[String]) -> bool {
    words
        .first()
        .map(|w| {
            let base = w.rsplit('/').next().unwrap_or(w);
            matches!(
                base,
                "sh" | "bash"
                    | "zsh"
                    | "fish"
                    | "dash"
                    | "python"
                    | "python3"
                    | "perl"
                    | "ruby"
                    | "node"
            )
        })
        .unwrap_or(false)
}

impl SimpleCommand {
    fn base(&self) -> &str {
        self.words
            .first()
            .map(|w| w.rsplit('/').next().unwrap_or(w))
            .unwrap_or("")
    }

    fn has_flag(&self, short: char, long: &str) -> bool {
        self.words
            .iter()
            .skip(1)
            .any(|w| w == long || (w.starts_with('-') && !w.starts_with("--") && w.contains(short)))
    }

    /// Commands that only read state. Env assignments make anything non-read-only
    /// (e.g. LD_PRELOAD, GIT_SSH_COMMAND).
    pub fn is_read_only(&self) -> bool {
        if self.has_env_assignment {
            return false;
        }
        let w = &self.words;
        match self.base() {
            "ls" | "pwd" | "cat" | "head" | "tail" | "wc" | "echo" | "printf" | "grep" | "rg"
            | "file" | "stat" | "which" | "tree" | "du" | "df" | "diff" | "sort" | "uniq"
            | "cut" | "date" | "basename" | "dirname" | "realpath" | "true" | "false" | "test"
            | "[" | "less" | "jq" => true,
            "find" => !w.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "-exec"
                        | "-execdir"
                        | "-delete"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprintf"
                        | "-fls"
                )
            }),
            "sed" => !w.iter().any(|a| a.starts_with("-i") || a == "--in-place"),
            // git diff/log/show can run repo-configured external tools (diff.external), so they ask.
            "git" => {
                matches!(
                    w.get(1).map(String::as_str),
                    Some("status" | "rev-parse" | "ls-files" | "remote")
                ) && w.len() <= 4
            }
            _ => false,
        }
    }

    /// Commands that confirm even in `auto` mode.
    pub fn is_destructive(&self) -> bool {
        let w = &self.words;
        let sub = w.get(1).map(String::as_str);
        match self.base() {
            "rm" => self.has_flag('r', "--recursive") || self.has_flag('f', "--force"),
            "sudo" | "doas" | "su" | "dd" | "shred" | "truncate" | "mkfs" | "fdisk" | "parted"
            | "wipefs" | "reboot" | "shutdown" | "poweroff" | "kill" | "pkill" | "killall" => true,
            b if b.starts_with("mkfs.") => true,
            "chmod" | "chown" | "chgrp" => self.has_flag('R', "--recursive"),
            "git" => match sub {
                Some("push") => w.iter().any(|a| {
                    a == "-f"
                        || a == "--force"
                        || a.starts_with("--force-with-lease")
                        || a.starts_with('+')
                }),
                Some("reset") => w.iter().any(|a| a == "--hard"),
                Some("clean") => w.iter().any(|a| a.starts_with('-') && a.contains('f')),
                Some("checkout") | Some("restore") => w.iter().any(|a| a == "." || a == "--"),
                Some("branch") => w.iter().any(|a| a == "-D"),
                Some("stash") => matches!(w.get(2).map(String::as_str), Some("drop" | "clear")),
                _ => false,
            },
            _ => false,
        }
    }
}
