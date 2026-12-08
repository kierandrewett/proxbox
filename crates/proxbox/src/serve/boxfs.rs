//! Files inside a running box, opened from the host without running
//! anything in the box.
//!
//! The worker is host root. Opening box paths as host root would let a box
//! user reach host-owned files that the box can see but not touch, such as
//! `/proc/kcore` or writable files under the box's `/proc` and `/sys`. So
//! every file operation runs on a new thread that first takes the host IDs
//! the box's own user maps to, with no capabilities. Linux keeps credentials
//! per thread when they are changed with the raw system calls; the glibc
//! wrappers would change every thread of the worker, so this module calls
//! the kernel directly. The thread ends when the operation ends.
//!
//! Paths resolve with `openat2` and `RESOLVE_IN_ROOT` from the box's root
//! directory, so `..` and symlinks cannot leave the box, and with
//! `RESOLVE_NO_MAGICLINKS`, so `/proc/*/root` style links cannot either.

use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use anyhow::{Context, bail};

use super::ipc::{ErrorKind, WorkerError, err};
use crate::digest;

/// Largest `/etc/passwd` the worker reads.
const PASSWD_LIMIT: u64 = 4 << 20;

/// One line of `/proc/PID/uid_map` or `gid_map`: IDs `inside..inside+count`
/// in the box are `outside..outside+count` on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IdRange {
    inside: u32,
    outside: u32,
    count: u32,
}

/// The root directory of one running box and its ID maps.
pub struct BoxRoot {
    root: OwnedFd,
    uids: Vec<IdRange>,
    gids: Vec<IdRange>,
}

/// A user inside the box, as `/etc/passwd` in the box describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

/// What a finished transfer reports.
#[derive(Debug, Clone)]
pub struct Transferred {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub mode: u32,
}

impl BoxRoot {
    /// Opens the root of container `vmid` through the PID of its init.
    /// Checks after opening that the PID still belongs to that container,
    /// so a PID reused by a host process is never mistaken for the box.
    pub fn open(vmid: u32, pid: u32) -> Result<Self, WorkerError> {
        let proc = format!("/proc/{pid}");
        let root = open_path(&format!("{proc}/root"), libc::O_PATH | libc::O_DIRECTORY)
            .map_err(|e| err(ErrorKind::Failed, format!("cannot open the root of box {vmid}: {e}")))?;
        let cgroup = std::fs::read_to_string(format!("{proc}/cgroup")).unwrap_or_default();
        if !in_container_cgroup(&cgroup, vmid) {
            return Err(err(ErrorKind::Failed, format!("PID {pid} is not the init of box {vmid}; try again")));
        }
        let read_map = |name: &str| -> Result<Vec<IdRange>, WorkerError> {
            let text = std::fs::read_to_string(format!("{proc}/{name}"))
                .map_err(|e| err(ErrorKind::Failed, format!("cannot read {proc}/{name}: {e}")))?;
            Ok(parse_id_map(&text))
        };
        Ok(Self { root, uids: read_map("uid_map")?, gids: read_map("gid_map")? })
    }

    /// Runs `f` on a new thread holding the host IDs of box user
    /// `uid`/`gid`, with no capabilities.
    async fn run_as<T, F>(&self, uid: u32, gid: u32, f: F) -> Result<T, WorkerError>
    where
        T: Send + 'static,
        F: FnOnce(RawFd) -> Result<T, WorkerError> + Send + 'static,
    {
        let host_uid = map_id(&self.uids, uid)
            .ok_or_else(|| err(ErrorKind::Invalid, format!("uid {uid} is not mapped in this box")))?;
        let host_gid = map_id(&self.gids, gid)
            .ok_or_else(|| err(ErrorKind::Invalid, format!("gid {gid} is not mapped in this box")))?;
        // The thread gets its own copy of the root descriptor, so the
        // operation outlives nothing it borrows.
        let root = self.root.try_clone().map_err(|e| err(ErrorKind::Failed, format!("cannot copy root: {e}")))?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("proxbox-boxfs".into())
            .spawn(move || {
                let result = match become_box_user(host_uid, host_gid) {
                    Ok(()) => f(root.as_raw_fd()),
                    Err(e) => Err(err(ErrorKind::Failed, format!("cannot take the box user's IDs: {e:#}"))),
                };
                let _ = tx.send(result);
            })
            .map_err(|e| err(ErrorKind::Failed, format!("cannot start a file thread: {e}")))?;
        rx.await.unwrap_or_else(|_| Err(err(ErrorKind::Failed, "the file thread stopped".to_owned())))
    }

