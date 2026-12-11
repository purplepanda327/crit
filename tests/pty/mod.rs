use std::{
    io::{ErrorKind, Read},
    sync::mpsc,
    thread,
};

/// A terminal presents each DEC synchronized update at its closing marker.
/// Outside an update, controls such as Ghostty's color queries are immediate.
pub(super) fn frames(mut reader: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let send_prefix = |pending: &mut Vec<u8>, keep: usize| {
            if pending.len() == keep {
                return Ok(());
            }
            let tail = pending.split_off(pending.len() - keep);
            tx.send(std::mem::replace(pending, tail))
        };
        let mut bytes = [0; 8192];
        let mut pending = Vec::new();
        let mut in_frame = false;
        loop {
            let count = match reader.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            for &byte in &bytes[..count] {
                pending.push(byte);
                if in_frame && pending.ends_with(END) {
                    send_prefix(&mut pending, 0)?;
                    in_frame = false;
                } else if !in_frame && pending.ends_with(BEGIN) {
                    send_prefix(&mut pending, BEGIN.len())?;
                    in_frame = true;
                }
            }
            if !in_frame {
                // Only a possible opening marker can span the next read.
                let keep = (1..BEGIN.len())
                    .rev()
                    .find(|&len| pending.ends_with(&BEGIN[..len]))
                    .unwrap_or(0);
                send_prefix(&mut pending, keep)?;
            }
        }
        // A PTY can close mid-sequence or mid-frame. Deliver its final bytes.
        send_prefix(&mut pending, 0)
    });
    rx
}
