#!/usr/bin/env python3
"""Haalp native-messaging host.

Receives a completion event from the Haalp browser extension and signals the
Haalp app by writing the app label to ~/.config/haalp/.browser_done (whose
mtime the app's BrowserBridge detector watches). Stores no conversation data.
"""
import json
import os
import struct
import sys


def read_message():
    raw_len = sys.stdin.buffer.read(4)
    if len(raw_len) != 4:
        return {}
    msg_len = struct.unpack("<I", raw_len)[0]
    data = sys.stdin.buffer.read(msg_len)
    try:
        return json.loads(data)
    except Exception:
        return {}


def send_message(obj):
    payload = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(struct.pack("<I", len(payload)))
    sys.stdout.buffer.write(payload)
    sys.stdout.buffer.flush()


def main():
    msg = read_message()
    app = str(msg.get("app", "ai"))
    if app not in ("claude", "chatgpt"):
        app = "ai"
    cfg = os.path.expanduser("~/.config/haalp")
    os.makedirs(cfg, exist_ok=True)
    with open(os.path.join(cfg, ".browser_done"), "w") as f:
        f.write(app)
    send_message({"ok": True})


if __name__ == "__main__":
    main()
