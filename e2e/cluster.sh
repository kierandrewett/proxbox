#!/usr/bin/env bash
# Live end-to-end run against a two-node Proxmox VE cluster: every request
# goes to node A, and the boxes it reaches live on node B.
#
# Needs:
#   E2E_ROOT_A, E2E_ROOT_B  commands that run a root shell script from stdin
#                           on node A and node B
#   E2E_URL_A, E2E_URL_B    proxbox URLs of node A and node B
#   E2E_DEB                 the package to test (default: newest target/debian/proxbox_*.deb)
# Optional:
#   E2E_IMAGE      image to create boxes from (default: the server default)
#   E2E_INIT_ARGS  extra arguments for `proxbox init`, as for e2e/run.sh
#
# Both nodes need net.ipv4.ip_forward=1. The host running this script needs
# python3 with venv (Debian: python3-venv) and internet access for the MCP
# checks. The run edits the quota settings in
# /etc/pve/priv/proxbox/config.toml and sets them back to the defaults.
#
# With two e2e/test-node.sh nodes on the same host, joined with
# `TEST_NODE=2 e2e/test-node.sh join`:
#   E2E_ROOT_A="e2e/test-node.sh ssh bash -s" E2E_URL_A=https://127.0.0.1:8009 \
#   E2E_ROOT_B="env TEST_NODE=2 e2e/test-node.sh ssh bash -s" E2E_URL_B=https://127.0.0.1:8109 \
#   E2E_INIT_ARGS="--rootfs-storage local --enable-firewall" e2e/cluster.sh
#
# Writes e2e-results/<UTC time>-cluster/ with the full log and summary.txt.
set -euo pipefail
export PATH="/usr/local/bin:/usr/bin:/bin:$PATH"

: "${E2E_ROOT_A:?set E2E_ROOT_A to a command that runs a root script from stdin on node A}"
: "${E2E_ROOT_B:?set E2E_ROOT_B to a command that runs a root script from stdin on node B}"
: "${E2E_URL_A:?set E2E_URL_A to the proxbox URL of node A}"
: "${E2E_URL_B:?set E2E_URL_B to the proxbox URL of node B}"
DEB="${E2E_DEB:-$(ls -t target/debian/proxbox_*_amd64.deb 2>/dev/null | head -1)}"
[ -f "$DEB" ] || { echo "no package; run just deb or set E2E_DEB" >&2; exit 2; }
DEB="$(realpath "$DEB")"

RUN="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="e2e-results/$RUN-cluster"
mkdir -p "$OUT"
LOG="$OUT/log.txt"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export XDG_CONFIG_HOME="$WORK/config"
TOKEN_NAME="e2e$(date -u +%H%M%S)"
E2E_USER="proxbox-e2e@pve"

log() { printf '[cluster] %s\n' "$*" | tee -a "$LOG" >&2; }
on_a() { $E2E_ROOT_A 2>&1 | tee -a "$LOG"; }
on_b() { $E2E_ROOT_B 2>&1 | tee -a "$LOG"; }
# value_on ROOT: runs a script on a node and prints its last output line.
value_on() { $1 2>>"$LOG" | tail -1; }
pass=0
fail=0
check() {
    if [ "$2" = ok ]; then pass=$((pass + 1)); log "PASS $1"; else fail=$((fail + 1)); log "FAIL $1"; fi
}

log "run $RUN, package $(basename "$DEB"), node A $E2E_URL_A, node B $E2E_URL_B"
sha256sum "$DEB" | tee -a "$LOG"
(cd "$WORK" && ar x "$DEB" && tar -xf data.tar.* ./usr/bin/proxbox)
CLI="$WORK/usr/bin/proxbox"
"$CLI" --version | tee -a "$LOG"

install_script() {
    echo "cat > /tmp/proxbox-e2e.deb.b64 <<'B64'"; base64 -w 76 "$DEB"; echo "B64"
    echo 'base64 -d /tmp/proxbox-e2e.deb.b64 > /tmp/proxbox-e2e.deb && rm /tmp/proxbox-e2e.deb.b64'
    # --reinstall: the same version again still restarts the service, so it
    # serves the node certificates /etc/pve lists now.
    echo 'DEBIAN_FRONTEND=noninteractive apt-get install -y --reinstall --allow-downgrades /tmp/proxbox-e2e.deb >/dev/null && rm /tmp/proxbox-e2e.deb'
    echo 'dpkg-query -W proxbox; pvecm nodes'
}
log "install the package on both nodes"
install_script | on_a
install_script | on_b

