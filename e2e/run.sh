#!/usr/bin/env bash
# Live end-to-end run against one Proxmox VE node.
#
# Needs:
#   E2E_ROOT   command that runs a root shell script from stdin on the test
#              node, for example "ssh root@node1.example.com bash -s"
#   E2E_URL    proxbox URL of that node, for example https://node1.example.com:8009
#   E2E_DEB    the package to test (default: newest target/debian/proxbox_*.deb)
# Optional:
#   E2E_IMAGE  image to create the box from (default: the server default)
#   E2E_INIT_ARGS  extra arguments for `proxbox init`, for example
#              "--rootfs-storage local" on a node without LVM, and
#              "--enable-firewall" on a node whose datacenter firewall is off
#
# The node needs net.ipv4.ip_forward=1; e2e/test-node.sh sets it. The host
# running this script needs python3 with venv (Debian: python3-venv) and
# internet access: the MCP checks install the Python MCP SDK into a
# throwaway venv.
# The run adds settings keys from before 0.9 to
# /etc/pve/priv/proxbox/config.toml and removes them afterwards.
#
# With e2e/test-node.sh on the same host:
#   E2E_ROOT="e2e/test-node.sh ssh bash -s" E2E_URL=https://127.0.0.1:8009 \
#   E2E_INIT_ARGS="--rootfs-storage local --enable-firewall" e2e/run.sh
#
# Writes e2e-results/<UTC time>/ with the full log and summary.txt.
set -euo pipefail
export PATH="/usr/local/bin:/usr/bin:/bin:$PATH"

: "${E2E_ROOT:?set E2E_ROOT to a command that runs a root script from stdin on the node}"
: "${E2E_URL:?set E2E_URL to the node URL, for example https://node1.example.com:8009}"
DEB="${E2E_DEB:-$(ls -t target/debian/proxbox_*_amd64.deb 2>/dev/null | head -1)}"
[ -f "$DEB" ] || { echo "no package; run just deb or set E2E_DEB" >&2; exit 2; }
DEB="$(realpath "$DEB")"

RUN="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="e2e-results/$RUN"
mkdir -p "$OUT"
LOG="$OUT/log.txt"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export XDG_CONFIG_HOME="$WORK/config"
TOKEN_NAME="e2e$(date -u +%H%M%S)"
E2E_USER="proxbox-e2e@pve"

log() { printf '[e2e] %s\n' "$*" | tee -a "$LOG" >&2; }
node() { $E2E_ROOT 2>&1 | tee -a "$LOG"; }
pass=0
fail=0
check() {
    if [ "$2" = ok ]; then pass=$((pass + 1)); log "PASS $1"; else fail=$((fail + 1)); log "FAIL $1"; fi
}

log "run $RUN, package $(basename "$DEB"), node $E2E_URL"
sha256sum "$DEB" | tee -a "$LOG"

# The CLI under test is the one in the package.
(cd "$WORK" && ar x "$DEB" && tar -xf data.tar.* ./usr/bin/proxbox)
CLI="$WORK/usr/bin/proxbox"
"$CLI" --version | tee -a "$LOG"

log "install the package on the node"
{ echo "cat > /tmp/proxbox-e2e.deb.b64 <<'B64'"; base64 -w 76 "$DEB"; echo "B64"
  echo 'base64 -d /tmp/proxbox-e2e.deb.b64 > /tmp/proxbox-e2e.deb && rm /tmp/proxbox-e2e.deb.b64'
  echo 'DEBIAN_FRONTEND=noninteractive apt-get install -y --allow-downgrades /tmp/proxbox-e2e.deb >/dev/null && rm /tmp/proxbox-e2e.deb'
  echo 'dpkg-query -W proxbox'; } | node

log "proxbox init"
echo "proxbox init ${E2E_INIT_ARGS:-}" | node
# init restarts the service; that start must find every node address in the IP set.
WARNINGS="$(echo 'sleep 3; journalctl -q -o cat _SYSTEMD_INVOCATION_ID=$(systemctl show -p InvocationID --value proxbox)' \
    | $E2E_ROOT 2>>"$LOG" | tee -a "$LOG" | grep -c 'not in firewall IP set')" || true
[ "$WARNINGS" = 0 ] && check "the service finds every node address in IP set proxbox-nodes" ok \
    || check "the service finds every node address in IP set proxbox-nodes (warnings: $WARNINGS)" fail

# make_token NAME: a token of the e2e user with the ProxboxUser role; prints
# its secret.
make_token() {
    cat <<EOF | $E2E_ROOT 2>>"$LOG" | tail -1
set -e
pveum user list --output-format json | grep -q '"$E2E_USER"' || pveum user add $E2E_USER --comment 'proxbox e2e'
pveum user token add $E2E_USER $1 --privsep 1 --output-format json | python3 -c 'import json,sys; print(json.load(sys.stdin)["value"])'
pveum acl modify /pool/proxbox --roles ProxboxUser --users $E2E_USER --tokens '$E2E_USER!$1'
EOF
}
remove_token() {
    # Remove the token's ACL first; Proxmox keeps ACL entries of deleted tokens.
    echo "pveum acl delete /pool/proxbox --roles ProxboxUser --tokens '$E2E_USER!$1'; pveum user token remove $E2E_USER $1" | node
}

log "create a test token with the ProxboxUser role"
SECRET="$(make_token "$TOKEN_NAME")"
[ -n "$SECRET" ] || { log "could not create the test token"; exit 1; }

FINGERPRINT="$(cat <<'EOF' | $E2E_ROOT 2>>"$LOG" | tail -1
f=/etc/pve/local/pveproxy-ssl.pem; [ -f "$f" ] || f=/etc/pve/local/pve-ssl.pem
openssl x509 -in "$f" -noout -fingerprint -sha256 | cut -d= -f2
EOF
)"
log "node certificate $FINGERPRINT"
GATEWAY="$(echo "ip -4 -br addr show proxbr0 | awk '{print \$3}' | cut -d/ -f1" | $E2E_ROOT 2>>"$LOG" | tail -1)"
NODE_IP="$(echo "ip -4 route get 1.1.1.1 | grep -o 'src [0-9.]*' | cut -d' ' -f2" | $E2E_ROOT 2>>"$LOG" | tail -1)"
# Boxes have no IPv6 network, but the kernel gives the bridge and each box a
# link-local address; a box must not reach the node or another box with it.
GATEWAY6="$(echo "ip -6 -br addr show proxbr0 scope link | awk '{print \$3}' | cut -d/ -f1" | $E2E_ROOT 2>>"$LOG" | tail -1)"
log "box gateway $GATEWAY ($GATEWAY6), node address $NODE_IP"

