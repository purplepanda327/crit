//! Identify a Codex TUI only in the foreground job which emitted its thread title.
use crate::intent::Agent;
use std::ffi::{OsStr, OsString};
use std::mem::{MaybeUninit, size_of, size_of_val};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr;

/// Darwin supplies argv and the environment in the same buffer. Parse exactly
/// argc terminated arguments after the padded executable path and ignore the rest.
fn argv(bytes: &[u8]) -> Option<Vec<&str>> {
    let (count, bytes) = bytes.split_at_checked(size_of::<libc::c_int>())?;
    let argc = usize::try_from(libc::c_int::from_ne_bytes(count.try_into().ok()?)).ok()?;
    let (_, tail) = bytes.split_at_checked(memchr::memchr(0, bytes)? + 1)?;
    let args = &tail[tail.iter().position(|&b| b != 0)?..];
    if argc == 0 || argc > args.len() {
        return None;
    }
    let mut fields = args.split_inclusive(|&b| b == 0);
    (0..argc)
        .map(|_| std::str::from_utf8(fields.next()?.strip_suffix(&[0])?).ok())
        .collect()
}

fn process_args(pid: libc::pid_t, buf: &mut Vec<u8>) -> Option<Vec<&str>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len = 0;
    let read = |mib: &mut [i32; 3], out: *mut libc::c_void, len: &mut usize| unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, out, len, ptr::null_mut(), 0)
    };
    if read(&mut mib, ptr::null_mut(), &mut len) != 0 {
        return None;
    }
    buf.resize(len, 0);
    if read(&mut mib, buf.as_mut_ptr().cast(), &mut len) != 0 {
        return None;
    }
    argv(buf.get(..len)?)
}

pub(crate) fn process_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let size = size_of_val(&info) as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    let path = unsafe { info.assume_init() }.pvi_cdir.vip_path;
    let bytes = path
        .as_flattened()
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let path = PathBuf::from(OsString::from_vec(bytes));
    path.is_absolute().then_some(path)
}

fn members(group: libc::pid_t) -> Option<Vec<libc::pid_t>> {
    // proc_listpgrppids returns a PID count. A full buffer may have omitted
    // another Codex process, so grow and retry before attributing the title.
    let mut pids = vec![0; 8];
    loop {
        let bytes = libc::c_int::try_from(size_of_val(pids.as_slice())).ok()?;
        let n = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), bytes) };
        if n <= 0 {
            return None;
        }
        if (n as usize) < pids.len() {
            pids.truncate(n as usize);
            return Some(pids);
        }
        pids.resize(pids.len().checked_mul(2)?, 0);
    }
}

fn parent_pid(pid: libc::pid_t) -> Option<libc::pid_t> {
    let mut info = MaybeUninit::<libc::proc_bsdshortinfo>::uninit();
    let size = size_of_val(&info) as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    (n == size).then(|| unsafe { info.assume_init() }.pbsi_ppid as libc::pid_t)
}

pub(crate) fn foreground_codex(group: libc::pid_t) -> Option<(u32, PathBuf)> {
    let mut buf = Vec::new();
    let mut launcher = None;
    let mut client = None;
    for pid in members(group)? {
        let Some(args) = process_args(pid, &mut buf) else {
            continue;
        };
        let Some((program, options)) = super::cli_program(&args) else {
            continue;
        };
        if !matches!(program, "codex" | "codex.exe") {
            continue;
        }
        if super::chat_ui(Agent::Codex, options).is_none() {
            if pid == group {
                return None;
            }
            continue;
        }
        let slot = if matches!(
            Path::new(args[0]).file_name().and_then(OsStr::to_str),
            Some("sh" | "bash")
        ) {
            &mut launcher
        } else {
            &mut client
        };
        if slot.replace(pid).is_some() {
            return None;
        }
    }
    // A shell frontend may wait for its native child. Two independent Codex
    // commands in a pipeline can share a terminal, so their title is ambiguous.
    if let (Some(wrapper), Some(pid)) = (launcher, client)
        && parent_pid(pid)? != wrapper
    {
        return None;
    }
    let pid = client.or(launcher)?;
    let cwd = process_cwd(pid)?;
    (unsafe { libc::getpgid(pid) } == group).then_some((pid as u32, cwd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_stop_before_environment_and_preserve_empty_values() {
        let mut bytes = 3_i32.to_ne_bytes().to_vec();
        bytes.extend_from_slice(b"/opt/codex\0\0\0codex\0\0resume\0OPTION=ignored\0");
        assert_eq!(argv(&bytes).unwrap(), ["codex", "", "resume"]);
        assert!(argv(&bytes[..bytes.len() - 17]).is_none());
    }
}
