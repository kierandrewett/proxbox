//! Files inside a running box.
//!
//! The worker is host root. File work for a box runs in a short-lived child
//! process, `proxbox __boxfs`, that joins the box's user and mount
//! namespaces before it touches a path. In there `/` is the box's root
//! directory and the process is root of the box (or the box user the caller
//! named), with capabilities that count only in the box's user namespace.
//! So it can open what that user can open in the box, as `exec` can, and
//! nothing more: host-owned files the box can see, such as `/proc/kcore`,
//! belong to IDs the box does not map, and no capability in the box's
//! namespace overrides their permissions.
//!
//! Joining a user namespace needs a single-threaded process, which the
//! worker is not; a new process also keeps the worker's own credentials
//! untouched. The child gets the namespaces and the data socket as
//! descriptors 3, 4 and 5, runs one `Op`, and prints its result as one JSON
//! line.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Stdio;

use proxbox_api::types::{Archive, PullRequest, PushPart, PushRequest};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ipc::{ErrorKind, WorkerError, err};
use crate::digest;

/// First argument that makes `proxbox` run as the file helper.
pub const HELPER_ARG: &str = "__boxfs";

/// Descriptors the helper finds: the box's user and mount namespaces and
/// the data socket (absent for `Op::User`).
const USER_NS_FD: RawFd = 3;
const MNT_NS_FD: RawFd = 4;
const DATA_FD: RawFd = 5;

/// Largest `/etc/passwd` the helper reads.
const PASSWD_LIMIT: u64 = 4 << 20;

/// A user inside the box, as `/etc/passwd` in the box describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

/// What a finished transfer reports. `size` and `sha256` cover the bytes
/// that moved; `file_size` is the whole file when that differs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transferred {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub mode: u32,
    #[serde(default)]
    pub file_size: Option<u64>,
}

/// One operation of the helper.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    /// Finds a user in the box's `/etc/passwd`.
    User { user: Option<String> },
    /// Writes what arrives on the data socket.
    Push(PushRequest),
    /// Reads into the data socket.
    Pull(PullRequest),
}

/// The namespaces of one running box, held open for helper processes.
pub struct BoxNs {
    user: OwnedFd,
    mnt: OwnedFd,
}

impl BoxNs {
    /// Opens the namespaces of container `vmid` through the PID of its init.
    /// Checks after opening that the PID still belongs to that container,
    /// so a PID reused by a host process is never mistaken for the box.
    pub fn open(vmid: u32, pid: u32) -> Result<Self, WorkerError> {
        let proc = format!("/proc/{pid}");
        let open = |name: &str| -> Result<OwnedFd, WorkerError> {
            File::open(format!("{proc}/ns/{name}"))
                .map(OwnedFd::from)
                .map_err(|e| err(ErrorKind::Failed, format!("cannot open the {name} namespace of box {vmid}: {e}")))
        };
        let user = open("user")?;
        let mnt = open("mnt")?;
        let cgroup = fs::read_to_string(format!("{proc}/cgroup")).unwrap_or_default();
        if !in_container_cgroup(&cgroup, vmid) {
            return Err(err(ErrorKind::Failed, format!("PID {pid} is not the init of box {vmid}; try again")));
        }
        // Boxes are unprivileged, so their user namespace is never the
        // host's. Joining the host's would leave the helper host root.
        let ours = fs::metadata("/proc/self/ns/user").map_err(|e| err(ErrorKind::Failed, e.to_string()))?;
        let theirs = File::from(user.try_clone().map_err(|e| err(ErrorKind::Failed, e.to_string()))?)
            .metadata()
            .map_err(|e| err(ErrorKind::Failed, e.to_string()))?;
        if (ours.dev(), ours.ino()) == (theirs.dev(), theirs.ino()) {
            return Err(err(ErrorKind::Failed, format!("box {vmid} shares the host's user namespace")));
        }
        Ok(Self { user, mnt })
    }

    /// Finds `user` (a name or a numeric uid) in the box. `None` is root.
    pub async fn user(&self, user: Option<&str>) -> Result<BoxUser, WorkerError> {
        self.run(&Op::User { user: user.map(str::to_owned) }, None).await
    }

