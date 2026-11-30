#!/usr/bin/env python3
"""A browser for tests: speaks CDP on fds 3 (in) and 4 (out) like Chromium's
--remote-debugging-pipe. Every Target.attachToBrowserTarget gets a new
session; Page.navigate answers with a frameNavigated event on its session;
anything else is answered with {"echo": method}. Records its argv in
$FAKE_BROWSER_ARGS when set."""
import json
import os
import sys

if os.environ.get("FAKE_BROWSER_ARGS"):
    with open(os.environ["FAKE_BROWSER_ARGS"], "w") as f:
        json.dump(sys.argv[1:], f)

commands = os.fdopen(3, "rb", buffering=0)
replies = os.fdopen(4, "wb", buffering=0)
sessions = 0
pending = b""


def send(message):
    replies.write(json.dumps(message).encode() + b"\0")


while True:
    chunk = commands.read(65536)
    if not chunk:
        break
    pending += chunk
    while b"\0" in pending:
        frame, pending = pending.split(b"\0", 1)
        message = json.loads(frame)
        reply = {"id": message["id"]}
        if "sessionId" in message:
            reply["sessionId"] = message["sessionId"]
        method = message.get("method")
        if method == "Target.attachToBrowserTarget":
            sessions += 1
            reply["result"] = {"sessionId": f"S{sessions}"}
        elif method == "Page.navigate":
            reply["result"] = {"frameId": "F"}
            url = message.get("params", {}).get("url")
            send({"method": "Page.frameNavigated", "sessionId": message.get("sessionId"), "params": {"url": url}})
        else:
            reply["result"] = {"echo": method}
        send(reply)
