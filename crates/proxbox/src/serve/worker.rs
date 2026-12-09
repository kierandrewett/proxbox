//! The root half of `proxbox serve`. It holds the service token and makes
//! every change to Proxmox. It accepts only the typed requests in `ipc`.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proxbox_api::meta::{self, BoxMeta};
use proxbox_api::pve::{Pve, PveError, Resource, segment};
use proxbox_api::types::{BoxInfo, CreateRequest, ExecRequest, FIREWALL_GROUP, POOL, PullRequest, PushRequest, TAG};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot};

use super::attach;
use super::boxfs::{self, BoxRoot, Transferred};
use super::cluster::{self, CreateLock, Reservation};
use super::fdpass::{self, FdInbox};
use super::ipc::{ErrorKind, WorkerError, WorkerOp, WorkerReply, err};
use super::lease::{Activity, Seen};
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
    memory_mb: u64,
}

/// What a create finds under the cluster lock.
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
        }
    }

    /// The online node with the most free memory. The local node wins a tie,
    /// so a cluster of one never forwards.
    async fn place(&self) -> Result<String, WorkerError> {
        let nodes: Vec<Resource> = self.pve.get("/cluster/resources", &[("type", "node".into())]).await?;
        let free = |r: &Resource| r.maxmem.unwrap_or(0).saturating_sub(r.mem.unwrap_or(0));
        nodes
            .iter()
            .filter(|r| r.kind == "node" && r.status.as_deref() == Some("online"))
            .filter_map(|r| r.node.as_ref().map(|name| (free(r), *name == self.node, name)))
            .max()
            .map(|(_, _, name)| name.clone())
            .ok_or_else(|| err(ErrorKind::Failed, "Proxmox lists no online node"))
    }

    async fn exec(&self, id: u64, vmid: u32, request: &ExecRequest) -> Result<WorkerReply, WorkerError> {
        // Take the descriptors first, so they never wait unclaimed.
        let kind = if request.tty.is_some() { fdpass::Kind::Terminal } else { fdpass::Kind::Pipe };
        let stdio = self.fds.take(id, 3, kind).await?;
        attach::validate(request)?;
        let root = self.open_box(vmid).await?;
        let user = root.user(request.user.as_deref()).await?;
        drop(root);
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

    async fn push(&self, id: u64, vmid: u32, request: PushRequest) -> Result<Transferred, WorkerError> {
        let data = self.data_socket(id).await?;
        boxfs::check_box_path(&request.path)?;
        if request.sha256.len() != 64 || !request.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(err(ErrorKind::Invalid, "sha256 must be 64 hex digits".to_owned()));
        }
        let root = self.open_box(vmid).await?;
        let hold = self.activity.hold(vmid);
        self.renew(vmid).await;
        let PushRequest { path, name, mode, size, sha256 } = request;
        let done = root.push(path, name, mode, size, sha256.to_ascii_lowercase(), data).await;
        drop(hold);
        self.renew(vmid).await;
        let done = done?;
        eprintln!("[push] VMID {vmid}: {} ({} bytes)", done.path, done.size);
        Ok(done)
    }

    async fn pull(&self, id: u64, vmid: u32, request: PullRequest) -> Result<Transferred, WorkerError> {
        let data = self.data_socket(id).await?;
        boxfs::check_box_path(&request.path)?;
        let root = self.open_box(vmid).await?;
        let hold = self.activity.hold(vmid);
        self.renew(vmid).await;
        let done = root.pull(request.path, data).await;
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

    async fn write_lease(&self, vmid: u32) -> Result<(), WorkerError> {
        let config = self.pve.lxc_config(&self.node, vmid).await?;
        let Some(mut m) = meta_of(&config) else { return Ok(()) };
        let ttl = m.ttl();
        let until = unix_now().saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX / 2));
        if m.keep || until - m.lease_until < LEASE_WRITE_SECS {
            return Ok(());
        }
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
            let last_used = match self.activity.seen(vmid) {
                Seen::Busy => continue,
                Seen::IdleSince(t) => Some(t),
                Seen::Never => None,
            };
            if m.keep || unix_now() < m.lease_end(last_used) {
                continue;
            }
            eprintln!("[reaper] box {} (VMID {vmid}, owner {}) is past its idle lease; deleting", m.id, m.owner);
            match self.destroy(node, vmid).await {
                Ok(()) => self.activity.forget(vmid),
                Err(e) => eprintln!("[reaper] cannot delete VMID {vmid}: {}", e.message),
            }
        }
        Ok(())
    }

    /// The socket a push or pull request carried, in blocking mode for the
    /// file thread.
    async fn data_socket(&self, id: u64) -> Result<UnixStream, WorkerError> {
        let fd = self.fds.take(id, 1, fdpass::Kind::Socket).await?.pop().expect("take returns the count asked for");
        let socket = UnixStream::from(fd);
        socket.set_nonblocking(false).map_err(|e| err(ErrorKind::Failed, format!("bad data socket: {e}")))?;
        Ok(socket)
    }

    /// The root of a running box on this node.
    async fn open_box(&self, vmid: u32) -> Result<BoxRoot, WorkerError> {
        self.local_box(vmid).await?;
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
        BoxRoot::open(vmid, pid)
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

        // The cluster lock covers the request check, the quota check and the
        // VMID choice, on every node, so two requests cannot both see room
        // for one box. The cluster filesystem may drop a lock after 120
        // seconds, so the work under it is cut off well before that, as
        // Proxmox's own cfs_lock does. The reservation written under it
        // stands for the box until the container exists.
        let lock = CreateLock::acquire().await?;
        let now = unix_now();
        let slot = tokio::time::timeout(CreateLock::HOLD, self.reserve_slot(owner, request, now)).await;
        drop(lock);
        let vmid = match slot {
            Err(_) => {
                return Err(err(
                    ErrorKind::Failed,
                    format!("the quota check took over {} seconds; retry", CreateLock::HOLD.as_secs()),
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
            keep: request.keep,
            ttl_secs: plan.ttl_secs,
        };

        let hostname = plan.hostname.unwrap_or_else(|| format!("box-{id}"));
        let settings = &self.settings;
        let form = [
            ("vmid", vmid.to_string()),
            ("ostemplate", template),
            ("hostname", hostname),
            ("cores", request.cpu.to_string()),
            ("memory", (request.mem_gb * 1024).to_string()),
            ("swap", "0".into()),
            ("rootfs", format!("{}:{}", settings.rootfs_storage, request.disk_gb)),
            ("net0", format!("name=eth0,bridge={},ip=dhcp,firewall=1", settings.vnet)),
            ("unprivileged", "1".into()),
            ("features", "nesting=1".into()),
            ("pool", POOL.into()),
            ("description", box_meta.to_line()),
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
        // other quota checks read is a cache, and it can miss the new box for
        // a few seconds. Checks count a reservation once its box is listed,
        // as that box; deleting the box removes it, or it expires. It goes
        // at once only when the task failed and Proxmox removed what it made.
        // An unanswered request or a task still running may yet make the
        // container, so that reservation stays too.
        if let Err(PveError::Task { .. }) = &created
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
    /// request, or a quota check and a reserved VMID for a new one.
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
        // Reservations whose container is listed count once, as the box.
        let pending: Vec<&Reservation> = reserved
            .iter()
            .filter(|r| r.owner == owner && !owned.iter().any(|o| o.resource.vmid == Some(r.vmid)))
            .collect();
        self.check_quota(owner, &owned, &pending, request)?;
        let vmid = self.free_vmid(&reserved).await?;
        cluster::reserve(&Reservation {
            vmid,
            owner: owner.to_owned(),
            request_id: request.request_id.clone(),
            mem_gb: request.mem_gb,
            node: self.node.clone(),
            until: now + cluster::RESERVATION_SECS,
        })?;
        Ok(Slot::Reserved(vmid))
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

    /// Refuses a create that would take `owner` past the box count or total
    /// memory limit. `pending` are the owner's boxes still being created.
    fn check_quota(
        &self,
        owner: &str,
        owned: &[Owned],
        pending: &[&Reservation],
        request: &CreateRequest,
    ) -> Result<(), WorkerError> {
        let s = &self.settings;
        let count = u32::try_from(owned.len() + pending.len()).unwrap_or(u32::MAX);
        if count >= s.max_boxes_per_token {
            return Err(err(
                ErrorKind::Quota,
                format!("{owner} has {count} boxes; the limit is {}. Delete one first", s.max_boxes_per_token),
            ));
        }
        let pending_mb: u64 = pending.iter().map(|r| u64::from(r.mem_gb) * 1024).sum();
        let used_gb = (owned.iter().map(|o| o.memory_mb).sum::<u64>() + pending_mb).div_ceil(1024);
        let limit = u64::from(s.max_mem_gb_per_token);
        if used_gb + u64::from(request.mem_gb) > limit {
            return Err(err(
                ErrorKind::Quota,
                format!(
                    "{owner} has {used_gb} GB of memory in boxes; {} GB more would pass the limit of {limit} GB",
                    request.mem_gb
                ),
            ));
        }
        Ok(())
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
        if !(1..=s.max_cpu).contains(&request.cpu) {
            return invalid(format!("cpu must be between 1 and {}", s.max_cpu));
        }
        if !(1..=s.max_mem_gb).contains(&request.mem_gb) {
            return invalid(format!("memory must be between 1 and {} GB", s.max_mem_gb));
        }
        if !(1..=s.max_disk_gb).contains(&request.disk_gb) {
            return invalid(format!("disk must be between 1 and {} GB", s.max_disk_gb));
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
        let ttl_secs = request.ttl_secs.unwrap_or(s.default_ttl_secs);
        if !(60..=30 * 86_400).contains(&ttl_secs) {
            return invalid("ttl must be between 1 minute and 30 days".into());
        }
        Ok(Plan { image, hostname: request.name.clone(), ttl_secs })
    }

    /// Every container in the pool that `owner` made, tagged or not: a
    /// create may have stopped before tagging, and it still counts.
    async fn owned_by(&self, owner: &str) -> Result<Vec<Owned>, WorkerError> {
        let mut owned = Vec::new();
        for resource in self.pve.guests().await?.into_iter().filter(Resource::in_pool) {
            let (Some(node), Some(vmid)) = (&resource.node, resource.vmid) else { continue };
            let config = self.pve.lxc_config(node, vmid).await?;
            if let Some(meta) = meta_of(&config)
                && meta.owner == owner
            {
                let memory_mb = config.get("memory").and_then(Value::as_u64).unwrap_or(0);
                owned.push(Owned { resource, meta, memory_mb });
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

    /// Checks that `vmid` is a box (pool, tag and metadata) on this node.
    async fn local_box(&self, vmid: u32) -> Result<(), WorkerError> {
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
        if meta_of(&self.pve.lxc_config(&node, vmid).await?).is_none() {
            return Err(err(ErrorKind::Invalid, format!("VMID {vmid} has no proxbox metadata")));
        }
        Ok(())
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
        Ok(box_info(&m, vmid, &node, &config, status))
    }
}

fn transferred(t: Transferred) -> WorkerReply {
    WorkerReply::Transferred { path: t.path, size: t.size, sha256: t.sha256, mode: t.mode }
}

/// Builds the API view of a box from its own config and live status, not
/// from the cluster resource cache.
pub fn box_info(m: &BoxMeta, vmid: u32, node: &str, config: &HashMap<String, Value>, status: String) -> BoxInfo {
    BoxInfo {
        id: m.id.clone(),
        name: config.get("hostname").and_then(Value::as_str).unwrap_or_default().to_owned(),
        vmid,
        node: node.to_owned(),
        status,
        image: m.image.clone(),
        created: m.created,
        lease_until: (!m.keep).then_some(m.lease_until),
    }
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
