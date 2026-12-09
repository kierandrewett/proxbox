//! File descriptors from the front to the worker.
//!
//! Streaming requests (exec, push, pull) need a byte channel between the
//! client connection, which the front holds, and the command or file, which
//! only the worker may open. The front makes that channel (pipes or a socket
//! pair) and hands the worker its ends over a second socketpair of type
//! `SOCK_SEQPACKET`, which keeps each message whole. One message is the
//! 8-byte request ID with the descriptors attached; the JSON request with the
//! same ID follows on the main socket.

use std::collections::HashMap;
use std::io::{IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use nix::errno::Errno;
use nix::sys::socket::{
    AddressFamily, ControlMessage, ControlMessageOwned, MsgFlags, SockFlag, SockType, recvmsg, sendmsg, socketpair,
};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;

/// Most descriptors one request carries (exec: stdin, stdout, stderr).
const MAX_FDS: usize = 3;

/// How long the worker waits for the descriptors of a request.
const TAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A connected `SOCK_SEQPACKET` pair, both ends non-blocking and close-on-exec.
pub fn pair() -> anyhow::Result<(OwnedFd, OwnedFd)> {
    socketpair(AddressFamily::Unix, SockType::SeqPacket, None, SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK)
        .context("cannot create the descriptor socketpair")
}

/// The front's end: sends descriptors for one request.
pub struct FdSender {
    socket: AsyncFd<OwnedFd>,
}

impl FdSender {
    pub fn new(socket: OwnedFd) -> anyhow::Result<Self> {
        Ok(Self { socket: register(socket, Interest::WRITABLE)? })
    }

    pub async fn send(&self, id: u64, fds: &[BorrowedFd<'_>]) -> anyhow::Result<()> {
        let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
        let bytes = id.to_le_bytes();
        loop {
            let mut ready = self.socket.writable().await?;
            let sent = ready.try_io(|socket| {
                let iov = [IoSlice::new(&bytes)];
                let cmsg = [ControlMessage::ScmRights(&raw)];
                sendmsg::<()>(socket.as_raw_fd(), &iov, &cmsg, MsgFlags::empty(), None).map_err(std::io::Error::from)
            });
            match sent {
                Ok(result) => {
                    result.context("cannot pass descriptors to the worker")?;
                    return Ok(());
                }
                Err(_would_block) => continue,
            }
        }
    }
}

/// The worker's end: collects descriptors until their request takes them.
pub struct FdInbox {
    waiting: Mutex<HashMap<u64, Vec<OwnedFd>>>,
    arrived: Notify,
}

impl FdInbox {
    pub fn new() -> Self {
        Self { waiting: Mutex::default(), arrived: Notify::new() }
    }

    /// Receives messages until the front closes its end.
    pub async fn run(&self, socket: OwnedFd) -> anyhow::Result<()> {
        let socket = register(socket, Interest::READABLE)?;
        loop {
            let mut ready = socket.readable().await?;
            let received = ready.try_io(|socket| receive(socket.as_raw_fd()).map_err(std::io::Error::from));
            let Ok(result) = received else { continue };
            let Some((id, fds)) = result.context("cannot receive descriptors from the front")? else {
                return Ok(());
            };
            self.waiting.lock().unwrap_or_else(|e| e.into_inner()).insert(id, fds);
            self.arrived.notify_waiters();
        }
    }

    /// The descriptors sent for request `id`: `count` of them, each of
    /// `kind`. A front that passed anything else (a host file or directory,
    /// say) gets nothing done with it: the request fails.
    pub async fn take(&self, id: u64, count: usize, kind: Kind) -> anyhow::Result<Vec<OwnedFd>> {
        let deadline = tokio::time::Instant::now() + TAKE_TIMEOUT;
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            if let Some(fds) = self.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                if fds.len() != count {
                    bail!("request {id} carried {} descriptors, not {count}", fds.len());
                }
                if !fds.iter().all(|fd| kind.matches(fd)) {
                    bail!("request {id} carried descriptors that are not {kind:?}s");
                }
                return Ok(fds);
            }
            if tokio::time::timeout_at(deadline, arrived).await.is_err() {
                bail!("the front sent no descriptors for request {id}");
            }
        }
    }
}

/// What a passed descriptor must be.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    Pipe,
    Socket,
    /// A terminal: the slave side of a pty the front opened.
    Terminal,
}

impl Kind {
    fn matches(self, fd: &OwnedFd) -> bool {
        let want = match self {
            Self::Pipe => libc::S_IFIFO,
            Self::Socket => libc::S_IFSOCK,
            Self::Terminal => libc::S_IFCHR,
        };
        // SAFETY: stat is plain data that fstat fills in.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstat on a descriptor we own.
        let ok = unsafe { libc::fstat(fd.as_raw_fd(), &raw mut stat) } == 0;
        if !ok || stat.st_mode & libc::S_IFMT != want {
            return false;
        }
        // A character device must also be a terminal, not, say, /dev/mem.
        // SAFETY: isatty only reads the descriptor's state.
        !matches!(self, Self::Terminal) || unsafe { libc::isatty(fd.as_raw_fd()) } == 1
    }
}

fn register(socket: OwnedFd, interest: Interest) -> std::io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: the OwnedFd is a valid descriptor, and AsyncFd owns it until
    // it is dropped; nothing replaces or closes it in the meantime.
    unsafe { AsyncFd::register_with_interest(socket, interest) }.map_err(std::io::Error::from)
}

/// Reads one message. `None` when the front closed its end.
fn receive(socket: RawFd) -> Result<Option<(u64, Vec<OwnedFd>)>, Errno> {
    let mut bytes = [0u8; 8];
    let mut space = nix::cmsg_space!([RawFd; MAX_FDS]);
    let mut iov = [IoSliceMut::new(&mut bytes)];
    let message = recvmsg::<()>(socket, &mut iov, Some(&mut space), MsgFlags::MSG_CMSG_CLOEXEC)?;
    let length = message.bytes;
    let mut fds = Vec::new();
    for cmsg in message.cmsgs()? {
        if let ControlMessageOwned::ScmRights(raw) = cmsg {
            // SAFETY: the kernel just installed these descriptors in this
            // process for us; nothing else owns them.
            fds.extend(raw.into_iter().map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }));
        }
    }
    if length == 0 && fds.is_empty() {
        return Ok(None);
    }
    if length != 8 {
        // A malformed message: drop its descriptors and wait for the next.
        return Ok(Some((u64::MAX, Vec::new())));
    }
    Ok(Some((u64::from_le_bytes(bytes), fds)))
}
