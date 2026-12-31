"""Private per-endpoint smoke peer, or a single exact Rust test."""
import hashlib
import json
import mmap
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile

ROLE = os.environ["REMORA_NAT_ROLE"]
IP = os.environ["REMORA_NAT_LOCAL_IP"]
SERVER = ("192.0.2.1", 3478)


def check(valid, error):
    if not valid:
        raise SystemExit(f"{ROLE}: {error}")


def isolated():
    check(os.readlink("/proc/self/ns/net") == os.environ["LAB_NET"], "wrong namespace")
    for line in Path("/proc/self/status").read_text().splitlines():
        if line.startswith(("CapEff:", "CapAmb:", "CapBnd:", "CapPrm:")):
            check(int(line.split()[1], 16) == 0, "unexpected privileges")
    for path in ("/dev/net/tun", "/dev/input", "/dev/dri", "/dev/snd", "/run/user",
                 "/tmp/.X11-unix", "/etc/resolv.conf", "/lab"):
        check(not Path(path).exists(), "unexpected device or mount")
    check({n for _, n in socket.if_nameindex()} == {"lo", "lab0"}, "unexpected interface")
    routes = json.loads(subprocess.check_output(["ip", "-j", "-4", "route"]))
    check([(r["dst"], r["dev"], r["prefsrc"]) for r in routes] ==
          [("192.0.2.0/24", "lab0", IP)], "unexpected route")
    check(not subprocess.check_output(["ip", "-o", "-6", "route"]), "unexpected IPv6 route")


def encode(address):
    return struct.pack("!4sH", socket.inet_aton(address[0]), address[1])


def receive(udp, source):
    data, address = udp.recvfrom(1500)
    check(address == source, "unexpected datagram source")
    return data


def pair(udp):
    who = {}
    for _ in range(2):
        label, addr = udp.recvfrom(128)
        check(label in (b"host", b"viewer"), "bad registration")
        check(addr[0] == ("192.0.2.10" if label == b"host" else "192.0.2.20"),
              "wrong external mapping")
        check(addr[1] != 49123, "expected port translation")
        who[label] = addr
    check(len(who) == 2, "missing registration")
    # Only viewer knows the other endpoint at this point. Its first
    # datagram must be rejected before the host opens its own filter.
    udp.sendto(encode(who[b"host"]), who[b"viewer"])
    check(receive(udp, who[b"viewer"]) == b"sent", "missing probe")
    udp.sendto(encode(who[b"viewer"]), who[b"host"])


def transfer(udp):
    udp.sendto(ROLE.encode(), SERVER)
    ip, port = struct.unpack("!4sH", receive(udp, SERVER))
    peer = (socket.inet_ntoa(ip), port)
    check(peer[0] == ("192.0.2.20" if ROLE == "host" else "192.0.2.10"), "wrong peer")
    if ROLE == "host":
        udp.sendto(b"ready", peer)
        check(receive(udp, peer) == b"ready", "unsolicited datagram passed")
        data = bytes(range(256)) * 512
        for n in range(128):
            udp.sendto(bytes([n]) + data[1024*n:1024*(n+1)], peer)
            check(receive(udp, peer) == bytes([n]), "acknowledgment mismatch")
        check(receive(udp, peer) == hashlib.sha256(data).digest(), "payload mismatch")
    else:
        udp.sendto(b"must be filtered", peer)
        udp.sendto(b"sent", SERVER)
        check(receive(udp, peer) == b"ready", "host failed to open")
        udp.sendto(b"ready", peer)
        data = bytearray()
        for n in range(128):
            block = receive(udp, peer)
            check(len(block) == 1025 and block[0] == n, "unexpected block")
            data.extend(block[1:])
            udp.sendto(bytes([n]), peer)
        check(len(data) == 128 * 1024, "incomplete transfer")
        udp.sendto(hashlib.sha256(data).digest(), peer)


def run():
    isolated()
    if sys.argv[1] == "--self-test":
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.settimeout(4.0)
            udp.bind((IP, SERVER[1] if ROLE == "server" else 49123))
            (pair if ROLE == "server" else transfer)(udp)
    else:
        # Reject the ordinary desktop binary before executing it. Never
        # publish client output or treat a zero-test invocation as a pass.
        with open("/test-bin", "rb") as binary:
            with mmap.mmap(binary.fileno(), 0, access=mmap.ACCESS_READ) as image:
                check(image[:4] == b"\x7fELF" and image.find(b"--include-ignored") >= 0
                      and image.find(b"test result:") >= 0, "expected a Rust test executable")
        args = ["/test-bin", "--exact", sys.argv[1], "--include-ignored", "--test-threads=1"]
        with tempfile.TemporaryFile() as output:
            result = subprocess.run(args, stdout=output, stderr=output, timeout=22)
            check(result.returncode == 0, f"test exit status {result.returncode}")
            output.seek(0)
            check(b"test result: ok. 1 passed; 0 failed" in output.read(), "expected one Rust test")


if __name__ == "__main__":
    run()