    pub async fn push(&self, request: PushRequest, data: UnixStream) -> Result<Transferred, WorkerError> {
        self.run(&Op::Push(request), Some(data)).await
    }

    pub async fn pull(&self, request: PullRequest, data: UnixStream) -> Result<Transferred, WorkerError> {
        self.run(&Op::Pull(request), Some(data)).await
    }

    async fn run<T: DeserializeOwned>(&self, op: &Op, data: Option<UnixStream>) -> Result<T, WorkerError> {
        let failed = |what: &str, e: &dyn std::fmt::Display| err(ErrorKind::Failed, format!("{what}: {e}"));
        let arg = serde_json::to_string(op).map_err(|e| failed("cannot encode the file request", &e))?;
        let fds = [self.user.as_raw_fd(), self.mnt.as_raw_fd(), data.as_ref().map_or(-1, AsRawFd::as_raw_fd)];
        // /proc/self/exe is this binary even after a package upgrade
        // replaced the file on disk.
        let mut command = tokio::process::Command::new("/proc/self/exe");
        command
            .arg(HELPER_ARG)
            .arg(arg)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // SAFETY: place_fds makes only async-signal-safe system calls.
        unsafe {
            command.pre_exec(move || place_fds(&fds));
        }
        let child = command.spawn().map_err(|e| failed("cannot start the file helper", &e))?;
        // The helper holds its own copy now; ours must go, or the front
        // would never see the end of a pull.
        drop(data);
        let out = child.wait_with_output().await.map_err(|e| failed("the file helper failed", &e))?;
        let line = String::from_utf8_lossy(&out.stdout);
        match line.lines().last().map(serde_json::from_str::<Result<T, WorkerError>>) {
            Some(Ok(result)) => result,
            _ => Err(err(
                ErrorKind::Failed,
                format!("the file helper failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim()),
            )),
        }
    }
}

/// Runs between fork and exec in the helper: moves the descriptors to 3, 4
/// and 5 without close-on-exec. Each is first copied above 5, so moving one
/// never overwrites another that sits on a target number.
fn place_fds(fds: &[RawFd; 3]) -> io::Result<()> {
    let mut high = [-1; 3];
    for (slot, &fd) in high.iter_mut().zip(fds) {
        if fd >= 0 {
            // SAFETY: fcntl on a descriptor this process owns.
            let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD, 10) };
            if copy < 0 {
                return Err(io::Error::last_os_error());
            }
            *slot = copy;
        }
    }
    for (target, &fd) in (USER_NS_FD..).zip(&high) {
        if fd < 0 {
            continue;
        }
        // SAFETY: dup2 and close on descriptors this process owns.
        if unsafe { libc::dup2(fd, target) } < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { libc::close(fd) };
    }
    Ok(())
}

