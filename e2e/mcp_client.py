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
import hashlib
import io
import json
import os
import sys
import tarfile
import uuid

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.client.streamable_http import create_mcp_http_client, streamable_http_client

TOOLS = {"create_box", "list_boxes", "info", "exec", "job_output", "list_jobs", "kill_job", "push_file", "pull_file",
         "resize_box", "clone_box", "list_snapshots", "snapshot_box", "rollback_box", "delete_snapshot", "delete_box",
         "sweep_boxes"}

failures = 0


def check(name, ok, detail=""):
    global failures
    if ok:
        print(f"PASS {name}", flush=True)
    else:
        failures += 1
        print(f"FAIL {name} {detail}".rstrip(), flush=True)


async def call(session, tool, arguments):
    """Calls a tool; returns (is_error, structured content or error text).
    The structured content must match the JSON text block."""
    result = await session.call_tool(tool, arguments)
    text = "".join(block.text for block in result.content if getattr(block, "type", "") == "text")
    if result.is_error:
        return True, text
    parsed = json.loads(text)
    if result.structured_content is not None and result.structured_content != parsed:
        return True, f"structured content differs from the text: {result.structured_content!r}"
    return False, parsed


async def scenario(session, node):
    await session.initialize()
    tools = {tool.name for tool in (await session.list_tools()).tools}
    check("the server lists the box tools", TOOLS <= tools, f"got {sorted(tools)}")
    listed = {tool.name: tool for tool in (await session.list_tools()).tools}
    check("every tool declares an output schema", all(t.output_schema for t in listed.values()),
          str([n for n, t in listed.items() if not t.output_schema]))

    error, info = await call(session, "info", {})
    check("info shows the token, usage and nodes", not error and info.get("nodes") and "usage" in info, str(info))

    name = f"mcp-{uuid.uuid4().hex[:8]}"
    create = {"name": name, "cpu": 1, "mem_gb": 1, "disk_gb": 4, "ttl": "30m", "request_id": uuid.uuid4().hex,
              "labels": {"mcp": name}}
    if node:
        create["node"] = node
    error, message = await call(session, "create_box", {"ttl": "5d"})
    check("create_box with a 5d ttl is a tool error naming the longest ttl",
          error and "longer than 4d, the longest ttl" in str(message) and "HTTP" not in str(message), str(message))
    error, message = await call(session, "create_box", {"ttl": "30m", "keep": True})
    check("create_box with the removed keep field is a tool error naming keep",
          error and "keep" in str(message), str(message))
    error, made = await call(session, "create_box", create)
    check(f"create_box {name}{' on ' + node if node else ''}", not error and (not node or made.get("node") == node), str(made))
    if error:
        return
    box = made["id"]

    error, again = await call(session, "create_box", create)
    check("create_box with the same request_id returns the same box", not error and again.get("id") == box, str(again))
    before = await call(session, "list_boxes", {})
    error, message = await call(session, "clone_box", {"box": box, "ttl": "30m", "keep": True})
    after = await call(session, "list_boxes", {})
    check("clone_box with the removed keep field is a tool error naming keep, and makes no box",
          error and "keep" in str(message) and len(before[1]["boxes"]) == len(after[1]["boxes"]), str(message))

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
        "pull_file returns binary bytes as base64",
        not error and pulled.get("encoding") == "base64" and base64.b64decode(pulled.get("content", "")) == binary,
        "" if not error else str(pulled),
    )
    error, pulled = await call(session, "pull_file", {"box": box, "path": "/usr/local/bin/hello"})
    check(
        "pull_file returns text with its mode",
        not error and pulled.get("encoding") == "utf-8" and pulled.get("content") == script and pulled["mode"] == "755",
        str(pulled),
    )

    # A file larger than one call: three parts of 8 MiB, then read back in
    # ranges of 16 MiB.
    big = os.urandom(24 << 20)
    part = 8 << 20
    upload = uuid.uuid4().hex[:12]
    results = []
    for offset in range(0, len(big), part):
        chunk = big[offset : offset + part]
        last = offset + part >= len(big)
        args = {"box": box, "path": "/root/big/file.bin", "content_base64": base64.b64encode(chunk).decode(),
                "upload": upload, "offset": offset, "last": last, "parents": True}
        if last:
            args["file_sha256"] = hashlib.sha256(big).hexdigest()
        results.append(await call(session, "push_file", args))
    ok = all(not e for e, _ in results) and results[-1][1].get("complete") and not results[0][1].get("complete")
    check("push_file sends a 24 MiB file in three parts", ok, str([r if e else {k: v for k, v in r.items()} for e, r in results]))
    got, offset, eof = b"", 0, False
    while not eof:
        error, pulled = await call(session, "pull_file", {"box": box, "path": "/root/big/file.bin", "offset": offset, "encoding": "base64"})
        if error:
            break
        got += base64.b64decode(pulled["content"])
        offset += pulled["size"]
        eof = pulled["eof"]
    check("pull_file reads the 24 MiB file back in ranges", got == big, f"got {len(got)} bytes")
    error, message = await call(session, "push_file", {"box": box, "path": "/root/big/gap.bin", "content": "tail",
                                                      "upload": "gap", "offset": 1000, "last": True})
    check("push_file refuses a last part without file_sha256", error and "file_sha256" in str(message), str(message))

    error, pushed = await call(session, "push_file", {"box": box, "path": "/home/nobody-owned/x.txt", "content": "x",
                                                     "user": "65534", "parents": True})
    check("push_file as an unprivileged user cannot create directories under /home", error, str(pushed))

    archive = io.BytesIO()
    with tarfile.open(fileobj=archive, mode="w:gz") as tar:
        data = b"inside the archive\n"
        info = tarfile.TarInfo("pkg/readme.txt")
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))
    error, pushed = await call(session, "push_file", {"box": box, "path": "/opt/unpacked", "extract": "tar.gz", "parents": True,
                                                     "content_base64": base64.b64encode(archive.getvalue()).decode()})
    error2, ran = await call(session, "exec", {"box": box, "argv": ["cat", "/opt/unpacked/pkg/readme.txt"]})
    check("push_file with extract unpacks a tar.gz", not error and not error2 and ran["stdout"] == "inside the archive\n", str(pushed))
    error, pulled = await call(session, "pull_file", {"box": box, "path": "/opt/unpacked", "archive": "tar.gz"})
    names = []
    if not error:
        with tarfile.open(fileobj=io.BytesIO(base64.b64decode(pulled["content"])), mode="r:gz") as tar:
            names = tar.getnames()
    check("pull_file with archive returns the directory as a tar.gz",
          "pkg/readme.txt" in [n.removeprefix("./") for n in names], str(names or pulled))

    error, message = await call(session, "pull_file", {"box": box, "path": "/proc/kcore"})
    check("pull_file cannot read node-owned files", error, str(message))

    error, ran = await call(session, "exec", {"box": box, "command": "cd /tmp && echo $PWD $X", "env": {"X": "y"}})
    check("exec runs a shell command line with env", not error and ran["stdout"] == "/tmp y\n" and ran["state"] == "exited", str(ran))

    error, ran = await call(session, "exec", {"box": box, "command": "echo early; sleep 4; echo late", "wait_secs": 1})
    check("exec that outlives wait_secs goes on as a job", not error and ran["state"] == "running" and ran["job"], str(ran))
    if not error and ran.get("job"):
        error, out = await call(session, "job_output", {"box": box, "job": ran["job"], "stdout_offset": ran["stdout_next"], "wait_secs": 10})
        tail = out.get("stdout", "") if not error else ""
        if not error and out["job"]["state"] == "running":
            error, out = await call(session, "job_output", {"box": box, "job": ran["job"], "stdout_offset": out["stdout_next"], "wait_secs": 10})
            tail += out.get("stdout", "") if not error else ""
        check("job_output reads the rest of the job's output", not error and "late" in (ran["stdout"] + tail), str(out))

    error, ran = await call(session, "exec", {"box": box, "argv": ["sleep", "303"], "background": True})
    if not error:
        error, killed = await call(session, "kill_job", {"box": box, "job": ran["job"]})
        check("kill_job stops a background job", not error and killed["state"] == "killed", str(killed))
    else:
        check("exec background starts a job", False, str(ran))

    error, boxes = await call(session, "list_boxes", {"labels": {"mcp": name}})
    check("list_boxes with labels shows the box", not error and [b["id"] for b in boxes["boxes"]] == [box], str(boxes))

    error, message = await call(session, "sweep_boxes", {"confirm": False})
    check("sweep_boxes without confirm is refused", error, str(message))

    error, deleted = await call(session, "delete_box", {"box": box})
    check("delete_box", not error, str(deleted))
    error, boxes = await call(session, "list_boxes", {})
    check("the box is gone", not error and all(b["id"] != box for b in boxes["boxes"]), str(boxes))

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
