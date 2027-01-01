# Spec: proxbox

Status: phases 1 to 5 are released, latest 0.11.0 (install, `init`, `login`,
`create`, `list`, `delete`, `exec`, `push`, `pull`, leases, reaper, `sweep`,
firewall groups, forwarding between nodes, placement, a create lock across a
cluster, MCP at `/mcp`, `proxbox mcp` and `proxbox mcp --listen`, `exec -t`
and `shell` without reattach). 0.7.0 adds what a review of agents' first
MCP use asked for: file transfer in the box's namespaces with users,
directories, archives and files of any size; background jobs; `cwd` and
`env` for exec; labels; `info`; resize, clone and snapshots; create steps;
structured MCP output. 0.7.1 stops finished jobs filling the job limit.
0.8.0 lists the boxes of every token of the caller's Proxmox user, and box
metadata is a checked `key = value` section in the Notes. 0.8.1 mounts box
root disks with `discard`, so deleted files free thin storage. 0.9.0 removes
the per-token quotas and the largest-box settings; `info` reports usage only.
0.9.1 checks a new disk against the storage's real free space. 0.10.0
removes `--keep`: every box has an idle lease of at most 4 days. 0.10.1
refuses a ttl over 4 days in the client and explains a removed `--keep`.
0.10.2 finds the box of a request without reading every box one by one.
0.11.0 deletes every box at a maximum age (`max_age_secs`, 1 day by
default), however much it is used; no lease runs past it.

## Objective

proxbox gives people and AI agents disposable Linux boxes on their own Proxmox
VE nodes, through a small, script-friendly command surface:

```text
proxbox login URL
proxbox create [--name N] [--cpu 2] [--mem 4] [--disk 12] [--image IMAGE] [--node NODE] [--ttl 6h]
               [--label K=V]... [--user U] [--request-id ID]
proxbox exec ID [-it | -d] [--user U] [--timeout S] [-w DIR] [-e K=V]... [--] COMMAND...
proxbox jobs ID | logs [-f] ID JOB | kill ID JOB
proxbox push ID [-r | --extract] [--user U] [-p] [--mode M] LOCAL REMOTE
proxbox pull ID [-r] [--user U] REMOTE LOCAL
proxbox shell ID [--user U]
proxbox resize ID [--cpu N] [--mem GB] [--disk GB]
proxbox clone ID [--snapshot S] [--name N]
proxbox snapshot list|create|rollback|delete ID [NAME]
proxbox delete ID
proxbox list [--label K=V]...
proxbox sweep [--label K=V]...
proxbox info
proxbox mcp [--listen ADDR] [--disable-tool TOOL]...
```

The same operations are MCP tools, so an AI agent with no local machine can use
boxes through any MCP client or gateway.

Success means: `apt install proxbox` on a Proxmox VE node and one `proxbox
init` per cluster is the whole install. `create` returns an ID in under 30
seconds from a cached image, `exec` behaves like a local command (output, exit
code, no time cap), files move both ways with checksum verification, idle boxes
are reaped, and an AI agent can do the same through MCP.

## Principles

- **One binary, one package.** `proxbox` is the node service, the CLI and the
  MCP server. There is no separate server, helper, relay or guest agent.
- **Every node is equal.** Each node runs the service. Any node accepts any
  request and forwards it to the node that holds the box, as the Proxmox API
  does. A standalone node is a cluster of one.
- **Proxmox is the control plane.** Users, API tokens, permissions, pools,
  certificates, cluster membership, networking, images and box state all come
  from Proxmox. proxbox adds only what Proxmox cannot do: run commands and move
  files inside a container.
- **Nothing in the box.** Boxes run plain OCI images. proxbox reaches them from
  the host.

## Non-goals

- Saved environments built inside proxbox. Reusable environments are OCI
  images built from Dockerfiles in CI; within one cluster, `clone` and
  snapshots copy a box that is already set up.
- Ansible recipes, desktops, VNC, port forwarding.
- Federation across separate Proxmox clusters. The CLI keeps one named context
  (URL and token) per cluster and `--context` selects one.