    /// Finds `user` (a name or a numeric uid) in the box's `/etc/passwd`.
    /// `None` is root. A numeric uid without an entry is allowed, with the
    /// same gid and home `/`, as `lxc-attach --uid` allows.
    pub async fn user(&self, user: Option<&str>) -> Result<BoxUser, WorkerError> {
        let wanted = user.unwrap_or("root").to_owned();
        let passwd = self
            .run_as(0, 0, |root| {
                let file = open_in(root, "/etc/passwd", libc::O_RDONLY).ok();
                let mut text = String::new();
                if let Some(file) = file {
                    let _ = File::from(file).take(PASSWD_LIMIT).read_to_string(&mut text);
                }
                Ok(text)
            })
            .await?;
        find_user(&passwd, &wanted)
            .ok_or_else(|| err(ErrorKind::Invalid, format!("no user {wanted} in the box's /etc/passwd")))
    }

    /// Writes the bytes from `data` to `path` as box root. The file appears
    /// under its final name only when the size and SHA-256 match.
    pub async fn push(
        &self,
        path: String,
        name: String,
        mode: u32,
        size: u64,
        sha256: String,
        data: UnixStream,
    ) -> Result<Transferred, WorkerError> {
        self.run_as(0, 0, move |root| push_in(root, &path, &name, mode, size, &sha256, data)).await
    }

    /// Reads the regular file `path` as box root into `data`.
    pub async fn pull(&self, path: String, data: UnixStream) -> Result<Transferred, WorkerError> {
        self.run_as(0, 0, move |root| pull_in(root, &path, data)).await
    }
}

fn push_in(
    root: RawFd,
    path: &str,
    name: &str,
    mode: u32,
    size: u64,
    sha256: &str,
    mut data: UnixStream,
) -> Result<Transferred, WorkerError> {
    let invalid = |m: String| err(ErrorKind::Invalid, m);
    check_box_path(path)?;
    // An existing directory takes the file under the client's file name;
    // anything else names the file itself.
    let (dir, file_name, shown) = match open_in(root, path, libc::O_PATH | libc::O_DIRECTORY) {
        Ok(dir) => (dir, name.to_owned(), format!("{}/{name}", path.trim_end_matches('/'))),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
            let (parent, base) = split_path(path).ok_or_else(|| invalid(format!("{path} names no file")))?;
            let dir = open_in(root, parent, libc::O_PATH | libc::O_DIRECTORY)
                .map_err(|e| fs_error(&format!("directory {parent}"), &e))?;
            (dir, base.to_owned(), path.to_owned())
        }
        Err(e) => return Err(fs_error(path, &e)),
    };
    check_file_name(&file_name)?;
    let dir = dir.as_raw_fd();
    let temp = format!(".proxbox-{}", digest::random_hex(8));
    let temp_c = CString::new(temp.clone()).expect("hex has no NUL");
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: plain system call on a descriptor we own and a C string.
    let fd = unsafe { libc::openat(dir, temp_c.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(fs_error(&shown, &std::io::Error::last_os_error()));
    }
    // SAFETY: openat just returned this descriptor to us.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let remove_temp = || {
        // SAFETY: plain system call on a descriptor we own and a C string.
        unsafe { libc::unlinkat(dir, temp_c.as_ptr(), 0) };
    };

    // Read at most one byte past the declared size: enough to see that the
    // client sent too much, without letting it fill the box's disk.
    let copied = digest::copy_sha256(&mut (&mut data).take(size.saturating_add(1)), &mut file);
    let (written, received_sha) = match copied {
        Ok(done) => done,
        Err(e) => {
            remove_temp();
            return Err(err(ErrorKind::Failed, format!("writing {shown} failed: {e}")));
        }
    };
    if written != size || received_sha != sha256 {
        remove_temp();
        return Err(err(
            ErrorKind::Failed,
            format!(
                "{shown}: received {written} bytes with SHA-256 {received_sha}, expected {size} bytes with {sha256}"
            ),
        ));
    }
    let mode = mode & 0o777;
    let finished =
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode)).and_then(|()| file.sync_all());
    if let Err(e) = finished {
        remove_temp();
        return Err(fs_error(&shown, &e));
    }
    let final_c = CString::new(file_name).map_err(|_| invalid("file name contains NUL".into()))?;
    // SAFETY: plain system call on descriptors and C strings we own.
    if unsafe { libc::renameat(dir, temp_c.as_ptr(), dir, final_c.as_ptr()) } < 0 {
        let e = std::io::Error::last_os_error();
        remove_temp();
        return Err(fs_error(&shown, &e));
    }
    Ok(Transferred { path: shown, size: written, sha256: received_sha, mode })
}