log "proxbox init on node A"
echo "proxbox init ${E2E_INIT_ARGS:-}" | on_a

NODE_A="$(echo hostname | value_on "$E2E_ROOT_A")"
NODE_B="$(echo hostname | value_on "$E2E_ROOT_B")"
LINK_A="$(echo "getent ahostsv4 \$(hostname) | awk 'NR == 1 {print \$1}'" | value_on "$E2E_ROOT_A")"
fingerprint_script() {
    cat <<'EOF'
f=/etc/pve/local/pveproxy-ssl.pem; [ -f "$f" ] || f=/etc/pve/local/pve-ssl.pem
openssl x509 -in "$f" -noout -fingerprint -sha256 | cut -d= -f2
EOF
}
FP_A="$(fingerprint_script | value_on "$E2E_ROOT_A")"
FP_B="$(fingerprint_script | value_on "$E2E_ROOT_B")"
log "node A $NODE_A ($LINK_A), node B $NODE_B"

# make_token NAME: a token of the e2e user with the ProxboxUser role; prints
# its secret. Users and ACLs are cluster-wide, so node A makes them.
make_token() {
    cat <<EOF | value_on "$E2E_ROOT_A"
set -e
pveum user list --output-format json | grep -q '"$E2E_USER"' || pveum user add $E2E_USER --comment 'proxbox e2e'
pveum user token add $E2E_USER $1 --privsep 1 --output-format json | python3 -c 'import json,sys; print(json.load(sys.stdin)["value"])'
pveum acl modify /pool/proxbox --roles ProxboxUser --users $E2E_USER --tokens '$E2E_USER!$1'
EOF
}
SECRET="$(make_token "$TOKEN_NAME")"
[ -n "$SECRET" ] || { log "could not create the test token"; exit 1; }

wait_service() { # URL
    for _ in $(seq 1 60); do
        curl -sk --max-time 3 "$1/api/v1/version" >/dev/null && return 0
        sleep 2
    done
    return 1
}
log "wait for both node services (node B reads the service token init wrote)"
wait_service "$E2E_URL_A" && wait_service "$E2E_URL_B" && check "both node services answer" ok \
    || check "both node services answer" fail

log "IP set proxbox-nodes holds both nodes' cluster addresses"
LINK_B="$(echo "getent ahostsv4 \$(hostname) | awk 'NR == 1 {print \$1}'" | value_on "$E2E_ROOT_B")"
SET="$(echo "pvesh get /cluster/firewall/ipset/proxbox-nodes --output-format json" | value_on "$E2E_ROOT_A")"
echo "$SET" >> "$LOG"
for ip in "$LINK_A" "$LINK_B"; do
    case "$SET" in
        *"\"$ip\""*) check "IP set proxbox-nodes holds $ip" ok ;;
        *) check "IP set proxbox-nodes holds $ip" fail ;;
    esac
done
# Node B's service started before init and read the IP set once the settings appeared.
WARNINGS="$(echo 'journalctl -q -o cat _SYSTEMD_INVOCATION_ID=$(systemctl show -p InvocationID --value proxbox)' \
    | $E2E_ROOT_B 2>>"$LOG" | tee -a "$LOG" | grep -c 'not in firewall IP set')" || true
[ "$WARNINGS" = 0 ] && check "node B's service finds its addresses in IP set proxbox-nodes" ok \
    || check "node B's service finds its addresses in IP set proxbox-nodes (warnings: $WARNINGS)" fail

login() { # URL FINGERPRINT NAME
    PROXBOX_TOKEN_SECRET="$SECRET" "$CLI" login "$1" --token-id "$E2E_USER!$TOKEN_NAME" \
        --fingerprint "$2" --name "$3" >>"$LOG" 2>&1
}
login "$E2E_URL_A" "$FP_A" a && login "$E2E_URL_B" "$FP_B" b && check "login to both nodes" ok \
    || check "login to both nodes" fail
export PROXBOX_CONTEXT=a

