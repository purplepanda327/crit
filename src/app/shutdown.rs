use crate::event::Event;
use mio::{Events, Interest, Poll, Token, unix::SourceFd};
use signal_hook::iterator::{Handle, backend::SignalDelivery, exfiltrator::SignalOnly};
use std::{
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    sync::mpsc::SyncSender,
    thread,
};

/// Darwin reports a closed PTY as EOF. The keyboard reader waits for complete input events,
/// so observe the terminal independently, without consuming bytes or relying on SIGHUP.
pub(super) fn watch(tty: RawFd, tx: SyncSender<Event>) -> io::Result<Handle> {
    const SIGNAL: Token = Token(0);
    const TERMINAL: Token = Token(1);
    let (read, write) = UnixStream::pair()?;
    let mut signals = SignalDelivery::with_pipe(
        read,
        write,
        SignalOnly,
        [libc::SIGHUP, libc::SIGINT, libc::SIGTERM],
    )?;
    let handle = signals.handle();
    let mut poll = Poll::new()?;
    poll.registry().register(
        &mut SourceFd(&signals.get_read().as_raw_fd()),
        SIGNAL,
        Interest::READABLE,
    )?;
    poll.registry()
        .register(&mut SourceFd(&tty), TERMINAL, Interest::READABLE)?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut events = Events::with_capacity(2);
            loop {
                match poll.poll(&mut events, None) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                    Ok(()) => {}
                }
                if signals.handle().is_closed() {
                    return;
                }
                if events.iter().any(|event| event.token() == SIGNAL)
                    && let Some(signal) = signals.pending().max_by_key(|s| *s == libc::SIGTERM)
                {
                    let _ = tx.send(Event::from_shutdown_signal(signal));
                    return;
                }
                if events.iter().any(|event| {
                    event.token() == TERMINAL && (event.is_read_closed() || event.is_error())
                }) {
                    break;
                }
            }
            let _ = tx.send(Event::Shutdown);
        })?;
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::{Read, Write},
        os::fd::FromRawFd,
        ptr,
        sync::mpsc,
        time::Duration,
    };

    #[test]
    fn closing_terminal_delivers_shutdown_without_a_signal() {
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            0
        );
        let mut master = unsafe { File::from_raw_fd(master) };
        let mut slave = unsafe { File::from_raw_fd(slave) };
        let (tx, rx) = mpsc::sync_channel(1);
        let _handle = watch(slave.as_raw_fd(), tx).unwrap();
        master.write_all(b"hello\n").unwrap();
        let mut line = [0; 6];
        slave.read_exact(&mut line).unwrap();
        assert_eq!(&line, b"hello\n");
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(master);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(Event::Shutdown)
        ));
    }
}