- Proxmox Datacenter Manager. Version 1.1.7 documents no container create or
  destroy, so it cannot be a backend.
- gVisor or VMs. Boxes are unprivileged LXC with resource caps.

## Architecture

```mermaid
flowchart LR
  CLI["proxbox CLI"] -- "HTTPS, user token" --> F1
  AI["AI agent via MCP gateway"] -- "MCP over HTTPS" --> F1
  subgraph A["node A"]
    F1["front<br/>user proxbox"] -- "socketpair" --> W1["worker<br/>root, service token"]
    F1 -- "check user token" --> P1["Proxmox API<br/>+ /etc/pve"]
    W1 -- "create, delete" --> P1
    W1 -- "exec, files" --> B1["box"]
  end
  subgraph B["node B"]
    F2["front"] --> W2["worker"] --> B2["box"]
  end
  F1 -- "forward, mTLS" --> F2
  P1 -. "/etc/pve shared<br/>in a cluster" .- B
```

### The service on a node

`proxbox.service` runs `proxbox serve` on every Proxmox node. It mirrors the
`pveproxy`/`pvedaemon` split inside one binary:

| Process | Runs as | Does |
| --- | --- | --- |
| front | system user `proxbox` | TLS listener, authentication, routing, forwarding to other nodes, MCP endpoint, sessions |
| worker | root, child of front over a socketpair | holds the service token; creates and deletes boxes; `attach`, `push`, `pull` into proxbox containers on this node; reaps this node's expired boxes |

The worker accepts only typed requests. Except for `create`, each names a VMID
on its own node that is in the `proxbox` pool and carries the `proxbox` tag.
The only host programs it starts are `/usr/bin/lxc-attach`, with fixed
options and the caller's argv after `--`, never through a shell, and itself as
the file helper (`proxbox __boxfs`). It never gives the service token to the
front.

### Identity and permissions

- **TLS:** the service uses the node's Proxmox certificate (the custom or ACME
  certificate if set, else the one the cluster CA signed). Clients trust a node
  the same way they trust its web UI. The worker checks the certificate files
  once a minute; when one changes (an ACME renewal, `pvecm updatecerts`) the
  service exits and systemd starts it again with the new one, because other
  nodes pin the certificates `/etc/pve` lists. Running streams end then.
- **Clients:** authenticate with a Proxmox API token. The service checks the
  token and reads its privileges by calling the local Proxmox API with it.
- **Users get no container config rights.** The `ProxboxUser` role holds only
  `VM.Audit`, `VM.Console` and `Pool.Audit`. Users cannot edit a box's tags,
  description or resources, so they cannot change its owner or lease or hide
  it from the reaper.
- **The service makes every change.** `proxbox init` creates the Proxmox user
  `proxbox@pve` and an API token for it, limited to the `proxbox` pool, the
  image storage and the proxbox network. The token lives in `/etc/pve/priv`,
  which only root can read, so only the worker uses it. Proxmox task logs name
  `proxbox@pve`; the service journal records the requesting token for every
  create and delete.
- **Who may do what:** `create`, `list` and `sweep` need the `ProxboxUser`
  privileges on `/pool/proxbox`. `exec`, `push`, `pull`, `shell` and `delete`
  need `VM.Console` on the container and the caller's token must be the owner
  recorded in the box description.
- **Between nodes:** mutual TLS. The calling front presents its node's
  certificate that the cluster CA signed and trusts only the certificates
  `/etc/pve/nodes/<peer>/` lists for the peer. The peer accepts the
  `proxbox-forwarded-by` header only on a connection whose client
  certificate is one of the nodes' certificates in `/etc/pve`; the header
  without one is refused with 403. Node certificates are issued for server
  use only (checked on Proxmox VE 9.3), so a standard client certificate
  check against the CA would refuse them; the fingerprint list is the check.
  The caller's token travels with the request and the peer checks it as for
  any request. A forwarded request is never forwarded again. Peers and their
  addresses come from the cluster member list.
- **Setup:** `proxbox init` creates the pool, the role, the service user and
  token, and the network once per cluster. Granting a user `ProxboxUser` on
  `/pool/proxbox` is all the access setup there is.