box_field() { # ID FIELD
    "$CLI" list --json 2>>"$LOG" | python3 -c '
import json, sys
print(next((str(b[sys.argv[2]]) for b in json.load(sys.stdin) if b["id"] == sys.argv[1]), ""))' "$1" "$2"
}
gone() { [ -z "$(box_field "$1" id)" ]; }
new_box() { # NAME [ARGS...]: creates a box through the current context and prints its ID
    local name="$1"
    shift
    "$CLI" create --name "$name" --cpu 1 --mem 1 --disk 4 ${E2E_IMAGE:+--image "$E2E_IMAGE"} "$@" 2>>"$LOG"
}

log "create through node A, on node B"
START=$(date +%s)
ID="$(new_box "far-$TOKEN_NAME" --node "$NODE_B")" || ID=""
if [ -n "$ID" ] && [ "$(box_field "$ID" node)" = "$NODE_B" ]; then
    check "create --node $NODE_B through node A ($(( $(date +%s) - START ))s)" ok
else
    check "create --node $NODE_B through node A" fail
fi

if [ -n "$ID" ]; then
    log "exec through node A into the box on node B"
    rc=0
    GOT="$("$CLI" exec "$ID" -- sh -c 'echo out; echo err >&2; exit 7' < /dev/null 2>"$WORK/err")" || rc=$?
    [ "$rc" = 7 ] && [ "$GOT" = out ] && grep -qx err "$WORK/err" \
        && check "exec through node A returns exit code 7 and both streams" ok \
        || check "exec through node A (rc $rc, out '$GOT')" fail
    GOT="$(printf 'one\ntwo\n' | "$CLI" exec "$ID" -- cat 2>>"$LOG")" || true
    [ "$GOT" = "$(printf 'one\ntwo')" ] && check "exec through node A passes standard input" ok \
        || check "exec through node A passes standard input (got $GOT)" fail

    log "a client that disconnects from node A stops the command on node B"
    "$CLI" exec "$ID" -- sleep 302 < /dev/null 2>>"$LOG" &
    EXEC_PID=$!
    sleep 3
    kill -KILL "$EXEC_PID"
    wait "$EXEC_PID" 2>/dev/null || true
    sleep 5
    LEFT="$("$CLI" exec "$ID" -- sh -c 'for p in /proc/[0-9]*; do tr "\0" " " < "$p/cmdline"; echo; done 2>/dev/null | grep -c "^sleep 302" || true' \
        < /dev/null 2>>"$LOG")" || true
    [ "$LEFT" = 0 ] && check "exec through node A stops when the client disconnects" ok \
        || check "exec through node A left the command running ($LEFT left)" fail

    log "push and pull 20 MB through node A"
    head -c 20971520 /dev/urandom > "$WORK/data.bin"
    SUM="$(sha256sum "$WORK/data.bin" | cut -d' ' -f1)"
    "$CLI" push "$ID" "$WORK/data.bin" /root/data.bin >>"$LOG" 2>&1 && check "push through node A" ok \
        || check "push through node A" fail
    BOX_SUM="$("$CLI" exec "$ID" -- sha256sum /root/data.bin < /dev/null 2>>"$LOG" | cut -d' ' -f1)" || true
    [ "$BOX_SUM" = "$SUM" ] && check "the file pushed through node A matches in the box" ok \
        || check "the file pushed through node A matches in the box" fail
    "$CLI" pull "$ID" /root/data.bin "$WORK/back.bin" >>"$LOG" 2>&1 \
        && [ "$(sha256sum "$WORK/back.bin" | cut -d' ' -f1)" = "$SUM" ] \
        && check "pull through node A matches the original" ok || check "pull through node A matches the original" fail

    log "jobs, resize, snapshots and clone through node A, on node B"
    JOB="$("$CLI" exec -d "$ID" sh -c 'echo far-job; exit 3' < /dev/null 2>>"$LOG")" || JOB=""
    RC=0
    "$CLI" logs -f "$ID" "$JOB" > "$WORK/job.out" 2>>"$LOG" || RC=$?
    [ -n "$JOB" ] && [ "$RC" = 3 ] && grep -q far-job "$WORK/job.out" \
        && check "a background job through node A runs on node B and logs -f follows it" ok \
        || check "a background job through node A (rc $RC)" fail
    "$CLI" resize "$ID" --cpu 2 >>"$LOG" 2>&1 && check "resize through node A" ok || check "resize through node A" fail
    "$CLI" exec "$ID" -- sh -c 'echo before > /root/state' < /dev/null 2>>"$LOG" || true
    "$CLI" snapshot create "$ID" s1 >>"$LOG" 2>&1 && check "snapshot create through node A" ok \
        || check "snapshot create through node A" fail
    "$CLI" exec "$ID" -- sh -c 'echo after > /root/state' < /dev/null 2>>"$LOG" || true
    "$CLI" snapshot rollback "$ID" s1 >>"$LOG" 2>&1 || true
    GOT="$("$CLI" exec "$ID" -- cat /root/state < /dev/null 2>>"$LOG")" || true
    [ "$GOT" = before ] && check "rollback through node A" ok || check "rollback through node A (got $GOT)" fail
    CLONE="$("$CLI" clone "$ID" --ttl 30m 2>>"$LOG")" || CLONE=""
    GOT="$([ -n "$CLONE" ] && "$CLI" list --json 2>>"$LOG" \
        | python3 -c 'import json,sys; print([b["node"] for b in json.load(sys.stdin) if b["id"]==sys.argv[1]][0])' "$CLONE")" || true
    [ "$GOT" = "$NODE_B" ] && check "clone through node A lands on node B with the source" ok \
        || check "clone through node A lands on node B (got '$GOT')" fail
    [ -z "$CLONE" ] || "$CLI" delete "$CLONE" >>"$LOG" 2>&1 || true
    "$CLI" snapshot delete "$ID" s1 >>"$LOG" 2>&1 && check "snapshot delete through node A" ok \
        || check "snapshot delete through node A" fail

    log "a box on node B cannot reach node A over the cluster link"
    rc=0
    "$CLI" exec "$ID" -- timeout 4 bash -c "</dev/tcp/$LINK_A/8006" < /dev/null >/dev/null 2>>"$LOG" || rc=$?
    [ "$rc" = 124 ] && check "box on node B cannot reach node A at $LINK_A:8006" ok \
        || check "box on node B reached node A at $LINK_A:8006 (rc $rc)" fail

    log "only cluster nodes may forward"
    STATUS="$(curl -sk -o "$WORK/forged.json" -w '%{http_code}' -X DELETE \
        -H "Authorization: PVEAPIToken=$E2E_USER!$TOKEN_NAME=$SECRET" -H "proxbox-forwarded-by: $NODE_A" \
        "$E2E_URL_B/api/v1/boxes/$ID")" || true
    cat "$WORK/forged.json" >> "$LOG"
    [ "$STATUS" = 403 ] && ! gone "$ID" && check "a forwarding header without a node certificate is refused (HTTP 403)" ok \
        || check "a forwarding header without a node certificate (HTTP $STATUS)" fail

    log "node B gets a new certificate; forwarding through node A recovers"
    printf '%s\n' "pvecm updatecerts --force >/dev/null" "systemctl restart pveproxy" | on_b
    START=$(date +%s)
    GOT=""
    while [ $(( $(date +%s) - START )) -lt 180 ]; do
        GOT="$("$CLI" exec "$ID" -- echo recovered < /dev/null 2>>"$LOG")" || true
        [ "$GOT" = recovered ] && break
        sleep 5
    done
    [ "$GOT" = recovered ] && check "exec through node A works again $(( $(date +%s) - START ))s after node B's certificate changed" ok \
        || check "exec through node A after node B's certificate changed" fail
    # The CLI pins the certificate it saw at login, so its context for node B
    # needs the new one, as a user's would.
    FP_B="$(fingerprint_script | value_on "$E2E_ROOT_B")"
    login "$E2E_URL_B" "$FP_B" b || check "login to node B with its new certificate" fail

    log "delete through node A"
    "$CLI" delete "$ID" >>"$LOG" 2>&1 && gone "$ID" && check "delete through node A removes the box on node B" ok \
        || check "delete through node A removes the box on node B" fail
