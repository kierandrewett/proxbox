//! `exec` in the worker: runs one command in a box with `lxc-attach`.
//!
//! LXC applies the box's AppArmor profile, seccomp filter, cgroup and
//! capability limits to the command, as it does for `pct exec`. The command
//! never goes through a host shell: the argv goes to `lxc-attach` after
//! `--` as separate arguments. Its standard streams are the descriptors the
//! front passed, so output flows to the client without the worker copying it.
//!
//! Signals to `lxc-attach` do not reach the command: it keeps running in the
//! box when `lxc-attach` dies. So `lxc-attach` starts in a process group of
//! its own, which the command and its children inherit, and stopping an
//! exec signals that whole group.

use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::Duration;

use proxbox_api::types::{ExecRequest, TIMED_OUT_CODE};
use tokio::process::Command;
use tokio::sync::oneshot;

use super::boxfs::BoxUser;
use super::ipc::{ErrorKind, WorkerError, WorkerReply, err};

/// The only host program the worker starts.
const LXC_ATTACH: &str = "/usr/bin/lxc-attach";

/// Most bytes of argv the worker accepts, a little under the kernel's own
/// limit for one argument list.
const ARGV_LIMIT: usize = 1 << 20;

/// Time a cancelled or timed-out command gets after SIGTERM before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// Shell script for `cwd`: change to `$1`, then run the rest of the
/// arguments as the command.
const CD_THEN_EXEC: &str = r#"cd "$1" || exit 125; shift; exec "$@""#;

/// Checks an exec request before anything runs.
pub fn validate(request: &ExecRequest) -> Result<(), WorkerError> {
    let invalid = |m: &str| Err(err(ErrorKind::Invalid, m.to_owned()));
    if request.argv.is_empty() || request.argv[0].is_empty() {
        return invalid("give a command to run");
    }
    if request.argv.iter().any(|a| a.contains('\0')) {
        return invalid("arguments must not contain NUL bytes");
    }
    // `env` and `cwd` reach `lxc-attach` as arguments too, so they count.
    let size = request.argv.iter().map(|a| a.len() + 1).sum::<usize>()
        + request.env.iter().map(|(name, value)| name.len() + value.len() + 2).sum::<usize>()
        + request.cwd.as_ref().map_or(0, |cwd| cwd.len() + CD_THEN_EXEC.len() + 2);
    if size > ARGV_LIMIT {
        return invalid("the command line, environment and cwd together pass 1 MiB");
    }
    if let Some(user) = &request.user {
        let ok = !user.is_empty()
            && user.len() <= 32
            && user.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && !user.starts_with('-');
        if !ok {
            return invalid("user must be a user name or a numeric uid");
        }
    }
    if request.timeout_secs == Some(0) {
        return invalid("timeout must be at least 1 second");
    }
    if let Some(cwd) = &request.cwd
        && (!cwd.starts_with('/') || cwd.contains('\0') || cwd.len() > 4096)
    {
        return invalid("cwd must be an absolute path in the box");
    }
    if request.env.len() > 64 {
        return invalid("give at most 64 environment variables");
    }
    for (name, value) in &request.env {
        let name_ok = !name.is_empty()
            && name.len() <= 128
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !name_ok {
            return invalid("environment variable names are letters, digits and '_', not starting with a digit");
        }
        if value.contains('\0') || value.len() > 65_536 {
            return invalid("environment values must not contain NUL bytes or pass 64 KiB");
        }
    }
    if let Some(tty) = &request.tty {
        if tty.rows == 0 || tty.cols == 0 {
            return invalid("the terminal needs at least one row and one column");
        }
        let ok = !tty.term.is_empty()
            && tty.term.len() <= 64
            && tty.term.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
        if !ok {
            return invalid("TERM must be a terminal type such as xterm-256color");
        }
    }
    Ok(())
}