fn pull_in(root: RawFd, path: &str, mut data: UnixStream) -> Result<Transferred, WorkerError> {
    check_box_path(path)?;
    // O_NONBLOCK keeps a FIFO from blocking the open; it is refused below.
    let fd = open_in(root, path, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY).map_err(|e| fs_error(path, &e))?;
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(|e| fs_error(path, &e))?;
    if !meta.file_type().is_file() {
        return Err(err(ErrorKind::Invalid, format!("{path} is not a regular file")));
    }
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777;
    let (size, sha256) = digest::copy_sha256(&mut file, &mut data)
        .map_err(|e| err(ErrorKind::Failed, format!("reading {path} failed: {e}")))?;
    Ok(Transferred { path: path.to_owned(), size, sha256, mode })
}

/// Gives the calling thread, and only it, the host IDs `uid`/`gid`. All
/// capabilities go with root, as the kernel clears them when every uid of
/// the thread becomes non-zero.
fn become_box_user(uid: u32, gid: u32) -> anyhow::Result<()> {
    if uid == 0 || gid == 0 {
        bail!("box IDs must not map to host root");
    }
    let groups = [gid];
    // SAFETY: raw system calls that change the credentials of this thread
    // only; the arguments are plain integers and a valid array.
    unsafe {
        if libc::syscall(libc::SYS_setgroups, 1, groups.as_ptr()) != 0
            || libc::syscall(libc::SYS_setresgid, gid, gid, gid) != 0
            || libc::syscall(libc::SYS_setresuid, uid, uid, uid) != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    let status = std::fs::read_to_string("/proc/thread-self/status").context("cannot read the thread status")?;
    let cap_eff = status.lines().find_map(|l| l.strip_prefix("CapEff:")).map(str::trim);
    if cap_eff.and_then(|c| u64::from_str_radix(c, 16).ok()) != Some(0) {
        bail!("the file thread still holds capabilities ({cap_eff:?})");
    }
    Ok(())
}

/// Opens `path` relative to the box root without leaving it.
fn open_in(root: RawFd, path: &str, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    let c_path = CString::new(path).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: open_how is a plain struct of integers; zero is a valid value
    // for every field.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: openat2 reads `how` and the path, both valid for the call.
    let fd =
        unsafe { libc::syscall(libc::SYS_openat2, root, c_path.as_ptr(), &raw const how, size_of::<libc::open_how>()) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat2 just returned this descriptor to us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Opens a host path (as the worker, not as a box user).
fn open_path(path: &str, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    let c_path = CString::new(path).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: plain system call with a valid C string.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: open just returned this descriptor to us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fs_error(what: &str, e: &std::io::Error) -> WorkerError {
    let kind = match e.raw_os_error() {
        Some(libc::ENOENT) => ErrorKind::NotFound,
        Some(libc::EACCES | libc::EPERM | libc::EISDIR | libc::ENOTDIR | libc::ELOOP | libc::EXDEV) => {
            ErrorKind::Invalid
        }
        _ => ErrorKind::Failed,
    };
    err(kind, format!("{what}: {e}"))
}

/// Box paths must be absolute, without NUL and of a sane length.
pub fn check_box_path(path: &str) -> Result<(), WorkerError> {
    if !path.starts_with('/') || path.contains('\0') || path.len() > 4096 {
        return Err(err(ErrorKind::Invalid, format!("{path:?} must be an absolute path in the box")));
    }
    Ok(())
}

fn check_file_name(name: &str) -> Result<(), WorkerError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') || name.len() > 255 {
        return Err(err(ErrorKind::Invalid, format!("{name:?} is not a file name")));
    }
    Ok(())
}

/// Splits `/a/b/c` into `/a/b` and `c`. `None` for paths that name no file.
fn split_path(path: &str) -> Option<(&str, &str)> {
    if path.ends_with('/') {
        return None;
    }
    let (parent, base) = path.rsplit_once('/')?;
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    Some((if parent.is_empty() { "/" } else { parent }, base))
}

fn parse_id_map(text: &str) -> Vec<IdRange> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse::<u32>);
            match (fields.next(), fields.next(), fields.next()) {
                (Some(Ok(inside)), Some(Ok(outside)), Some(Ok(count))) => Some(IdRange { inside, outside, count }),
                _ => None,
            }
        })
        .collect()
}