fi

log "placement without --node"
P1="$(new_box "p1-$TOKEN_NAME")" || P1=""
PLACED=""
[ -n "$P1" ] && PLACED="$(box_field "$P1" node)"
case "$PLACED" in
    "$NODE_A" | "$NODE_B") check "create without --node placed the box on $PLACED" ok ;;
    *) check "create without --node (node '$PLACED')" fail ;;
esac

quota() { # BOXES MEM_GB: on both nodes, then wait for both services
    for root in "$E2E_ROOT_A" "$E2E_ROOT_B"; do
        printf '%s\n' "sed -i -e 's/^max_boxes_per_token = .*/max_boxes_per_token = $1/' \
            -e 's/^max_mem_gb_per_token = .*/max_mem_gb_per_token = $2/' /etc/pve/priv/proxbox/config.toml" \
            "systemctl restart proxbox" | $root >>"$LOG" 2>&1
    done
    wait_service "$E2E_URL_A" && wait_service "$E2E_URL_B"
}

log "quota across nodes: 3 boxes per token"
"$CLI" sweep --yes >>"$LOG" 2>&1 || true
quota 3 64
Q1="$(new_box "q1-$TOKEN_NAME" --node "$NODE_A")" || Q1=""
Q2="$(PROXBOX_CONTEXT=b new_box "q2-$TOKEN_NAME" --node "$NODE_B")" || Q2=""
[ -n "$Q1" ] && [ -n "$Q2" ] && check "one box on each node" ok || check "one box on each node" fail
# Two creates at once, one through each node for its own node: one fits.
# The CLI runs directly here, so each refusal lands in its own file.
SMALL=(--cpu 1 --mem 1 --disk 4 ${E2E_IMAGE:+--image "$E2E_IMAGE"})
"$CLI" create --name "q3-$TOKEN_NAME" --node "$NODE_A" "${SMALL[@]}" > "$WORK/q3" 2>"$WORK/q3.err" &
PID_A=$!
PROXBOX_CONTEXT=b "$CLI" create --name "q4-$TOKEN_NAME" --node "$NODE_B" "${SMALL[@]}" > "$WORK/q4" 2>"$WORK/q4.err" &
PID_B=$!
ok_a=0; ok_b=0
wait "$PID_A" && ok_a=1
wait "$PID_B" && ok_b=1
cat "$WORK/q3.err" "$WORK/q4.err" >> "$LOG"
if [ $((ok_a + ok_b)) = 1 ] && grep -qh "the limit is 3" "$WORK/q3.err" "$WORK/q4.err"; then
    check "two creates at once on two nodes: one fits, one is refused" ok
