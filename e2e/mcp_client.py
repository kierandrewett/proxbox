#!/usr/bin/env python3
"""An MCP client that uses proxbox the way an AI agent would, for e2e runs.

Connects over stdio (`proxbox mcp`) or Streamable HTTP (`/mcp` on a node),
then creates a box, runs commands, moves files, lists and deletes it.
Prints one PASS or FAIL line per check and exits 1 if any failed.

Usage:
  mcp_client.py stdio PROXBOX_BINARY [--node NODE]
  mcp_client.py http URL TOKEN [--node NODE]

TOKEN is USER@REALM!NAME=SECRET. For https with a private CA, set
SSL_CERT_FILE to the CA certificate. Needs the `mcp` Python package.
"""

import argparse
import asyncio
import base64
import contextlib
import json
import os
import sys
import uuid

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.client.streamable_http import create_mcp_http_client, streamable_http_client

TOOLS = {"create_box", "list_boxes", "exec", "push_file", "pull_file", "delete_box", "sweep_boxes"}

failures = 0


def check(name, ok, detail=""):
    global failures
    if ok:
        print(f"PASS {name}", flush=True)
    else:
        failures += 1
        print(f"FAIL {name} {detail}".rstrip(), flush=True)


async def call(session, tool, arguments):
    """Calls a tool; returns (is_error, parsed JSON or error text)."""
    result = await session.call_tool(tool, arguments)
    text = "".join(block.text for block in result.content if getattr(block, "type", "") == "text")
    if result.is_error:
        return True, text
    return False, json.loads(text)


async def scenario(session, node):
    await session.initialize()
    tools = {tool.name for tool in (await session.list_tools()).tools}
    check("the server lists the seven box tools", TOOLS <= tools, f"got {sorted(tools)}")

    name = f"mcp-{uuid.uuid4().hex[:8]}"
    create = {"name": name, "cpu": 1, "mem_gb": 1, "disk_gb": 4, "ttl": "30m", "request_id": uuid.uuid4().hex}
    if node:
        create["node"] = node
    error, made = await call(session, "create_box", create)
    check(f"create_box {name}{' on ' + node if node else ''}", not error and (not node or made.get("node") == node), str(made))
    if error:
        return
    box = made["id"]

    error, again = await call(session, "create_box", create)
    check("create_box with the same request_id returns the same box", not error and again.get("id") == box, str(again))

    error, ran = await call(session, "exec", {"box": box, "argv": ["sh", "-c", "echo out; echo err >&2; exit 3"]})
    check(
        "exec returns exit code 3 and both streams",
        not error and ran["exit_code"] == 3 and ran["stdout"] == "out\n" and ran["stderr"] == "err\n",
        str(ran),
    )

    error, ran = await call(session, "exec", {"box": box, "argv": ["cat"], "stdin": "line one\nline two\n"})
    check("exec passes stdin", not error and ran["stdout"] == "line one\nline two\n", str(ran))

    error, ran = await call(session, "exec", {"box": box, "argv": ["sleep", "30"], "timeout_secs": 2})
    check("exec timeout_secs stops the command with 124", not error and ran["exit_code"] == 124 and ran["timed_out"], str(ran))

    error, ran = await call(session, "exec", {"box": box, "argv": ["sh", "-c", "yes | head -c 3000000"]})
    check(
        "exec keeps 1 MiB of output and counts the rest",
        not error and len(ran["stdout"]) == 1 << 20 and ran["stdout_omitted"] == 3000000 - (1 << 20),
        str({k: v for k, v in ran.items() if k != "stdout"}) if isinstance(ran, dict) else str(ran),
    )

    script = "#!/bin/sh\necho hello from $(hostname)\n"
    error, pushed = await call(session, "push_file", {"box": box, "path": "/usr/local/bin/hello", "content": script, "mode": "755"})
    check("push_file writes a text file", not error and pushed["size"] == len(script), str(pushed))
    error, ran = await call(session, "exec", {"box": box, "argv": ["hello"]})
    check("the pushed script runs from PATH", not error and ran["stdout"].startswith("hello from"), str(ran))

    binary = os.urandom(100000)
    error, pushed = await call(
        session, "push_file", {"box": box, "path": "/root/blob.bin", "content_base64": base64.b64encode(binary).decode()}
    )
    check("push_file writes a binary file from base64", not error and pushed["size"] == len(binary), str(pushed))
    error, pulled = await call(session, "pull_file", {"box": box, "path": "/root/blob.bin"})
    check(
        "pull_file returns the same bytes as base64",
        not error and base64.b64decode(pulled.get("content_base64", "")) == binary,
        "" if not error else str(pulled),
    )
    error, pulled = await call(session, "pull_file", {"box": box, "path": "/usr/local/bin/hello"})
    check("pull_file returns text with its mode", not error and pulled.get("content") == script and pulled["mode"] == "755", str(pulled))

    error, message = await call(session, "pull_file", {"box": box, "path": "/proc/1/root/etc/hostname"})
    check("pull_file cannot leave the box", error, str(message))

    error, boxes = await call(session, "list_boxes", {})
    check("list_boxes shows the box", not error and any(b["id"] == box for b in boxes), str(boxes))

    error, message = await call(session, "sweep_boxes", {"confirm": False})
    check("sweep_boxes without confirm is refused", error, str(message))

    error, deleted = await call(session, "delete_box", {"box": box})
    check("delete_box", not error, str(deleted))
    error, boxes = await call(session, "list_boxes", {})
    check("the box is gone", not error and all(b["id"] != box for b in boxes), str(boxes))

    error, message = await call(session, "exec", {"box": box, "argv": ["true"]})
    check("exec on a deleted box is a tool error", error and "no box" in message, str(message))


async def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="mode", required=True)
    stdio = sub.add_parser("stdio")
    stdio.add_argument("binary")
    http = sub.add_parser("http")
    http.add_argument("url")
    http.add_argument("token")
    for p in (stdio, http):
        p.add_argument("--node")
    args = parser.parse_args()

    async with contextlib.AsyncExitStack() as stack:
        if args.mode == "stdio":
            params = StdioServerParameters(command=args.binary, args=["mcp"], env=dict(os.environ))
            streams = await stack.enter_async_context(stdio_client(params))
        else:
            http_client = create_mcp_http_client(headers={"Authorization": f"PVEAPIToken={args.token}"})
            await stack.enter_async_context(http_client)
            streams = await stack.enter_async_context(streamable_http_client(args.url, http_client=http_client))
        session = await stack.enter_async_context(ClientSession(streams[0], streams[1]))
        await scenario(session, args.node)
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    asyncio.run(main())
