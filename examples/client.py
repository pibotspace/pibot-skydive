"""Use the engine from Python (standard library only), through the skydive program.

    python3 examples/client.py path/to/skydive

Sends no mouse or keyboard input: it runs a pause, and shows that an app without a grant is refused.
Keep your hands off mouse and keyboard while it runs, because your input stops a batch.
"""

import json
import subprocess
import sys


class Skydive:
    def __init__(self, program, *overlay_pids):
        self._process = subprocess.Popen(
            [program, *map(str, overlay_pids)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            encoding="utf-8",
        )
        self._id = 0

    def call(self, method, *params):
        """One request at a time. To stop a running batch, send `trip` from another thread and
        match answers by id."""
        self._id += 1
        request = {"id": self._id, "method": method, "params": params}
        self._process.stdin.write(json.dumps(request) + "\n")
        self._process.stdin.flush()
        while True:
            line = self._process.stdout.readline()
            if not line:
                raise RuntimeError("the engine process ended")
            answer = json.loads(line)
            if answer.get("id") == self._id:  # frames of a capture come without an id
                break
        if "error" in answer:
            raise RuntimeError(answer["error"])
        return answer["result"]

    def close(self):
        self._process.stdin.close()
        self._process.wait()


if __name__ == "__main__":
    engine = Skydive(sys.argv[1])
    try:
        print("version", engine.call("version"))
        permissions = engine.call("permissions")
        print("permissions", permissions)
        if permissions["inputMonitoring"]:
            engine.call("start")
            print("pause", engine.call("runBatch", [{"type": "wait", "ms": 10}]))
            print("no grant", engine.call("runBatch", [{"type": "move", "x": 5, "y": 5}]))
    finally:
        engine.close()
