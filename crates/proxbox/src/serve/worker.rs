//! The root half of `proxbox serve`. It holds the service token and makes
//! every change to Proxmox. It accepts only the typed requests in `ipc`.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proxbox_api::meta::{self, BoxMeta};
use proxbox_api::pve::{Pve, PveError, Resource, segment};
use proxbox_api::types::{
    BoxInfo, CloneRequest, CreateRequest, ExecRequest, FIREWALL_GROUP, NodeStatus, POOL, PullRequest, PushRequest,
    ResizeRequest, TAG,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot};

use super::attach;
use super::boxfs::{self, BoxNs, Transferred};
use super::cluster::{self, CreateLock, Reservation};
use super::fdpass::{self, FdInbox};
use super::ipc::{ErrorKind, SnapshotAction, WorkerError, WorkerOp, WorkerReply, err};
use super::lease::{Activity, Seen};
use crate::cli::duration_text;
use crate::settings::Settings;
use crate::{firewall, paths};

/// How often the reaper looks for boxes whose lease ended.
const REAP_EVERY: Duration = Duration::from_secs(30);

/// A lease is written back to the box only when it moves by at least this
/// many seconds, so a busy box causes at most one config write a minute.
const LEASE_WRITE_SECS: i64 = 60;

pub struct Worker {
    pve: Pve,
    node: String,
    settings: Settings,
    /// One lock per image, so two creates never pull the same image at once.
    image_locks: KeyedLocks,
    /// Descriptors the front passed for streaming requests.
    fds: Arc<FdInbox>,
    /// Running execs by request ID, to stop them on `Cancel`.
    execs: std::sync::Mutex<HashMap<u64, oneshot::Sender<()>>>,
    /// Recent use of boxes on this node, for the reaper.
    activity: Arc<Activity>,
}

/// A create request after validation, with defaults filled in.
struct Plan {
    image: String,
    hostname: Option<String>,
    ttl_secs: u64,
}

/// One container in the pool that a given token owns, tagged or not.
struct Owned {
    resource: Resource,
    meta: BoxMeta,
}

/// What a create finds under the cluster lock.
#[allow(clippy::large_enum_variant)] // one per create, moved out at once
enum Slot {
    /// The box an earlier attempt of the same request made.
    Existing(Resource),
    /// A VMID reserved for a new box.
    Reserved(u32),
}

/// One async lock per key, made on first use.
#[derive(Default)]
struct KeyedLocks(Mutex<HashMap<String, Arc<Mutex<()>>>>);

impl KeyedLocks {
    async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = self.0.lock().await.entry(key.to_owned()).or_default().clone();
        lock.lock_owned().await
    }
}

impl Worker {
    pub fn new(pve: Pve, node: String, settings: Settings, fds: Arc<FdInbox>) -> Self {
        Self {
            pve,
            node,
            settings,
            image_locks: KeyedLocks::default(),
            fds,
            execs: std::sync::Mutex::default(),
            activity: Arc::default(),
        }
    }