### Box state

The container's own Proxmox config is the only state:

- tag `proxbox`, and membership of the `proxbox` pool;
- a section at the end of the description (the Notes in the web UI): a
  fenced block named `proxbox` with one `key = value` line each for the
  format version, box ID, owner (token ID), request ID, image, created and
  lease expiry as UTC times, lease length, default user and
  `label.<key>` labels, then `sha256` over the lines above it. A value that
  is empty, holds control characters, or starts or ends with a space or
  starts with `"` is a JSON string. A section that fails its checksum,
  repeats or does not know a key, or a second section, makes the container
  "not a box". Notes above the section stay as they are.
- Nodes before 0.8 wrote one line, `proxbox: {...}`, with the same fields as
  JSON. Newer nodes read it and replace it with a section at the first lease
  renewal. Older nodes cannot read a section, so upgrade every node of a
  cluster together.
- Nodes before 0.10 could mark a box `keep = true`: never deleted for being
  idle. 0.10 reads the mark and never writes it. The reaper gives such a box
  a 4-day lease from the first time it sees it, once; after that the box is
  ordinary and is deleted after 4 idle days.

Only the service writes these fields; users have no privilege to edit them.
Proxmox replicates container configs across the cluster, so every node sees
every box. There are no state files and no event log. `create` is idempotent
on the request ID: a retry finds the existing container by its description and
continues from its current state.

### Box creation

1. The front picks a node: `--node`, else the online node with the highest
   free memory times idle CPU share (`mem_free * (1 - cpu_load)`, the load
   capped at 0.95) from the cluster resource list, the local node winning a
   tie. A create for another node goes to that node.
2. Ensures the image is cached on that node with Proxmox `oci-registry-pull`.
3. The worker creates the container with the service token, in the `proxbox`
   pool on the proxbox network, with caps and description, untagged and
   stopped. The root disk mounts with `discard`, so deleted files free their
   blocks on thin storage at once; a full clone keeps the option. Proxmox
   checks tag changes against the container path only, so the tag is set
   next, once pool permissions reach the container.
4. Starts it and waits for Proxmox to report it running. If tagging or
   starting fails, the worker removes the container.

A client that sends `Accept: application/x-ndjson` gets one JSON line per
step (the image, then the create) and then the box or the error; the front
asks the worker for the image step on its own so it can report it. The work
goes on if the client leaves, so a retry with the same request ID finds the
box. The MCP `create_box` gives up after 45 seconds with a message to call
again with that request ID, below the 60 seconds many gateways allow a call.

Status and name always come from the container (`status/current` and its
config). `/cluster/resources` is a cache refreshed every few seconds and is
used only to find boxes.

**Resize** sets `cores` and `memory` and grows the root disk with Proxmox
`resize`; disks never shrink. A running box sees the new CPU count within
about 10 seconds:
Proxmox's `pvestatd` sets its CPU set from `cores` on that cycle. **Clone**
is a full Proxmox clone on the same node, of the box now or of one of its
snapshots, with a new box ID and metadata; it takes a VMID reservation like a
create. Proxmox makes a full clone of a
running container only from a snapshot, so a clone of a running box takes a
snapshot `proxbox-clone-VMID` and deletes it after; if the clone's outcome
is unknown (a timeout, a 5xx answer) the snapshot stays, as the clone may
still read it. A reservation goes before it expires only when Proxmox
refused (a failed task or a 4xx answer) and the VMID is free. **Snapshots**
are Proxmox container snapshots; a rollback stops the box, restores it,
starts it and gives it a full lease, because the restored description holds
an old one. Clones of running boxes and snapshots need storage that can
snapshot (LVM-thin, ZFS). The service role has `VM.Clone`, `VM.Snapshot` and
`VM.Snapshot.Rollback` from 0.7; `init` adds them.

### Exec, files and shell

