//! Events the agent sends to whichever frontend is running (TUI or headless).

use tokio::sync::{mpsc, oneshot};

pub enum Answer {
    Yes,
    No,
    Always,
}

pub enum Event {
    /// Assistant text fragment.
    Text(String),
    /// Reasoning fragment length (content is not shown).
    Reasoning(usize),
    /// The assistant message finished streaming.
    StepDone,
    ToolStart {
        name: String,
        detail: String,
    },
    ToolEnd {
        name: String,
        detail: String,
        summary: String,
        preview: Vec<String>,
        is_error: bool,
    },
    Ask {
        tool: String,
        detail: String,
        reply: oneshot::Sender<Answer>,
    },
    /// Progress line from a sub-agent.
    Sub {
        label: String,
        line: String,
    },
    Usage {
        used: u64,
        window: u64,
    },
    Notice(String),
    Warn(String),
}

pub type Events = mpsc::UnboundedSender<Event>;