# reach BOX HOST PORT: the exit code of a TCP connect from the box: 0
# connected, 1 refused, 124 no answer (dropped).
reach() {
    local rc=0
    "$CLI" exec "$1" -- timeout 4 bash -c "</dev/tcp/$2/$3" < /dev/null >/dev/null 2>>"$LOG" || rc=$?
    echo "$rc"
}
# box_count: how many of its own boxes `list` shows for the current
# context. `list` also shows the user's other tokens' boxes.
box_count() {
    "$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print(sum(b["owner"] == sys.argv[1] for b in json.load(sys.stdin)))' "$E2E_USER!$TOKEN_NAME"
}
# gone ID: true when `list` no longer shows the box.
gone() {
    "$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; sys.exit(any(b["id"] == sys.argv[1] for b in json.load(sys.stdin)))' "$1"
}
# new_box NAME [ARGS...]: creates a box and prints its ID.
new_box() {
    local name="$1"
    shift
    "$CLI" create --name "$name" --cpu 1 --mem 1 --disk 4 ${E2E_IMAGE:+--image "$E2E_IMAGE"} "$@" 2>>"$LOG"
}

log "wait for the node service"
for _ in $(seq 1 30); do
    curl -sk --max-time 3 "$E2E_URL/api/v1/version" >/dev/null && break
    sleep 2
done

PROXBOX_TOKEN_SECRET="$SECRET" "$CLI" login "$E2E_URL" --token-id "$E2E_USER!$TOKEN_NAME" \
    --fingerprint "$FINGERPRINT" --name e2e 2>&1 | tee -a "$LOG" && check login ok || check login fail

log "create"
START=$(date +%s)
CREATE_ARGS=(--name "box-$TOKEN_NAME" --cpu 1 --mem 1 --disk 4 --ttl 30m --json)
[ -n "${E2E_IMAGE:-}" ] && CREATE_ARGS+=(--image "$E2E_IMAGE")
if "$CLI" create "${CREATE_ARGS[@]}" > "$WORK/create.json" 2>>"$LOG"; then
    cat "$WORK/create.json" | tee -a "$LOG"
    ID="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$WORK/create.json")"
    VMID="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["vmid"])' "$WORK/create.json")"
    check "create ($(( $(date +%s) - START ))s)" ok
    grep -q "preparing .*image\|preparing docker" "$LOG" && grep -q "creating and starting the box" "$LOG" \
        && check "create reports its steps" ok || check "create reports its steps" fail
else
    check create fail
    ID=""
fi

if [ -n "$ID" ]; then
    "$CLI" list 2>&1 | tee -a "$LOG"
    "$CLI" list --json > "$WORK/list.json"
    python3 - "$WORK/list.json" "$ID" <<'EOF' && check "list shows the box running" ok || check "list shows the box running" fail
import json, sys
boxes = json.load(open(sys.argv[1]))
assert any(b["id"] == sys.argv[2] and b["status"] == "running" for b in boxes), boxes
EOF

    log "the user's token must not be able to edit the box config"
    STATUS="$(cat <<EOF | $E2E_ROOT 2>>"$LOG" | tail -1
curl -sk -o /dev/null -w '%{http_code}' -X PUT -H 'Authorization: PVEAPIToken=$E2E_USER!$TOKEN_NAME=$SECRET' \
    --data-urlencode 'description=proxbox: {}' https://127.0.0.1:8006/api2/json/nodes/\$(hostname)/lxc/$VMID/config
