//! XDG base directories. ternwing never writes anywhere else (and never touches dotfiles).

use std::path::PathBuf;

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(fallback),
    }
    .join("ternwing")
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share")
}

pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache")
}

pub fn sessions_dir() -> PathBuf {
    data_dir().join("sessions")
}

pub fn checkpoints_dir() -> PathBuf {
    data_dir().join("checkpoints")
}

pub fn spill_dir() -> PathBuf {
    cache_dir().join("spill")
}
