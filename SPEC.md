# Spec: proxbox

Status: draft for review. Nothing is implemented yet.

## Objective

proxbox gives people and AI agents disposable Linux boxes on their own Proxmox
nodes, through a small, script-friendly command surface:

```text
proxbox login URL
proxbox create [--name N] [--cpu 2] [--mem 4] [--disk 12] [--image IMAGE] [--remote R] [--ttl 6h | --keep]
proxbox exec ID [--root] [--timeout S] [--shell] -- COMMAND...
proxbox push ID LOCAL REMOTE
proxbox pull ID REMOTE LOCAL
proxbox delete ID
proxbox list
proxbox sweep
proxbox shell ID
```

The same operations are MCP tools, so an AI agent with no local machine can use
boxes through any MCP client or gateway.

Success means: on a Proxmox VE 9 node, `create` returns an ID in under 30
seconds from a cached image, `exec` behaves like a local command (output, exit
code, no time cap), files move both ways with checksum verification, idle boxes
are reaped, and an AI agent can do the same through MCP.

## Non-goals

- Saved environments, clone, or snapshot management. Reusable environments are
  OCI images built from Dockerfiles in CI.
- Ansible recipes, desktops, VNC, port forwarding.
- A relay service. The proxbox server reaches boxes on the node's private bridge.
- Multi-node scheduling. One server per Proxmox node; the CLI talks to each.
- gVisor or VMs. Boxes are unprivileged LXC with resource caps.

## Architecture

```mermaid
flowchart LR
  CLI["proxbox CLI"] -- "HTTPS + API key (private network)" --> API
  AI["AI agent"] --> GW["MCP client or gateway"] -- "MCP + API key" --> MCP
  subgraph node["Proxmox node"]
    subgraph server["proxbox-server (user proxbox)"]
      API["HTTP API"]
      MCP["MCP endpoint"]
      ST[("state dir: boxes/, events.jsonl, keys")]
      CA["node CA"]
    end
    HELP["proxbox-helper (root, unix socket)"]
    PVE["Proxmox API (scoped token)"]
    BOX["box: unprivileged LXC<br/>PID 1 = proxbox-agent"]
  end
  MCP --> API
  API --> ST
  API --> PVE
  API -- "typed requests" --> HELP
  API -- "mTLS, private bridge" --> BOX
```

| Component | Runs as | Holds | Responsibility |
| --- | --- | --- | --- |
| `proxbox` (CLI) | the user | server URLs and API keys, mode 600 | the commands above, streaming I/O |
| `proxbox-server` | system user `proxbox` | PVE token, node CA key, API key hashes, state | API, MCP, lifecycle, reaper, agent proxy |
| `proxbox-helper` | root | nothing secret | exactly two fixed actions (below) |
| `proxbox-agent` | PID 1 in the box | its own server certificate | exec, files, sessions |

### Box creation

1. Server writes `boxes/ID.json` with state `creating` and appends to `events.jsonl`.
2. Server makes sure the image digest has a cached template: Proxmox
   `oci-registry-pull`, then a compatibility check once per digest.
3. Server creates the LXC from the template on the proxbox bridge, with
   `entrypoint=/usr/local/bin/proxbox-agent init`, caps from the request, and
   metadata naming the box ID and owner. The container is not started.
4. Server issues the box certificate from the node CA and asks the helper to
   install the agent bundle.
5. Server starts the container. The agent runs as PID 1, gets its address by
   DHCP, and listens on the private bridge.
6. Server connects with mTLS, checks the box identity, and sets state `ready`.

Any failure leaves the state file at the last completed step. `proxbox create`
retries are idempotent on the request ID, and the server resumes from the state
file. There is no separate repair command.

### State

- `boxes/ID.json` is the only source of truth for a box. Every change writes a
  temporary file, syncs it, renames it over the old one and syncs the
  directory, under a per-box lock held by the server.
- `events.jsonl` is an append-only audit log. The server never reads it to decide
  anything, so a lost or partial line cannot change box state.
- On start, the server reads every `boxes/*.json`, compares each with Proxmox by
  VMID and proxbox metadata, and resumes any box left in `creating` or
  `deleting`. A Proxmox container with proxbox metadata but no state file is
  reported, never adopted or deleted automatically.

### Helper contract

The helper listens on a root-owned unix socket that only `proxbox` can open. It
accepts exactly:

| Request | Checks | Effect |
| --- | --- | --- |
| `install_agent { vmid, bundle }` | VMID exists, container is stopped, its description carries proxbox metadata, server state shows `creating` for that VMID; bundle has exactly `server.pem`, `server-key.pem`, `client-ca.pem` as PEM | Mounts the rootfs with `pct mount`, writes the agent binary from the helper's own copy and the three files to fixed paths with fixed modes, unmounts |
| `apply_firewall { vmid }` | same ownership check | Writes the box firewall from a fixed template using only the VMID and its bridge address |