    pub async fn handle(&self, id: u64, op: WorkerOp) -> Result<WorkerReply, WorkerError> {
        match op {
            WorkerOp::Create { owner, request } => self.create(&owner, &request).await.map(WorkerReply::Created),
            WorkerOp::Image { image } => self.prepare_image(image).await.map(|()| WorkerReply::Done),
            WorkerOp::Delete { vmid } => self.delete(vmid).await.map(|()| WorkerReply::Deleted),
            WorkerOp::Exec { vmid, request } => self.exec(id, vmid, &request).await,
            WorkerOp::Push { vmid, request } => self.push(id, vmid, request).await.map(transferred),
            WorkerOp::Pull { vmid, request } => self.pull(id, vmid, request).await.map(transferred),
            WorkerOp::Cancel { id } => {
                if let Some(stop) = self.execs.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                    let _ = stop.send(());
                }
                Ok(WorkerReply::Cancelled)
            }
            WorkerOp::Members => cluster::members(&self.node).map(WorkerReply::Members).map_err(WorkerError::from),
            WorkerOp::Place => self.place().await.map(|node| WorkerReply::Placed { node }),
            WorkerOp::Nodes => self.nodes().await.map(WorkerReply::Nodes),
            WorkerOp::Resize { vmid, request } => self.resize(vmid, &request).await.map(WorkerReply::Created),
            WorkerOp::Clone { owner, vmid, request } => {
                self.clone_box(&owner, vmid, &request).await.map(WorkerReply::Created)
            }
            WorkerOp::Snapshot { vmid, action } => self.snapshot(vmid, action).await.map(|()| WorkerReply::Done),
        }
    }

    /// The nodes of the cluster with their CPU and memory use.
    async fn nodes(&self) -> Result<Vec<NodeStatus>, WorkerError> {
        let nodes: Vec<Resource> = self.pve.get("/cluster/resources", &[("type", "node".into())]).await?;
        let gb = |bytes: Option<u64>| bytes.unwrap_or(0) as f64 / f64::from(1u32 << 30);
        let mut out: Vec<NodeStatus> = nodes
            .iter()
            .filter(|r| r.kind == "node")
            .filter_map(|r| {
                let name = r.node.clone()?;
                Some(NodeStatus {
                    name,
                    online: r.status.as_deref() == Some("online"),
                    cpus: r.maxcpu.map_or(0, |c| c as u32),
                    cpu_load: r.cpu.unwrap_or(0.0),
                    mem_gb: gb(r.maxmem),
                    mem_free_gb: gb(r.maxmem.map(|m| m.saturating_sub(r.mem.unwrap_or(0)))),
                })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// The online node with the most free memory, weighted by how much of
    /// its CPU is idle, so a node busy with builds gets fewer new boxes.
    /// The local node wins a tie, so a cluster of one never forwards.
    async fn place(&self) -> Result<String, WorkerError> {
        let score = |n: &NodeStatus| n.mem_free_gb * (1.0 - n.cpu_load.clamp(0.0, 0.95));
        self.nodes()
            .await?
            .into_iter()
            .filter(|n| n.online)
            .max_by(|a, b| {
                score(a).total_cmp(&score(b)).then_with(|| (a.name == self.node).cmp(&(b.name == self.node)))
            })
            .map(|n| n.name)
            .ok_or_else(|| err(ErrorKind::Failed, "Proxmox lists no online node"))
    }

    async fn exec(&self, id: u64, vmid: u32, request: &ExecRequest) -> Result<WorkerReply, WorkerError> {
        // Take the descriptors first, so they never wait unclaimed.
        let kind = if request.tty.is_some() { fdpass::Kind::Terminal } else { fdpass::Kind::Pipe };
        let stdio = self.fds.take(id, 3, kind).await?;
        attach::validate(request)?;
        let (ns, meta) = self.open_box(vmid).await?;
        let user = ns.user(request.user.as_deref().or(meta.user.as_deref())).await?;
        let (stop, cancel) = oneshot::channel();
        self.execs.lock().unwrap_or_else(|e| e.into_inner()).insert(id, stop);
        eprintln!("[exec] VMID {vmid} as {}: {}", user.name, request.argv.first().map_or("", String::as_str));
        let hold = self.activity.hold(vmid);
        self.renew(vmid).await;
        let result = attach::run(vmid, &user, request, stdio, cancel).await;
        drop(hold);
        self.renew(vmid).await;
        self.execs.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        result
    }

    async fn push(&self, id: u64, vmid: u32, mut request: PushRequest) -> Result<Transferred, WorkerError> {
        let data = self.data_socket(id).await?;
        boxfs::check_box_path(&request.path)?;
        let (ns, meta) = self.open_box(vmid).await?;
        request.user = request.user.or(meta.user);
        let hold = self.activity.hold(vmid);
        self.renew(vmid).await;
        let done = ns.push(request, data).await;
        drop(hold);
        self.renew(vmid).await;
        let done = done?;
        eprintln!("[push] VMID {vmid}: {} ({} bytes)", done.path, done.size);
        Ok(done)
    }

    async fn pull(&self, id: u64, vmid: u32, mut request: PullRequest) -> Result<Transferred, WorkerError> {
        let data = self.data_socket(id).await?;
        boxfs::check_box_path(&request.path)?;
        let (ns, meta) = self.open_box(vmid).await?;
        request.user = request.user.or(meta.user);
        let hold = self.activity.hold(vmid);
        self.renew(vmid).await;
        let done = ns.pull(request, data).await;
        drop(hold);
        self.renew(vmid).await;
        let done = done?;
        eprintln!("[pull] VMID {vmid}: {} ({} bytes)", done.path, done.size);
        Ok(done)
    }

    /// Moves the lease of box `vmid` on this node to a full lease from now.
    /// A failed write is logged, not returned: the call that used the box
    /// must not fail because of it, and the reaper also sees the use in
    /// `activity`.
    async fn renew(&self, vmid: u32) {
        if let Err(e) = self.write_lease(vmid).await {
            eprintln!("[lease] VMID {vmid}: cannot renew the lease: {}", e.message);
        }
    }

    /// Writes a full lease from now, cut short at the box's maximum age. A
    /// box that a node before 0.10 kept gets the longest lease; a box whose
    /// stored lease ends later than a full lease from now gets that full
    /// lease. After that it is an ordinary box.
    async fn write_lease(&self, vmid: u32) -> Result<(), WorkerError> {
        let config = self.pve.lxc_config(&self.node, vmid).await?;
        let Some(mut m) = meta_of(&config) else { return Ok(()) };
        let ttl = if m.legacy_keep { meta::MAX_TTL_SECS } else { m.ttl() };
        let until = unix_now()
            .saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX / 2))
            .min(m.age_end(self.settings.max_age_secs));
        let too_long = m.lease_until > until;
        if !m.legacy_keep && !too_long && until - m.lease_until < LEASE_WRITE_SECS {
            return Ok(());
        }
        if m.legacy_keep || too_long {
            eprintln!("[lease] box {} (VMID {vmid}) had no lease or a longer one; it now ends in {ttl} s idle", m.id);
        }
        m.legacy_keep = false;
        m.lease_until = until;
        m.ttl_secs = ttl;
        let description = config.get("description").and_then(Value::as_str).unwrap_or_default();
        let mut form = vec![("description", m.replace_in(description))];
        // The digest makes Proxmox refuse the write if the config changed
        // since it was read, rather than overwrite that change.
        if let Some(digest) = config.get("digest").and_then(Value::as_str) {
            form.push(("digest", digest.to_owned()));
        }
        let _: Value = self.pve.put(&format!("/nodes/{}/lxc/{vmid}/config", segment(&self.node)), &form).await?;
        Ok(())
    }

    /// Deletes this node's boxes whose lease ended, every `REAP_EVERY`.
    pub async fn reap_forever(self: Arc<Self>) {
        loop {
            tokio::time::sleep(REAP_EVERY).await;
            if let Err(e) = self.reap().await {
                eprintln!("[reaper] {}", e.message);
            }
        }
    }

    /// Only containers in the proxbox pool, with the proxbox tag and valid
    /// metadata, on this node, are candidates.
    async fn reap(&self) -> Result<(), WorkerError> {
        for resource in self.pve.guests().await?.into_iter().filter(Resource::is_box) {
            let (Some(node), Some(vmid)) = (&resource.node, resource.vmid) else { continue };
            if *node != self.node {
                continue;
            }
            let config = match self.pve.lxc_config(node, vmid).await {
                Ok(config) => config,
                Err(e) => {
                    eprintln!("[reaper] VMID {vmid}: cannot read the config: {e}");
                    continue;
                }
            };
            let Some(m) = meta_of(&config) else { continue };
            // The maximum age holds even while the box is in use.
            let too_old = unix_now() >= m.age_end(self.settings.max_age_secs);
            if !too_old {
                let last_used = match self.activity.seen(vmid) {
                    Seen::Busy => continue,
                    Seen::IdleSince(t) => Some(t),
                    Seen::Never => None,
                };
                let longest = unix_now().saturating_add(i64::try_from(meta::MAX_TTL_SECS).unwrap_or(i64::MAX / 2));
                if m.legacy_keep || m.lease_until > longest {
                    self.renew(vmid).await;
                    continue;
                }
                if unix_now() < m.lease_end(last_used) {
                    continue;
                }
            }
            let why = if too_old { "has reached its maximum age" } else { "is past its idle lease" };
            eprintln!("[reaper] box {} (VMID {vmid}, owner {}) {why}; deleting", m.id, m.owner);
            match self.destroy(node, vmid).await {
                Ok(()) => self.activity.forget(vmid),
                Err(e) => eprintln!("[reaper] cannot delete VMID {vmid}: {}", e.message),
            }
        }
        Ok(())
    }

    /// The socket a push or pull request carried, in blocking mode for the
    /// file helper.
    async fn data_socket(&self, id: u64) -> Result<UnixStream, WorkerError> {
        let fd = self.fds.take(id, 1, fdpass::Kind::Socket).await?.pop().expect("take returns the count asked for");
        let socket = UnixStream::from(fd);
        socket.set_nonblocking(false).map_err(|e| err(ErrorKind::Failed, format!("bad data socket: {e}")))?;
        Ok(socket)
    }

    /// The namespaces of a running box on this node, and its metadata.
    async fn open_box(&self, vmid: u32) -> Result<(BoxNs, BoxMeta), WorkerError> {
        let meta = self.local_box(vmid).await?;
        #[derive(Deserialize)]
        struct Current {
            status: String,
            pid: Option<Value>,
        }
        let path = format!("/nodes/{}/lxc/{vmid}/status/current", segment(&self.node));
        let current: Current = self.pve.get(&path, &[]).await?;
        if current.status != "running" {
            return Err(err(ErrorKind::Invalid, format!("box VMID {vmid} is {}, not running", current.status)));
        }
        // Proxmox sends the PID as a number or a string depending on version.
        let pid = current
            .pid
            .and_then(|p| p.as_u64().or_else(|| p.as_str().and_then(|s| s.parse().ok())))
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p > 1)
            .ok_or_else(|| err(ErrorKind::Failed, format!("Proxmox reports no PID for running box VMID {vmid}")))?;
        Ok((BoxNs::open(vmid, pid)?, meta))
    }

    async fn create(&self, owner: &str, request: &CreateRequest) -> Result<BoxInfo, WorkerError> {
        let plan = self.validate(request)?;
        if let Some(node) = &request.node
            && *node != self.node
        {
            return Err(err(
                ErrorKind::Invalid,
                format!("this node is {}; send requests for node {node} to that node", self.node),
            ));
        }
        // Box rules apply only while the datacenter firewall is on; a box
        // made while it is off would reach the nodes and other boxes.
        let cluster_fw = std::fs::read_to_string(paths::CLUSTER_FIREWALL).unwrap_or_default();
        if !firewall::datacenter_enabled(&cluster_fw) {
            return Err(err(
                ErrorKind::Failed,
                "the datacenter firewall is off, so a box would not be isolated; \
                 an administrator must turn it on (proxbox init --enable-firewall)",
            ));
        }
        let template = self.ensure_image(&plan.image).await?;

        // The cluster lock covers the check for an earlier attempt of the
        // same request and the VMID choice, on every node, so two creates
        // cannot pick the same VMID. The cluster filesystem may drop a lock
        // after 120 seconds, so the work under it is cut off well before
        // that, as Proxmox's own cfs_lock does. The reservation written
        // under it stands for the box until the container exists.
        let lock = CreateLock::acquire().await?;
        let now = unix_now();
        let slot = tokio::time::timeout(CreateLock::HOLD, self.reserve_slot(owner, request, now)).await;
        drop(lock);
        let vmid = match slot {
            Err(_) => {
                return Err(err(
                    ErrorKind::Failed,
                    format!("reserving a VMID took over {} seconds; retry", CreateLock::HOLD.as_secs()),
                ));
            }
            Ok(Err(e)) => return Err(e),
            // A retry of a request that already made a box continues with that box.
            Ok(Ok(Slot::Existing(resource))) => return self.finish_existing(resource).await,
            Ok(Ok(Slot::Reserved(vmid))) => vmid,
        };
        let id = meta::new_id();
        let box_meta = BoxMeta {
            v: meta::VERSION,
            id: id.clone(),
            owner: owner.to_owned(),
            request_id: request.request_id.clone(),
            image: plan.image.clone(),
            created: now,
            lease_until: now + i64::try_from(plan.ttl_secs).unwrap_or(i64::MAX / 2),
            legacy_keep: false,
            ttl_secs: plan.ttl_secs,
            labels: request.labels.clone(),
            user: request.user.clone(),
        };

        let hostname = plan.hostname.unwrap_or_else(|| format!("box-{id}"));
        let settings = &self.settings;
        let form = [
            ("vmid", vmid.to_string()),
            ("ostemplate", template),
            ("hostname", hostname),
            ("cores", request.cpu.to_string()),
            ("memory", (u64::from(request.mem_gb) * 1024).to_string()),
            ("swap", "0".into()),
            // `discard` gives the blocks of deleted files back to thin storage
            // (LVM-thin, sparse files) at once; without it a busy box holds
            // every block it ever wrote until its disk is deleted. Proxmox
            // passes it to the bind mount of ZFS and btrfs subvolumes, which
            // ignores it.
            ("rootfs", format!("{}:{},mountoptions=discard", settings.rootfs_storage, request.disk_gb)),
            ("net0", format!("name=eth0,bridge={},ip=dhcp,firewall=1", settings.vnet)),
            ("unprivileged", "1".into()),
            ("features", "nesting=1".into()),
            ("pool", POOL.into()),
            ("description", box_meta.to_section()),
            // Images without an init would exit at once; keep PID 1 alive with
            // the image's own `sleep`. Nothing from proxbox runs in the box.
            ("entrypoint", "sleep infinity".into()),
        ];
        eprintln!("[create] box {id} as VMID {vmid} for {owner}");
        let created = async {
            let upid: String = self.pve.post(&format!("/nodes/{}/lxc", segment(&self.node)), &form).await?;
            self.pve.wait_task(&self.node, &upid, Duration::from_secs(600)).await
        }
        .await;
        // The reservation stays after a successful create: the resource list
        // other creates read is a cache, and it can miss the new box for a
        // few seconds, so its VMID must stay taken. Deleting the box removes
        // it, or it expires. It goes at once only when Proxmox refused
        // (`PveError::refused`) and the VMID is still free. An unanswered
        // request, a 5xx answer or a task still running may yet make the
        // container, so that reservation stays until it expires.
        if let Err(e) = &created
            && e.refused()
            && matches!(self.pve.id_is_free(vmid).await, Ok(true))
        {
            cluster::release(vmid);
        }
        created?;
        if let Err(e) = self.finish_setup(&self.node, vmid, false, false).await {
            eprintln!("[create] box {id} did not start; removing VMID {vmid}: {}", e.message);
            if let Err(cleanup) = self.destroy(&self.node, vmid).await {
                eprintln!("[create] cannot remove VMID {vmid}: {}", cleanup.message);
            }
            return Err(e);
        }
        self.box_info(vmid).await
    }

    /// The work under the cluster create lock: an earlier box for the same
    /// request, or a reserved VMID for a new one.
    async fn reserve_slot(&self, owner: &str, request: &CreateRequest, now: i64) -> Result<Slot, WorkerError> {
        let reserved = cluster::reservations(now)?;
        let mut owned = self.owned_by(owner).await?;
        if let Some(i) = owned.iter().position(|o| o.meta.request_id == request.request_id) {
            return Ok(Slot::Existing(owned.swap_remove(i).resource));
        }
        if reserved.iter().any(|r| r.owner == owner && r.request_id == request.request_id) {
            return Err(err(
                ErrorKind::Conflict,
                format!("request {} is still creating its box; retry in a moment", request.request_id),
            ));
        }
        self.check_room(request.disk_gb, &reserved).await?;
        let vmid = self.free_vmid(&reserved).await?;
        cluster::reserve(&Reservation {
            vmid,
            owner: owner.to_owned(),
            request_id: request.request_id.clone(),
            storage: self.settings.rootfs_storage.clone(),
            disk_gb: request.disk_gb,
            node: self.node.clone(),
            until: now + cluster::RESERVATION_SECS,
        })?;
        Ok(Slot::Reserved(vmid))
    }

    /// Refuses `disk_gb` more GB of disk when the box storage has less real
    /// free space than that. Each existing guest counts for what it really
    /// uses, as thin storage does; a disk of boxes still being created
    /// counts in full until its volume exists, so two creates cannot both
    /// take the same free space. Boxes can still grow into their disks later
    /// and fill the storage; watch its use. Call it under the create lock.
    async fn check_room(&self, disk_gb: u32, reserved: &[Reservation]) -> Result<(), WorkerError> {
        let storage = &self.settings.rootfs_storage;
        let base = format!("/nodes/{}/storage/{storage}", self.node);
        let status = pvesh_get(&format!("{base}/status")).await?;
        let free = status.get("avail").and_then(number).map_or(0, |n| n as u64);
        let shared = matches!(status.get("shared"), Some(v) if v.as_u64() == Some(1) || v.as_bool() == Some(true));
        let content = pvesh_get(&format!("{base}/content")).await?;
        let vmids: Vec<u64> = content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|volume| volume.get("vmid").and_then(number).map(|n| n as u64))
            .collect();
        let pending: u64 = reserved
            .iter()
            .filter(|r| r.storage == *storage && (shared || r.node == self.node))
            .filter(|r| !vmids.contains(&u64::from(r.vmid)))
            .map(|r| u64::from(r.disk_gb) << 30)
            .sum();
        let room = free.saturating_sub(pending);
        if u64::from(disk_gb) << 30 > room {
            return Err(err(
                ErrorKind::NoSpace,
                format!(
                    "{storage} on {} has {} GB free, so a {disk_gb} GB disk does not fit; delete a box, ask for a \
                     smaller disk and grow it later, or add storage",
                    self.node,
                    room >> 30,
                ),
            ));
        }
        Ok(())
    }

    /// The lowest free VMID that no other create has reserved. Proxmox's
    /// next ID knows nothing of reservations, so step past them.
    async fn free_vmid(&self, reserved: &[Reservation]) -> Result<u32, WorkerError> {
        let mut candidate = self.pve.next_id().await?;
        for _ in 0..1000 {
            if !reserved.iter().any(|r| r.vmid == candidate) && self.pve.id_is_free(candidate).await? {
                return Ok(candidate);
            }
            candidate += 1;
        }
        Err(err(ErrorKind::Failed, "no free VMID among the next 1000"))
    }

    fn validate(&self, request: &CreateRequest) -> Result<Plan, WorkerError> {
        let invalid = |message: String| Err(err(ErrorKind::Invalid, message));
        let s = &self.settings;
        let id_ok = !request.request_id.is_empty()
            && request.request_id.len() <= 64
            && request.request_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !id_ok {
            return invalid("request_id must be 1 to 64 letters, digits, '-' or '_'".into());
        }
        if request.cpu == 0 {
            return invalid("cpu must be at least 1".into());
        }
        if request.mem_gb == 0 {
            return invalid("memory must be at least 1 GB".into());
        }
        if request.disk_gb == 0 {
            return invalid("disk must be at least 1 GB".into());
        }
        let image = request.image.clone().unwrap_or_else(|| s.default_image.clone());
        if !valid_image(&image) {
            return invalid(format!("image {image:?} must be a registry reference with a tag, such as debian:trixie"));
        }
        if let Some(name) = &request.name
            && !valid_hostname(name)
        {
            return invalid(
                "name must be 1 to 63 lower-case letters, digits or '-', not starting or ending with '-'".into(),
            );
        }
        if request.keep {
            return invalid("boxes cannot be kept since proxbox 0.10; give a ttl instead".into());
        }
        let ttl_secs = request.ttl_secs.unwrap_or(s.default_ttl_secs);
        let longest = meta::MAX_TTL_SECS.min(s.max_age_secs);
        if !(meta::MIN_TTL_SECS..=longest).contains(&ttl_secs) {
            return invalid(format!(
                "ttl must be from 1 minute to {}; each use of a box starts its lease again, but a box is deleted {} \
                 after it is made however much it is used",
                duration_text(longest),
                duration_text(s.max_age_secs),
            ));
        }
        validate_labels(&request.labels).map_err(|m| err(ErrorKind::Invalid, m))?;
        if let Some(user) = &request.user
            && !valid_user(user)
        {
            return invalid("user must be a user name or a numeric uid".into());
        }
        Ok(Plan { image, hostname: request.name.clone(), ttl_secs })
    }

    /// Every container in the pool that `owner` made, tagged or not: a
    /// create may have stopped before tagging, and a retry of its request
    /// must still find it.
    async fn owned_by(&self, owner: &str) -> Result<Vec<Owned>, WorkerError> {
        let mut owned = Vec::new();
        for resource in self.pve.guests().await?.into_iter().filter(Resource::in_pool) {
            let (Some(node), Some(vmid)) = (&resource.node, resource.vmid) else { continue };
            let config = self.pve.lxc_config(node, vmid).await?;
            if let Some(meta) = meta_of(&config)
                && meta.owner == owner
            {
                owned.push(Owned { resource, meta });
            }
        }
        Ok(owned)
    }

    async fn finish_existing(&self, resource: Resource) -> Result<BoxInfo, WorkerError> {
        let vmid = resource.vmid.unwrap_or_default();
        let node = resource.node.clone().unwrap_or_else(|| self.node.clone());
        let running = self.pve.lxc_status(&node, vmid).await? == "running";
        self.finish_setup(&node, vmid, resource.is_box(), running).await?;
        self.box_info(vmid).await
    }

    /// Tags a box, gives it the firewall group, and starts it. Proxmox
    /// checks tag changes against the container itself, not the pool given
    /// at create time, so the tag can only be set once the container is in
    /// the pool, where the service's pool permissions reach it.
    async fn finish_setup(&self, node: &str, vmid: u32, tagged: bool, running: bool) -> Result<(), WorkerError> {
        let base = format!("/nodes/{}/lxc/{vmid}", segment(node));
        if !tagged {
            let _: Value = self.pve.put(&format!("{base}/config"), &[("tags", TAG.into())]).await?;
        }
        self.isolate(&base).await?;
        if !running {
            let upid: String = self.pve.post(&format!("{base}/status/start"), &[]).await?;
            self.pve.wait_task(node, &upid, Duration::from_secs(120)).await?;
        }
        Ok(())
    }

    /// Turns on the container's firewall: nothing comes in, and only what
    /// the `proxbox` group allows goes out. Safe to repeat.
    async fn isolate(&self, base: &str) -> Result<(), WorkerError> {
        let options = [
            ("enable", "1".to_owned()),
            ("policy_in", "DROP".into()),
            ("policy_out", "DROP".into()),
            ("dhcp", "1".into()),
            ("macfilter", "1".into()),
        ];
        let _: Value = self.pve.put(&format!("{base}/firewall/options"), &options).await?;
        let rules: Vec<Value> = self.pve.get(&format!("{base}/firewall/rules"), &[]).await?;
        let has_group = rules.iter().any(|r| {
            r.get("type").and_then(Value::as_str) == Some("group")
                && r.get("action").and_then(Value::as_str) == Some(FIREWALL_GROUP)
        });
        if !has_group {
            let rule = [("type", "group".to_owned()), ("action", FIREWALL_GROUP.into()), ("enable", "1".into())];
            let _: Value = self.pve.post(&format!("{base}/firewall/rules"), &rule).await?;
        }
        Ok(())
    }

    /// Makes sure the image is on the image storage and returns its volume ID.
    async fn ensure_image(&self, image: &str) -> Result<String, WorkerError> {
        let storage = &self.settings.image_storage;
        let file = template_file(image);
        let volid = format!("{storage}:vztmpl/{file}.tar");
        let _held = self.image_locks.lock(&file).await;

        #[derive(Deserialize)]
        struct Content {
            volid: String,
        }
        let content_path = format!("/nodes/{}/storage/{}/content", segment(&self.node), segment(storage));
        let content: Vec<Content> = self.pve.get(&content_path, &[("content", "vztmpl".into())]).await?;
        if content.iter().any(|c| c.volid == volid) {
            return Ok(volid);
        }
        eprintln!("[image] pulling {image} into {volid}");
        let pull_path = format!("/nodes/{}/storage/{}/oci-registry-pull", segment(&self.node), segment(storage));
        let upid: String = self.pve.post(&pull_path, &[("reference", image.to_owned()), ("filename", file)]).await?;
        self.pve.wait_task(&self.node, &upid, Duration::from_secs(1200)).await?;
        Ok(volid)
    }

    async fn delete(&self, vmid: u32) -> Result<(), WorkerError> {
        self.local_box(vmid).await?;
        self.destroy(&self.node, vmid).await?;
        self.activity.forget(vmid);
        eprintln!("[delete] VMID {vmid}");
        Ok(())
    }

    /// Checks that `vmid` is a box (pool, tag and metadata) on this node and
    /// returns its metadata.
    async fn local_box(&self, vmid: u32) -> Result<BoxMeta, WorkerError> {
        let guests = self.pve.guests().await?;
        let resource = guests
            .into_iter()
            .find(|r| r.vmid == Some(vmid))
            .ok_or_else(|| err(ErrorKind::NotFound, format!("VMID {vmid} does not exist")))?;
        if !resource.is_box() {
            return Err(err(ErrorKind::Invalid, format!("VMID {vmid} is not a proxbox box")));
        }
        let node = resource.node.clone().unwrap_or_default();
        if node != self.node {
            return Err(err(ErrorKind::Invalid, format!("VMID {vmid} is on node {node}; send the request there")));
        }
        meta_of(&self.pve.lxc_config(&node, vmid).await?)
            .ok_or_else(|| err(ErrorKind::Invalid, format!("VMID {vmid} has no proxbox metadata")))
    }

    /// Stops (if running) and removes a container with its disks, and the
    /// create reservation that may still stand for it. Callers check first
    /// that the container is a box.
    async fn destroy(&self, node: &str, vmid: u32) -> Result<(), WorkerError> {
        let base = format!("/nodes/{}/lxc/{vmid}", segment(node));
        if self.pve.lxc_status(node, vmid).await? == "running" {
            let upid: String = self.pve.post(&format!("{base}/status/stop"), &[]).await?;
            self.pve.wait_task(node, &upid, Duration::from_secs(120)).await?;
        }
        let query = [("purge", "1".to_owned()), ("destroy-unreferenced-disks", "1".to_owned())];
        let upid: String = self.pve.delete(&base, &query).await?;
        self.pve.wait_task(node, &upid, Duration::from_secs(300)).await?;
        cluster::release(vmid);
        Ok(())
    }

    /// Pulls the image a create will use, so the front can report that step
    /// on its own. `None` is the default image.
    async fn prepare_image(&self, image: Option<String>) -> Result<(), WorkerError> {
        let image = image.unwrap_or_else(|| self.settings.default_image.clone());
        if !valid_image(&image) {
            return Err(err(ErrorKind::Invalid, format!("image {image:?} must be a registry reference with a tag")));
        }
        self.ensure_image(&image).await.map(drop)
    }

    /// Changes the CPU cores and memory of a running box, and grows its
    /// disk.
    async fn resize(&self, vmid: u32, request: &ResizeRequest) -> Result<BoxInfo, WorkerError> {
        let invalid = |m: String| Err(err(ErrorKind::Invalid, m));
        if request.cpu.is_none() && request.mem_gb.is_none() && request.disk_gb.is_none() {
            return invalid("give cpu, mem_gb or disk_gb".into());
        }
        if request.cpu == Some(0) {
            return invalid("cpu must be at least 1".into());
        }
        if request.mem_gb == Some(0) {
            return invalid("memory must be at least 1 GB".into());
        }
        self.local_box(vmid).await?;
        let base = format!("/nodes/{}/lxc/{vmid}", segment(&self.node));
        let config = self.pve.lxc_config(&self.node, vmid).await?;
        if let Some(disk) = request.disk_gb {
            let now = disk_gb(&config);
            if disk < now {
                return invalid(format!("the disk is {now} GB; disks only grow"));
            }
            if disk > now {
                // Under the create lock until the resize task has grown the
                // volume, so a create or resize elsewhere counts the new
                // size. A resize that outlasts the lock's limit finishes
                // outside it.
                let lock = CreateLock::acquire().await?;
                let deadline = tokio::time::Instant::now() + CreateLock::HOLD;
                let start = async {
                    self.check_room(disk - now, &cluster::reservations(unix_now())?).await?;
                    let upid: String = self
                        .pve
                        .put(&format!("{base}/resize"), &[("disk", "rootfs".into()), ("size", format!("{disk}G"))])
                        .await?;
                    Ok::<_, WorkerError>(upid)
                };
                let upid = tokio::time::timeout_at(deadline, start)
                    .await
                    .unwrap_or_else(|_| Err(err(ErrorKind::Failed, "checking the storage took too long; retry")))?;
                let wait = Duration::from_secs(600);
                let finished = tokio::time::timeout_at(deadline, self.pve.wait_task(&self.node, &upid, wait)).await;
                drop(lock);
                match finished {
                    Ok(result) => result?,
                    Err(_) => self.pve.wait_task(&self.node, &upid, wait).await?,
                }
            }
        }
        let mut form = Vec::new();
        if let Some(cpu) = request.cpu {
            form.push(("cores", cpu.to_string()));
        }
        if let Some(mem) = request.mem_gb {
            form.push(("memory", (u64::from(mem) * 1024).to_string()));
        }
        if !form.is_empty() {
            let _: Value = self.pve.put(&format!("{base}/config"), &form).await?;
        }
        eprintln!("[resize] VMID {vmid}: {request:?}");
        self.box_info(vmid).await
    }

    /// A new box with a full copy of box `vmid`'s disk, now or at a
    /// snapshot, on this node.
    async fn clone_box(&self, owner: &str, vmid: u32, request: &CloneRequest) -> Result<BoxInfo, WorkerError> {
        let source = self.local_box(vmid).await?;
        let config = self.pve.lxc_config(&self.node, vmid).await?;
        // Proxmox makes a full clone of a running container only from a
        // snapshot, so a clone of the box as it is now takes one for the
        // copy and deletes it after.
        let running = request.snapshot.is_none() && self.pve.lxc_status(&self.node, vmid).await? == "running";
        if let Some(snapshot) = &request.snapshot
            && !valid_snapshot_name(snapshot)
        {
            return Err(err(ErrorKind::Invalid, format!("{snapshot:?} is not a snapshot name")));
        }
        // The new box asks for what the source has, so the request checks
        // of create apply unchanged.
        let like = CreateRequest {
            request_id: request.request_id.clone(),
            name: request.name.clone(),
            cpu: config.get("cores").and_then(number).map_or(1, |n| n as u32),
            mem_gb: config.get("memory").and_then(number).map_or(1, |mb| (mb as u32).div_ceil(1024)),
            disk_gb: disk_gb(&config).max(1),
            image: Some(source.image.clone()),
            node: None,
            ttl_secs: request.ttl_secs,
            keep: request.keep,
            labels: request.labels.clone().unwrap_or_else(|| source.labels.clone()),
            user: source.user.clone(),
        };
        let plan = self.validate(&like)?;
        let lock = CreateLock::acquire().await?;
        let now = unix_now();
        let slot = tokio::time::timeout(CreateLock::HOLD, self.reserve_slot(owner, &like, now)).await;
        drop(lock);
        let newid = match slot {
            Err(_) => return Err(err(ErrorKind::Failed, "reserving a VMID took too long; retry")),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(Slot::Existing(resource))) => return self.finish_existing(resource).await,
            Ok(Ok(Slot::Reserved(newid))) => newid,
        };
        let id = meta::new_id();
        let box_meta = BoxMeta {
            v: meta::VERSION,
            id: id.clone(),
            owner: owner.to_owned(),
            request_id: like.request_id.clone(),
            image: source.image.clone(),
            created: now,
            lease_until: now + i64::try_from(plan.ttl_secs).unwrap_or(i64::MAX / 2),
            legacy_keep: false,
            ttl_secs: plan.ttl_secs,
            labels: like.labels.clone(),
            user: like.user.clone(),
        };
        let mut form = vec![
            ("newid", newid.to_string()),
            ("hostname", plan.hostname.unwrap_or_else(|| format!("box-{id}"))),
            ("pool", POOL.into()),
            ("full", "1".into()),
            ("storage", self.settings.rootfs_storage.clone()),
            ("description", box_meta.to_section()),
        ];
        let temporary = running.then(|| format!("proxbox-clone-{newid}"));
        if let Some(snapshot) = request.snapshot.as_ref().or(temporary.as_ref()) {
            form.push(("snapname", snapshot.clone()));
        }
        eprintln!("[clone] box {} (VMID {vmid}) to box {id} as VMID {newid} for {owner}", source.id);
        let snapshots = format!("/nodes/{}/lxc/{vmid}/snapshot", segment(&self.node));
        let cloned = async {
            if let Some(name) = &temporary {
                let form = [("snapname", name.clone()), ("description", "for a proxbox clone; deleted after".into())];
                let upid: String = self.pve.post(&snapshots, &form).await?;
                self.pve.wait_task(&self.node, &upid, Duration::from_secs(600)).await?;
            }
            let upid: String =
                self.pve.post(&format!("/nodes/{}/lxc/{vmid}/clone", segment(&self.node)), &form).await?;
            self.pve.wait_task(&self.node, &upid, Duration::from_secs(1800)).await
        }
        .await;
        // The snapshot goes once the clone is done or Proxmox refused it. After
        // a timeout or a 5xx answer the clone may still be reading it, so it
        // stays, and the box's owner can delete it with the snapshot commands.
        if let Some(name) = &temporary {
            if cloned.as_ref().err().is_none_or(PveError::refused) {
                let deleted = async {
                    let upid: String = self.pve.delete(&format!("{snapshots}/{}", segment(name)), &[]).await?;
                    self.pve.wait_task(&self.node, &upid, Duration::from_secs(600)).await
                }
                .await;
                if let Err(e) = deleted {
                    eprintln!("[clone] cannot delete snapshot {name} of VMID {vmid}: {e}");
                }
            } else {
                eprintln!("[clone] keeping snapshot {name} of VMID {vmid}: the clone's outcome is not known");
            }
        }
        // As for a create: the reservation goes at once only when Proxmox
        // refused and the VMID is still free.
        if let Err(e) = &cloned
            && e.refused()
            && matches!(self.pve.id_is_free(newid).await, Ok(true))
        {
            cluster::release(newid);
        }
        cloned?;
        // A clone copies the description, so set this box's own section;
        // the tag came with the copy only if Proxmox kept it.
        let base = format!("/nodes/{}/lxc/{newid}", segment(&self.node));
        let _: Value = self.pve.put(&format!("{base}/config"), &[("description", box_meta.to_section())]).await?;
        let tagged = self
            .pve
            .lxc_config(&self.node, newid)
            .await?
            .get("tags")
            .and_then(Value::as_str)
            .is_some_and(|t| t.split([';', ',', ' ']).any(|tag| tag == TAG));
        if let Err(e) = self.finish_setup(&self.node, newid, tagged, false).await {
            eprintln!("[clone] box {id} did not start; removing VMID {newid}: {}", e.message);
            if let Err(cleanup) = self.destroy(&self.node, newid).await {
                eprintln!("[clone] cannot remove VMID {newid}: {}", cleanup.message);
            }
            return Err(e);
        }
        self.box_info(newid).await
    }

    async fn snapshot(&self, vmid: u32, action: SnapshotAction) -> Result<(), WorkerError> {
        self.local_box(vmid).await?;
        let base = format!("/nodes/{}/lxc/{vmid}/snapshot", segment(&self.node));
        let name = match &action {
            SnapshotAction::Create { name, .. }
            | SnapshotAction::Rollback { name }
            | SnapshotAction::Delete { name } => name,
        };
        if !valid_snapshot_name(name) {
            return Err(err(
                ErrorKind::Invalid,
                format!(
                    "{name:?} is not a snapshot name: 2 to 40 letters, digits, '-' and '_', starting with a letter"
                ),
            ));
        }
        let upid: String = match &action {
            SnapshotAction::Create { name, description } => {
                if description.len() > 1024 || description.contains('\0') {
                    return Err(err(ErrorKind::Invalid, "the description is longer than 1 KiB"));
                }
                let form = [("snapname", name.clone()), ("description", description.clone())];
                self.pve.post(&base, &form).await?
            }
            SnapshotAction::Rollback { name } => {
                self.pve.post(&format!("{base}/{}/rollback", segment(name)), &[]).await?
            }
            SnapshotAction::Delete { name } => self.pve.delete(&format!("{base}/{}", segment(name)), &[]).await?,
        };
        self.pve.wait_task(&self.node, &upid, Duration::from_secs(1800)).await?;
        if let SnapshotAction::Rollback { .. } = action {
            // The rollback stops the box and puts back the config of that
            // time, lease included: start it and give it a full lease.
            if self.pve.lxc_status(&self.node, vmid).await? != "running" {
                let start: String =
                    self.pve.post(&format!("/nodes/{}/lxc/{vmid}/status/start", segment(&self.node)), &[]).await?;
                self.pve.wait_task(&self.node, &start, Duration::from_secs(120)).await?;
            }
            self.renew(vmid).await;
        }
        eprintln!("[snapshot] VMID {vmid}: {action:?}");
        Ok(())
    }

    async fn box_info(&self, vmid: u32) -> Result<BoxInfo, WorkerError> {
        let guests = self.pve.guests().await?;
        let resource = guests
            .into_iter()
            .find(|r| r.vmid == Some(vmid))
            .ok_or_else(|| err(ErrorKind::Failed, format!("VMID {vmid} disappeared after create")))?;
        let node = resource.node.clone().unwrap_or_default();
        let config = self.pve.lxc_config(&node, vmid).await?;
        let m = meta_of(&config).ok_or_else(|| err(ErrorKind::Failed, format!("VMID {vmid} lost its metadata")))?;
        let status = self.pve.lxc_status(&node, vmid).await?;
        Ok(box_info(&m, vmid, &node, &config, status, self.settings.max_age_secs))
    }
}