/// Entry point of `proxbox __boxfs OP`: joins the box, runs one operation
/// and prints its result as one JSON line. Runs before any thread starts.
pub fn helper_main(arg: &str) -> ! {
    let result = enter().and_then(|()| {
        let op: Op =
            serde_json::from_str(arg).map_err(|e| err(ErrorKind::Invalid, format!("bad file request: {e}")))?;
        run_op(op)
    });
    let line =
        serde_json::to_string(&result).unwrap_or_else(|e| format!(r#"{{"Err":{{"kind":"failed","message":"{e}"}}}}"#));
    println!("{line}");
    std::process::exit(0);
}

/// Joins the box's user namespace, then its mount namespace, which makes
/// the box's root directory our `/`.
fn enter() -> Result<(), WorkerError> {
    let os = |what: &str| err(ErrorKind::Failed, format!("{what}: {}", io::Error::last_os_error()));
    // SAFETY: plain system calls on descriptors the worker placed for us.
    unsafe {
        if libc::setns(USER_NS_FD, libc::CLONE_NEWUSER) != 0 {
            return Err(os("cannot join the box's user namespace"));
        }
        if libc::setns(MNT_NS_FD, libc::CLONE_NEWNS) != 0 {
            return Err(os("cannot join the box's mount namespace"));
        }
        libc::close(USER_NS_FD);
        libc::close(MNT_NS_FD);
        libc::umask(0o022);
    }
    std::env::set_current_dir("/").map_err(|e| err(ErrorKind::Failed, format!("cannot enter the box: {e}")))
}

fn run_op(op: Op) -> Result<serde_json::Value, WorkerError> {
    match op {
        Op::User { user } => to_json(&lookup(user.as_deref())?),
        Op::Push(request) => {
            become_user(&lookup(request.user.as_deref())?)?;
            to_json(&push(&request, data_socket())?)
        }
        Op::Pull(request) => {
            become_user(&lookup(request.user.as_deref())?)?;
            to_json(&pull(&request, data_socket())?)
        }
    }
}

fn to_json(value: &impl Serialize) -> Result<serde_json::Value, WorkerError> {
    serde_json::to_value(value).map_err(|e| err(ErrorKind::Failed, e.to_string()))
}

fn data_socket() -> UnixStream {
    // SAFETY: the worker placed the data socket on this descriptor.
    unsafe { UnixStream::from_raw_fd(DATA_FD) }
}

/// Finds `user` in the box's `/etc/passwd`. `None` is root.
fn lookup(user: Option<&str>) -> Result<BoxUser, WorkerError> {
    let wanted = user.unwrap_or("root");
    let mut passwd = String::new();
    if let Ok(file) = File::open("/etc/passwd") {
        let _ = file.take(PASSWD_LIMIT).read_to_string(&mut passwd);
    }
    find_user(&passwd, wanted)
        .ok_or_else(|| err(ErrorKind::Invalid, format!("no user {wanted} in the box's /etc/passwd")))
}

/// Takes the IDs of `user` inside the box. Root of the box keeps its
/// capabilities in the box's namespace; any other user has none.
fn become_user(user: &BoxUser) -> Result<(), WorkerError> {
    let os = |what: &str| err(ErrorKind::Failed, format!("{what}: {}", io::Error::last_os_error()));
    let groups = [user.gid];
    // SAFETY: plain system calls; the process is single-threaded.
    unsafe {
        if libc::setgroups(1, groups.as_ptr()) != 0 || libc::setresgid(user.gid, user.gid, user.gid) != 0 {
            return Err(os("cannot take the box user's group"));
        }
        // Become root of the box first: going from there to another user
        // is what makes the kernel drop every capability.
        if libc::setresuid(0, 0, 0) != 0 || libc::setresuid(user.uid, user.uid, user.uid) != 0 {
            return Err(os("cannot take the box user's ID"));
        }
    }
    if user.uid != 0 {
        let held = held_caps().map_err(|e| err(ErrorKind::Failed, format!("cannot read capabilities: {e}")))?;
        if held != 0 {
            return Err(err(ErrorKind::Failed, format!("the file helper still holds capabilities ({held:#x})")));
        }
    }
    Ok(())
}

/// This process's effective and permitted capability sets, OR-ed. The
/// permitted set counts too: a process can make any permitted capability
/// effective again. Read with `capget`, as the box's `/proc` does not show
/// processes outside the box.
fn held_caps() -> io::Result<u64> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    #[allow(dead_code)] // the kernel fills every field; `inheritable` is not read
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const VERSION_3: u32 = 0x2008_0522;
    let mut header = Header { version: VERSION_3, pid: 0 };
    let mut data = [Data::default(); 2];
    // SAFETY: capget fills two Data structs for version 3, as given.
    if unsafe { libc::syscall(libc::SYS_capget, &raw mut header, data.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let set = |low: u32, high: u32| u64::from(low) | (u64::from(high) << 32);
    Ok(set(data[0].effective, data[1].effective) | set(data[0].permitted, data[1].permitted))
}

fn push(request: &PushRequest, data: UnixStream) -> Result<Transferred, WorkerError> {
    check_box_path(&request.path)?;
    if request.sha256.len() != 64 || !request.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(err(ErrorKind::Invalid, "sha256 must be 64 hex digits"));
    }
    let mut data = BufReader::new(data);
    // With `extract`, `path` is the directory to unpack into; the archive
    // waits there in a hidden file. Without, the file goes next to its
    // final name.
    let (dir, shown) = match request.extract {
        Some(_) => {
            let dir = unpack_dir(&request.path, request.parents)?;
            (dir.clone(), dir)
        }
        None => {
            let (dir, file_name) = target(&request.path, &request.name, request.parents)?;
            let shown = format!("{}/{file_name}", dir.trim_end_matches('/'));
            (dir, shown)
        }
    };
    if let Some(part) = &request.part {
        return push_part(request, part, &dir, &shown, &mut data);
    }
    let temp = format!("{}/.proxbox-{}", dir.trim_end_matches('/'), digest::random_hex(8));
    let mut file = receive(&temp, &mut data, request.size, &request.sha256, &shown)?;
    match request.extract {
        Some(archive) => {
            let unpacked = unpack(file, archive, &dir);
            let _ = fs::remove_file(&temp);
            unpacked?;
        }
        None => finish(&mut file, &temp, &shown, request.mode)?,
    }
    Ok(Transferred {
        path: shown,
        size: request.size,
        sha256: request.sha256.to_ascii_lowercase(),
        mode: if request.extract.is_some() { 0o755 } else { request.mode & 0o777 },
        file_size: None,
    })
}

/// The directory an archive unpacks into, made first with `parents`.
fn unpack_dir(path: &str, parents: bool) -> Result<String, WorkerError> {
    let dir = path.trim_end_matches('/');
    let dir = if dir.is_empty() { "/" } else { dir };
    if parents {
        make_dirs(dir)?;
    }
    match fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(dir.to_owned()),
        Ok(_) => Err(err(ErrorKind::Invalid, format!("{dir} is not a directory"))),
        Err(e) => Err(fs_error(&format!("directory {dir}"), &e)),
    }
}

/// The directory a push writes into and the file's name there: `path`
/// itself when it is a directory, else its parent, made first with
/// `parents`.
fn target(path: &str, name: &str, parents: bool) -> Result<(String, String), WorkerError> {
    if Path::new(path).is_dir() {
        check_file_name(name)?;
        return Ok((path.to_owned(), name.to_owned()));
    }
    let (parent, base) = split_path(path).ok_or_else(|| err(ErrorKind::Invalid, format!("{path} names no file")))?;
    check_file_name(base)?;
    if parents {
        make_dirs(parent)?;
    }
    match fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => Ok((parent.to_owned(), base.to_owned())),
        Ok(_) => Err(err(ErrorKind::Invalid, format!("{parent} is not a directory"))),
        Err(e) => Err(fs_error(&format!("directory {parent}"), &e)),
    }
}

