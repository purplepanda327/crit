//! What one profile asks of a peer's window: to start a job there, or to move one of its jobs
//! here. A request waits in a spool file for the endpoint that holds the connection, crosses as
//! one status-session message, and waits in the receiver's spool for its window.

use super::{JobId, RequestId, printable, projects::ProjectKey};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// A request that has not reached a window by then is dropped, never carried out late.
pub(super) const REQUEST_TTL: Duration = Duration::from_secs(30);
/// How long an answer waits for the window that asked.
pub(super) const ANSWER_TTL: Duration = Duration::from_secs(600);
const MAX_TEXT: usize = 512;
const MAX_RESUME: usize = 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Start {
    pub request: RequestId,
    pub project: ProjectKey,
    /// A checkout of the project on the receiving device; its main checkout when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub program: String,
    /// The chat to reopen, as the receiving device names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Move {
    pub request: RequestId,
    pub job: JobId,
}

/// Show the job's terminal to a viewer on the device that asks, which is this large.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct View {
    /// Also names the stream that carries the terminal.
    pub request: RequestId,
    pub job: JobId,
    pub rows: u16,
    pub cols: u16,
    /// Space for a private frontend. Legacy hosts still receive the minimum shared grid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_size: Option<(u16, u16)>,
    /// The viewer will open the transport. The host must listen even if it also has a route.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub viewer_dials: bool,
}

/// End the exact live pane that issued this attachment's token.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Close {
    pub request: RequestId,
    pub job: JobId,
    pub view: RequestId,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Answer {
    pub request: RequestId,
    pub ok: bool,
    pub text: String,
}

impl Answer {
    pub fn new(request: RequestId, ok: bool, text: &str) -> Self {
        Self {
            request,
            ok,
            text: printable(text, MAX_TEXT),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Note {
    Start(Start),
    Move(Move),
    View(View),
    Close(Close),
    Result(Answer),
}

fn text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

impl Note {
    pub fn request(&self) -> &RequestId {
        match self {
            Self::Start(start) => &start.request,
            Self::Move(moved) => &moved.request,
            Self::View(view) => &view.request,
            Self::Close(close) => &close.request,
            Self::Result(answer) => &answer.request,
        }
    }

    /// A peer's note reaches a command line and a dialog.
    pub fn valid(&self) -> bool {
        match self {
            Self::Start(start) => {
                start
                    .path
                    .as_deref()
                    .is_none_or(|path| path.starts_with('/') && text(path, MAX_TEXT))
                    && (1..=32).contains(&start.program.len())
                    && start.program.bytes().all(|byte| byte.is_ascii_lowercase())
                    && start
                        .resume
                        .as_deref()
                        .is_none_or(|resume| !resume.is_empty() && text(resume, MAX_RESUME))
            }
            Self::Move(_) | Self::Close(_) => true,
            Self::View(view) => {
                super::stream::valid_size(view.rows, view.cols)
                    && view
                        .native_size
                        .is_none_or(|(r, c)| super::stream::valid_size(r, c))
            }
            Self::Result(answer) => text(&answer.text, MAX_TEXT),
        }
    }

    pub fn ttl(&self) -> Duration {
        match self {
            Self::Result(_) => ANSWER_TTL,
            _ => REQUEST_TTL,
        }
    }
}