- **exec:** the worker starts `lxc-attach -n VMID --clear-env --uid U --gid G
  -v HOME=.. -v USER=.. -v LOGNAME=.. -v TERM=.. [-v NAME=VALUE ...] --
  ARGV...`, with `TERM=dumb` unless the client asks for a terminal, and the
  request's `env` as further `-v` options. `lxc-attach` has no working
  directory option, so with `cwd` the argv is `/bin/sh -c 'cd "$1" || exit
  125; shift; exec "$@"' proxbox-cwd DIR ARGV...`: the directory and the
  command are arguments, never part of the script. The user is the
  request's, else the box's default user, else root. LXC applies
  the container's AppArmor profile, seccomp filter, cgroup and capability
  limits, as it does for `pct exec`; proxbox does not reimplement them.
  `--clear-env` keeps the image's configured environment, PATH included.
  The front creates the command's stdin, stdout and stderr pipes and passes
  them to the worker with `SCM_RIGHTS` over a second, `SOCK_SEQPACKET`,
  socketpair, so output never passes through the worker. Output and the
  exit code stream back over WebSocket.
- **jobs:** `POST /api/v1/boxes/{key}/jobs` starts an exec whose pipes the
  front of the box's node reads into memory instead of a WebSocket, and
  answers at once with the job. Each stream keeps its last 8 MiB; a read
  (`GET .../jobs/{job}?stdout_offset=&stderr_offset=&wait=`) returns at most
  1 MiB of each from offsets counted from the start of the stream, waits up
  to 30 seconds for something new, and says where each stream ends. A kill
  cancels the worker request, which stops the process group as below. Jobs
  live in the front: a service restart loses them and their output, and the
  command may go on in the box. Each token may hold 64 jobs per node, which
  bounds the output kept in memory. At 64, a new job makes room by
  forgetting the token's oldest finished job; only 64 running jobs refuse a
  new one, with 429 `quota`, checked before the command starts. A finished
  job is also forgotten an hour after it ended. The MCP `exec` runs every
  command as a job and waits up to `wait_secs` (45 by default) for it.
- **stopping an exec:** signals to `lxc-attach` do not reach the command in
  the box (checked on Proxmox VE 9.3: it keeps running after `lxc-attach`
  dies). `lxc-attach` therefore starts in a new process group, which the
  command inherits. A timeout or a client disconnect sends SIGTERM to the
  group, then SIGKILL after 2 seconds, before the group leader is reaped.
- **push, pull:** no program runs inside the box. The worker opens the
  user and mount namespaces of the container's init (`/proc/PID/ns/user`
  and `ns/mnt`), checks that the PID is in the container's cgroup, then
  starts a file helper: itself, `proxbox __boxfs`, with those namespaces and
  the data socket as descriptors. Before it touches a path the helper joins
  the box's user namespace, then its mount namespace, so `/` is the box's
  root, and takes the IDs of the box user the request names (root by
  default). As root of the box it holds capabilities only in the box's user
  namespace: it can open what root in the box can open, files in other
  users' 0700 directories included, as `exec` can. Host-owned files the box
  can see, such as `/proc/kcore` and `/proc/sys`, belong to IDs the box does
  not map, so no capability in the box overrides their permissions. Paths
  and symbolic links resolve in the box's mount namespace and cannot leave
  it; `/proc/1` there is the box's own init. Joining a user namespace needs
  a single-threaded process, so the helper is a new process that runs before
  any thread starts. As any other user, the helper has no capabilities and
  the file permissions in the box decide.
- A push writes a hidden temporary file next to the target and renames it
  into place after the size and SHA-256 match; a pull ends with the
  SHA-256, which the client checks before renaming its own temporary file.
  A push can make missing parent directories (`parents`), as the writing
  user. It can carry an archive (tar, tar.gz or tar.xz) to unpack into a
  directory; files then belong to the writing user, not to the IDs in the
  archive. A pull can send a directory as such an archive. The CLI moves
  directories this way (`push -r`, `pull -r`) and streams files of any size.
- MCP calls carry at most 16 MiB. A larger push goes in parts: each names
  an upload and its offset; the box keeps the parts in
  `.proxbox-upload-<name>` next to the target and moves the file into place
  with the last part, which must carry the whole file's SHA-256: the part
  checksums cannot show that no part is missing, and a gap would read as
  zeros. A part at offset 0 starts the upload from empty. A larger
  pull goes in ranges (`offset`, `length`); each answer gives the whole
  file's size.
