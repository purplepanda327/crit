//! Read only the lifecycle records needed to decide whether a managed local
//! thread was working. No prompt, command output or model text leaves this read.
use super::{is_uuid, open_index};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const WINDOW: u64 = 256 * 1024;

fn rollout(home: &Path, thread: &str) -> Option<File> {
    let db = open_index(home, &std::env::current_dir().ok()?).ok()??;
    let path: String = db
        .query_row(
            "SELECT rollout_path FROM threads WHERE id = ?1 AND archived = 0",
            [thread],
            |row| row.get(0),
        )
        .ok()?;
    let path = PathBuf::from(path).canonicalize().ok()?;
    if !path.starts_with(home.join("sessions").canonicalize().ok()?) || path.extension()? != "jsonl"
    {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let head = region(&file, 0, len.min(WINDOW))?;
    let newline = memchr::memchr(b'\n', &head)?;
    let header: Value = serde_json::from_slice(&head[..newline]).ok()?;
    if header["type"] != "session_meta" || header["payload"]["id"].as_str() != Some(thread) {
        return None;
    }
    Some(file)
}

/// Read under the native writer fence. Only a known unfinished or interrupted
/// turn can justify continuing work that the live pane identified as busy.
pub(crate) fn checkpoint_needs_continuation(thread: &str) -> bool {
    super::codex_home()
        .and_then(|home| rollout(&home, thread))
        .is_some_and(|file| continuable(&file))
}

fn continuable(file: &File) -> bool {
    matches!(
        stable_boundary(file),
        Some((Boundary::Open(_) | Boundary::Interrupted, _))
    )
}

fn stable_boundary(file: &File) -> Option<(Boundary, u64)> {
    let len = file.metadata().ok()?.len();
    let state = boundary(file, len)?;
    (file.metadata().ok()?.len() == len).then_some((state, len))
}

pub(super) fn active(home: &Path, thread: &str) -> Option<bool> {
    let file = rollout(home, thread)?;
    observe_activity(&file, || std::thread::sleep(Duration::from_millis(120)))
}

fn observe_activity(file: &File, observe: impl FnOnce()) -> Option<bool> {
    let (state, len) = stable_boundary(file)?;
    match state {
        Boundary::Completed | Boundary::Interrupted => Some(false),
        Boundary::Open(_) => {
            // A crash can leave a task_started record in an idle resumed thread.
            // Require new output explicitly attributed to a turn under the observed writer.
            observe();
            let (updated, after) = stable_boundary(file)?;
            if after <= len {
                return None;
            }
            match updated {
                Boundary::Completed | Boundary::Interrupted => Some(false),
                Boundary::Open(evidence) => (evidence >= len).then_some(true),
            }
        }
    }
}

fn region(file: &File, offset: u64, bytes: u64) -> Option<Vec<u8>> {
    let mut data = vec![0; bytes.try_into().ok()?];
    file.read_exact_at(&mut data, offset).ok()?;
    Some(data)
}

enum Boundary {
    Completed,
    Interrupted,
    Open(u64),
}

fn boundary(file: &File, len: u64) -> Option<Boundary> {
    let start = len.saturating_sub(WINDOW);
    let data = region(file, start, len - start)?;
    let complete = data.strip_suffix(b"\n")?;
    let mut end = len;
    let mut progress = None;
    for line in complete.rsplit(|&b| b == b'\n') {
        end -= line.len() as u64 + 1;
        // The window can begin in the middle of a record.
        if start != 0 && end == start {
            break;
        }
        let record: Value = serde_json::from_slice(line).ok()?;
        let payload = &record["payload"];
        let kind = match record["type"].as_str()? {
            "event_msg" => payload["type"].as_str()?,
            "turn_context" => "turn_context",
            "session_meta" | "compacted" => return None,
            _ => continue,
        };
        match kind {
            "task_complete" | "turn_complete" | "turn_aborted" | "task_started"
            | "turn_started" => {
                let id = payload["turn_id"].as_str().filter(|id| is_uuid(id))?;
                if payload["root_turn_id"]
                    .as_str()
                    .is_some_and(|root| root != id)
                {
                    return None;
                }
                if matches!(kind, "task_started" | "turn_started") {
                    if payload["root_turn_id"].as_str() != Some(id) {
                        return None; // Older starts cannot prove this was the root's work.
                    }
                    if let Some((turn, offset)) = progress {
                        return (turn == id).then_some(Boundary::Open(offset));
                    }
                    return Some(Boundary::Open(end));
                }
                if progress.is_some() {
                    return None;
                }
                return Some(
                    if kind == "turn_aborted"
                        && payload["reason"] == "interrupted"
                        && payload["error"].is_null()
                        && payload["root_turn_id"].as_str() == Some(id)
                    {
                        Boundary::Interrupted
                    } else {
                        Boundary::Completed
                    },
                );
            }
            "turn_context" | "exec_command_begin" | "patch_apply_begin" | "mcp_tool_call_begin" => {
                if progress.is_none() {
                    progress = Some((payload["turn_id"].as_str()?.to_owned(), end));
                }
            }
            "request_user_input"
            | "exec_approval_request"
            | "apply_patch_approval_request"
            | "request_permissions"
            | "elicitation_request"
            | "entered_review_mode"
            | "exited_review_mode"
            | "error"
            | "stream_error"
            | "session_configured"
            | "thread_rolled_back"
            | "shutdown_complete" => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    const TURN: &str = "01a2344b-ab39-7823-be7c-63d86de42a86";

    #[test]
    fn lifecycle_records_require_matching_root_and_attributed_progress() {
        let mut file = tempfile::tempfile().unwrap();
        let mut event = |name: &str, id: &str| {
            let offset = file.metadata().unwrap().len();
            writeln!(
                file,
                "{}",
                serde_json::json!({"type":"event_msg","payload":{"type":name,"turn_id":id,"root_turn_id":id,"reason":"interrupted"}})
            )
            .unwrap();
            (offset, boundary(&file, file.metadata().unwrap().len()))
        };
        assert!(matches!(
            event("task_started", TURN),
            (0, Some(Boundary::Open(0)))
        ));
        let (append, state) = event("exec_command_begin", TURN);
        assert!(matches!(state, Some(Boundary::Open(offset)) if offset == append));
        assert!(matches!(
            event("task_complete", TURN),
            (_, Some(Boundary::Completed))
        ));
        assert!(event("exec_command_begin", TURN).1.is_none());
        assert!(event("turn_aborted", "").1.is_none());
        assert!(matches!(
            event("turn_aborted", TURN),
            (_, Some(Boundary::Interrupted))
        ));
        assert!(event("request_user_input", TURN).1.is_none());
    }

    #[test]
    fn an_unfinished_saved_turn_is_not_evidence_of_a_running_turn() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("config.toml"), "sqlite_home = '.'").unwrap();
        let sessions = home.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let path = sessions.join("rollout.jsonl");
        let db = rusqlite::Connection::open(home.path().join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, archived INTEGER)",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, 0)",
            [TURN, path.to_str().unwrap()],
        )
        .unwrap();
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"session_meta","payload":{"id":TURN}})
        )
        .unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":TURN,"root_turn_id":TURN}})
        )
        .unwrap();
        assert_eq!(active(home.path(), TURN), None);
        let reader = rollout(home.path(), TURN).unwrap();
        assert_eq!(
            observe_activity(&reader, || {
                writeln!(file, "{}", serde_json::json!({"type":"event_msg","payload":{"type":"exec_command_begin","turn_id":TURN}})).unwrap()
            }),
            Some(true)
        );
        assert!(continuable(&reader));
        writeln!(file, "{}", serde_json::json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":TURN}})).unwrap();
        assert_eq!(active(home.path(), TURN), Some(false));
        assert!(!continuable(&reader));
        write!(file, "{{").unwrap(); // A writer has not finished appending this record.
        assert_eq!(active(home.path(), TURN), None);
        assert!(!continuable(&reader));
        assert_eq!(
            active(home.path(), "01a2344b-ab39-7823-be7c-63d86de42a87"),
            None
        );
    }

    #[test]
    fn a_fenced_checkpoint_can_continue_only_a_known_interruption_or_open_root_turn() {
        for (reason, expected) in [
            ("interrupted", true),
            ("replaced", false),
            ("review_ended", false),
            ("budget_limited", false),
            ("unknown", false),
        ] {
            let mut file = tempfile::tempfile().unwrap();
            writeln!(file, "{}", serde_json::json!({"type":"event_msg","payload":{"type":"turn_aborted","turn_id":TURN,"root_turn_id":TURN,"reason":reason}})).unwrap();
            assert_eq!(continuable(&file), expected, "{reason}");
        }
        for kind in [
            "request_permissions",
            "request_user_input",
            "error",
            "elicitation_request",
        ] {
            let mut file = tempfile::tempfile().unwrap();
            writeln!(file, "{}", serde_json::json!({"type":"event_msg","payload":{"type":"turn_started","turn_id":TURN,"root_turn_id":TURN}})).unwrap();
            writeln!(
                file,
                "{}",
                serde_json::json!({"type":"event_msg","payload":{"type":kind,"turn_id":TURN}})
            )
            .unwrap();
            assert!(!continuable(&file), "{kind}");
        }
    }
}
