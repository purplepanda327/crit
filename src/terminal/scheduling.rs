//! Apply scheduling hints once in the pane supervisor, before it forks the agent.
//! Descendants inherit them. The OS retains control of CPU time, cores and memory.
pub(super) fn background_nice(inherited: libc::c_int) -> libc::c_int {
    let adjustment = if cfg!(target_os = "macos") { 19 } else { 10 };
    (inherited.max(0) + adjustment).min(19)
}

// musl's POSIX scheduler wrappers return ENOSYS. The Linux syscalls apply to
// the individual thread whose policy the pane supervisor wants to change.
#[cfg(target_os = "linux")]
pub(super) fn scheduler_policy(tid: libc::pid_t) -> libc::c_int {
    unsafe { libc::syscall(libc::SYS_sched_getscheduler, tid) as libc::c_int }
}

#[cfg(target_os = "linux")]
pub(super) fn set_scheduler_policy(policy: libc::c_int) {
    unsafe {
        let parameters: libc::sched_param = std::mem::zeroed();
        libc::syscall(libc::SYS_sched_setscheduler, 0, policy, &parameters);
    }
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
        let policy = scheduler_policy(0);
        if policy >= 0 && policy & !libc::SCHED_RESET_ON_FORK == libc::SCHED_OTHER {
            let batch = libc::SCHED_BATCH | (policy & libc::SCHED_RESET_ON_FORK);
            set_scheduler_policy(batch);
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
