#!/usr/bin/env python3
"""Check the real Linux adapters on an isolated, virtual stereo device."""

import json
import os
from contextlib import ExitStack
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time


CORE = """
context.properties = {
    core.daemon = true
    core.name = pipewire-remora
    support.dbus = false
    default.clock.rate = 48000
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-client-device }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
    { name = libpipewire-module-protocol-pulse args = { server.address = [ "unix:native" ] } }
]
context.objects = [
    { factory = spa-node-factory args = {
        factory.name = support.node.driver
        node.name = Dummy-Driver
        priority.driver = 200000
    } }
    { factory = adapter args = {
        factory.name = support.null-audio-sink
        node.name = remora-test-null
        media.class = Audio/Sink
        audio.position = [ FL FR ]
    } }
]
"""

POLICY = """
wireplumber.profiles = {
    remora-test = {
        inherits = [ policy, mixin.systemwide-session, mixin.stateless ]
        hardware.audio = disabled
        hardware.bluetooth = disabled
        hardware.video-capture = disabled
        support.dbus = disabled
        support.system-dbus = disabled
    }
}
"""


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def run(tmp, stack):
    # Compile only the std-only adapter. No Cargo target, user preferences,
    # inherited Pulse server, session manager, or physical device is needed.
    module = Path(__file__).resolve().parents[1] / "src/sound_device/pulse.rs"
    code = f"const SAMPLES: usize = 1920; #[path={json.dumps(str(module), ensure_ascii=False)}] mod pulse;"
    probe = tmp / "probe"
    server = f"unix:{tmp}/pulse/native"
    subprocess.run(
        ["rustc", "--edition=2024", "--test", "-", "-o", probe],
        env={**os.environ, "REMORA_PRIVATE_PULSE_SERVER": server},
        input=code, text=True, check=True,
    )
    (tmp / "home").mkdir()
    (tmp / "pulse").mkdir()
    (tmp / "core.conf").write_text(CORE)
    (tmp / "pulse.conf").write_text(f"autospawn = no\ndefault-server = {server}\n")
    policy_dir = tmp / "config/wireplumber/wireplumber.conf.d"
    policy_dir.mkdir(parents=True)
    (policy_dir / "99-remora.conf").write_text(POLICY)
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(tmp / "home"),
        "XDG_CONFIG_HOME": str(tmp / "config"),
        "XDG_RUNTIME_DIR": str(tmp),
        "PIPEWIRE_RUNTIME_DIR": str(tmp),
        "PIPEWIRE_REMOTE": "pipewire-remora",
        "PULSE_RUNTIME_PATH": str(tmp / "pulse"),
        "PULSE_SERVER": server,
        "PULSE_CLIENTCONFIG": str(tmp / "pulse.conf"),
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={tmp}/no-bus",
        "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={tmp}/no-bus",
        "LC_ALL": "C",
    }

    def start(*args):
        log = stack.enter_context((tmp / f"{args[0]}.log").open("w"))
        proc = subprocess.Popen(args, env=env, stdout=log, stderr=log)
        stack.callback(stop, proc)
        return proc

    def virtual_only():
        if not (tmp / "pulse/native").is_socket():
            return False
        try:
            for kind, name in (("sinks", "remora-test-null"), ("sources", "remora-test-null.monitor")):
                listing = subprocess.check_output(
                    ["pactl", "list", "short", kind], env=env, timeout=1, text=True,
                )
                if [line.split("\t")[1] for line in listing.splitlines()] != [name]:
                    return False
            return True
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            return False

    daemon = start("pipewire", "-c", tmp / "core.conf")
    for _ in range(100):
        if (tmp / "pipewire-remora").is_socket():
            break
        time.sleep(0.02)
    else:
        raise RuntimeError("Private PipeWire socket unavailable")
    policy = start("wireplumber", "-p", "remora-test")
    for _ in range(100):
        if daemon.poll() is not None or policy.poll() is not None:
            raise RuntimeError("Private audio server failed to start")
        if virtual_only():
            name = "pulse::isolated_loopback"
            tests = subprocess.check_output(
                [probe, "--list", "--ignored"], env=env, timeout=2, text=True,
            )
            if f"{name}: test" not in tests.splitlines():
                raise RuntimeError("The Rust adapter probe has no loopback test")
            subprocess.run(
                [probe, "--ignored", "--exact", name],
                env=env, timeout=8, check=True,
            )
            return
        time.sleep(0.02)
    raise RuntimeError("Expected exactly one virtual sink and its monitor")


if __name__ == "__main__":
    with TemporaryDirectory(prefix="remora-pulse-", dir="/tmp") as directory, ExitStack() as stack:
        root = Path(directory)
        try:
            run(root, stack)
        except Exception:
            for log in root.glob("*.log"):
                print(log.read_text())
            raise
