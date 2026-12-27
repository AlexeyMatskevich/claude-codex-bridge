#!/usr/bin/env python3
"""Synthetic window driver. No desktop access or dialogs."""
import json
from pathlib import Path
import sys


def window(key, app, title, focused=False):
    return {"id": key, "app": app, "title": title, "focused": focused, "modal": False,
            "x": 0, "y": 0, "width": 500, "height": 400}


windows = [
    window(1, "Unrelated", "Public"),
    window(2, "Notebook", "Unrelated", focused=True),
    window(3, "Notebook", "Public"),
    window(4, "Blocked", "Unavailable"),
]


def tree(stage):
    node = {"id": "atspi:1", "role": "push button", "name": "Open",
            "states": ["showing", "visible", "enabled"], "actions": ["click"], "children": []}
    if stage:
        node.update(id="atspi:2", role="entry", name="Form", actions=[],
                    value="Draft" if stage == 2 else "")
        node["states"].append("editable")
    hidden = {"id": "atspi:3", "role": "text", "states": [], "name": "Unrelated text"}
    protected = {"id": "atspi:4", "role": "password text", "states": ["visible", "showing"],
                 "value": "Unrelated input"}
    return {"id": "atspi:10", "role": "frame", "name": "Public",
            "states": ["showing", "visible", "enabled"], "children": [node, hidden, protected]}


if __name__ == "__main__":
    assert sys.argv[1:] == ["--zenity", str(Path(__file__).resolve()), "server"]
    stage = 0
    fresh = False
    for line in sys.stdin:
        request = json.loads(line)
        data = request.get("input", {})
        command = request["command"]
        reply = {"id": request["id"], "ok": True, "output": None}
        if command == "list_windows":
            assert request["id"] == 1
            if data.get("requested_app") == "noTEBook":
                assert data == {"requested_app": "noTEBook", "requested_title": "Public"}
            else:
                assert data in ({"requested_app": "Blocked"}, {"requested_app": "Missing"})
            reply["output"] = windows
        elif data["window"]["id"] == 4:
            reply.update(ok=False, error="User denied window access")
        else:
            assert data["window"]["id"] == 3
            if command == "get_window_state":
                reply["output"] = {"window": windows[2], "ax_tree": tree(stage),
                                   "ax_tree_source": "at_spi", "screenshots": []}
                fresh = True
            else:
                assert fresh
                if command == "click":
                    assert stage == 0 and data["element_id"] == "atspi:1"
                else:
                    assert command == "type_text" and stage == 1
                    assert data["element_id"] == "atspi:2" and data["text"] == "Draft"
                fresh = False
                stage += 1
        print(json.dumps(reply), flush=True)