EOF
)"
    [ "$STATUS" = 403 ] && check "user token cannot edit box config (HTTP $STATUS)" ok \
        || check "user token cannot edit box config (HTTP $STATUS)" fail

    log "exec: exit code, stdout and stderr"
    rc=0
    "$CLI" exec "$ID" -- sh -c 'echo to-stdout; echo to-stderr >&2; exit 7' \
        > "$WORK/out.txt" 2> "$WORK/err.txt" < /dev/null || rc=$?
    cat "$WORK/out.txt" "$WORK/err.txt" >> "$LOG"
    if [ "$rc" = 7 ] && grep -qx to-stdout "$WORK/out.txt" && grep -qx to-stderr "$WORK/err.txt"; then
        check "exec returns exit code 7 and both streams" ok
    else
        check "exec returns exit code 7 and both streams (got $rc)" fail
    fi

    log "exec: standard input"
    GOT="$(printf 'line one\nline two\n' | "$CLI" exec "$ID" -- sh -c 'cat; echo done' 2>>"$LOG")" || true
    [ "$GOT" = "$(printf 'line one\nline two\ndone')" ] && check "exec passes standard input" ok \
        || check "exec passes standard input (got $GOT)" fail

    log "exec: --user"
    GOT="$("$CLI" exec "$ID" --user nobody -- id -u < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = 65534 ] && check "exec --user nobody runs as uid 65534" ok || check "exec --user nobody (got $GOT)" fail

    log "exec: --timeout"
    START=$(date +%s)
    rc=0
    "$CLI" exec "$ID" --timeout 2 -- sleep 60 < /dev/null 2>>"$LOG" || rc=$?
    TOOK=$(( $(date +%s) - START ))
    if [ "$rc" = 124 ] && [ "$TOOK" -lt 15 ]; then
        check "exec --timeout stops the command (exit 124 after ${TOOK}s)" ok
    else
        check "exec --timeout (got $rc after ${TOOK}s)" fail
    fi

    log "exec: a client that disconnects stops its command"
    "$CLI" exec "$ID" -- sleep 301 < /dev/null 2>>"$LOG" &
    EXEC_PID=$!
    sleep 3
    kill -KILL "$EXEC_PID"
    wait "$EXEC_PID" 2>/dev/null || true
    sleep 5
    LEFT="$("$CLI" exec "$ID" -- sh -c 'for p in /proc/[0-9]*; do tr "\0" " " < "$p/cmdline"; echo; done 2>/dev/null | grep -c "^sleep 301" || true' \
        < /dev/null 2>>"$LOG")" || true
    [ "$LEFT" = 0 ] && check "exec stops the command when the client disconnects" ok \
        || check "exec left the command running ($LEFT left)" fail

    log "push and pull 100 MB"
    head -c 104857600 /dev/urandom > "$WORK/big.bin"
    SUM="$(sha256sum "$WORK/big.bin" | cut -d' ' -f1)"
    START=$(date +%s)
    if "$CLI" push "$ID" "$WORK/big.bin" /root/big.bin 2>&1 | tee -a "$LOG"; then
        check "push 100 MB ($(( $(date +%s) - START ))s)" ok
    else
        check "push 100 MB" fail
    fi
    BOX_SUM="$("$CLI" exec "$ID" -- sha256sum /root/big.bin < /dev/null 2>>"$LOG" | cut -d' ' -f1)" || true
    [ "$BOX_SUM" = "$SUM" ] && check "the pushed file has the same SHA-256 in the box" ok \
        || check "the pushed file has the same SHA-256 in the box" fail
    START=$(date +%s)
    if "$CLI" pull "$ID" /root/big.bin "$WORK/back.bin" 2>&1 | tee -a "$LOG"; then
        check "pull 100 MB ($(( $(date +%s) - START ))s)" ok
    else
        check "pull 100 MB" fail
    fi
    cmp -s "$WORK/big.bin" "$WORK/back.bin" && check "the pulled file matches the original" ok \
        || check "the pulled file matches the original" fail
    rm -f "$WORK/big.bin" "$WORK/back.bin"

    log "push into a directory keeps the name and the mode"
    printf '#!/bin/sh\necho script-ran\n' > "$WORK/tool.sh"
    chmod 755 "$WORK/tool.sh"
    "$CLI" push "$ID" "$WORK/tool.sh" /usr/local/bin 2>>"$LOG" || true
    GOT="$("$CLI" exec "$ID" -- tool.sh < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = script-ran ] && check "pushed script runs from PATH" ok || check "pushed script runs from PATH" fail

    log "push and pull as root and as a user, into directories root does not own"
    "$CLI" exec "$ID" -- sh -c 'useradd -m -s /bin/sh node && chmod 700 /home/node' < /dev/null >>"$LOG" 2>&1 || true
    "$CLI" push "$ID" "$WORK/tool.sh" /home/node/ >>"$LOG" 2>&1 \
        && check "root pushes into a 0700 directory of another user" ok \
        || check "root pushes into a 0700 directory of another user" fail
    "$CLI" push --user node -p --mode 600 "$ID" "$WORK/tool.sh" /home/node/a/b/secret.sh >>"$LOG" 2>&1 || true
    GOT="$("$CLI" exec "$ID" -- stat -c '%U:%G %a' /home/node/a /home/node/a/b/secret.sh < /dev/null 2>>"$LOG" | tr '\n' ' ')" || true
    [ "$GOT" = "node:node 755 node:node 600 " ] && check "push --user -p makes the user's directories and file" ok \
        || check "push --user -p makes the user's directories and file (got $GOT)" fail
    rm -f "$WORK/secret.sh"
    "$CLI" pull --user node "$ID" /home/node/a/b/secret.sh "$WORK/secret.sh" >>"$LOG" 2>&1 && cmp -s "$WORK/tool.sh" "$WORK/secret.sh" \
        && check "pull --user reads the user's own file" ok || check "pull --user reads the user's own file" fail
    rm -f "$WORK/other.sh"
    if "$CLI" pull --user 65534 "$ID" /home/node/a/b/secret.sh "$WORK/other.sh" >>"$LOG" 2>&1 || [ -e "$WORK/other.sh" ]; then
        check "pull as another user is refused by the file's permissions" fail
    else
        check "pull as another user is refused by the file's permissions" ok
    fi

    log "push and pull directories and archives"
    mkdir -p "$WORK/tree/sub/deeper"
    head -c 300000 /dev/urandom > "$WORK/tree/sub/deeper/blob"
    printf 'top\n' > "$WORK/tree/top.txt"
    chmod 750 "$WORK/tree/sub"
    ln -s top.txt "$WORK/tree/link"
    "$CLI" push -r "$ID" "$WORK/tree" /root >>"$LOG" 2>&1 || true
    GOT="$("$CLI" exec "$ID" -- sh -c 'cd /root/tree && stat -c %a sub && readlink link && sha256sum sub/deeper/blob | cut -c1-64' \
        < /dev/null 2>>"$LOG" | tr '\n' ' ')" || true
    WANT="750 top.txt $(sha256sum "$WORK/tree/sub/deeper/blob" | cut -c1-64) "
    [ "$GOT" = "$WANT" ] && check "push -r copies a directory with modes and links" ok \
        || check "push -r copies a directory with modes and links (got $GOT)" fail
    rm -rf "$WORK/back"
    mkdir "$WORK/back"
    "$CLI" pull -r "$ID" /root/tree "$WORK/back" >>"$LOG" 2>&1 || true
    diff -r --no-dereference "$WORK/tree" "$WORK/back/tree" >>"$LOG" 2>&1 \
        && check "pull -r brings the directory back unchanged" ok || check "pull -r brings the directory back unchanged" fail
    tar -C "$WORK/tree" -cJf "$WORK/tree.tar.xz" .
    "$CLI" push --extract -p "$ID" "$WORK/tree.tar.xz" /srv/unpacked >>"$LOG" 2>&1 || true
    GOT="$("$CLI" exec "$ID" -- cat /srv/unpacked/top.txt < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = top ] && check "push --extract unpacks a .tar.xz into a new directory" ok \
        || check "push --extract unpacks a .tar.xz into a new directory (got $GOT)" fail
    rm -rf "$WORK/tree" "$WORK/back" "$WORK/tree.tar.xz"

    log "files stay inside the box"
    echo "echo 'proxbox e2e host file' > /root/proxbox-e2e-host-file; hostname > /root/proxbox-e2e-node-name" | node
    "$CLI" exec "$ID" -- sh -c 'ln -s /root/proxbox-e2e-host-file /tmp/to-host; ln -s ../../../../../../.. /tmp/up' \
        < /dev/null 2>>"$LOG" || true
    refused() { # BOX_PATH: pull must fail and leave nothing behind
        rm -f "$WORK/escaped"
        if "$CLI" pull "$ID" "$1" "$WORK/escaped" >>"$LOG" 2>&1 || [ -e "$WORK/escaped" ]; then
            check "pull $1 is refused" fail
        else
            check "pull $1 is refused" ok
        fi
    }
    refused /tmp/to-host
    refused /tmp/up/root/proxbox-e2e-host-file
    refused /proc/kcore
    # /proc/1 in the box is the box's own init, so this reads the box's file.
    rm -f "$WORK/hostname"
    "$CLI" pull "$ID" /proc/1/root/etc/hostname "$WORK/hostname" >>"$LOG" 2>&1 || true
    NODE_NAME="$(echo 'cat /root/proxbox-e2e-node-name' | $E2E_ROOT 2>>"$LOG" | tail -1)"
    [ -s "$WORK/hostname" ] && [ "$(cat "$WORK/hostname")" != "$NODE_NAME" ] \
        && check "/proc/1/root in the box is the box's root, not the node's" ok \
        || check "/proc/1/root in the box is the box's root, not the node's" fail
    "$CLI" push "$ID" "$WORK/tool.sh" /tmp/up/root/proxbox-e2e-escape >>"$LOG" 2>&1 || true
    LEAKED="$(echo 'test -e /root/proxbox-e2e-escape && echo leaked || echo kept; rm -f /root/proxbox-e2e-escape' | $E2E_ROOT 2>>"$LOG" | tail -1)"
    [ "$LEAKED" = kept ] && check "a push through a symlink that climbs out stays in the box" ok \
        || check "a push through a symlink that climbs out stays in the box" fail
    if "$CLI" push "$ID" "$WORK/tool.sh" /proc/sys/kernel/hostname >>"$LOG" 2>&1; then
        check "push to a node-owned file under /proc/sys is refused" fail
    else
        check "push to a node-owned file under /proc/sys is refused" ok
    fi
    echo "rm -f /root/proxbox-e2e-host-file /root/proxbox-e2e-node-name" | node

    log "exec: working directory and environment"
    GOT="$("$CLI" exec -w /tmp -e GREETING=hello "$ID" sh -c 'echo "$PWD $GREETING"' < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = "/tmp hello" ] && check "exec --cwd and --env" ok || check "exec --cwd and --env (got $GOT)" fail

    log "background jobs"
    JOB="$("$CLI" exec -d "$ID" sh -c 'echo started; sleep 3; echo finished >&2; exit 7' < /dev/null 2>>"$LOG")" || JOB=""
    "$CLI" jobs "$ID" 2>>"$LOG" | tee -a "$LOG" | grep -q "$JOB" && [ -n "$JOB" ] \
        && check "jobs lists the job" ok || check "jobs lists the job" fail
    RC=0
    "$CLI" logs -f "$ID" "$JOB" > "$WORK/job.out" 2> "$WORK/job.err" || RC=$?
    [ "$RC" = 7 ] && grep -q started "$WORK/job.out" && grep -q finished "$WORK/job.err" \
        && check "logs -f follows a job to its end and its exit code" ok \
        || check "logs -f follows a job to its end (rc $RC)" fail
    LONG="$("$CLI" exec -d "$ID" sleep 302 < /dev/null 2>>"$LOG")" || LONG=""
    sleep 2
    "$CLI" kill "$ID" "$LONG" 2>&1 | tee -a "$LOG" | grep -q killed && check "kill stops a job" ok || check "kill stops a job" fail
    LEFT="$("$CLI" exec "$ID" -- sh -c 'for p in /proc/[0-9]*; do tr "\0" " " < "$p/cmdline"; echo; done 2>/dev/null | grep -c "^sleep 302" || true' \
        < /dev/null 2>>"$LOG")" || true
    [ "$LEFT" = 0 ] && check "a killed job leaves no process" ok || check "a killed job left $LEFT processes" fail
    # Finished jobs must not fill the 64-job cap: MCP exec runs every command
    # as a job, so a busy agent starts far more than 64 in an hour.
    STARTED=0
    for _ in $(seq 1 70); do
        "$CLI" exec -d "$ID" true < /dev/null >/dev/null 2>>"$LOG" && STARTED=$((STARTED + 1))
    done
    [ "$STARTED" = 70 ] && check "70 short jobs in a row all start (finished jobs make room)" ok \
        || check "70 short jobs in a row: only $STARTED started" fail

    log "resize"
    "$CLI" resize "$ID" --cpu 2 --mem 2 --disk 6 >>"$LOG" 2>&1 || true
    GOT="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; b=[b for b in json.load(sys.stdin) if b["id"]==sys.argv[1]][0]; print(b["cpu"], b["mem_gb"], b["disk_gb"])' "$ID")" || true
    [ "$GOT" = "2 2 6" ] && check "resize changes CPU, memory and disk" ok || check "resize changes CPU, memory and disk (got $GOT)" fail
    # Proxmox sets a running box's CPU set from `cores` in pvestatd, every
    # 10 seconds, so nproc can lag the resize by that much.
    for _ in $(seq 1 15); do
        GOT="$("$CLI" exec "$ID" -- sh -c 'nproc; df -BG --output=size / | tail -1 | tr -dc 0-9' < /dev/null 2>>"$LOG" | tr '\n' ' ')" || true
        case "$GOT" in "2 6"|"2 5") break ;; esac
        sleep 2
    done
    case "$GOT" in "2 6"|"2 5") check "the box sees 2 CPUs and the larger disk" ok ;; *) check "the box sees 2 CPUs and the larger disk (got $GOT)" fail ;; esac
    if "$CLI" resize "$ID" --disk 4 >>"$LOG" 2>&1; then check "a disk cannot shrink" fail; else check "a disk cannot shrink" ok; fi

    log "deleted files free thin storage"
    # The root disk mounts with discard: a deleted file gives its blocks back
    # to the thin pool at once, not only when the box is deleted. Before the
    # snapshots below, which would keep the blocks shared.
    VMID="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print([b["vmid"] for b in json.load(sys.stdin) if b["id"]==sys.argv[1]][0])' "$ID")" || VMID=""
    "$CLI" exec "$ID" -- grep -E '^[^ ]+ / .*[ ,]discard[ ,]' /proc/mounts < /dev/null >>"$LOG" 2>&1 \
        && check "the box's root disk mounts with discard" ok || check "the box's root disk mounts with discard" fail
    # thin_used: percent of the box's thin volume in use, empty when its
    # storage is not LVM-thin.
    thin_used() {
        sleep 10
        cat <<EOF | $E2E_ROOT 2>>"$LOG" | tail -1
v=\$(pct config $VMID | sed -n 's/^rootfs: \([^,]*\).*/\1/p')
lvs --noheadings -o data_percent "\$(pvesm path "\$v")" 2>/dev/null | tr -d ' '
EOF
    }
    "$CLI" exec "$ID" -- dd if=/dev/urandom of=/root/fill bs=1M count=1024 conv=fsync < /dev/null >>"$LOG" 2>&1 || true
    FULL="$(thin_used)" || FULL=""
    "$CLI" exec "$ID" -- sh -c 'rm /root/fill && sync' < /dev/null >>"$LOG" 2>&1 || true
    FREED="$(thin_used)" || FREED=""
    log "thin volume of VMID $VMID: ${FULL:-?}% with a 1 GiB file, ${FREED:-?}% after deleting it"
    if [ -z "$FULL" ]; then
        log "skip: the box's storage is not LVM-thin"
    elif python3 -c 'import sys; sys.exit(not float(sys.argv[1]) - float(sys.argv[2]) >= 10)' "$FULL" "$FREED" 2>>"$LOG"; then
        check "deleting a 1 GiB file frees its blocks in the thin pool" ok
    else
        check "deleting a 1 GiB file frees its blocks in the thin pool ($FULL% to $FREED%)" fail
    fi

    log "snapshots and clone"
    "$CLI" exec "$ID" -- sh -c 'echo before > /root/state' < /dev/null 2>>"$LOG" || true
    "$CLI" snapshot create "$ID" snap1 --description "e2e" >>"$LOG" 2>&1 && check "snapshot create" ok || check "snapshot create" fail
    "$CLI" snapshot list "$ID" --json 2>>"$LOG" | grep -q '"snap1"' && check "snapshot list shows it" ok || check "snapshot list shows it" fail
    "$CLI" exec "$ID" -- sh -c 'echo after > /root/state' < /dev/null 2>>"$LOG" || true
    "$CLI" snapshot rollback "$ID" snap1 >>"$LOG" 2>&1 || true
    GOT="$("$CLI" exec "$ID" -- cat /root/state < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = before ] && check "rollback restores the snapshot and the box runs" ok || check "rollback restores the snapshot (got $GOT)" fail
    CLONE="$("$CLI" clone "$ID" --name "clone-$TOKEN_NAME" --ttl 30m 2>>"$LOG")" || CLONE=""
    GOT="$([ -n "$CLONE" ] && "$CLI" exec "$CLONE" -- cat /root/state < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = before ] && check "clone copies a running box's disk" ok || check "clone copies a running box's disk (got $GOT)" fail
    GOT="$([ -n "$CLONE" ] && "$CLI" exec "$CLONE" -- grep -cE '^[^ ]+ / .*[ ,]discard[ ,]' /proc/mounts < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = 1 ] && check "a clone's root disk mounts with discard" ok || check "a clone's root disk mounts with discard (got $GOT)" fail
    if ! SNAPS="$("$CLI" snapshot list "$ID" --json 2>>"$LOG")"; then
        check "the clone's temporary snapshot is gone (snapshot list failed)" fail
    elif grep -q 'proxbox-clone-' <<<"$SNAPS"; then
        check "the clone's temporary snapshot is gone" fail
    else
        check "the clone's temporary snapshot is gone" ok
    fi
    [ -n "$CLONE" ] && "$CLI" delete "$CLONE" >>"$LOG" 2>&1
    "$CLI" snapshot delete "$ID" snap1 >>"$LOG" 2>&1 && check "snapshot delete" ok || check "snapshot delete" fail

    log "info"
    "$CLI" info --json > "$WORK/info.json" 2>>"$LOG" || true
    python3 - "$WORK/info.json" <<'EOF' >>"$LOG" 2>&1 && check "info shows usage, nodes and limits" ok || check "info shows usage, nodes and limits" fail
