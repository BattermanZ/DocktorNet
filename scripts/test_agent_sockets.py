"""Run with python3 scripts/test_agent_sockets.py /path/to/docktornet-agent."""

import contextlib
import http.server as h
import json
import secrets
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from queue import Queue

reports = Queue()


class Handler(h.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        name = self.server.name
        self.send_response(200)
        self.end_headers()
        self.wfile.write(
            json.dumps(
                [{"Names": ["/" + name], "Labels": {"docktornet.test": name}}]
            ).encode()
        )

    def do_POST(self):
        reports.put(json.loads(self.rfile.read(int(self.headers["content-length"]))))
        self.send_response(200)
        self.end_headers()


@contextlib.contextmanager
def serve(server):
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()


@contextlib.contextmanager
def engine(path, name):
    s = socketserver.UnixStreamServer(str(path), Handler)
    s.name = name
    with serve(s):
        yield
    path.unlink()


def check(second):
    data = reports.get(timeout=6)
    assert sorted(c["labels"]["docktornet.test"] for c in data["containers"]) == [
        "one",
        second,
    ], data
    print(data)


def exercise(binary, all_missing):
    with (
        tempfile.TemporaryDirectory() as d,
        serve(h.HTTPServer(("127.0.0.1", 0), Handler)) as server,
    ):
        a, b = Path(d) / "one", Path(d) / "two"
        env = {
            "DOCKTORNET_MACHINE_ID": "test",
            "DOCKTORNET_SECRET": secrets.token_hex(32),
            "DOCKTORNET_SERVER_URL": f"http://127.0.0.1:{server.server_port}",
            "DOCKTORNET_FORWARD_HOST": "127.0.0.1",
            "DOCKTORNET_POLL_INTERVAL": "1s",
            "DOCKTORNET_SOCKETS": f"podman:{a},podman:{b}",
        }
        with contextlib.ExitStack() as stack, tempfile.TemporaryFile() as logs:
            if not all_missing:
                stack.enter_context(engine(a, "one"))
            with subprocess.Popen(
                [binary], cwd=d, env=env, stdout=logs, stderr=subprocess.STDOUT
            ) as agent:
                try:
                    if all_missing:
                        time.sleep(2)
                        assert agent.poll() is None and reports.empty()
                        stack.enter_context(engine(a, "one"))
                    time.sleep(2)
                    assert agent.poll() is None and reports.empty()
                    with engine(b, "two"):
                        check("two")
                    time.sleep(2)
                    assert reports.empty()
                    with engine(b, "replacement"):
                        check("replacement")
                finally:
                    agent.terminate()
            logs.seek(0)
            assert str(b) in logs.read().decode()


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve()
    for all_missing in (False, True):
        exercise(binary, all_missing)
