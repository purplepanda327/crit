#[cfg(any(not(target_os = "linux"), test))]
use anyhow::Context;
use anyhow::Result;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
pub const OPEN_URL: &str = "xdg-open";
#[cfg(not(target_os = "linux"))]
pub const OPEN_URL: &str = "open";

#[cfg(target_os = "linux")]
pub fn running_executable() -> Result<PathBuf> {
    Ok(format!("/proc/{}/exe", std::process::id()).into())
}

#[cfg(not(target_os = "linux"))]
pub fn running_executable() -> Result<PathBuf> {
    installed_executable()
}

#[cfg(any(not(target_os = "linux"), test))]
fn installed_executable() -> Result<PathBuf> {
    std::env::current_exe().context("locating the Crit executable")
}

pub fn executable_argument() -> Result<String> {
    running_executable()?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("Crit executable path is not UTF-8"))
}

#[cfg(not(target_os = "linux"))]
pub fn verify_peer_user(stream: &std::os::unix::net::UnixStream) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut uid = 0;
    let mut gid = 0;
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } < 0 {
        return Err(std::io::Error::last_os_error()).context("identify integration socket peer");
    }
    anyhow::ensure!(
        uid == unsafe { libc::geteuid() },
        "foreign integration socket client"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn installed_path_can_relaunch_the_current_executable() {
        let status = std::process::Command::new(super::installed_executable().unwrap())
            .args(["--exact", "platform::tests::relaunch_fixture"])
            .env("CRIT_RELAUNCH_FIXTURE", "1")
            .output()
            .unwrap();
        assert_eq!(status.status.code(), Some(73));
    }

    #[test]
    fn relaunch_fixture() {
        if std::env::var_os("CRIT_RELAUNCH_FIXTURE").is_some() {
            std::process::exit(73);
        }
    }
}