else
    check "two creates at once on two nodes ($ok_a and $ok_b succeeded)" fail
fi
COUNT="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')" || COUNT="?"
[ "$COUNT" = 3 ] && check "the token holds 3 boxes across the cluster" ok \
    || check "the token holds $COUNT boxes across the cluster" fail
quota 10 64

log "sweep through node A deletes boxes on both nodes"
"$CLI" sweep --yes 2>&1 | tee -a "$LOG"
COUNT="$("$CLI" list --json 2>>"$LOG" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')" || COUNT="?"
[ "$COUNT" = 0 ] && check "sweep through node A deleted every box" ok || check "sweep left $COUNT boxes" fail

log "MCP through node A: an agent's client uses a box on node B"
. e2e/mcp-lib.sh
echo "cat /etc/pve/pve-root-ca.pem" | $E2E_ROOT_A 2>>"$LOG" > "$WORK/ca.pem"
mcp_guards "mcp via A" "$E2E_URL_A" "$E2E_USER!$TOKEN_NAME=$SECRET"
mcp_client "mcp http via A" "$WORK/ca.pem" http "$E2E_URL_A/mcp" "$E2E_USER!$TOKEN_NAME=$SECRET" --node "$NODE_B"
mcp_client "mcp stdio via A" "$WORK/ca.pem" stdio "$CLI" --node "$NODE_B"

log "remove the test token"
echo "pveum acl delete /pool/proxbox --roles ProxboxUser --tokens '$E2E_USER!$TOKEN_NAME'; pveum user token remove $E2E_USER $TOKEN_NAME" \
    | on_a

{
    echo "run: $RUN"
    echo "package: $(basename "$DEB") $(sha256sum "$DEB" | cut -d' ' -f1)"
    echo "nodes: $NODE_A $E2E_URL_A, $NODE_B $E2E_URL_B"
    echo "passed: $pass"
    echo "failed: $fail"
} | tee "$OUT/summary.txt"
[ "$fail" -eq 0 ]