fn make_dirs(dir: &str) -> Result<(), WorkerError> {
    fs::DirBuilder::new().recursive(true).mode(0o755).create(dir).map_err(|e| fs_error(dir, &e))
}

/// Writes `size` bytes from `data` into the new file `temp`, and checks
/// their SHA-256. Removes `temp` on any failure.
fn receive(temp: &str, data: &mut impl Read, size: u64, sha256: &str, shown: &str) -> Result<File, WorkerError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(temp)
        .map_err(|e| fs_error(shown, &e))?;
    let checked = copy_exact(data, &mut file, size, sha256, shown);
    if let Err(e) = checked {
        let _ = fs::remove_file(temp);
        return Err(e);
    }
    Ok(file)
}

/// Copies at most one byte past `size` (enough to see that the client sent
/// too much, without letting it fill the box's disk) and checks the count
/// and SHA-256.
fn copy_exact(
    data: &mut impl Read,
    to: &mut impl Write,
    size: u64,
    sha256: &str,
    shown: &str,
) -> Result<(), WorkerError> {
    let (written, received) = digest::copy_sha256(&mut data.take(size.saturating_add(1)), to)
        .map_err(|e| err(ErrorKind::Failed, format!("writing {shown} failed: {e}")))?;
    if written != size || !received.eq_ignore_ascii_case(sha256) {
        return Err(err(
            ErrorKind::Failed,
            format!("{shown}: received {written} bytes with SHA-256 {received}, expected {size} bytes with {sha256}"),
        ));
    }
    Ok(())
}

