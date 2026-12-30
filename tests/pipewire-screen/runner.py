"""Sandbox-only runner for the virtual desktop video source."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import struct
import subprocess as sp
import sys
import time


def stop(process):
    process.terminate()
    try:
        process.wait(timeout=2)
    except sp.TimeoutExpired:
        process.kill()
        process.wait()


def graph():
    return json.loads(sp.check_output(["pw-dump"], timeout=2))


def objects(state, kind):
    for obj in state:
        if obj["type"] == f"PipeWire:Interface:{kind}":
            yield obj["id"], obj["info"]["props"]


def run(stack):
    def start(*args):
        process = sp.Popen(args)
        stack.callback(stop, process)
        return process

    path = Path(os.environ["REMORA_TEST_PW_SOCKET"])
    assert Path(__file__) == Path("/fixture/runner.py") and not Path("/run/user").exists()
    assert path == Path("/run/remora-test/pipewire-remora")
    assert path.parent.stat().st_mode & 0o777 == 0o700 and not path.exists()
    daemon = start("pipewire", "-c", "/fixture/core.conf")
    for _ in range(150):
        if daemon.poll() is not None:
            raise RuntimeError("Private PipeWire failed to start")
        if path.is_socket():
            break
        time.sleep(0.02)
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(str(path))
        pid, uid, _ = struct.unpack("3i", s.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    assert pid == daemon.pid and uid == os.getuid()
    os.environ["REMORA_TEST_PW_PID"] = str(pid)
    producer = start("/tmp/video")
    for _ in range(100):
        if producer.poll() is not None:
            raise RuntimeError("Video source failed to start")
        entries = [(n, p) for n, p in objects(graph(), "Node") if p.get("node.name") == "remora-test-video"]
        if entries:
            break
        time.sleep(0.02)
    (node, props), = entries
    assert props["media.class"] == "Video/Source"
    serial = props["object.serial"]
    layout = os.environ["REMORA_TEST_PW_FORMAT"]
    print(f"Verified PipeWire pid={pid}, node={node}, serial={serial}, synthetic 320x180 {layout}")
    os.environ.update(REMORA_TEST_PW_NODE=str(node), REMORA_TEST_PW_SERIAL=str(serial))
    clients = [sys.argv[1:]]
    if sys.argv[1:] == ["--self-test"]:
        clients = [["/tmp/video", "--serial"], ["/tmp/video", "--node"]]
    linked = set()
    for args in clients:
        before = len(linked)
        route(start(*args), node, serial, linked, producer, daemon)
        if len(linked) == before:
            raise RuntimeError("No matching video stream was requested")


def route(client, node, serial, linked, producer, daemon):
    # Minimal routing policy, independent of the installed session manager.
    # Only link streams that explicitly requested this exact synthetic node.
    while client.poll() is None:
        if producer.poll() is not None or daemon.poll() is not None:
            raise RuntimeError("The virtual screen stopped")
        state = graph()
        ports = {int(p["node.id"]): n for n, p in objects(state, "Port")}
        for n, p in objects(state, "Node"):
            if p.get("media.class") != "Stream/Input/Video" or n not in ports or node not in ports:
                continue
            if p["object.serial"] in linked:
                continue
            match = (str(p["target.object"]) == str(serial) if "target.object" in p
                     else str(p.get("node.target")) == str(node))
            if not match or not p.get("node.autoconnect"):
                raise RuntimeError(f"Unexpected video target: {p}")
            sp.run(["pw-link", str(ports[node]), str(ports[n])], check=True, timeout=2)
            linked.add(p["object.serial"])
        time.sleep(0.02)
    if client.returncode != 0:
        raise SystemExit(client.returncode)


if __name__ == "__main__":
    with ExitStack() as stack:
        run(stack)