/// Runs the command and waits for it. `stdio` is stdin, stdout and stderr:
/// three pipes, or with `request.tty` the terminal three times. A message
/// on `cancel` stops it early.
pub async fn run(
    vmid: u32,
    user: &BoxUser,
    request: &ExecRequest,
    stdio: Vec<OwnedFd>,
    cancel: oneshot::Receiver<()>,
) -> Result<WorkerReply, WorkerError> {
    let [stdin, stdout, stderr]: [OwnedFd; 3] =
        stdio.try_into().map_err(|_| err(ErrorKind::Failed, "exec needs three descriptors".to_owned()))?;
    // Without a terminal LXC would set TERM=linux; say there is none.
    let term = request.tty.as_ref().map_or("dumb", |tty| tty.term.as_str());
    let mut command = Command::new(LXC_ATTACH);
    // --clear-env still applies the box's configured environment (the
    // image's ENV, including PATH); only the host's variables are dropped.
    command
        .arg("-n")
        .arg(vmid.to_string())
        .arg("--clear-env")
        .args(["--uid", &user.uid.to_string(), "--gid", &user.gid.to_string()])
        .args(["-v", &format!("HOME={}", user.home)])
        .args(["-v", &format!("USER={}", user.name)])
        .args(["-v", &format!("LOGNAME={}", user.name)])
        .args(["-v", &format!("TERM={term}")])
        .args(request.env.iter().flat_map(|(name, value)| ["-v".to_owned(), format!("{name}={value}")]))
        .arg("--");
    // lxc-attach has no option for the working directory, so a shell in
    // the box changes to it first. The directory and the command are
    // arguments to that shell, never part of its script.
    if let Some(cwd) = &request.cwd {
        command.args(["/bin/sh", "-c", CD_THEN_EXEC, "proxbox-cwd", cwd.as_str()]);
    }
    command
        .args(&request.argv)
        .env_clear()
        // lxc-attach starts the command in the box directory with the same
        // path as its own working directory.
        .current_dir("/")
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true);
    if request.tty.is_some() {
        // A session of its own with the terminal as its controlling
        // terminal: lxc-attach then opens a terminal in the box, copies
        // between the two, and gets SIGWINCH when the front resizes ours.
        // setsid also makes it a process group leader, as below.
        // SAFETY: setsid and ioctl are async-signal-safe and touch only
        // the new process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else {
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| err(ErrorKind::Failed, format!("cannot start lxc-attach: {e}")))?;
    // The command now holds the only other copies of the stream ends; drop
    // ours so the front sees end of file when the command exits.
    drop(command);
    let group = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()).unwrap_or(0);

    let timeout = async {
        match request.timeout_secs {
            Some(secs) => tokio::time::sleep(Duration::from_secs(secs)).await,
            None => std::future::pending().await,
        }
    };
    let stopped = tokio::select! {
        status = child.wait() => {
            let status = status.map_err(|e| err(ErrorKind::Failed, format!("cannot wait for lxc-attach: {e}")))?;
            // lxc-attach reports a command killed by a signal as 128 plus
            // the signal, like a shell.
            let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            return Ok(WorkerReply::Exited { code, timed_out: false, cancelled: false });
        }
        () = timeout => true,
        _ = cancel => false,
    };
    stop_group(group).await;
    let _ = child.wait().await;
    Ok(WorkerReply::Exited { code: TIMED_OUT_CODE, timed_out: stopped, cancelled: !stopped })
}

/// Sends SIGTERM to the exec's process group, gives it `KILL_GRACE`, then
/// sends SIGKILL to whatever is left. lxc-attach, the group leader, is not
/// reaped until this returns, so the group ID cannot be reused meanwhile.
async fn stop_group(group: libc::pid_t) {
    if group <= 1 {
        return;
    }
    // SAFETY: kill(2) on a process group this worker created.
    unsafe { libc::kill(-group, libc::SIGTERM) };
    let deadline = tokio::time::Instant::now() + KILL_GRACE;
    while tokio::time::Instant::now() < deadline && !exited_unreaped(group) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // SAFETY: as above; the leader is at most a zombie, so the ID is ours.
    unsafe { libc::kill(-group, libc::SIGKILL) };
}

/// True when child `pid` has exited, without reaping it.
fn exited_unreaped(pid: libc::pid_t) -> bool {
    // SAFETY: siginfo_t is plain data; waitid fills it in.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    // SAFETY: waitid with WNOWAIT only reports on our own child.
    let found = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &raw mut info, flags) };
    // SAFETY: si_pid is valid to read after a successful waitid.
    found == 0 && unsafe { info.si_pid() } != 0
}

#[cfg(test)]
mod tests {
    //! Ways exec validation could fail, written before these tests:
    //! 1. an empty argv or empty program name reaches lxc-attach;
    //! 2. a user value that looks like an option (`--foo`) reaches its argv;
    //! 3. a zero timeout kills every command at once;
    //! 4. a `TERM` with a space, `=` or control character reaches lxc-attach
    //!    as another variable, or empty;
    //! 5. a terminal with zero rows or columns is accepted, so full-screen
    //!    programs draw nothing.

    use super::*;
    use proxbox_api::types::Tty;

    fn request(argv: &[&str], user: Option<&str>, timeout_secs: Option<u64>) -> ExecRequest {
        ExecRequest {
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            user: user.map(str::to_owned),
            timeout_secs,
            ..ExecRequest::default()
        }
    }

    fn tty(rows: u16, cols: u16, term: &str) -> ExecRequest {
        ExecRequest { tty: Some(Tty { rows, cols, term: term.to_owned() }), ..request(&["sh"], None, None) }
    }

    #[test]
    fn validation() {
        assert!(validate(&request(&["true"], None, None)).is_ok());
        assert!(validate(&request(&[], None, None)).is_err());
        assert!(validate(&request(&[""], None, None)).is_err());
        assert!(validate(&request(&["sh"], Some("--uid=0"), None)).is_err());
        assert!(validate(&request(&["sh"], Some("node"), None)).is_ok());
        assert!(validate(&request(&["sh"], Some("1000"), None)).is_ok());
        assert!(validate(&request(&["sh"], None, Some(0))).is_err());
    }

    #[test]
    fn terminal_validation() {
        assert!(validate(&tty(40, 120, "xterm-256color")).is_ok());
        assert!(validate(&tty(24, 80, "screen.xterm-256color")).is_ok());
        assert!(validate(&tty(24, 80, "xterm 256")).is_err());
        assert!(validate(&tty(24, 80, "xterm\nPATH=/tmp")).is_err());
        assert!(validate(&tty(24, 80, "A=B")).is_err());
        assert!(validate(&tty(24, 80, "")).is_err());
        assert!(validate(&tty(0, 80, "xterm")).is_err());
        assert!(validate(&tty(24, 0, "xterm")).is_err());
    }
}
