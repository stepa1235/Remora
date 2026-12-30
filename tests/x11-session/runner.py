"""Two normal Remora clients in the private X11 sandbox created by run.sh."""

from contextlib import ExitStack
import ctypes as ct
import errno
import hashlib
import json
import os
from pathlib import Path
import re
import socket
import subprocess as sp
from time import monotonic, sleep


WIDTH, HEIGHT = 880, 556
PORT = 48952
PRIMARY = (121, 68, 223)
SELECTED = (43, 32, 67)
DANGER = (59, 32, 39)
UNCHECKED = (27, 27, 34)
MARK_A = ((21, 218, 162), (220, 18, 81))
MARK_B = ((251, 132, 72), (50, 99, 221))


def verify_sandbox():
    if not __debug__ or Path(__file__) != Path("/fixture/runner.py"):
        raise SystemExit("Use tests/x11-session/run.sh")
    for ns in ("net", "mnt", "pid"):
        assert os.readlink(f"/proc/self/ns/{ns}") != os.environ[f"OUTER_{ns.upper()}"]
    status = Path("/proc/self/status").read_text().splitlines()
    assert all(int(s.split()[1], 16) == 0 for s in status if s.startswith("Cap"))
    assert not any(os.getenv(k) for k in ("DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"))
    for path in ("/run/user", "/run/dbus", "/dev/dri", "/dev/input", "/dev/nvidia0", "/dev/snd"):
        assert not Path(path).exists()
    assert not any(Path("/tmp/.X11-unix").iterdir())
    assert socket.if_nameindex() == [(1, "lo")]
    interface, = json.loads(sp.check_output(["ip", "-j", "address"]))
    assert {a["local"] for a in interface["addr_info"]} == {"127.0.0.1", "::1", "192.0.2.1"}


def display_driver():
    lib = ct.CDLL("/tmp/display.so")
    pointer, integer = ct.c_void_p, ct.c_int
    signatures = [
        ("open_screen", pointer, integer, integer),
        ("close_screen", None, pointer),
        ("focus_remora", integer, pointer),
        ("pixels", None, pointer, pointer, ct.c_size_t),
        ("paint", None, pointer, ct.c_ulong, ct.c_ulong),
        ("move_pointer", None, pointer, integer, integer),
        ("click", None, pointer, integer, integer),
        ("position", None, pointer, ct.POINTER(integer)),
        ("type_loopback", None, pointer),
        ("copy_link", integer, pointer, pointer, integer),
        ("paste", integer, pointer, ct.c_char_p),
    ]
    for name, result, *args in signatures:
        fn = getattr(lib, name)
        fn.argtypes = args
        fn.restype = result
    return lib


def wait_for(check, description, timeout=6):
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        value = check()
        if value:
            return value
        sleep(0.05)
    raise RuntimeError(f"Timed out waiting for {description}")


def stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=2)
    except sp.TimeoutExpired:
        process.kill()
        process.wait()