import json, sys
info = json.load(open(sys.argv[1]))
assert info["usage"]["boxes"] >= 1 and info["usage"]["mem_gb"] >= 2, info["usage"]
assert info["nodes"] and info["nodes"][0]["online"] and info["limits"], info
EOF
    # A reader that leaves early (`| head`, `| grep -q`) closes the pipe; the
    # CLI must end with status 0, not panic. `true` reads nothing and has
    # exited by the time the network answer is printed.
    set +o pipefail
    "$CLI" info --json 2>"$WORK/pipe.err" | true
    RC="${PIPESTATUS[0]}"
    set -o pipefail
    if [ "$RC" = 0 ] && ! grep -q panicked "$WORK/pipe.err"; then
        check "a closed output pipe ends the CLI quietly" ok
    else
        check "a closed output pipe ends the CLI quietly (rc $RC: $(head -c 200 "$WORK/pipe.err"))" fail
    fi

    log "labels, a default user, and sweep by label"
    LA="$("$CLI" create --name "la-$TOKEN_NAME" --cpu 1 --mem 1 --disk 4 --ttl 30m --label "e2e=$TOKEN_NAME" --label part=a --user nobody 2>>"$LOG")" || LA=""
    LB="$("$CLI" create --name "lb-$TOKEN_NAME" --cpu 1 --mem 1 --disk 4 --ttl 30m --label "e2e=$TOKEN_NAME" --label part=b 2>>"$LOG")" || LB=""
    GOT="$("$CLI" exec "$LA" -- id -un < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = nobody ] && check "exec runs as the box's default user" ok || check "exec runs as the box's default user (got $GOT)" fail
    GOT="$("$CLI" list --json --label part=a 2>>"$LOG" | python3 -c 'import json,sys; print(" ".join(b["id"] for b in json.load(sys.stdin)))')" || true
    [ "$GOT" = "$LA" ] && check "list --label finds one box" ok || check "list --label finds one box (got $GOT)" fail
    "$CLI" sweep -y --label part=a >>"$LOG" 2>&1 || true
    GOT="$("$CLI" list --json --label "e2e=$TOKEN_NAME" 2>>"$LOG" | python3 -c 'import json,sys; print(" ".join(b["id"] for b in json.load(sys.stdin)))')" || true
    [ "$GOT" = "$LB" ] && check "sweep --label deletes only the labelled box" ok || check "sweep --label deletes only the labelled box (left $GOT)" fail
    [ -n "$LB" ] && "$CLI" delete "$LB" >>"$LOG" 2>&1

    log "network: internet yes, node no"
    RC="$(reach "$ID" 1.1.1.1 443)"
    [ "$RC" = 0 ] && check "box reaches the internet" ok || check "box reaches the internet (got $RC)" fail

    # Another node's public address is out of reach only through IP set
    # proxbox-nodes. One node has no other node, so put a public address in
    # the set for a moment and check that the box loses it.
    IPSET=/cluster/firewall/ipset/proxbox-nodes
    echo "pvesh get $IPSET --output-format json" | $E2E_ROOT 2>>"$LOG" | grep -q "\"$NODE_IP\"" \
        && check "IP set proxbox-nodes holds the node address $NODE_IP" ok \
        || check "IP set proxbox-nodes holds the node address $NODE_IP" fail
    echo "pvesh create $IPSET --cidr 1.1.1.1 --comment proxbox-e2e && sleep 20" | node
    RC="$(reach "$ID" 1.1.1.1 443)"
    echo "pvesh delete $IPSET/1.1.1.1 && sleep 20" | node
    [ "$RC" = 124 ] && check "box cannot reach an address in IP set proxbox-nodes" ok \
        || check "box cannot reach an address in IP set proxbox-nodes (got $RC)" fail
    RC="$(reach "$ID" 1.1.1.1 443)"
    [ "$RC" = 0 ] && check "box reaches the address again once it leaves the IP set" ok \
        || check "box reaches the address again once it leaves the IP set (got $RC)" fail

    for target in "$GATEWAY:8006" "$NODE_IP:8006" "$NODE_IP:8009" "$GATEWAY6%eth0:8006" "$GATEWAY6%eth0:22"; do
        RC="$(reach "$ID" "${target%:*}" "${target##*:}")"
        [ "$RC" = 124 ] && check "box cannot reach the node at $target" ok \
            || check "box cannot reach the node at $target (got $RC)" fail
    done

    "$CLI" delete "$ID" 2>&1 | tee -a "$LOG" && check delete ok || check delete fail
    "$CLI" list --json > "$WORK/list2.json"
    python3 - "$WORK/list2.json" "$ID" <<'EOF' && check "box gone after delete" ok || check "box gone after delete" fail
import json, sys
assert all(b["id"] != sys.argv[2] for b in json.load(open(sys.argv[1])))
EOF
fi

log "reaper: an idle box goes, a box with an open exec stays"
IDLE="$(new_box "idle-$TOKEN_NAME" --ttl 1m)" || IDLE=""
BUSY="$(new_box "busy-$TOKEN_NAME" --ttl 1m)" || BUSY=""
if [ -n "$IDLE" ] && [ -n "$BUSY" ]; then
    START=$(date +%s)
    RC="$(reach "$IDLE" "$GATEWAY" 8006)"
    [ "$RC" = 124 ] && check "a new box is isolated at once" ok || check "a new box is isolated at once (got $RC)" fail
    BUSY_VMID="$("$CLI" list --json | python3 -c 'import json,sys; print(next(b["vmid"] for b in json.load(sys.stdin) if b["id"] == sys.argv[1]))' "$BUSY")" || true
    BUSY_IP="$(echo "lxc-info -n $BUSY_VMID -iH | grep -v : | head -1" | $E2E_ROOT 2>>"$LOG" | tail -1)"
    # lxc-info does not list link-local addresses; read it in the box.
    BUSY_IP6="$("$CLI" exec "$BUSY" -- sh -c "awk '\$6 == \"eth0\" && \$1 ~ /^fe80/ {print \$1}' /proc/net/if_inet6 | sed 's/.\{4\}/&:/g; s/:\$//'" < /dev/null 2>>"$LOG")"
    for target in "$BUSY_IP" "$BUSY_IP6%eth0"; do
        RC="$(reach "$IDLE" "$target" 22)"
        [ "$RC" = 124 ] && check "a box cannot reach another box ($target)" ok \
            || check "a box cannot reach another box ($target, got $RC)" fail
    done

    "$CLI" exec "$BUSY" -- sleep 170 < /dev/null >/dev/null 2>>"$LOG" &
    BUSY_EXEC=$!
    for _ in $(seq 1 20); do
        gone "$IDLE" && break
        sleep 10
    done
    TOOK=$(( $(date +%s) - START ))
    gone "$IDLE" && check "the idle box was reaped (${TOOK}s after create, lease 60s)" ok \
        || check "the idle box was not reaped after ${TOOK}s" fail
    sleep $(( START + 150 - $(date +%s) > 0 ? START + 150 - $(date +%s) : 0 ))
    gone "$BUSY" && check "the box with an open exec was reaped" fail \
        || check "the box with an open exec is kept ($(( $(date +%s) - START ))s, lease 60s)" ok
    wait "$BUSY_EXEC" || true
    END=$(date +%s)
    for _ in $(seq 1 20); do
        gone "$BUSY" && break
        sleep 10
    done
    gone "$BUSY" && check "the box was reaped after its exec ended ($(( $(date +%s) - END ))s later)" ok \
        || check "the box was not reaped after its exec ended" fail
else
    check "create the reaper boxes" fail
fi

log "settings from before 0.9: the retired limit keys are ignored, and nothing limits box count or size"
retired() { # add | remove, then restart the service and wait for it
    local edit="printf 'max_boxes_per_token = 1\nmax_mem_gb_per_token = 1\nmax_cpu = 1\nmax_mem_gb = 1\n' >> /etc/pve/priv/proxbox/config.toml"
    [ "$1" = remove ] && edit="sed -i '/^max_\(boxes_per_token\|mem_gb_per_token\|cpu\|mem_gb\) = /d' /etc/pve/priv/proxbox/config.toml"
    printf '%s\n' "$edit" "systemctl restart proxbox" | node
    for _ in $(seq 1 30); do
        curl -sk --max-time 3 "$E2E_URL/api/v1/version" >/dev/null && return 0
        sleep 2
    done
    return 1
}
retired add && check "the service starts with retired keys in its settings" ok \
    || check "the service starts with retired keys in its settings" fail
big_box() { "$CLI" create --name "$1" --cpu 2 --mem 2 --disk 4 ${E2E_IMAGE:+--image "$E2E_IMAGE"} 2>>"$LOG"; }
S1="$(big_box "s1-$TOKEN_NAME")" || S1=""
S2="$(big_box "s2-$TOKEN_NAME")" || S2=""
[ -n "$S1" ] && [ -n "$S2" ] && check "two 2 CPU, 2 GB boxes past the old limits of 1" ok \
    || check "two 2 CPU, 2 GB boxes past the old limits of 1" fail
if msg="$("$CLI" create --name "huge-$TOKEN_NAME" --cpu 1 --mem 1 --disk 100000 2>&1)"; then
    check "a 100000 GB disk is refused for lack of storage" fail
else
    echo "$msg" >> "$LOG"
    echo "$msg" | grep -q "does not fit" && ! echo "$msg" | grep -q "HTTP" \
        && check "a 100000 GB disk is refused for lack of storage, with no HTTP status" ok \
        || check "a 100000 GB disk is refused for lack of storage (got: $msg)" fail
fi
if [ -z "$S1" ]; then
    check "growing a disk past the storage is refused (no box to grow)" fail
elif msg="$("$CLI" resize "$S1" --disk 100000 2>&1)"; then
    check "growing a disk past the storage is refused" fail
else
    echo "$msg" >> "$LOG"
    echo "$msg" | grep -q "does not fit" && ! echo "$msg" | grep -q "HTTP" \
        && check "growing a disk past the storage is refused, with no HTTP status" ok \
        || check "growing a disk past the storage is refused (got: $msg)" fail
fi
log "no box can be kept: the CLI explains the removed --keep, refuses a ttl over 4 days itself, and the node refuses keep from older clients"
before="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')"
if msg="$("$CLI" create --name "kept-$TOKEN_NAME" --keep 2>&1)"; then
    check "create --keep is refused" fail
else
    echo "$msg" >> "$LOG"
    echo "$msg" | grep -q "cannot be kept since proxbox 0.10. A box is deleted after it is idle for its --ttl" \
        && check "create --keep is refused with the reason and the lease rules" ok \
        || check "create --keep is refused (got: $msg)" fail
fi
if msg="$("$CLI" create --name "long-$TOKEN_NAME" --ttl 5d 2>&1)"; then
    check "create --ttl 5d is refused" fail
else
    echo "$msg" >> "$LOG"
    echo "$msg" | grep -q "5d is longer than 4d, the longest ttl" && ! echo "$msg" | grep -q "Creating" \
        && check "create --ttl 5d is refused before any work, naming the longest ttl" ok \
        || check "create --ttl 5d is refused (got: $msg)" fail
fi
if [ -z "$S1" ]; then
    check "clone --keep is refused (no box to clone)" fail
elif msg="$("$CLI" clone "$S1" --keep 2>&1)"; then
    check "clone --keep is refused" fail
else
    echo "$msg" >> "$LOG"
    echo "$msg" | grep -q "cannot be kept since proxbox 0.10" \
        && check "clone --keep is refused with the reason" ok \
        || check "clone --keep is refused (got: $msg)" fail
fi
after="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')"
[ "$before" = "$after" ] && check "the refused creates and clone made no box" ok \
    || check "the refused creates and clone made no box ($before boxes before, $after after)" fail
kept_request() {
    curl -sk -o "$WORK/kept.json" -w '%{http_code}' -X POST -H 'Content-Type: application/json' \
        -H "Authorization: PVEAPIToken=$E2E_USER!$TOKEN_NAME=$SECRET" --data "$2" "$E2E_URL/api/v1/$1"
}
code="$(kept_request boxes \
    '{"request_id":"kept-'"$TOKEN_NAME"'","name":null,"cpu":1,"mem_gb":1,"disk_gb":4,"image":null,"node":null,"ttl_secs":null,"keep":true}')"
cat "$WORK/kept.json" >> "$LOG"
[ "$code" = 400 ] && grep -q "cannot be kept" "$WORK/kept.json" \
    && check "the node refuses a create with keep (HTTP 400)" ok \
    || check "the node refuses a create with keep (HTTP $code)" fail
code="$(kept_request boxes \
    '{"request_id":"long-'"$TOKEN_NAME"'","name":null,"cpu":1,"mem_gb":1,"disk_gb":4,"image":null,"node":null,"ttl_secs":432000,"keep":false}')"
cat "$WORK/kept.json" >> "$LOG"
[ "$code" = 400 ] && grep -q "ttl must be from 1 minute to 1d; each use of a box starts its lease again" "$WORK/kept.json" \
    && check "the node refuses a 5-day ttl from an older client, with the limit (HTTP 400)" ok \
    || check "the node refuses a 5-day ttl from an older client (HTTP $code)" fail
if [ -z "$S1" ]; then
    check "the node refuses a clone with keep (no box to clone)" fail
else
    code="$(kept_request "boxes/$S1/clone" '{"request_id":"keptc-'"$TOKEN_NAME"'","name":null,"ttl_secs":null,"keep":true}')"
    cat "$WORK/kept.json" >> "$LOG"
    [ "$code" = 400 ] && grep -q "cannot be kept" "$WORK/kept.json" \
        && check "the node refuses a clone with keep (HTTP 400)" ok \
        || check "the node refuses a clone with keep (HTTP $code)" fail
fi
retired remove || check "the service restarts without the retired keys" fail

log "maximum box age: info reports it, a longer ttl is refused, and a box in use is deleted when it reaches it"
INFO_AGE="$("$CLI" info --json 2>>"$LOG" | python3 -c 'import json,sys; i = json.load(sys.stdin); print(i["max_age_secs"], any("deleted 1d after it is made" in l for l in i["limits"]))')"
[ "$INFO_AGE" = "86400 True" ] && check "info reports a maximum box age of 1 day, in max_age_secs and limits" ok \
    || check "info reports a maximum box age of 1 day (got: $INFO_AGE)" fail
before="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')"
if msg="$("$CLI" create --name "old-$TOKEN_NAME" --ttl 2d 2>&1)"; then
    check "create --ttl 2d is refused by the node" fail
else
    echo "$msg" >> "$LOG"
    echo "$msg" | grep -q "ttl must be from 1 minute to 1d" && echo "$msg" | grep -q "a box is deleted 1d after it is made" \
        && check "create --ttl 2d is refused, naming the 1d maximum age" ok \
        || check "create --ttl 2d is refused (got: $msg)" fail
fi
after="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')"
[ "$before" = "$after" ] && check "the refused create made no box" ok \
    || check "the refused create made no box ($before boxes before, $after after)" fail
max_age() { # set SECS | reset, then restart the service and wait for it
    local edit="sed -i 's/^default_ttl_secs = .*/default_ttl_secs = 60/' /etc/pve/priv/proxbox/config.toml && echo 'max_age_secs = ${2:-}' >> /etc/pve/priv/proxbox/config.toml"
    [ "$1" = reset ] && edit="sed -i 's/^default_ttl_secs = .*/default_ttl_secs = 21600/; /^max_age_secs = /d' /etc/pve/priv/proxbox/config.toml"
    printf '%s\n' "$edit" "systemctl restart proxbox" | node
    for _ in $(seq 1 30); do
        curl -sk --max-time 3 "$E2E_URL/api/v1/version" >/dev/null && return 0
        sleep 2
    done
    return 1
}
if max_age set 150; then
    # A 1m lease, so the use at 100 s moves the lease end by more than the
    # minute the worker waits for before it writes, and the cap shows.
    OLD="$(new_box "old-$TOKEN_NAME" --ttl 1m)" || OLD=""
    if [ -n "$OLD" ]; then
        START=$(date +%s)
        ENDS="$("$CLI" list --json | python3 -c 'import json,sys; b = next(b for b in json.load(sys.stdin) if b["id"] == sys.argv[1]); print(b["lease_until"] - b["created"], b["max_age_secs"])' "$OLD")" || ENDS=""
        [ "$ENDS" = "60 150" ] && check "a 1m box under a 150s maximum age lists a 60s lease and max_age_secs 150" ok \
            || check "a 1m box under a 150s maximum age (lease length and max age: $ENDS)" fail
        "$CLI" exec "$OLD" -- sleep 400 < /dev/null >/dev/null 2>>"$LOG" &
        OLD_EXEC=$!
        sleep 100
        "$CLI" exec "$OLD" -- true < /dev/null >/dev/null 2>>"$LOG" || true
        LEFT="$("$CLI" list --json | python3 -c 'import json,sys; b = next(b for b in json.load(sys.stdin) if b["id"] == sys.argv[1]); print(b["lease_until"] - b["created"])' "$OLD")" || LEFT=""
        [ "$LEFT" = 150 ] && check "use of the box moves its lease end only as far as the maximum age" ok \
            || check "use of the box moves its lease end only as far as the maximum age (lease end - created: $LEFT)" fail
        kill -0 "$OLD_EXEC" 2>/dev/null && BUSY_AT_100=yes || BUSY_AT_100=no
        for _ in $(seq 1 30); do
            gone "$OLD" && break
            sleep 5
        done
        TOOK=$(( $(date +%s) - START ))
        # Reaper every 30 s: the box goes between 150 and about 190 s after create.
        if [ "$BUSY_AT_100" = yes ] && gone "$OLD" && [ "$TOOK" -le 210 ]; then
            check "the box with an open exec was deleted at its maximum age (${TOOK}s after create, max age 150s)" ok
        else
            check "the box with an open exec was deleted at its maximum age (${TOOK}s after create, exec open at 100s: $BUSY_AT_100, gone: $(gone "$OLD" && echo yes || echo no))" fail
        fi
        kill "$OLD_EXEC" 2>/dev/null || true
        wait "$OLD_EXEC" 2>/dev/null || true
    else
        check "create the maximum age box" fail
    fi
    max_age reset || check "the service restarts with the default maximum age" fail
else
    check "the service starts with max_age_secs = 150" fail
fi

log "another token of the same user: list shows its box, nothing else may touch it; sweep deletes only the caller's boxes"
OTHER_TOKEN="${TOKEN_NAME}b"
OTHER_SECRET="$(make_token "$OTHER_TOKEN")"
PROXBOX_TOKEN_SECRET="$OTHER_SECRET" "$CLI" login "$E2E_URL" --token-id "$E2E_USER!$OTHER_TOKEN" \
    --fingerprint "$FINGERPRINT" --name e2e-other >>"$LOG" 2>&1
OTHER="$(PROXBOX_CONTEXT=e2e-other new_box "other-$TOKEN_NAME")" || OTHER=""
export PROXBOX_CONTEXT=e2e
if [ -n "$OTHER" ]; then
    "$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys
b = [x for x in json.load(sys.stdin) if x["id"] == sys.argv[1]]
sys.exit(not (b and b[0]["owner"] == sys.argv[2]))' "$OTHER" "$E2E_USER!$OTHER_TOKEN" \
        && check "list shows another token's box of the same user, with its owner" ok \
        || check "list shows another token's box of the same user, with its owner" fail
    if msg="$("$CLI" exec "$OTHER" true 2>&1)"; then
        check "exec in another token's box is refused" fail
    else
        echo "$msg" >> "$LOG"
        echo "$msg" | grep -q "belongs to token $E2E_USER!$OTHER_TOKEN" \
            && check "exec in another token's box is refused, naming the owner" ok \
            || check "exec in another token's box is refused, naming the owner (got: $msg)" fail
    fi
    "$CLI" delete "$OTHER" >>"$LOG" 2>&1 && check "delete of another token's box is refused" fail \
        || check "delete of another token's box is refused" ok
else
    check "create a box with another token" fail
fi
"$CLI" sweep --yes 2>&1 | tee -a "$LOG"
[ "$(box_count)" = 0 ] && check "sweep deleted all of the caller's boxes" ok || check "sweep left boxes behind" fail
[ -n "$OTHER" ] && ! PROXBOX_CONTEXT=e2e-other gone "$OTHER" && check "sweep kept another token's box" ok \
    || check "sweep kept another token's box" fail
PROXBOX_CONTEXT=e2e-other "$CLI" delete "$OTHER" >>"$LOG" 2>&1 || true

log "terminal: exec -it and shell, as a person at a keyboard"
TTYBOX="$(new_box "tty-$TOKEN_NAME")" || TTYBOX=""
if [ -n "$TTYBOX" ]; then
    rc=0
    python3 e2e/tty_client.py "$CLI" "$TTYBOX" > "$WORK/tty.out" 2>>"$LOG" || rc=$?
    seen=0
    while IFS= read -r line; do
        case "$line" in
            "PASS "*) check "${line#PASS }" ok; seen=1 ;;
            "FAIL "*) check "${line#FAIL }" fail; seen=1 ;;
            *) echo "$line" >> "$LOG" ;;
        esac
    done < "$WORK/tty.out"
    [ "$seen" = 1 ] || check "the terminal client stopped early (exit $rc; see the log)" fail
    # The timed-out terminal command and its background child must be gone.
    sleeping="$("$CLI" exec "$TTYBOX" sh -c 'for p in /proc/[0-9]*; do cat "$p/comm" 2>/dev/null; done | grep -c "^sleep$" || true' 2>>"$LOG")"
    [ "$sleeping" = 0 ] && check "nothing of a timed-out terminal command is left in the box" ok \
        || check "a timed-out terminal command left $sleeping sleep processes in the box" fail
    rc=0
    msg="$("$CLI" exec -t "$TTYBOX" true < /dev/null 2>&1)" || rc=$?
    [ "$rc" = 255 ] && echo "$msg" | grep -q "needs a terminal" \
        && check "exec -t without a terminal is refused" ok \
        || check "exec -t without a terminal (exit $rc: $msg)" fail
    "$CLI" delete "$TTYBOX" >>"$LOG" 2>&1 || true