/// Sets the mode, syncs and renames `temp` to `shown`.
fn finish(file: &mut File, temp: &str, shown: &str, mode: u32) -> Result<(), WorkerError> {
    let done = file
        .set_permissions(fs::Permissions::from_mode(mode & 0o777))
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(temp, shown));
    if let Err(e) = done {
        let _ = fs::remove_file(temp);
        return Err(fs_error(shown, &e));
    }
    Ok(())
}

/// Writes one part of an upload into `.proxbox-upload-<name>` next to the
/// target; the last part checks the whole file and moves it into place.
fn push_part(
    request: &PushRequest,
    part: &PushPart,
    dir: &str,
    shown: &str,
    data: &mut impl Read,
) -> Result<Transferred, WorkerError> {
    let valid = !part.upload.is_empty()
        && part.upload.len() <= 64
        && part.upload.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !valid {
        return Err(err(ErrorKind::Invalid, "upload must be 1 to 64 of a-z, 0-9, - and _"));
    }
    let temp = format!("{}/.proxbox-upload-{}", dir.trim_end_matches('/'), part.upload);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(part.offset == 0)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)
        .map_err(|e| fs_error(&temp, &e))?;
    file.seek(SeekFrom::Start(part.offset)).map_err(|e| fs_error(&temp, &e))?;
    copy_exact(data, &mut file, request.size, &request.sha256, shown)?;
    let end = part.offset + request.size;
    if !part.last {
        let file_size = file.metadata().map_err(|e| fs_error(&temp, &e))?.len();
        return Ok(Transferred {
            path: shown.to_owned(),
            size: request.size,
            sha256: request.sha256.to_ascii_lowercase(),
            mode: 0o600,
            file_size: Some(file_size),
        });
    }
    // The last part: nothing may follow it, and the whole file must match.
    // Each part's own checksum cannot show that no part is missing; a gap
    // would read as zeros.
    let expected = part.file_sha256.as_deref().ok_or_else(|| {
        err(ErrorKind::Invalid, "the last part of an upload needs file_sha256, the SHA-256 of the whole file")
    })?;
    file.set_len(end).map_err(|e| fs_error(&temp, &e))?;
    file.seek(SeekFrom::Start(0)).map_err(|e| fs_error(&temp, &e))?;
    let (_, whole) = digest::copy_sha256(&mut file, &mut io::sink()).map_err(|e| fs_error(&temp, &e))?;
    if !whole.eq_ignore_ascii_case(expected) {
        return Err(err(
            ErrorKind::Failed,
            format!("{shown}: the uploaded file has SHA-256 {whole}, expected {expected}; send it again from offset 0"),
        ));
    }
    match request.extract {
        Some(archive) => {
            let unpacked = unpack(file, archive, dir);
            let _ = fs::remove_file(&temp);
            unpacked?;
        }
        None => finish(&mut file, &temp, shown, request.mode)?,
    }
    Ok(Transferred {
        path: shown.to_owned(),
        size: request.size,
        sha256: request.sha256.to_ascii_lowercase(),
        mode: request.mode & 0o777,
        file_size: Some(end),
    })
}

fn unpack(mut file: File, archive: Archive, dir: &str) -> Result<(), WorkerError> {
    file.seek(SeekFrom::Start(0)).map_err(|e| fs_error(dir, &e))?;
    let reader: Box<dyn Read> = match archive {
        Archive::Tar => Box::new(BufReader::new(file)),
        Archive::TarGz => Box::new(flate2::read::GzDecoder::new(BufReader::new(file))),
        Archive::TarXz => Box::new(xz2::read::XzDecoder::new(BufReader::new(file))),
    };
    let mut tar = tar::Archive::new(reader);
    tar.set_preserve_permissions(true);
    tar.set_preserve_mtime(true);
    tar.set_overwrite(true);
    // Files belong to the user who pushes them, not to the IDs on the
    // machine that made the archive.
    tar.set_preserve_ownerships(false);
    tar.set_unpack_xattrs(false);
    tar.unpack(dir).map_err(|e| err(ErrorKind::Invalid, format!("cannot unpack the archive into {dir}: {e}")))
}

