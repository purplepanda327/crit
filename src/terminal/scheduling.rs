//! Apply scheduling hints once in the pane supervisor, before it forks the agent.
//! Descendants inherit them. The OS retains control of CPU time, cores and memory.
pub(super) fn background_nice(inherited: libc::c_int) -> libc::c_int {
    let adjustment = if cfg!(target_os = "macos") { 19 } else { 10 };
    (inherited.max(0) + adjustment).min(19)
}

pub(super) fn apply_agent_priority() {
    if std::env::var_os("CRIT_PANE_LOW_PRIORITY").is_none() {
        return;
    }
    // Keep agents below interactive siblings even when the window was already niced.
    let inherited = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    let nice = background_nice(inherited);
    if nice > inherited && unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) } != 0 {
        eprintln!(
            "crit: could not lower agent priority: {}",
            std::io::Error::last_os_error()
        );
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let policy = libc::sched_getscheduler(0);
        if policy >= 0 && policy & !libc::SCHED_RESET_ON_FORK == libc::SCHED_OTHER {
            let batch = libc::SCHED_BATCH | (policy & libc::SCHED_RESET_ON_FORK);
            libc::sched_setscheduler(0, batch, &libc::sched_param { sched_priority: 0 });
        }
        // A 1 ms wakeup tolerance lets the kernel coalesce background timers. Keep any
        // coarser setting that the caller already supplied.
        let zero = 0 as libc::c_ulong;
        let slack = libc::prctl(libc::PR_GET_TIMERSLACK, zero, zero, zero, zero);
        if (1..1_000_000).contains(&slack) {
            libc::prctl(
                libc::PR_SET_TIMERSLACK,
                1_000_000 as libc::c_ulong,
                zero,
                zero,
                zero,
            );
        }
    }
}
