# shellcheck shell=bash
# MCP checks shared by e2e/run.sh and e2e/cluster.sh; sourced, not run.
# Needs WORK, LOG and check() from the sourcing script, python3 with venv
# support, and internet access for `pip install mcp`.

# mcp_client LABEL CA_FILE ARGS...: runs e2e/mcp_client.py ARGS... and turns
# each of its PASS and FAIL lines into a check. CA_FILE verifies https.
mcp_client() {
    local label="$1" ca="$2" rc=0 seen=0 failed=0 line
    shift 2
    if [ ! -x "$WORK/venv/bin/python" ]; then
        # The client the checks were written against; a new major version
        # may change its API.
        if ! { python3 -m venv "$WORK/venv" && "$WORK/venv/bin/pip" install -q 'mcp==2.3.0'; } >>"$LOG" 2>&1; then
            check "$label: set up the Python MCP client (python3-venv, pip install mcp)" fail
            return
        fi
    fi
    SSL_CERT_FILE="$ca" "$WORK/venv/bin/python" e2e/mcp_client.py "$@" > "$WORK/mcp.out" 2>>"$LOG" || rc=$?
    while IFS= read -r line; do
        case "$line" in
            "PASS "*) check "$label: ${line#PASS }" ok; seen=1 ;;
            "FAIL "*) check "$label: ${line#FAIL }" fail; seen=1; failed=1 ;;
            *) echo "$line" >> "$LOG" ;;
        esac
    done < "$WORK/mcp.out"
    if [ "$seen" = 0 ] || { [ "$rc" != 0 ] && [ "$failed" = 0 ]; }; then
        check "$label: the MCP client stopped early (exit $rc; see the log)" fail
    fi
}

# mcp_guards LABEL URL TOKEN: /mcp refuses a request without a token, and a
# request that names a host the node does not answer to (DNS rebinding).
mcp_guards() {
    local label="$1" url="$2" token="$3" code
    local body='{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'
    local headers=(-H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream')
    code="$(curl -sk -o /dev/null -w '%{http_code}' -X POST "${headers[@]}" -d "$body" "$url/mcp")" || true
    [ "$code" = 401 ] && check "$label: /mcp without a token is refused (HTTP 401)" ok \
        || check "$label: /mcp without a token (HTTP $code)" fail
    code="$(curl -sk -o /dev/null -w '%{http_code}' -X POST "${headers[@]}" -d "$body" \
        -H "Authorization: PVEAPIToken=$token" -H 'Host: rebound.example' "$url/mcp")" || true
    [ "$code" = 403 ] && check "$label: /mcp refuses a host name the node does not answer to (HTTP 403)" ok \
        || check "$label: /mcp with Host rebound.example (HTTP $code)" fail
}