- **exec -t:** the client sends its window size and `TERM` in the request.
  The front opens a pty and passes the slave three times as the command's
  streams. The worker starts `lxc-attach` in a new session with the slave as
  its controlling terminal; lxc-attach then opens a terminal in the box and
  copies between the two. A `Resize` message sets the size on the master, so
  lxc-attach gets SIGWINCH and resizes the terminal in the box. Output and
  errors arrive together as standard output. The client puts its own
  terminal in raw mode, so Ctrl-C and other keys reach the box. Stopping it
  signals lxc-attach's session; the command in the box gets SIGHUP when its
  terminal closes. Nodes before 0.6.0 ignore the terminal, so the client
  checks the node version first.
- **shell:** `exec -t` with a login shell: bash when the image has it, else
  sh. Not built yet: the owning node keeping the pty for 10 minutes after a
  disconnect, so `proxbox shell ID` reattaches.

### Lifecycle and reaping

```mermaid
stateDiagram-v2
  [*] --> creating
  creating --> running
  creating --> failed
  failed --> creating: create retried
  running --> deleting: delete, sweep, reaper
  failed --> deleting
  deleting --> [*]
```

- **Activity** is a lease. Every `create`, `exec`, `push`, `pull` and `shell`
  call renews it; a running `exec`, background job or attached `shell` holds
  it open. Processes started in the box by other means do not count; they
  keep their box only with a longer `--ttl`. No box is ever exempt from its
  lease: since 0.10 nodes refuse `keep` in create and clone requests.
- Lease writes to the container description happen only when they move the
  lease end by at least a minute, so a busy box causes at most one write a
  minute. The worker also keeps the last use of each box, and its running
  calls, in memory; the reaper takes the later of the two, so a box used
  since the last write is never reaped early. After a service restart only
  the description counts, which can be up to a minute behind.
- The lease length is stored with the box (`ttl_secs`, default 6 hours,
  between 1 minute and the maximum box age; a longer length stored by an
  older node counts as 4 days). Boxes made by 0.1 have no such field; their
  length is the gap between creation and their first lease end.
- **Maximum age:** a box is deleted `max_age_secs` (node setting, default 1
  day) after `created`, even while it is busy. A lease write never moves the
  lease end past that time, and `BoxInfo.lease_until` shows the earlier of
  the two. A create or clone whose ttl is longer than the maximum age is
  refused. Boxes are for one task; the maximum age stops a box that is used
  every day from living for weeks.
- **Reaper:** every 30 seconds, each node's worker deletes its own boxes
  that reached the maximum age, and those whose lease expired unless busy.
  It touches only containers in the `proxbox` pool with the `proxbox` tag and
  valid metadata.
- **Sweep** deletes every box owned by the caller's token and nothing else.
  Boxes on other nodes are deleted through their nodes.

### Networking and isolation

- Unprivileged LXC only. CPU and memory are cgroup caps, not reservations.
- `proxbox init` creates a Proxmox SDN simple zone with SNAT and DHCP
  (dnsmasq with Proxmox IPAM). SDN config is cluster-wide. SNAT needs
  `net.ipv4.ip_forward=1` on every node; SDN turns forwarding on for the box
  bridge only (checked on Proxmox VE 9.3), so `init` refuses to run without
  it and the service logs a warning at start.
- A datacenter firewall security group `proxbox` allows outbound IPv4
  internet and blocks private, shared (`100.64.0.0/10`, used by Tailscale)
  and link-local IPv4 ranges and all of IPv6, so the nodes' private
  addresses, other boxes and home or VPN networks are out of reach. DNS to
  the configured server is allowed first. Every box gets the group at
  creation, with incoming and outgoing policy DROP, so nothing reaches a box
  from outside.
- A second group, `proxbox-host`, is the first datacenter rule. It makes
  every node drop IPv4 traffic from the box subnet except DHCP, so a node's
  public addresses are out of reach too.