fn map_id(ranges: &[IdRange], id: u32) -> Option<u32> {
    ranges.iter().find_map(|r| {
        let offset = id.checked_sub(r.inside)?;
        (offset < r.count).then(|| r.outside.checked_add(offset)).flatten()
    })
}

/// True when a `/proc/PID/cgroup` file places the process in container
/// `vmid`, as LXC on Proxmox VE names it (`/lxc/VMID` and below).
fn in_container_cgroup(cgroup: &str, vmid: u32) -> bool {
    let wanted = format!("/lxc/{vmid}");
    cgroup.lines().any(|line| {
        let path = line.splitn(3, ':').nth(2).unwrap_or_default();
        path == wanted || path.starts_with(&format!("{wanted}/"))
    })
}

fn find_user(passwd: &str, wanted: &str) -> Option<BoxUser> {
    let numeric = wanted.parse::<u32>().ok();
    let entry = passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        let [name, _, uid, gid, _, home, ..] = fields.as_slice() else { return None };
        let (uid, gid) = (uid.parse::<u32>().ok()?, gid.parse::<u32>().ok()?);
        let hit = match numeric {
            Some(n) => uid == n,
            None => *name == wanted,
        };
        hit.then(|| BoxUser { name: (*name).to_owned(), uid, gid, home: (*home).to_owned() })
    });
    match (entry, numeric) {
        (Some(user), _) => Some(user),
        (None, Some(uid)) => Some(BoxUser { name: uid.to_string(), uid, gid: uid, home: "/".into() }),
        (None, None) if wanted == "root" => Some(BoxUser { name: "root".into(), uid: 0, gid: 0, home: "/root".into() }),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    //! Ways the path and ID handling could fail, written before these tests:
    //! 1. a uid outside every map range maps anyway, or an edge of a range is
    //!    off by one, so a file thread runs as the wrong host user;
    //! 2. a cgroup path of another container whose VMID starts with the same
    //!    digits (100 and 1000) passes the PID check;
    //! 3. a trailing slash, `.` or `..` becomes a file name;
    //! 4. a user name that is a prefix of another matches it, or a numeric
    //!    user without a passwd entry is refused.

    use super::*;

    #[test]
    fn id_maps() {
        let map = parse_id_map("         0     100000      65536\n");
        assert_eq!(map_id(&map, 0), Some(100_000));
        assert_eq!(map_id(&map, 65_535), Some(165_535));
        assert_eq!(map_id(&map, 65_536), None);
        let split = parse_id_map("0 100000 1000\n1000 1000 1\n1001 101001 64535\n");
        assert_eq!(map_id(&split, 999), Some(100_999));
        assert_eq!(map_id(&split, 1000), Some(1000));
        assert_eq!(map_id(&split, 1001), Some(101_001));
    }

    #[test]
    fn cgroup_check() {
        assert!(in_container_cgroup("0::/lxc/100/ns/init.scope\n", 100));
        assert!(in_container_cgroup("0::/lxc/100\n", 100));
        assert!(!in_container_cgroup("0::/lxc/1000/ns\n", 100));
        assert!(!in_container_cgroup("0::/system.slice/pveproxy.service\n", 100));
        assert!(!in_container_cgroup("0::/user.slice/lxc/100\n", 100));
    }

    #[test]
    fn paths() {
        assert_eq!(split_path("/root/a.txt"), Some(("/root", "a.txt")));
        assert_eq!(split_path("/a.txt"), Some(("/", "a.txt")));
        assert_eq!(split_path("/root/"), None);
        assert_eq!(split_path("/root/.."), None);
        assert_eq!(split_path("/root/."), None);
        assert!(check_box_path("relative/path").is_err());
        assert!(check_box_path("/ok/path").is_ok());
        assert!(check_file_name("..").is_err());
        assert!(check_file_name("a/b").is_err());
    }

    #[test]
    fn users() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\nnodeadmin:x:1001:1001::/home/nodeadmin:/bin/sh\n\
                      node:x:1000:1000::/home/node:/bin/sh\n";
        assert_eq!(find_user(passwd, "node").map(|u| u.uid), Some(1000));
        assert_eq!(find_user(passwd, "1001").map(|u| u.home), Some("/home/nodeadmin".into()));
        assert_eq!(find_user(passwd, "2000").map(|u| (u.uid, u.gid)), Some((2000, 2000)));
        assert_eq!(find_user("", "root").map(|u| u.uid), Some(0));
        assert!(find_user(passwd, "nobody-here").is_none());
    }
}