No paths, file names, commands or rule text come from the caller.

### Lifecycle and reaping

```mermaid
stateDiagram-v2
  [*] --> creating
  creating --> ready
  creating --> failed
  failed --> creating: create retried
  ready --> deleting: delete, sweep, reaper
  failed --> deleting
  deleting --> [*]
```

- **Activity** is a lease. Every `create`, `exec`, `push`, `pull` and `shell`
  call renews the box's lease while it runs and at its end. A running `exec` or
  attached `shell` holds the lease open. Processes inside the box do not count;
  a detached job keeps its box only with `--keep`, `--ttl`, or `proxbox
  keepalive ID`.
- **Reaper** runs in the server. It deletes boxes whose lease expired (default 6
  hours) unless marked `--keep`. It acts only on boxes in its own state with
  proxbox metadata.
- **Sweep** deletes every box owned by the caller's API key and nothing else.
- Lease timestamps live in the server state dir on disk and survive restarts.

### Isolation and resources

- Unprivileged LXC only. CPU and memory are cgroup caps, not reservations.
- Private bridge with NAT and DHCP (Proxmox SDN zone). Box firewall allows
  outbound internet and the server's agent port, and blocks the node, other
  boxes, and private and VPN address ranges.
- Each API key sees only its own boxes. Per-key quotas: box count and total
  memory caps.

### Protocols

- CLI and MCP to server: HTTPS JSON; streams (`exec`, `shell`, `push`, `pull`)
  over WebSocket.
- Server to agent: HTTPS JSON and WebSocket over mTLS, node CA on both sides.
- One version field; additive changes only within a major version; capabilities
  are constants in `proxbox-proto`.

## Tech stack

Rust 2024 (1.95 or later). `tokio`, `axum` (server and agent),
`reqwest` (PVE client, CLI), `tokio-tungstenite`, `rustls` with `rcgen`, `clap`,
`serde`. MCP via the official Rust SDK (`rmcp`), to be confirmed in phase 4.
Task runner: `just`.

## Commands

```sh
just check      # cargo fmt --check, cargo clippy --all-targets -D warnings
just test       # cargo test --workspace
just e2e        # live run against a Proxmox node; writes an artifact under e2e-results/
```

## Project structure

```text
crates/proxbox         CLI binary `proxbox`
crates/proxbox-proto   shared API and agent types, version and capability constants
crates/proxbox-server  server binary: API, MCP, lifecycle, reaper, PVE client
crates/proxbox-helper  root helper binary
crates/proxbox-agent   guest agent binary (static musl)
deploy/                systemd units, SDN and firewall setup for a node
docs/                  operator and user docs
e2e/                   live end-to-end scenarios
```

## Code style

Rust formatting from `rustfmt`, 4-space indent, ASCII comments, guard clauses.
Errors: `anyhow` in binaries, `thiserror` in shared crates. Logs use prefix tags
such as `[create]`, `[reaper]`, `[helper]`. One module per concern; no file over
about 800 lines.

## Testing strategy

- End-to-end first: `just e2e` runs create, exec, push, pull, list, delete,
  sweep and the reaper against a real node, and saves the command, environment
  and result under `e2e-results/`.
- Isolated tests only where a failure list was written first: helper request
  validation, state transitions, lease expiry.

## Boundaries

- Always: keep the command surface stable; validate every helper request; keep the
  PVE token and CA key on the node; commit in small working steps.
- Ask first: new top-level commands, new dependencies beyond the stack above,
  changes on a Proxmox node outside the proxbox SDN zone and the `proxbox` user,
  publishing the repository.
- Never: run untrusted input through a shell on the node, give the helper a
  generic file or command action, touch guests that lack proxbox metadata.

## Phases

| Phase | Delivers | Acceptance |
| --- | --- | --- |
| 1 | Server with API keys, PVE client, `create`, `list`, `delete` without the agent; CLI `login` | Live: create and delete a box on a test node from the CLI |
| 2 | Agent as PID 1, helper `install_agent`, mTLS, `exec`, `push`, `pull` | Live: exec returns exit codes; a 100 MB push and pull match checksums |
| 3 | Leases, reaper, `sweep`, `--keep`, `--ttl`, quotas | Live: an idle box is reaped; a box with an open exec is not |
| 4 | MCP endpoint over the same API | An AI agent creates, execs in and deletes a box through an MCP client |
| 5 | `shell` with persistent sessions; helper `apply_firewall` | Live: shell survives reconnect; box cannot reach the node or private ranges |

## Open questions

1. Name: `proxbox` is free on crates.io, but an unrelated NetBox plugin uses
   the same name. Keep it or pick another?
2. Image registry for built images: a public registry or a self-hosted one.
3. Persistent `/work` volume per box or per project: now or later.
4. Server exposure: private network only, or also behind a public HTTPS proxy.
