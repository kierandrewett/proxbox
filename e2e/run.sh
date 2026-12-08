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
#              "--rootfs-storage local" on a node without LVM
#
# With e2e/test-node.sh on the same host:
#   E2E_ROOT="e2e/test-node.sh ssh bash -s" E2E_URL=https://127.0.0.1:8009 \
#   E2E_INIT_ARGS="--rootfs-storage local" e2e/run.sh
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

log "create a test token with the ProxboxUser role"
SECRET="$(cat <<EOF | $E2E_ROOT 2>>"$LOG" | tail -1
set -e
pveum user list --output-format json | grep -q '"$E2E_USER"' || pveum user add $E2E_USER --comment 'proxbox e2e'
pveum user token add $E2E_USER $TOKEN_NAME --privsep 1 --output-format json | python3 -c 'import json,sys; print(json.load(sys.stdin)["value"])'
pveum acl modify /pool/proxbox --roles ProxboxUser --users $E2E_USER --tokens '$E2E_USER!$TOKEN_NAME'
EOF
)"
[ -n "$SECRET" ] || { log "could not create the test token"; exit 1; }

FINGERPRINT="$(cat <<'EOF' | $E2E_ROOT 2>>"$LOG" | tail -1
f=/etc/pve/local/pveproxy-ssl.pem; [ -f "$f" ] || f=/etc/pve/local/pve-ssl.pem
openssl x509 -in "$f" -noout -fingerprint -sha256 | cut -d= -f2
EOF
)"
log "node certificate $FINGERPRINT"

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

    log "files stay inside the box"
    echo "echo 'proxbox e2e host file' > /root/proxbox-e2e-host-file" | node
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
    refused /proc/1/root/etc/hostname
    refused /proc/kcore
    echo "rm -f /root/proxbox-e2e-host-file" | node

    "$CLI" delete "$ID" 2>&1 | tee -a "$LOG" && check delete ok || check delete fail
    "$CLI" list --json > "$WORK/list2.json"
    python3 - "$WORK/list2.json" "$ID" <<'EOF' && check "box gone after delete" ok || check "box gone after delete" fail
import json, sys
assert all(b["id"] != sys.argv[2] for b in json.load(open(sys.argv[1])))
EOF
fi

log "remove the test token"
# Remove the token's ACL first; Proxmox keeps ACL entries of deleted tokens.
echo "pveum acl delete /pool/proxbox --roles ProxboxUser --tokens '$E2E_USER!$TOKEN_NAME'; pveum user token remove $E2E_USER $TOKEN_NAME" | node

{
    echo "run: $RUN"
    echo "package: $(basename "$DEB") $(sha256sum "$DEB" | cut -d' ' -f1)"
    echo "node: $E2E_URL"
    echo "passed: $pass"
    echo "failed: $fail"
} | tee "$OUT/summary.txt"
[ "$fail" -eq 0 ]