- Boxes have no IPv6 network, but the kernel gives each box and the node's
  bridge a link-local address. Through it a box reached the node's SSH, web
  UI and proxbox ports (checked on Proxmox VE 9.3). Group `proxbox` drops
  all IPv6 from boxes.
- A datacenter rule drops IPv6 arriving on the box bridge (`iface` = the
  VNet, source `::/0`). Group rules cannot name an interface.
- A box's traffic to another node leaves through SNAT with its own node's
  address, so the other node cannot tell it from cluster traffic. Cluster IP
  set `proxbox-nodes` lists every node's IPv4 addresses, and group `proxbox`
  drops traffic to it right after the DNS rules.
- `init` adds to the set each node's cluster address, the addresses in each
  node's network config and the local node's interface addresses; it never
  removes entries. At start, the service logs a warning when one of its
  node's addresses is not in the set.
- Proxmox applies guest firewall rules only while the datacenter firewall is
  on (checked on Proxmox VE 9.3). `init` stops when it is off, unless run with
  `--enable-firewall`, which turns it on and sets the incoming policy to
  ACCEPT when none is set, so traffic to the nodes is filtered as before. The
  worker refuses to create a box while it is off.
- A list shows the boxes of every token of the caller's Proxmox user, each
  with its owner token, and can keep those with given labels. Only the owner
  token can use a box: exec, files, jobs, resize, snapshots, clone and delete
  of another token's box answer 403 with the owner in the message. Sweep
  counts only the caller's own boxes. A create takes the cluster lock
  `proxbox-create` in `/etc/pve/priv/lock`, as Proxmox's own `cfs_lock` does:
  `mkdir` there is
  atomic across nodes, and the cluster filesystem drops a lock 120 seconds
  after it first saw it once a waiter asks (checked on a two-node Proxmox VE
  9.3 cluster). Under the lock, held for seconds, the worker looks for a box
  an earlier attempt of the same request made, picks a VMID no reservation
  holds, and writes a reservation to
  `/etc/pve/priv/proxbox/reservations/<vmid>.json`. The reservation holds
  its VMID until its box is deleted or it expires after 15 minutes. It goes
  at once only when the create task failed and Proxmox removed the
  container. There is no per-token quota and no largest box: before 0.9 the
  settings `max_boxes_per_token`, `max_mem_gb_per_token`, `max_cpu`,
  `max_mem_gb` and `max_disk_gb` limited them, and 0.9 ignores those keys in
  an existing settings file.
- A new disk must fit in the box storage's real free space. Under the create
  lock, a create, a clone and a disk resize read the storage's free space
  (`avail`) and take off the full disks of reservations whose volume does
  not exist yet (`pvesh` as root lists the volumes). When the new disk, or
  the growth of a resized one, is larger than what is left, the request fails
  with 507 `no_space`. Existing guests count for what they really use, as
  thin storage does, so they can still grow into their disks later and fill
  the storage; the operator watches its use (csociety: a Grafana alert at
  80%). 0.9.0 counted every volume's full size instead, which refused new
  boxes on csociety while its pool was 42% full. A resize keeps the lock
  until its task ends, at most the lock's 60 seconds.

### Protocols

- Client to node: HTTPS JSON; `exec`, `shell`, `push` and `pull` stream over
  WebSocket.
- MCP: tools `info`, `create_box`, `list_boxes`, `exec`, `job_output`,
  `list_jobs`, `kill_job`, `push_file`, `pull_file`, `resize_box`,
  `clone_box`, `list_snapshots`, `snapshot_box`, `rollback_box`,
  `delete_snapshot`, `delete_box` and `sweep_boxes`, built on the same client
  as the CLI. Each declares an output schema and answers with structured
  content and the same JSON as text; lists come wrapped in an object
  (`{boxes}`, `{jobs}`, `{snapshots}`) because structured content must be
  one. `proxbox mcp` serves them over stdio with a saved context. Every node
  serves them at `/mcp` over Streamable HTTP, stateless, so a gateway may
  send any call to any node. The front checks the caller's token first; each
  tool then calls the node's own API over loopback with that token, so the
  tools have exactly the token's rights and reach boxes on every node through
  normal forwarding. `exec` keeps 1 MiB of each output stream and counts the
  rest; a file call moves up to 16 MiB as text or base64, with parts and
  ranges for larger files. `proxbox mcp --disable-tool` and the cluster
  setting `mcp_disabled_tools` leave tools out.