else
    check "create a box for the terminal checks" fail
fi

log "MCP: an agent's client creates, runs commands in and deletes a box"
. e2e/mcp-lib.sh
echo "cat /etc/pve/pve-root-ca.pem" | $E2E_ROOT 2>>"$LOG" > "$WORK/ca.pem"
mcp_guards mcp "$E2E_URL" "$E2E_USER!$TOKEN_NAME=$SECRET"
mcp_client "mcp stdio" "$WORK/ca.pem" stdio "$CLI"
mcp_client "mcp http" "$WORK/ca.pem" http "$E2E_URL/mcp" "$E2E_USER!$TOKEN_NAME=$SECRET"

log "MCP over HTTP from another machine: proxbox mcp --listen, with the node from PROXBOX_URL and no saved context"
# E2E_BRIDGE_PORT: a free local port for the bridge (other tools may hold 18080).
BRIDGE_PORT="${E2E_BRIDGE_PORT:-18080}"
BRIDGE="http://127.0.0.1:$BRIDGE_PORT"
mkdir -p "$WORK/no-config"
XDG_CONFIG_HOME="$WORK/no-config" PROXBOX_URL="$E2E_URL" PROXBOX_FINGERPRINT="$FINGERPRINT" \
    "$CLI" mcp --listen "127.0.0.1:$BRIDGE_PORT" >>"$LOG" 2>&1 &