fn transferred(t: Transferred) -> WorkerReply {
    WorkerReply::Transferred { path: t.path, size: t.size, sha256: t.sha256, mode: t.mode, file_size: t.file_size }
}

/// Builds the API view of a box from its own config and live status, not
/// from the cluster resource cache.
pub fn box_info(
    m: &BoxMeta,
    vmid: u32,
    node: &str,
    config: &HashMap<String, Value>,
    status: String,
    max_age_secs: u64,
) -> BoxInfo {
    BoxInfo {
        id: m.id.clone(),
        name: config.get("hostname").and_then(Value::as_str).unwrap_or_default().to_owned(),
        vmid,
        node: node.to_owned(),
        status,
        image: m.image.clone(),
        created: m.created,
        lease_until: (!m.legacy_keep).then(|| m.lease_until.min(m.age_end(max_age_secs))),
        ttl_secs: m.ttl(),
        max_age_secs,
        cpu: config.get("cores").and_then(number).map_or(0, |n| n as u32),
        mem_gb: config.get("memory").and_then(number).map_or(0, |mb| (mb as u32).div_ceil(1024)),
        disk_gb: disk_gb(config),
        labels: m.labels.clone(),
        user: m.user.clone(),
        owner: m.owner.clone(),
    }
}

/// A config value Proxmox sends as a number or a numeric string.
fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

