#!/usr/bin/env python3
"""Synthetic Codex stdio server for the bridge integration tests."""
import json
import os
from pathlib import Path
import sys
import time
from uuid import UUID, uuid4


def uid():
    return str(uuid4())


def send(message):
    print(json.dumps(message), flush=True)


def save(record):
    path = threads / record["thread"]["id"]
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(record))
    tmp.replace(path)


def load(key):
    return json.loads((threads / str(UUID(key))).read_text())


def models():
    for n, levels in enumerate((["low", "medium", "high", "persistent"], ["low"]), 1):
        name = f"mock-{n}"
        yield {
            "id": name, "model": name, "displayName": name, "description": "Test model",
            "isDefault": n == 1, "hidden": False,
            "defaultReasoningEffort": "medium" if n == 1 else "low",
            "supportedReasoningEfforts": [
                {"reasoningEffort": level, "description": level} for level in levels
            ],
        }


def start_thread(p):
    old = load(p["threadId"]) if p.get("threadId") else {}
    isolated = p.get("isolatedDynamicTools", False)
    tools = p.get("dynamicTools", [])
    if tools:
        assert not old and len(tools) == 1
        assert tools[0]["type"] == "function" and tools[0]["name"] == "computer"
    if isolated:
        assert not old and p.get("ephemeral") is True and not p.get("projectId")
        assert p.get("baseInstructions") and p.get("developerInstructions")
        assert p.get("environments") == [] and p.get("dynamicTools") == tools
        assert not (cwd / "AGENTS.md").exists()
    model = p.get("model") or old.get("model") or "mock-1"
    effort = (p.get("config") or {}).get("model_reasoning_effort")
    if not effort and model == old.get("model"):
        effort = old["reasoningEffort"]
    if not effort:
        effort = next(m["defaultReasoningEffort"] for m in models() if m["id"] == model)
    key = p.get("threadId") or uid()
    now = int(time.time())
    thread = {
        "id": key, "sessionId": key, "projectId": p.get("projectId"), "source": "appServer",
        "modelProvider": "mock", "cliVersion": "0.0.0", "createdAt": now, "updatedAt": now,
        "ephemeral": p.get("ephemeral", False), "cwd": p.get("cwd", str(cwd)),
        "preview": "", "turns": [], "status": {"type": "idle"},
        **old.get("thread", {}), "model": model, "reasoningEffort": effort,
    }
    sandbox = {
        "type": "workspaceWrite" if p.get("sandbox") == "workspace-write" else "readOnly",
        "networkAccess": False, "writableRoots": [],
    }
    record = {
        "thread": thread, "model": model, "modelProvider": "mock", "reasoningEffort": effort,
        "cwd": thread["cwd"], "sandbox": sandbox, "approvalPolicy": "never",
        "approvalsReviewer": "user", "instructionSources": [],
        "isolatedDynamicTools": isolated and not (home / ".unsupported").exists(),
    }
    save({**record, "instructions": p.get("developerInstructions"), "computer": bool(tools)})
    if p.get("excludeTurns"):
        thread["turns"] = []
    return record


def first_text(items):
    return next((i["text"] for i in items if i["type"] == "text"), None)


def operate(thread, turn_id, isolated):
    """Play a user who can choose a target only from the latest visible controls."""
    def call(want_success=True, **arguments):
        key = uid()
        send({"id": key, "method": "item/tool/call", "params": {
            "threadId": thread["id"], "turnId": turn_id, "callId": uid(),
            "tool": "computer", "arguments": arguments,
        }})
        message = json.loads(sys.stdin.readline())
        assert message["id"] == key and message["result"]["success"] is want_success
        return message["result"]["contentItems"][0]["text"]

    call(False, action="click", element="7", expectation="Open")
    first = call(action="view")
    if isolated:
        call(False, action="click", element="atspi:1" if "atspi:" in first else "7")
    assert "Open" in first and "Unrelated" not in first
    native = "atspi:" in first
    if not native:
        call(False, action="click", element="8", expectation="Open")
    call(action="click", element="atspi:1" if native else "7", expectation="Open the form")
    if (home / ".skip-refresh").exists():
        return "unverified"
    second = call(action="view")
    assert "Form" in second
    if native:
        call(action="type", element="atspi:2", text="Draft", expectation="Fill in the name")
        assert "Draft" in call(action="view")
    return "typed" if native else "opened"