BRIDGE_PID=$!
for _ in $(seq 1 20); do curl -s -o /dev/null "$BRIDGE/mcp" && break; sleep 0.5; done
mcp_guards "mcp bridge" "$BRIDGE" "$E2E_USER!$TOKEN_NAME=$SECRET"
code="$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' -H "Authorization: PVEAPIToken=$E2E_USER!$TOKEN_NAME=wrong" \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "$BRIDGE/mcp")" || true
[ "$code" = 401 ] && check "mcp bridge: a token the node rejects is refused (HTTP 401)" ok \
    || check "mcp bridge: a token the node rejects (HTTP $code)" fail
mcp_client "mcp bridge" "$WORK/ca.pem" http "$BRIDGE/mcp" "$E2E_USER!$TOKEN_NAME=$SECRET"
kill "$BRIDGE_PID" 2>/dev/null || true

log "remove the test tokens"
remove_token "$TOKEN_NAME"
remove_token "$OTHER_TOKEN"

{
    echo "run: $RUN"
    echo "package: $(basename "$DEB") $(sha256sum "$DEB" | cut -d' ' -f1)"
    echo "node: $E2E_URL"
    echo "passed: $pass"
    echo "failed: $fail"
} | tee "$OUT/summary.txt"
[ "$fail" -eq 0 ]