fn pull(request: &PullRequest, data: UnixStream) -> Result<Transferred, WorkerError> {
    let path = request.path.as_str();
    check_box_path(path)?;
    if let Some(archive) = request.archive {
        return pull_archive(path, archive, data);
    }
    // O_NONBLOCK keeps a FIFO from blocking the open; it is refused below.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| fs_error(path, &e))?;
    let meta = file.metadata().map_err(|e| fs_error(path, &e))?;
    if !meta.file_type().is_file() {
        let what = if meta.is_dir() { "is a directory; pull it as an archive" } else { "is not a regular file" };
        return Err(err(ErrorKind::Invalid, format!("{path} {what}")));
    }
    let mode = meta.permissions().mode() & 0o7777;
    let offset = request.offset.unwrap_or(0);
    let mut data = io::BufWriter::new(data);
    let (size, sha256) = if offset == 0 && request.length.is_none() {
        digest::copy_sha256(&mut file, &mut data)
    } else {
        file.seek(SeekFrom::Start(offset)).and_then(|_| {
            let mut range = (&mut file).take(request.length.unwrap_or(u64::MAX));
            digest::copy_sha256(&mut range, &mut data)
        })
    }
    .map_err(|e| err(ErrorKind::Failed, format!("reading {path} failed: {e}")))?;
    let ranged = offset != 0 || request.length.is_some();
    Ok(Transferred { path: path.to_owned(), size, sha256, mode, file_size: ranged.then_some(meta.len()) })
}

/// Sends the directory `path` as an archive. Symbolic links go in as links.
fn pull_archive(path: &str, archive: Archive, data: UnixStream) -> Result<Transferred, WorkerError> {
    let meta = fs::metadata(path).map_err(|e| fs_error(path, &e))?;
    if !meta.is_dir() {
        return Err(err(ErrorKind::Invalid, format!("{path} is not a directory")));
    }
    let mut counted = Counted { inner: io::BufWriter::new(data), size: 0, hasher: Sha256::new() };
    let failed = |e: io::Error| err(ErrorKind::Failed, format!("archiving {path} failed: {e}"));
    match archive {
        Archive::Tar => write_tar(path, &mut counted).map_err(failed)?,
        Archive::TarGz => {
            let mut gz = flate2::write::GzEncoder::new(&mut counted, flate2::Compression::fast());
            write_tar(path, &mut gz).and_then(|()| gz.finish().map(drop)).map_err(failed)?;
        }
        Archive::TarXz => {
            let mut xz = xz2::write::XzEncoder::new(&mut counted, 3);
            write_tar(path, &mut xz).and_then(|()| xz.finish().map(drop)).map_err(failed)?;
        }
    }
    counted.inner.flush().map_err(failed)?;
    Ok(Transferred {
        path: path.to_owned(),
        size: counted.size,
        sha256: digest::hex(&counted.hasher.finalize()),
        mode: meta.permissions().mode() & 0o7777,
        file_size: None,
    })
}

fn write_tar(path: &str, out: &mut impl Write) -> io::Result<()> {
    let mut tar = tar::Builder::new(out);
    tar.follow_symlinks(false);
    tar.mode(tar::HeaderMode::Complete);
    tar.append_dir_all(".", path)?;
    tar.finish()
}

/// A writer that counts and hashes what passes through.
struct Counted<W: Write> {
    inner: W,
    size: u64,
    hasher: Sha256,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.size += n as u64;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn fs_error(what: &str, e: &io::Error) -> WorkerError {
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
    //! 1. a cgroup path of another container whose VMID starts with the same
    //!    digits (100 and 1000) passes the PID check;
    //! 2. a trailing slash, `.` or `..` becomes a file name;
    //! 3. a user name that is a prefix of another matches it, or a numeric
    //!    user without a passwd entry is refused.

    use super::*;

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