def turn(method, p, reply):
    record = load(p["threadId"])
    thread = record["thread"]

    def notify(event, **params):
        send({"method": event, "params": {"threadId": thread["id"], **params}})

    if method == "turn/interrupt":
        current = next(t for t in thread["turns"] if t["id"] == p["turnId"])
        current["status"] = "interrupted"
        thread["status"] = {"type": "idle"}
        save(record)
        reply({})
        notify("turn/completed", turn=current)
        return

    if (home / ".unsupported").exists():
        (home / ".material-received").touch()
    inputs = p.get("input", [])
    text = first_text(inputs)
    previous = None
    if thread["turns"]:
        previous = first_text(thread["turns"][-1]["items"][0]["content"])
    model = record["model"] = thread["model"] = p.get("model") or record["model"]
    effort = record["reasoningEffort"] = thread["reasoningEffort"] = p.get("effort") or record["reasoningEffort"]
    current = {"id": uid(), "status": "inProgress", "items": []}
    review = method == "review/start"
    ack = {"turn": current.copy()}
    if review:
        assert record["instructions"] and record["sandbox"]["type"] == "readOnly"
        ack["reviewThreadId"] = thread["id"]
    if text != "early":
        reply(ack)
    notify("turn/started", turn=current)
    thread["turns"].append(current)
    thread["updatedAt"] = int(time.time())
    current["items"] = [{"type": "userMessage", "id": uid(), "content": inputs}]
    if text == "slow":
        thread["status"] = {"type": "active", "activeFlags": []}
        save(record)
        return
    if text == "wait for release":
        # Do not finish the turn until a new client has attached.
        deadline = time.monotonic() + 15
        while not (home / ".release").exists():
            assert time.monotonic() < deadline and home.is_dir()
            time.sleep(0.05)
    if text == "fail":
        current.update(status="failed", error={"message": "Synthetic failure"})
    else:
        if review:
            item = {"type": "exitedReviewMode", "id": uid(), "review": json.dumps(p["target"])}
        else:
            response = {
                "input": inputs, "model": model, "effort": effort, "sandbox": record["sandbox"],
                "previous": previous, "instructions": record["instructions"],
                "isolated": record["isolatedDynamicTools"],
            }
            if record["computer"]:
                try:
                    response["computer"] = operate(thread, current["id"], record["isolatedDynamicTools"])
                except (AssertionError, KeyError, IndexError, ValueError):
                    current.update(status="failed", error={"message": "Computer check failed"})
                    notify("turn/completed", turn=current)
                    return
            item = {"type": "agentMessage", "id": uid(), "phase": "final_answer",
                    "text": json.dumps(response, ensure_ascii=False)}
        current["items"].append(item)
        notify("item/completed", turnId=current["id"], item=item)
        current["status"] = "completed"
    save(record)
    notify("turn/completed", turn=current)
    if text == "early":
        reply(ack)


def handle(request):
    key = request.get("id")
    if key is None:
        return

    def reply(result):
        send({"id": key, "result": result})

    p = request.get("params") or {}
    method = request["method"]
    if method == "initialize":
        reply({"userAgent": "fixture/1"})
    elif method == "model/list":
        reply({"data": list(models()), "nextCursor": None})
    elif method == "skills/list":
        skills = [
            {"name": n, "enabled": n == "format", "scope": "repo",
             "description": "Test skill", "path": str(cwd / n / "SKILL.md")}
            for n in ("format", "disabled")
        ]
        reply({"data": [{"cwd": str(cwd), "skills": skills, "errors": []}]})
    elif method in ("project/list", "project/create"):
        items = json.loads(projects.read_text()) if projects.exists() else []
        if method == "project/list":
            reply({"data": items, "nextCursor": None})
        else:
            project = {"name": p["name"], "roots": p["roots"], "id": uid()}
            projects.write_text(json.dumps(items + [project]))
            reply({"project": project})
    elif method == "thread/list":
        data = [load(f.name)["thread"] for f in threads.iterdir() if f.suffix != ".tmp"]
        data = [{**t, "turns": []} for t in data if p.get("cwd", t["cwd"]) == t["cwd"]]
        reply({"data": data, "nextCursor": None})
    elif method == "thread/read":
        thread = load(p["threadId"])["thread"]
        if not p.get("includeTurns"):
            thread["turns"] = []
        reply({"thread": thread})
    elif method in ("thread/start", "thread/resume"):
        reply(start_thread(p))
    elif method in ("turn/start", "review/start", "turn/interrupt"):
        turn(method, p, reply)
    else:
        send({"id": key, "error": {"code": -32601, "message": "Unknown method"}})


if __name__ == "__main__":
    home = Path(os.environ["HOME"])
    cwd = Path.cwd()
    threads = cwd / ".fixture-threads"
    threads.mkdir(exist_ok=True)
    projects = home / ".fixture-projects"
    for line in sys.stdin:
        request = json.loads(line)
        try:
            handle(request)
        except (AssertionError, KeyError, OSError, ValueError, StopIteration) as error:
            send({"id": request.get("id"), "error": {
                "code": -32602, "message": f"Fixture rejected {request['method']} ({type(error).__name__})",
            }})
