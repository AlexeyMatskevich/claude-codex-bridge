#!/usr/bin/env python3
"""Offline integration tests. Run python3 test/bridge_test.py PATH_TO_BINARY."""
import base64
import json
import os
from pathlib import Path
import queue
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest

FIXTURE = Path(__file__).resolve().with_name("fixture.py")
DRIVER = FIXTURE.with_name("atspi.py")
NATIVE = ("--atspi", DRIVER, "--zenity", DRIVER)
APP = {"app": "noTEBook", "window": "Public"}
BROWSER = {"browser": "iab", "url": "https://example.org/"}
PROTOCOL = "2026-07-28"
TASKS = "io.modelcontextprotocol/tasks"


class Client:
    def __init__(self, root, flags, project=None):
        env = {
            "PATH": os.environ["PATH"], "HOME": str(root.parent),
            "XDG_STATE_HOME": str(root.parent), "PYTHONUTF8": "1",
        }
        if project:
            env["CLAUDE_PROJECT_DIR"] = str(project)
        self.process = subprocess.Popen(
            [BINARY, "--root", root, "--codex", FIXTURE, *flags],
            env=env, cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            text=True, encoding="utf-8",
        )
        self.inbox = queue.Queue()
        self.counter = 0
        self.reader = threading.Thread(target=self.read_messages, daemon=True)
        self.reader.start()

    def read_messages(self):
        for line in self.process.stdout:
            self.inbox.put(line)
        self.inbox.put(None)

    def send(self, method, params=None, notify=False):
        message = {"jsonrpc": "2.0", "method": method, "params": params or {}}
        if not notify:
            self.counter += 1
            message["id"] = self.counter
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()
        return self.counter

    def rpc(self, method, params=None):
        key = self.send(method, params)
        line = self.inbox.get(timeout=30)
        if not line:
            raise AssertionError(f"Bridge exited during {method}")
        msg = json.loads(line)
        if msg.get("id") != key or msg.get("jsonrpc") != "2.0":
            raise AssertionError(f"Unexpected JSON-RPC response for {method}")
        return msg

    def modern(self, method, params=None, *, tasks=True):
        meta = {
            "io.modelcontextprotocol/protocolVersion": PROTOCOL,
            "io.modelcontextprotocol/clientInfo": {"name": "tester", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {"extensions": {TASKS: {}}} if tasks else {},
        }
        return self.rpc(method, {"_meta": meta, **(params or {})})

    def await_task(self, key):
        deadline = time.monotonic() + 10
        while True:
            result = self.modern("tasks/get", key)["result"]
            if result["status"] != "working":
                return result
            if time.monotonic() >= deadline:
                raise AssertionError("Task did not reach a terminal state")
            time.sleep(0.05)

    def call(self, name, args=None, fail=False):
        msg = self.rpc("tools/call", {"name": name, "arguments": args or {}})
        result = msg["result"]
        data = json.loads(result["content"][0]["text"])
        if result.get("isError", False) != fail:
            raise AssertionError(f"Unexpected result for {name}: {str(data)[:300]}")
        return data

    def close(self):
        if self.process.stdin.closed:
            return
        self.process.stdin.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            raise
        finally:
            self.reader.join(timeout=1)
            self.process.stdout.close()


class BridgeTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name).resolve()
        self.root = self.home / "project"
        self.root.mkdir()
        self.db = self.home / "claude-codex-bridge" / "jobs.sqlite"

    def client(self, *flags, project=None, root=None):
        client = Client(root or self.root, flags, project)
        self.addCleanup(client.close)
        return client

    def connect(self, *flags, project=None):
        client = self.client(*flags, project=project)
        self.assertEqual(client.rpc("unknown")["error"]["code"], -32601)
        hello = client.rpc("initialize", {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "tester", "version": "1"},
        })
        self.assertEqual(hello["result"]["protocolVersion"], "2025-11-25")
        client.send("notifications/initialized", notify=True)
        return client

    def test_task_discovery_restart_and_result(self):
        a = self.client()
        info = a.modern("server/discover")["result"]
        self.assertIn(PROTOCOL, info["supportedVersions"])
        self.assertIn(TASKS, info["capabilities"]["extensions"])
        self.assertEqual(info["resultType"], "complete")
        self.assertTrue(a.modern("tools/list")["result"]["tools"])
        request = {"name": "delegate", "arguments": {
            "task": "wait for release", "effort": "persistent", "request_id": "once",
        }}
        task = a.modern("tools/call", request)["result"]
        self.assertEqual(task["resultType"], "task")
        self.assertEqual(task["status"], "working")
        self.assertIsNone(task["ttlMs"])
        self.assertGreater(task["pollIntervalMs"], 0)
        self.assertIn("hours", task["statusMessage"])
        key = {"taskId": task["taskId"]}
        # Claude can interrupt the stdio server on disconnect.
        a.process.send_signal(signal.SIGINT)
        a.close()

        b = self.client()
        running = b.modern("tasks/get", key)["result"]
        self.assertEqual(running["resultType"], "complete")
        self.assertEqual(running["status"], "working")
        self.assertEqual(running["createdAt"], task["createdAt"])
        self.assertTrue(running["lastUpdatedAt"])
        self.assertEqual(b.modern("tools/call", request)["result"]["taskId"], key["taskId"])
        legacy = self.connect()
        job_id = legacy.call("sessions")["items"][0]["job_id"]
        self.assertEqual(job_id, key["taskId"])
        job = legacy.call("result", {"job_id": job_id, "wait_seconds": 1})
        self.assertEqual(job["status"], "running")
        self.assertIn("hours", job["time_hint"])
        # Simulate several days elapsed, including a suspend longer than the
        # heartbeat grace period. A live worker must still own the reservation.
        age = 9 * 86400_000
        with sqlite3.connect(self.db) as db:
            db.execute("UPDATE jobs SET created=created-?, updated=updated-? WHERE id=?",
                       (age, age, job_id))
        resumed = b.modern("tasks/get", key)["result"]
        self.assertEqual(resumed["status"], "working")
        self.assertIsNone(resumed["ttlMs"])
        self.assertGreater(resumed["pollIntervalMs"], task["pollIntervalMs"])
        (self.home / ".release").touch()
        done = b.await_task(key)
        self.assertEqual(done["resultType"], "complete")
        self.assertEqual(done["status"], "completed")
        self.assertGreaterEqual(done["ttlMs"], age + 7 * 86400_000)
        self.assertEqual(done["result"]["resultType"], "complete")
        self.assertFalse(done["result"].get("isError"))
        answer = json.loads(done["result"]["content"][0]["text"])
        self.assertEqual(answer["job_id"], job_id)
        self.assertEqual(answer["effort"], "persistent")
        self.assertGreaterEqual(answer["elapsed_ms"], age)
        b.close()
        legacy.close()
        self.assertEqual(self.connect().call("result", {"job_id": job_id})["answer"], answer["answer"])

    def test_task_cancellation_and_scope(self):
        client = self.client()
        task = client.modern("tools/call", {
            "name": "delegate", "arguments": {"task": "slow"},
        })["result"]
        key = {"taskId": task["taskId"]}
        other_root = self.home / "other"
        other_root.mkdir()
        other = self.client(root=other_root)
        update = {**key, "inputResponses": {"unknown": {"resultType": "complete"}}}
        self.assertEqual(client.modern("tasks/update", update)["result"], {"resultType": "complete"})
        self.assertEqual(client.modern("tasks/update", key)["error"]["code"], -32602)
        self.assertEqual(other.modern("tasks/update", update)["error"]["code"], -32602)
        for method in ("tasks/get", "tasks/cancel"):
            self.assertEqual(other.modern(method, key)["error"]["code"], -32602)
            self.assertEqual(client.modern(method, {"taskId": "missing"})["error"]["code"], -32602)
        self.assertEqual(client.modern("tasks/get", key)["result"]["status"], "working")
        ack = client.modern("tasks/cancel", key)["result"]
        self.assertEqual(ack["resultType"], "complete")
        self.assertEqual(client.await_task(key)["status"], "cancelled")
        self.assertEqual(self.connect().call("result", {"job_id": key["taskId"]})["status"], "cancelled")

    def test_task_version_and_legacy_wait_cancellation(self):
        client = self.connect()
        unknown = client.rpc("server/discover", {
            "_meta": {"io.modelcontextprotocol/protocolVersion": "unknown"},
        })["error"]
        self.assertEqual(unknown["code"], -32022)
        self.assertIn(PROTOCOL, unknown["data"]["supported"])
        job = client.call("delegate", {"task": "slow", "wait_seconds": 0, "effort": "high"})
        self.assertIn("minutes", job["time_hint"])
        key = {"job_id": job["job_id"]}
        self.assertEqual(client.modern("tasks/get", {"taskId": key["job_id"]})["error"]["code"], -32602)
        wait = client.send("tools/call", {"name": "result", "arguments": {**key, "wait_seconds": 40}})
        client.send("notifications/cancelled", {"requestId": wait}, notify=True)
        self.assertEqual(client.call("result", {**key, "wait_seconds": 0})["status"], "running")
        client.call("cancel", key)
        self.assertEqual(client.call("result", key)["status"], "cancelled")

    def test_other_background_tools_and_retention(self):
        client = self.client(*NATIVE)
        for name, arguments in (("review", {}), ("audit", {"task": "Check"}),
                                ("first_use", {"text": "Hello"}), ("first_use", APP)):
            task = client.modern("tools/call", {"name": name, "arguments": arguments})["result"]
            key = {"taskId": task["taskId"]}
            done = client.await_task(key)
            self.assertFalse(done["result"]["isError"])
            self.assertEqual(done["status"], "completed")
            self.assertEqual(client.modern("tasks/get", key)["result"], done)
        with sqlite3.connect(self.db) as db:
            db.execute("UPDATE jobs SET updated=updated-?", (8 * 86400_000,))
        self.assertEqual(client.modern("tasks/get", key)["error"]["code"], -32602)
        with sqlite3.connect(self.db) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM mcp_tasks").fetchone()[0], 0)

    def test_task_tool_error_is_a_completed_call(self):
        client = self.client()
        task = client.modern("tools/call", {
            "name": "delegate", "arguments": {"task": "fail"},
        })["result"]
        done = client.await_task({"taskId": task["taskId"]})
        self.assertEqual(done["status"], "completed")
        self.assertTrue(done["result"]["isError"])
        self.assertIn("Synthetic", done["result"]["content"][0]["text"])

    def test_tasks_require_per_call_opt_in_and_independent_work(self):
        client = self.client("--browser-relay")
        client.modern("server/discover")
        for name, args, enabled, status in (
            ("delegate", {"task": "Quick"}, False, "completed"),
            ("first_use", {"text": "Start", "interactive": True}, True, "awaiting_observation"),
            ("delegate", {"task": "Open", **BROWSER}, True, "awaiting_browser"),
        ):
            reply = client.modern("tools/call", {"name": name, "arguments": args}, tasks=enabled)["result"]
            self.assertEqual(reply["resultType"], "complete")
            job = json.loads(reply["content"][0]["text"])
            self.assertEqual(job["status"], status)
            if status != "completed":
                key = {"job_id": job["job_id"]}
                legacy = self.connect("--browser-relay")
                legacy.call("cancel", key)
                self.assertEqual(legacy.call("result", key)["status"], "cancelled")

    def test_discovery_and_rejected_inputs(self):
        self.assertNotIn("--timeout-seconds", subprocess.check_output([BINARY, "--help"], text=True))
        client = self.connect()
        call = client.call
        tools = client.rpc("tools/list")["result"]["tools"]
        self.assertEqual(len(tools), 9)
        props = next(t for t in tools if t["name"] == "delegate")["inputSchema"]["properties"]
        self.assertIn("high", props["effort"]["description"])
        self.assertEqual(props["access"]["enum"], ["read-only"])
        self.assertEqual(call("catalog", {"filter": "mock-2"})["items"][0]["efforts"], ["low"])
        self.assertEqual([s["name"] for s in call("catalog", {"kind": "skills"})["items"]], ["format"])
        for args in ({}, {"task": "x", "access": "workspace-write"}, {"task": "x", "wait_seconds": 41},
                     {"task": "x", "cwd": ".."}, {"task": "x", "unsafe": True}):
            call("delegate", args, fail=True)
        for args in ({"model": "unknown"}, {"skills": ["disabled"]},
                     {"model": "mock-2", "effort": "high"}):
            call("delegate", {"task": "x", **args}, fail=True)

    def test_skills_resume_and_switch(self):
        a = self.connect()
        first = a.call("delegate", {
            "task": "Sort a list", "skills": ["format"], "model": "mock-1", "effort": "high",
        })
        self.assertEqual(first["status"], "completed")
        data = json.loads(first["answer"])
        self.assertEqual(data["input"][1]["name"], "format")
        self.assertTrue(data["input"][0]["text"].startswith("$format"))
        self.assertEqual(data["sandbox"]["type"], "readOnly")
        session = first["session_id"]
        self.assertEqual(first["desktop"], "codex://threads/" + session)
        a.close()
        call = self.connect("--include-existing").call
        self.assertEqual(call("sessions", {"source": "threads"})["items"][0]["session_id"], session)
        resumed = call("delegate", {"task": "Explain", "session_id": session})
        self.assertEqual(json.loads(resumed["answer"])["previous"], data["input"][0]["text"])
        self.assertEqual(resumed["effort"], "high")
        self.assertEqual(resumed["project_id"], first["project_id"])
        switched = call("delegate", {"session_id": session, "task": "Refine", "model": "mock-2"})
        self.assertEqual(switched["effort"], "low")
        self.assertEqual(switched["session_id"], session)
        self.assertEqual(call("sessions", {"source": "codex"})["items"][0]["session_id"], session)
        self.assertEqual(call("sessions", {"limit": 1})["next_offset"], 1)
        self.assertEqual(self.db.stat().st_mode & 0o077, 0)

    def test_native_review_and_read_only_after_edit(self):
        call = self.connect("--allow-write").call
        job = call("delegate", {"task": "Edit", "access": "workspace-write"})
        self.assertEqual(json.loads(job["answer"])["sandbox"]["type"], "workspaceWrite")
        for args, target in (
            ({}, {"type": "uncommittedChanges"}),
            ({"target": "base", "value": "origin/main"}, {"type": "baseBranch", "branch": "origin/main"}),
            ({"target": "commit", "value": "abcdef9"}, {"type": "commit", "sha": "abcdef9"}),
            ({"target": "custom", "value": "Check sorting"}, {"type": "custom", "instructions": "Check sorting"}),
        ):
            result = call("review", {"session_id": job["session_id"], **args})
            self.assertEqual(result["access"], "read-only")
            self.assertEqual(json.loads(result["answer"]), target)
        for args in ({"target": "base", "value": "-h"}, {"value": "ignored"},
                     {"target": "commit", "value": "main"}):
            call("review", args, fail=True)

    def test_reconnect_locks_retries_and_cancel(self):
        a = self.connect()
        args = {"task": "slow", "request_id": "unique", "wait_seconds": 0}
        job = a.call("delegate", args)
        a.close()
        b = self.connect()
        c = self.connect("--allow-write")
        key = {"job_id": job["job_id"]}
        running = b.call("result", {**key, "wait_seconds": 1})
        self.assertEqual(running["status"], "running")
        self.assertTrue(running["turn_id"])
        self.assertEqual(c.call("delegate", args)["job_id"], key["job_id"])
        c.call("delegate", {**args, "task": "different"}, fail=True)
        c.call("delegate", {"task": "more", "session_id": running["session_id"]}, fail=True)
        c.call("delegate", {"task": "edit", "access": "workspace-write"}, fail=True)
        c.call("cancel", key)
        self.assertEqual(b.call("result", key)["status"], "cancelled")
        follow = c.call("delegate", {"task": "early", "session_id": running["session_id"]})
        self.assertEqual(follow["status"], "completed")

    def test_pages_failures_and_boundaries(self):
        (self.root / "outside").symlink_to(self.home, target_is_directory=True)
        call = self.connect().call
        call("delegate", {"cwd": "outside", "task": "x"}, fail=True)
        call("delegate", {"task": "x", "session_id": "unknown"}, fail=True)
        task = "🌱" * 14000
        first = call("delegate", {"task": task})
        tail = call("result", {"job_id": first["job_id"], "offset": first["next_offset"]})
        self.assertEqual(json.loads(first["answer"] + tail["answer"])["input"][0]["text"], task)
        failure = call("delegate", {"task": "fail"}, fail=True)
        self.assertIn("Synthetic", failure["error"])

    def test_sidebar_labels_and_opt_out(self):
        call = self.connect().call
        a = call("delegate", {"task": "Draft"})
        self.assertEqual(a["project_name"], self.root.name)
        self.assertTrue(a["project_id"])
        self.assertEqual(call("review")["project_id"], a["project_id"])
        named = {"project_name": "Exploration"}
        c = call("delegate", {"task": "Plan", **named})
        self.assertNotEqual(c["project_id"], a["project_id"])
        self.assertEqual(c["project_name"], named["project_name"])
        self.assertEqual(call("delegate", {"task": "More", **named})["project_id"], c["project_id"])
        call("review", {"project_name": "wrong/path"}, fail=True)
        call("delegate", {"task": "Continue", "session_id": a["session_id"], **named}, fail=True)
        self.assertFalse(self.connect("--no-projects").call("review").get("project_id"))
        self.connect(project=self.home).call("review", fail=True)

    def test_nested_projects_match_by_folder(self):
        a = self.root / "lib"
        b = self.root / "other" / "lib"
        a.mkdir()
        b.mkdir(parents=True)
        (a / "module").mkdir()
        call = self.connect(project=a).call
        first = call("review")
        second = call("review", {"cwd": str(a / "module")})
        other = call("review", {"cwd": str(b)})
        self.assertEqual(first["project_id"], second["project_id"])
        self.assertEqual(first["project_name"], other["project_name"])
        self.assertNotEqual(first["project_id"], other["project_id"])

    def test_external_threads_stay_external(self):
        call = self.connect("--include-existing").call
        original = call("delegate", {"task": "First"})
        db = sqlite3.connect(self.db)
        try:
            db.executescript("DELETE FROM sessions; DELETE FROM jobs;")
        finally:
            db.close()
        args = {"session_id": original["session_id"], "task": "Continue"}
        imported = call("delegate", args)
        restricted = self.connect().call
        self.assertEqual(restricted("sessions")["items"], [])
        restricted("result", {"job_id": imported["job_id"]}, fail=True)
        restricted("delegate", args, fail=True)

    def test_audit_instructions_only_for_assessments(self):
        call = self.connect("--allow-write").call
        plain = call("delegate", {"task": "Write a short note"})
        self.assertFalse(json.loads(plain["answer"])["instructions"])
        session = {"session_id": plain["session_id"]}
        audit = call("audit", {"task": "Compare the two definitions", **session})
        data = json.loads(audit["answer"])
        self.assertTrue(data["instructions"])
        self.assertEqual(data["sandbox"]["type"], "readOnly")
        call("audit", {"task": "Rewrite", "access": "workspace-write"}, fail=True)
        follow = call("delegate", {"task": "Continue", **session})
        self.assertFalse(json.loads(follow["answer"])["instructions"])

    def test_first_use_without_background(self):
        (self.root / "AGENTS.md").write_text("Hidden background")
        call = self.connect("--no-projects").call
        for extra in ({"session_id": "old"}, {"access": "workspace-write"},
                      {"skills": ["format"]}, {"project_name": "Other"}):
            call("first_use", {"text": "Welcome", **extra}, fail=True)
        call("first_use", {"goal": "Read"}, fail=True)
        job = call("first_use", {"text": "Welcome", "goal": "Sign up"})
        self.assertEqual(job["status"], "completed")
        self.assertFalse(job.get("session_id"))
        self.assertFalse(job.get("desktop"))
        self.assertEqual(call("sessions", {"source": "threads"})["items"], [])
        data = json.loads(job["answer"])
        self.assertTrue(data["isolated"])
        self.assertNotIn("Hidden background", job["answer"])

    def test_first_use_stops_without_isolation(self):
        (self.home / ".unsupported").touch()
        call = self.connect().call
        call("first_use", {"text": "Private draft"}, fail=True)
        self.assertFalse((self.home / ".material-received").exists())

    def test_first_use_image_scope(self):
        call = self.connect().call
        image = self.root / "sample.png"
        # A synthetic 1x1 PNG, with no path or metadata.
        image.write_bytes(base64.b64decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwC"
            "AAAAC0lEQVR42mP8/x8AAwMCAO+jRroAAAAASUVORK5CYII="
        ))
        data = json.loads(call("first_use", {"image": image.name})["answer"])
        self.assertTrue(any(item["type"] == "image" for item in data["input"]))
        self.assertNotIn(str(image), json.dumps(data["input"]))
        image.rename(self.home / image.name)
        (self.root / image.name).symlink_to(self.home / image.name)
        call("first_use", {"image": image.name}, fail=True)

    def test_first_use_progressive_observations(self):
        client = self.connect()
        first = client.call("first_use", {"text": "Enter a name", "interactive": True})
        self.assertEqual(first["status"], "awaiting_observation")
        self.assertFalse(first.get("session_id"))
        key = {"job_id": first["job_id"]}
        first_step = {**key, "step_id": first["step_id"]}
        client.close()
        call = self.connect().call
        self.assertEqual(call("result", key)["step_id"], first["step_id"])
        call("advance", first_step, fail=True)
        next_step = call("advance", {**first_step, "text": "Name saved"})
        self.assertEqual(next_step["status"], "awaiting_observation")
        self.assertNotEqual(next_step["step_id"], first["step_id"])
        call("advance", {**first_step, "text": "Repeated"}, fail=True)
        last = {**key, "step_id": next_step["step_id"], "finish": True}
        result = call("advance", last)
        self.assertEqual(result["status"], "completed")
        self.assertFalse(result.get("desktop"))
        call("advance", last, fail=True)

    def test_cancel_waiting_observer(self):
        call = self.connect().call
        first = call("first_use", {"text": "Continue", "interactive": True})
        key = {"job_id": first["job_id"]}
        call("cancel", key)
        self.assertEqual(call("result", key)["status"], "cancelled")

    def test_computer_requires_opt_in_and_one_target(self):
        ordinary = self.connect()
        for args in (APP, BROWSER):
            ordinary.call("delegate", {"task": "Read", **args}, fail=True)
        client = self.connect(*NATIVE, "--browser-relay")
        tools = client.rpc("tools/list")["result"]["tools"]
        schema = {t["name"]: t["inputSchema"]["properties"] for t in tools}
        for name in ("delegate", "audit", "first_use"):
            for field in ("app", "window", "browser", "url"):
                self.assertIn(field, schema[name])
                self.assertNotIn(field, schema["review"])
        session = client.call("delegate", {"task": "Read"})["session_id"]
        for args in ({"window": "Public"}, {"browser": "chrome"}, {"url": BROWSER["url"]},
                     {**APP, **BROWSER}, {**APP, "session_id": session},
                     {**BROWSER, "url": "javascript:void(0)"}):
            client.call("delegate", {"task": "Read", **args}, fail=True)
        for extra in ({"text": "Hidden hint"}, {"image": "hint.png"}, {"interactive": True}):
            client.call("first_use", {**APP, "goal": "Read", **extra}, fail=True)

    def test_native_actions_and_isolation(self):
        (self.root / "AGENTS.md").write_text("Unrelated background")
        call = self.connect(*NATIVE).call
        for name in ("delegate", "audit", "first_use"):
            blind = name == "first_use"
            job = call(name, {**APP, ("goal" if blind else "task"): "Fill out a form"})
            self.assertEqual(job["status"], "completed")
            data = json.loads(job["answer"])
            self.assertEqual(data["computer"], "typed")
            self.assertEqual(job["computer"], {"views": 3, "actions": 2, "last_step_view": True})
            self.assertEqual(data["isolated"], blind)
            if blind:
                self.assertNotIn("session_id", job)
                self.assertNotIn("Unrelated", job["answer"])
                self.assertNotIn(APP["window"], str(data["input"]))
        for app in ("Blocked", "Missing"):
            call("delegate", {"task": "Read", "app": app}, fail=True)

    def test_live_requires_fresh_view_and_consent(self):
        client = self.connect(*NATIVE, "--no-projects")
        (self.home / ".skip-refresh").touch()
        failure = client.call("first_use", APP, fail=True)
        self.assertIn("not verified", failure["error"])
        (self.home / ".unsupported").touch()
        refused = client.call("first_use", APP, fail=True)
        self.assertIn("isolated", refused["error"])
        self.assertFalse((self.home / ".material-received").exists())

    def test_browser_round_trip_and_replay_protection(self):
        for name, browser in (("delegate", "chrome"), ("first_use", "iab")):
            client = self.connect("--browser-relay")
            blind = name == "first_use"
            target = {**BROWSER, "browser": browser}
            job = client.call(name, {**target, ("goal" if blind else "task"): "Open a form"})
            self.assertEqual(job["status"], "awaiting_browser")
            self.assertEqual(job["browser"], browser)
            self.assertEqual(job["url"], target["url"])
            self.assertNotIn("action", job)
            key = {"job_id": job["job_id"]}
            step = {**key, "step_id": job["step_id"]}
            reply = {**step, "text": "[7] button Open", "elements": ["7"]}
            client.close()
            self.connect().call("browser_reply", reply, fail=True)
            self.connect().call("result", key, fail=True)
            call = self.connect("--browser-relay").call
            call("advance", reply, fail=True)
            call("browser_reply", {**reply, "step_id": "wrong"}, fail=True)
            self.assertEqual(call("result", key)["step_id"], step["step_id"])
            call("browser_reply", reply, fail=True)
            def claim(job):
                to_claim = {**key, "step_id": job["step_id"]}
                claimed = call("browser_claim", to_claim)
                self.assertNotEqual(claimed["step_id"], job["step_id"])
                call("browser_claim", to_claim, fail=True)
                pending = call("result", key)
                self.assertTrue(pending["claimed"])
                self.assertNotIn("step_id", pending)
                self.assertNotIn("action", pending)
                return claimed
            first = claim(job)
            self.assertEqual(first["action"]["action"], "view")
            reply["step_id"] = first["step_id"]
            click = call("browser_reply", reply)
            self.assertEqual(click["status"], "awaiting_browser")
            click = claim(click)
            self.assertNotIn("expectation", click["action"])
            self.assertEqual(click["action"]["action"], "click")
            self.assertEqual(click["action"]["element"], "7")
            call("browser_reply", reply, fail=True)
            view = call("browser_reply", {**key, "step_id": click["step_id"], "text": "Clicked"})
            view = claim(view)
            self.assertEqual(view["action"]["action"], "view")
            end = call("browser_reply", {**key, "step_id": view["step_id"], "text": "Form"})
            self.assertEqual(end["status"], "completed")
            self.assertEqual(json.loads(end["answer"])["computer"], "opened")
            self.assertEqual(end["computer"], {"views": 2, "actions": 1, "last_step_view": True})
            self.assertEqual("session_id" not in end, blind)

    def test_browser_claim_race(self):
        a = self.connect("--browser-relay")
        b = self.connect("--browser-relay")
        job = a.call("delegate", {**BROWSER, "task": "Read"})
        step = {"job_id": job["job_id"], "step_id": job["step_id"]}
        for client in [a, b]:
            client.send("tools/call", {"name": "browser_claim", "arguments": step})
        responses = [json.loads(c.inbox.get(timeout=5))["result"] for c in [a, b]]
        self.assertEqual(sum(not item["isError"] for item in responses), 1)
        key = {"job_id": job["job_id"]}
        a.call("cancel", key)
        self.assertEqual(a.call("result", key)["status"], "cancelled")

    def test_browser_denial_and_cancellation(self):
        call = self.connect("--browser-relay").call
        job = call("audit", {**BROWSER, "task": "Read"})
        step = {"job_id": job["job_id"], "step_id": job["step_id"]}
        call("browser_reply", step, fail=True)
        step["step_id"] = call("browser_claim", step)["step_id"]
        denied = call("browser_reply", {**step, "denied": True}, fail=True)
        self.assertEqual(denied["status"], "failed")
        job = call("first_use", {**BROWSER, "goal": "Read"})
        key = {"job_id": job["job_id"]}
        call("cancel", key)
        self.assertEqual(call("result", key)["status"], "cancelled")
        call("browser_claim", {**key, "step_id": job["step_id"]}, fail=True)
        call("browser_reply", {**key, "step_id": job["step_id"], "text": "Open"}, fail=True)


if __name__ == "__main__":
    BINARY = Path(sys.argv.pop(1)).resolve(strict=True)
    unittest.main()