def spawn(stack, env, *args):
    process = sp.Popen(args, env=env, stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
    stack.callback(stop, process)
    return process


def tcp_state():
    """Count listeners and connected endpoints on this namespace's Remora port."""
    suffix = f":{PORT:04X}"
    listeners = endpoints = 0
    for table in ("tcp", "tcp6"):
        lines = Path("/proc/net", table).read_text().splitlines()
        for line in lines[1:]:
            local, remote, state = line.split()[1:4]
            listeners += state == "0A" and local.endswith(suffix)
            endpoints += state == "01" and (local.endswith(suffix) or remote.endswith(suffix))
    return listeners, endpoints


def rgb(frame, x, y):
    offset = (y * WIDTH + x) * 4
    return frame[offset + 2], frame[offset + 1], frame[offset]


class Desktop:
    def __init__(self, stack, driver, number, name):
        self.name = name
        self.driver = driver
        self.buffer = ct.create_string_buffer(WIDTH * HEIGHT * 4)
        home = Path("/home", name)
        for folder in ("config/remora", "run", "data", "cache"):
            (home / folder).mkdir(mode=0o700, parents=True)
        prefs = {"language": 2, "profile": 3, "panel": 1,
                 "software_only": True, "disable_update_checks": True}
        (home / "config/remora/preferences.json").write_text(json.dumps(prefs))
        env = dict(
            os.environ,
            DISPLAY=f":{number}",
            HOME=home,
            SLINT_BACKEND="winit-software",
            SLINT_SCALE_FACTOR="1",
            XDG_SESSION_TYPE="x11",
            XDG_CURRENT_DESKTOP="X11",
            XDG_RUNTIME_DIR=home / "run",
            XDG_CONFIG_HOME=home / "config",
            XDG_CACHE_HOME=home / "cache",
            XDG_DATA_HOME=home / "data",
            DBUS_SESSION_BUS_ADDRESS=f"unix:path={home}/no-bus",
            PIPEWIRE_REMOTE="no-pipewire",
            PULSE_SERVER=f"unix:{home}/no-pulse",
            NO_AT_BRIDGE="1",
        )
        server = spawn(
            stack, env, "/opt/Xvfb", env["DISPLAY"], "-screen", "0", "1280x720x24",
            "-nolisten", "tcp", "-noreset", "-ac", "-extension", "GLX", "+extension", "XTEST",
        )
        self.screen = wait_for(lambda: driver.open_screen(number, server.pid), f"{name} Xvfb")
        stack.callback(driver.close_screen, self.screen)
        self.app = spawn(stack, env, "/opt/remora")
        wait_for(lambda: driver.focus_remora(self.screen), f"{name} window", 12)
        wait_for(self.home, f"{name} home screen")

    def connections(self):
        # Count connected Unix sockets in this client, ignoring duplicated
        # FDs. X11 capture and input each need an extra display connection.
        connected = set()
        for line in Path("/proc/net/unix").read_text().splitlines()[1:]:
            fields = line.split()
            if fields[5] == "03":
                connected.add(f"socket:[{fields[6]}]")
        active = set()
        for fd in Path(f"/proc/{self.app.pid}/fd").iterdir():
            try:
                active.add(os.readlink(fd))
            except FileNotFoundError:
                pass  # The client just closed this FD.
        return len(active & connected)

    def frame(self):
        assert self.app.poll() is None, f"{self.name} exited unexpectedly"
        self.driver.pixels(self.screen, self.buffer, len(self.buffer))
        return self.buffer.raw

    def home(self):
        return rgb(self.frame(), 711, 114) == PRIMARY

    def comparing(self):
        frame = self.frame()
        return rgb(frame, 509, 497) == PRIMARY and rgb(frame, 118, 497) == DANGER

    def code(self):
        # Match the entire image of the 12 digits and 2 dashes. Exclude the
        # countdown, reject empty rows, and never write codes to the report.
        frame = self.frame()
        row = frame[97 * WIDTH * 4:143 * WIDTH * 4]
        assert row.count(bytes((255, 155, 190))) > 650, "missing verification code"
        mask = [any(rgb(frame, x, y) == (190, 155, 255) for y in range(99, 140))
                for x in range(25, 510)]
        glyphs = sum(on and not prev for prev, on in zip([False] + mask, mask))
        assert glyphs == 14, "unexpected verification code layout"
        return row

    def move(self, x, y):
        self.driver.move_pointer(self.screen, x, y)

    def click(self, x, y):
        self.driver.click(self.screen, x, y)
        self.move(900, 600)  # Keep the pointer outside the window between actions.
        sleep(0.19)  # Allow the 110 ms hover animation to finish.

    def pointer(self):
        point = (ct.c_int * 2)()
        self.driver.position(self.screen, point)
        return tuple(point)

    def button_row(self, x, top, bottom):
        # The preceding message can wrap to an extra line after a rejection.
        frame = self.frame()
        rows = [y for y in range(top, bottom) if rgb(frame, x, y) == SELECTED]
        assert len(rows) >= 30, "missing share or copy button"
        return (min(rows) + max(rows)) // 2

    def listen(self, link=False):
        assert self.home() and tcp_state() == (0, 0)
        self.click(552 if link else 738, self.button_row(663, 260, 440))
        wait_for(lambda: tcp_state()[0] > 0, "listening socket")
        if not link:
            return b"127.0.0.1"
        sleep(0.16)
        self.click(774, self.button_row(721, 118, 247))
        buf = ct.create_string_buffer(256)
        length = self.driver.copy_link(self.screen, buf, len(buf))
        value = buf.raw[:length]
        assert re.fullmatch(rb"remora://join/192\.0\.2\.1#[A-Za-z0-9_-]{43}", value)
        return value

    def connect(self, target):
        assert self.home()
        self.click(345, 130)
        if target == b"127.0.0.1":
            self.driver.type_loopback(self.screen)
        else:
            assert self.driver.paste(self.screen, target), "Ctrl+V failed"
        sleep(0.2)
        self.click(735, 130)
        wait_for(lambda: tcp_state()[0] == 0, "listener to close on first request")

    def paint(self, colors):
        pixels = [int.from_bytes(bytes(color), "big") for color in colors]
        self.driver.paint(self.screen, *pixels)

    def shows(self, colors):
        # Sample inside each marker in the aspect-fitted image. Lossy video
        # can shift the RGB values slightly.
        frame = self.frame()
        for color, center in zip(colors, (188, 358)):
            for y in (center - 12, center + 12):
                for x in (730, 770):
                    if max(abs(a - b) for a, b in zip(rgb(frame, x, y), color)) >= 23:
                        return False
        return True

    def quit(self):
        assert self.home()
        self.click(65, 526)
        assert self.app.wait(timeout=4) == 0


def run(stack):
    driver = display_driver()
    host = Desktop(stack, driver, 71, "host")
    viewer = Desktop(stack, driver, 72, "viewer")
    baseline = host.connections()
    assert baseline > 0
    codes = set()

    def idle():
        wait_for(lambda: host.home() and viewer.home(), "both clients to return home")
        wait_for(lambda: tcp_state() == (0, 0), "all session sockets to close")
        wait_for(lambda: host.connections() == baseline, "temporary X11 sockets to close")
        for family, ip in [(socket.AF_INET, "127.0.0.1"), (socket.AF_INET, "192.0.2.1"),
                           (socket.AF_INET6, "::1")]:
            with socket.socket(family, socket.SOCK_STREAM) as probe:
                probe.settimeout(0.5)
                assert probe.connect_ex((ip, PORT)) == errno.ECONNREFUSED

    def approve_one(first, other):
        wait_for(lambda: host.comparing() and viewer.comparing(), "both approval screens")
        code = host.code()
        assert code == viewer.code() and code not in codes, "different or reused code"
        codes.add(code)
        permissions = host.frame()
        assert rgb(permissions, 43, 194) == rgb(permissions, 43, 229) == UNCHECKED
        assert host.connections() == baseline and not viewer.shows(MARK_A)
        first.click(650, 504)
        sleep(0.24)
        assert not first.comparing() and rgb(first.frame(), 509, 497) == DANGER
        assert first.code() == other.code() == code and other.comparing()
        assert host.connections() == baseline and tcp_state() == (0, 2)
        assert not viewer.shows(MARK_A) and not viewer.shows(MARK_B)
        print(f"Fresh matching code. {first.name} approved alone. No capture or video.")

    def check_video():
        wait_for(lambda: viewer.shows(MARK_A), "first X11 markers", 10)
        host.paint(MARK_B)
        wait_for(lambda: viewer.shows(MARK_B), "changed X11 markers")
        assert host.connections() > baseline
        print("Verified two successive images of the 1280x720 virtual X11 screen.")

    def input_blocked():
        origin = host.pointer()
        viewer.click(740, 250)
        viewer.move(440, 278)
        sleep(0.25)
        assert host.pointer() == origin, "input reached host without permission"

    idle()
    print("Both desktop clients are idle. Port 48952 refuses connections.")
    host.paint(MARK_A)
    viewer.connect(host.listen())
    approve_one(viewer, host)
    host.click(155, 504)
    idle()
    print("Host declined IPv4. All session sockets closed.")

    host.listen()
    viewer.connect(b"::1")
    approve_one(host, viewer)
    viewer.click(155, 504)
    idle()
    print("Viewer declined IPv6. All session sockets closed.")

    viewer.connect(host.listen())
    approve_one(host, viewer)
    viewer.click(646, 503)
    check_video()
    input_blocked()
    host.click(240, 504)
    idle()
    print("View-only blocked input. Owner stopped sharing.")

    host.paint(MARK_A)
    invitation = host.listen(link=True)
    viewer.connect(invitation)
    approve_one(viewer, host)
    print("Copied a one-time link and pasted it on the other virtual desktop.")
    host.click(42, 193)  # Enable pointer and keyboard for this session only.
    assert rgb(host.frame(), 36, 190) == (139, 92, 246)
    host.click(642, 504)
    check_video()
    viewer.click(740, 240)
    viewer.move(440, 278)
    wait_for(lambda: all(abs(a - b) < 6 for a, b in zip(host.pointer(), (640, 360))),
             "authorized pointer movement")
    host.click(182, 504)  # Revoke input.
    input_blocked()
    viewer.click(675, 66)  # Stop from the viewer toolbar.
    idle()
    print("Authorized pointer movement, then revoked input. Viewer stopped sharing.")

    assert host.listen(link=True) != invitation, "invitation reused"
    viewer.connect(invitation)
    idle()
    print("Previous one-time link could not be used in a fresh session.")
    host.quit()
    viewer.quit()
    assert tcp_state() == (0, 0)
    print("PASS. Both clients exited and all session sockets closed.")


if __name__ == "__main__":
    verify_sandbox()
    digest = hashlib.sha256(Path("/opt/remora").read_bytes()).hexdigest()
    print(f"Remora binary SHA-256 {digest}")
    with ExitStack() as stack:
        run(stack)
