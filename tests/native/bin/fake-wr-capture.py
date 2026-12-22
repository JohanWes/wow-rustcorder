#!/usr/bin/env python3
"""Fake wr-capture: answers its stdin protocol and writes placeholder files."""
import json
import os
import signal
import sys

if sys.argv[1:2] == ["--version"]:
    sys.exit(0)

signal.signal(signal.SIGINT, signal.SIG_IGN)
directory = sys.argv[sys.argv.index("-o") + 1]
print("pipewire negotiation finished", file=sys.stderr, flush=True)
saved = 0
for line in sys.stdin:
    request = json.loads(line)
    if request["name"] == "start-recording":
        # The file starts at the keyframe before the requested lead-in.
        data = str(request["data"]["lead_in_ms"] + 900)
    else:
        saved += 1
        data = os.path.join(directory, f"Video_{saved}.mp4")
        with open(data, "wb") as file:
            file.write(b"fake media")
    print(json.dumps({"id": request["id"], "result": "ok", "data": data}), flush=True)