- Errors: every error body has `error`, the message, and since 0.7 `code`:
  `invalid` (400), `unauthorized` (401), `forbidden` (403), `not_found`
  (404), `conflict` (409), `quota` (429, too many running jobs) or `failed`.
  Before 0.7 that answer was 403.
- `/mcp` keeps rmcp's `Host` check against DNS rebinding. It answers to the
  node name, the addresses on the node's interfaces, the names `/etc/hosts`
  gives those addresses, loopback, and `mcp_allowed_hosts` from the cluster
  settings for gateways and proxies.
- `proxbox mcp --listen ADDR` serves the same tools over plain HTTP from any
  machine, for a gateway that should not reach a node's `/mcp` directly. The
  node comes from `PROXBOX_URL` (and `PROXBOX_FINGERPRINT`) or the saved
  context; no token is stored. Each request's `PVEAPIToken` is checked with
  `GET /api/v1/whoami` first (the node's 401 or 403 passes through), then
  every tool call uses it. Its `Host` check allows loopback, the listen
  address and `--allow-host` names.
- Node to node: the same API over mutual TLS.
- One version field; additive changes only within a major version.

## Packaging and install

One Debian package, `proxbox`, for Debian 13 (Proxmox VE 9), amd64. It
contains `/usr/bin/proxbox`, `proxbox.service` and the README. The unit
starts only when `/etc/pve/local` exists, so the same package installs the
CLI on any Debian machine.

A release tag makes CI build the package with `cargo-deb` on Debian 12, so
the binary runs on glibc 2.36 and later. CI attaches the package and a client
tarball (`proxbox-VERSION-x86_64-linux-gnu.tar.gz` with its SHA-256) to the
GitHub release. It republishes GitHub Pages with the APT repository, signed
with a dedicated release key and holding every released package, and with
`install.sh`, which installs the latest client tarball into `~/.local/bin`
after checking its SHA-256.

A node install is:

```sh
curl -fsSL https://kierandrewett.github.io/proxbox/proxbox.gpg -o /usr/share/keyrings/proxbox.gpg
cat > /etc/apt/sources.list.d/proxbox.sources <<'EOF'
Types: deb
URIs: https://kierandrewett.github.io/proxbox
Suites: trixie
Components: main
Signed-By: /usr/share/keyrings/proxbox.gpg
EOF
apt update && apt install proxbox skopeo dnsmasq
proxbox init    # once per cluster, on any node
```

A client install on other Linux machines is:

```sh
curl -fsSL https://kierandrewett.github.io/proxbox/install.sh | sh
```

Licence: AGPL-3.0.

## Tech stack

Rust 2024 (1.88 or later). `tokio`, `axum`, `axum-server`, `reqwest`,
`tokio-tungstenite`, `futures-util` for WebSocket streams, `rustls` with the
`aws-lc-rs` provider, `clap`, `serde`, `nix` for namespaces and ptys. MCP via
the official Rust SDK (`rmcp` 3.12) with `base64` for binary file content.
Packaging with `cargo-deb`.
Task runner: `just`.

## Commands

```sh
just check      # cargo fmt --check, cargo clippy --all-targets -D warnings
just test       # cargo test --workspace
just deb        # build the Debian package into target/debian/
just e2e        # live run against a Proxmox node; writes an artifact under e2e-results/
just e2e-cluster  # live run against a two-node cluster, every request through node A
```

## Project structure

```text
crates/proxbox         the binary: CLI, `serve`, `mcp`, `init`
crates/proxbox-api     API types, PVE client, shared by every mode
debian/                unit file, maintainer scripts, package metadata
.github/workflows/     CI, package build, APT repository publish
docs/                  install and user docs
e2e/                   live end-to-end scenarios
```

## Code style

Rust formatting from `rustfmt`, 4-space indent, ASCII comments, guard clauses.
Errors: `anyhow` in the binary, `thiserror` in `proxbox-api`. Logs use prefix
tags such as `[create]`, `[reaper]`, `[worker]`. One module per concern; no
file over about 800 lines.

## Testing strategy

- End-to-end first: `just e2e` installs the package on a test node, then runs
  create, exec, push, pull, list, delete, sweep and the reaper, and saves the
  command, environment and result under `e2e-results/`. `just e2e-cluster`
  does the same on two nodes with every request sent to node A: forwarding,
  placement, the forwarding check and a node certificate change.
  `e2e/test-node.sh` builds either setup from nested
  Proxmox VE nodes.
- MCP end to end: both runs drive the tools with the official Python MCP SDK
  (`e2e/mcp_client.py`, `mcp` 2.3.0 in a throwaway venv), over stdio and
  over `/mcp`, as an agent would; the cluster run uses a box on node B
  through node A. They also check that `/mcp` refuses a missing token and an
  unknown host name.
- Isolated tests only where a failure list was written first: worker request
  validation, description parsing, lease expiry.

## Boundaries

- Always: keep the command surface stable; validate every worker request; act
  only on containers in the `proxbox` pool with the `proxbox` tag; commit in
  small working steps.
- Ask first: new top-level commands, new dependencies beyond the stack above,
  changes on a Proxmox node outside what `proxbox init` creates, publishing a
  release.
- Never: run caller input through a host shell, give the worker a generic file
  or command action, give users container config privileges, store credentials
  other than the CLI's own token and the service token in `/etc/pve/priv`.

## Phases

| Phase | Delivers | Acceptance |
| --- | --- | --- |
| 1 | Workspace, Debian package, signed APT repo on GitHub Pages, `serve` with the front and worker split and token auth, `init`, `create`, `list`, `delete`, CLI `login` | `apt install proxbox` on a test node from the published repo; create and delete a box from another machine |
| 2 | `exec`, `push`, `pull` in the worker | Exec returns exit codes; a 100 MB push and pull match checksums |
| 3 | Leases, reaper, `sweep`, `--keep`, `--ttl`, quotas, firewall group | An idle box is reaped; a box with an open exec is not; a box cannot reach the node |
| 4 | Forwarding between nodes, placement | On a two-node cluster, exec through node A into a box on node B |
| 5 | MCP at `/mcp` and `proxbox mcp` | An AI agent creates, execs in and deletes a box through an MCP client |
| 6 | `shell` and `exec -t` (released in 0.6.0); reattach not built yet | A shell survives a client reconnect |

## Assumptions

Checked on a standalone Proxmox VE 9.3.1 node:

- The storage API has `oci-registry-pull`.
- The container API has no exec or file endpoint; only lifecycle, config,
  snapshots, firewall and console proxies.
- `/etc/pve` holds the cluster CA, the node certificate and a member list,
  even on a node that is not in a cluster.
- SDN simple zones with dnsmasq DHCP and Proxmox IPAM are available.

Checked on a two-node Proxmox VE 9.3 cluster (`e2e/cluster.sh`):

- `/etc/pve` and every container config replicate to all cluster nodes.
- Each node certificate is signed by the shared cluster CA, for server use
  only.
- `/etc/pve/.members` gives each node's name, cluster address and online
  state.

## Decisions

- Name: `proxbox`.
- Listen port: 8009. Nothing else on a Proxmox VE node uses it by default.
- Cluster settings and the service token live in `/etc/pve/priv/proxbox/`.
  The cluster filesystem accepts files there (checked on a test node); only
  root can read them.
- PID 1 of a box is the image's own `sleep infinity`, set as the container
  entrypoint. Images must contain `sleep`; a host-provided init would put
  proxbox files in the box.
- Phase 4 test cluster: two nested Proxmox VE nodes on a37 boxes, joined
  with `pvecm`. No real cluster is used for tests.

## Open questions

1. Persistent `/work` volume per box or per project: now or later.
