"""One private TUN per endpoint. Only this launcher needs namespace capabilities."""
import fcntl
import json
import os
from pathlib import Path
import socket
import stat
import struct
import subprocess
import sys

ROLES = {"server": "192.0.2.1", "host": "10.71.1.2", "viewer": "10.71.2.2"}


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def ns(kind="net"):
    return os.readlink("/proc/self/ns/" + kind)


def links(*args):
    return json.loads(subprocess.check_output(["/usr/bin/ip", "-j", *args]))


def empty_namespace():
    for kind in ("net", "mnt", "pid", "user"):
        require(ns(kind) != os.environ["OUTER_" + kind.upper()], "Host namespace detected")
    require(os.getuid() != 0 and not os.getenv("DISPLAY"), "Expected private unprivileged session")
    for path in ("/dev/dri", "/dev/input", "/dev/snd", "/dev/nvidia0", "/run/user",
                 "/tmp/.X11-unix", "/etc/resolv.conf", "/sys/class/net"):
        require(not Path(path).exists(), "Host mount detected")
    info = os.stat("/dev/net/tun")
    require(stat.S_ISCHR(info.st_mode) and info.st_rdev == os.makedev(10, 200), "Invalid TUN node")
    require([d["ifname"] for d in links("link")] == ["lo"], "Unexpected interfaces")
    require(not any(row["addr_info"] for row in links("address")), "Address already set")
    for family in ("-4", "-6"):
        require(not links(family, "route", "show", "table", "all"), "Nonempty initial routes")


def endpoint(role, control, name):
    previous = ns()
    os.unshare(os.CLONE_NEWNET)
    require(ns() != previous, "Failed to isolate endpoint")
    empty_namespace()
    # IFF_TUN | IFF_NO_PI | IFF_TUN_EXCL. Never attach to a preexisting
    # device or enable persistence. Closing the final fd removes this TUN.
    fd = os.open("/dev/net/tun", os.O_RDWR | os.O_NONBLOCK | os.O_CLOEXEC)
    result = fcntl.ioctl(fd, 0x400454CA, struct.pack("16sH22x", b"lab0", 0x9001))
    require(result[:5] == b"lab0\0", "Unexpected interface name")
    require({d["ifname"] for d in links("link")} == {"lo", "lab0"}, "Unexpected device")
    address = ROLES[role]
    for args in (
        ["link", "set", "lo", "up"],
        ["link", "set", "lab0", "addrgenmode", "none"],
        ["link", "set", "lab0", "mtu", "1500", "up"],
        ["addr", "add", address + "/32", "dev", "lab0"],
        ["route", "add", "192.0.2.0/24", "dev", "lab0", "src", address],
    ):
        subprocess.run(["/usr/bin/ip", *args], check=True)
    require([(r["dst"], r["dev"]) for r in links("-4", "route")] ==
            [("192.0.2.0/24", "lab0")], "Unexpected IPv4 routing table")
    require(not links("-6", "route"), "Unexpected IPv6 routes")
    socket.send_fds(control, [ns().encode()], [fd])
    os.close(fd)
    require(control.recv(1) == b"G", "Gate closed")
    control.close()
    # Keep only this newly created network namespace. A separate PID and
    # mount namespace hides the TUN node, the router and both other clients.
    extra = [] if name == "--self-test" else ["--ro-bind", "/test-bin", "/test-bin"]
    args = [
        "/usr/bin/setpriv", "--no-new-privs", "--bounding-set=-all", "--inh-caps=-all",
        "--ambient-caps=-all", "--",
        "/usr/bin/bwrap", "--unshare-all", "--share-net", "--die-with-parent", "--new-session",
        "--cap-drop", "ALL", "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
        "--setenv", "LC_ALL", "C.UTF-8", "--setenv", "HOME", "/home/test",
        "--setenv", "REMORA_NAT_ROLE", role, "--setenv", "REMORA_NAT_LOCAL_IP", address,
        "--setenv", "REMORA_NAT_SERVER", "192.0.2.1:3478", "--setenv", "LAB_NET", ns(),
        "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib",
        "--symlink", "usr/lib64", "/lib64", "--proc", "/proc", "--dev", "/dev",
        "--tmpfs", "/tmp", "--dir", "/etc", "--dir", "/home/test", "--dir", "/run",
        "--ro-bind", "/lab/peer.py", "/peer.py", *extra, "--chdir", "/tmp", "--",
        "/usr/bin/python3", "-I", "-B", "-u", "/peer.py", name,
    ]
    os.execv(args[0], args)


def main():
    empty_namespace()
    namespaces = {ns(), os.environ["OUTER_NET"]}
    channels = []
    inherit = []
    for role in ROLES:
        parent, child = socket.socketpair(type=socket.SOCK_SEQPACKET)
        parent.settimeout(4)
        pid = os.fork()
        if pid == 0:
            parent.close()
            for old in inherit:
                os.close(old)
            endpoint(role, child, sys.argv[1])
            os._exit(1)
        child.close()
        network, fds, _, _ = socket.recv_fds(parent, 128, 1)
        require(len(fds) == 1 and network.decode() not in namespaces, "Not an isolated endpoint")
        require(network.decode() == os.readlink(f"/proc/{pid}/ns/net"), "Namespace mismatch")
        namespaces.add(network.decode())
        channels.extend([role, str(pid), str(fds[0]), str(parent.fileno())])
        inherit.extend([fds[0], parent.detach()])
    empty_namespace()
    for fd in inherit:
        os.set_inheritable(fd, True)
    args = [
        "/usr/bin/setpriv", "--no-new-privs", "--bounding-set=-all", "--inh-caps=-all",
        "--ambient-caps=-all", "--", "/usr/bin/python3", "-I", "-B", "-u",
        "/lab/router.py", sys.argv[1], *channels,
    ]
    os.execv(args[0], args)


if __name__ == "__main__":
    main()
