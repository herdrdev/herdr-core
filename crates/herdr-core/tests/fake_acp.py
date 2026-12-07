"""Strict ACP v1 peer used by the isolated lane test; no accounts or network."""
import json
import os
import sys

if len(sys.argv) == 2:
    # The kill test observes release, not a PID that could have been reused.
    import fcntl
    lock = open(sys.argv[1], "a")
    fcntl.flock(lock, fcntl.LOCK_EX)


def recv():
    msg = json.loads(input())
    assert msg["jsonrpc"] == "2.0"
    return msg


def send(**fields):
    print(json.dumps({"jsonrpc": "2.0", **fields}), flush=True)


def update(kind, **fields):
    send(method="session/update", params={"sessionId": "sid", "update": {"sessionUpdate": kind, **fields}})


msg = recv()
assert msg["method"] == "initialize" and msg["params"]["protocolVersion"] == 1
send(id=msg["id"], result={"protocolVersion": 1, "agentCapabilities": {}})
msg = recv()
assert msg["method"] == "session/new" and msg["params"] == {"cwd": os.getcwd(), "mcpServers": []}
send(id=msg["id"], result={"sessionId": "sid"})
while True:
    msg = recv()
    assert msg["method"] == "session/prompt" and msg["params"]["sessionId"] == "sid"
    text = msg["params"]["prompt"][0]["text"]
    if text == "crash":
        sys.exit(19)
    update("agent_message_chunk", content={"type": "text", "text": "received: " + text})
    if text == "wait":
        cancel = recv()
        assert "id" not in cancel and cancel["method"] == "session/cancel" and cancel["params"] == {"sessionId": "sid"}
        send(id=msg["id"], result={"stopReason": "cancelled"})
        continue
    update("tool_call", toolCallId="test", title="Example", status="pending")
    update("plan", entries=[{"content": "Verify output", "priority": "high", "status": "pending"}])
    send(id="perm", method="session/request_permission", params={
        "sessionId": "sid", "toolCall": {"toolCallId": "test", "title": "Write file"},
        "options": [{"optionId": "ok", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "no", "name": "Reject", "kind": "reject_once"}]})
    reply = recv()
    assert reply["id"] == "perm" and reply["result"]["outcome"] == {"outcome": "selected", "optionId": "no"}
    send(id=msg["id"], result={"stopReason": "end_turn"})