/// `pvesh get PATH` as JSON. The worker runs as root, so this sees every
/// guest's volumes; the service token sees only those of guests it may audit.
async fn pvesh_get(path: &str) -> Result<Value, WorkerError> {
    let failed = |m: String| err(ErrorKind::Failed, format!("pvesh get {path}: {m}"));
    let out = tokio::process::Command::new("pvesh")
        .args(["get", path, "--output-format", "json"])
        .output()
        .await
        .map_err(|e| failed(e.to_string()))?;
    if !out.status.success() {
        return Err(failed(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| failed(e.to_string()))
}

/// Size of the root disk in GB, from `rootfs: local-lvm:vm-100-disk-0,size=12G`.
fn disk_gb(config: &HashMap<String, Value>) -> u32 {
    let rootfs = config.get("rootfs").and_then(Value::as_str).unwrap_or_default();
    let Some(size) = rootfs.split(',').find_map(|part| part.strip_prefix("size=")) else { return 0 };
    let (digits, unit) = size.split_at(size.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(size.len()));
    let n: f64 = digits.parse().unwrap_or(0.0);
    let gb = match unit {
        "T" => n * 1024.0,
        "M" => n / 1024.0,
        "K" => n / (1024.0 * 1024.0),
        _ => n,
    };
    gb.ceil() as u32
}

/// Labels: at most 32, keys 1 to 63 of `a-z`, `0-9`, `.`, `_`, `-` and `/`,
/// values at most 255 printable characters.
pub fn validate_labels(labels: &std::collections::BTreeMap<String, String>) -> Result<(), String> {
    if labels.len() > 32 {
        return Err("give at most 32 labels".into());
    }
    for (key, value) in labels {
        let key_ok = !key.is_empty()
            && key.len() <= 63
            && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-/".contains(&b));
        if !key_ok {
            return Err(format!("label key {key:?} must be 1 to 63 of a-z, 0-9, '.', '_', '-' and '/'"));
        }
        if value.len() > 255 || value.chars().any(char::is_control) {
            return Err(format!("the value of label {key} must be at most 255 printable characters"));
        }
    }
    Ok(())
}

/// A user name or numeric uid, as `exec --user` takes it.
pub fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 32
        && !user.starts_with('-')
        && user.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// A Proxmox snapshot name: 2 to 40 of letters, digits, `-` and `_`,
/// starting with a letter.
pub fn valid_snapshot_name(name: &str) -> bool {
    (2..=40).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The proxbox metadata in a container config, if any.
pub fn meta_of(config: &HashMap<String, Value>) -> Option<BoxMeta> {
    BoxMeta::from_description(config.get("description").and_then(Value::as_str).unwrap_or_default())
}

pub fn unix_now() -> i64 {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default();
    i64::try_from(secs).unwrap_or(i64::MAX)
}

/// Template file name for an image, in the form Proxmox keeps unchanged.
fn template_file(image: &str) -> String {
    let safe: String =
        image.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    format!("proxbox-{safe}")
}

/// An OCI reference with an explicit tag, using only the characters the
/// Proxmox pull API accepts.
fn valid_image(image: &str) -> bool {
    let Some((repository, tag)) = image.rsplit_once(':') else { return false };
    let tag_ok =
        !tag.is_empty() && tag.len() <= 128 && tag.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    let repo_ok = !repository.is_empty()
        && !repository.ends_with('/')
        && repository.chars().all(|c| c.is_ascii_alphanumeric() || "._-/:".contains(c));
    tag_ok && repo_ok && !tag.contains('/')
}

fn valid_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    //! Ways request validation could fail, written before these tests:
    //! 1. an image without a tag reaches Proxmox and fails late;
    //! 2. a registry port is mistaken for a tag (`host:5000/img`);
    //! 3. shell or path characters in a name or image are accepted;
    //! 4. two images map to the same template file and share a cache entry.

    use super::*;

    #[test]
    fn images_need_a_tag() {
        assert!(valid_image("debian:trixie"));
        assert!(valid_image("docker.io/library/debian:trixie"));
        assert!(valid_image("registry.example.com:5000/team/img:1.2"));
        assert!(!valid_image("debian"));
        assert!(!valid_image("registry.example.com:5000/team/img"));
        assert!(!valid_image("debian:trixie; rm -rf /"));
        assert!(!valid_image("debian:"));
    }

    #[test]
    fn hostnames_are_dns_labels() {
        assert!(valid_hostname("build-1"));
        assert!(!valid_hostname("Build"));
        assert!(!valid_hostname("-a"));
        assert!(!valid_hostname("a.b"));
        assert!(!valid_hostname(&"a".repeat(64)));
    }

    #[test]
    fn template_files_differ_per_image() {
        assert_eq!(template_file("docker.io/library/debian:trixie"), "proxbox-docker.io_library_debian_trixie");
        assert_ne!(template_file("a/b:c"), template_file("a/b:d"));
    }
}
