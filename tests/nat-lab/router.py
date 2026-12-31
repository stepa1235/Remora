"""Finite two-NAT model. No IP sockets or routes in the router process."""
from dataclasses import dataclass, field
import fcntl
import os
from pathlib import Path
import secrets
import select
import socket
import stat
import struct
import subprocess
import sys
import time

SERVER = ("192.0.2.1", 3478)
PRIVATE = {"host": "10.71.1.2", "viewer": "10.71.2.2"}
OUTSIDE = {"host": "192.0.2.10", "viewer": "192.0.2.20"}
HEADER = struct.Struct("!BBHHHBBH4s4sHHHH")
PROBES = (b"RMA1", b"RMC1")


def check(ok, message):
    if not ok:
        raise SystemExit(message)


def checksum(buf):
    if len(buf) % 2:
        buf += b"\0"
    total = sum(v for v, in struct.iter_unpack("!H", buf))
    while total > 65535:
        total = (total & 65535) + (total >> 16)
    return 65535 - total


@dataclass
class Mapping:
    local: int
    outside: int
    allowed: set = field(default_factory=set)


class Home:
    """Endpoint-independent UDP mapping, address-and-port-dependent filtering."""
    def __init__(self, role):
        self.role = role
        self.registered = None
        self.mapping = None
        self.direct_bytes = 0
        self.direct_packets = 0

    def send(self, port, dest):
        if self.mapping is None:
            outside = 40000 + secrets.randbelow(20000)
            if outside == port:
                outside += 1
            self.mapping = Mapping(port, outside)
        check(port == self.mapping.local, f"{self.role}: UDP socket changed")
        self.mapping.allowed.add(dest)
        if dest == SERVER:
            self.registered = self.mapping.outside
        return OUTSIDE[self.role], self.mapping.outside

    def accept(self, port, peer):
        if self.mapping and port == self.mapping.outside and peer in self.mapping.allowed:
            return PRIVATE[self.role], self.mapping.local
        return None


class Network:
    def __init__(self, fds, synthetic, loss):
        self.fds = fds
        self.synthetic = synthetic
        self.loss = loss and not synthetic
        self.homes = {role: Home(role) for role in PRIVATE}
        self.requests = set()
        self.responses = set()
        self.certificate = None
        self.blocked = self.control = self.control_bytes = self.largest = 0
        self.quic = self.lost = 0
        self.total = 0

    def rendezvous(self, role, target, payload):
        self.control += 1
        self.control_bytes += len(payload)
        self.largest = max(self.largest, len(payload))
        if self.synthetic:
            check(self.control <= 48 and self.largest <= 90, "Rendezvous budget exceeded")
            return
        # Permit exactly two registrations and the observed endpoint pair.
        # No opaque payloads or extra messages can use the server path.
        check(self.control <= 4, "Unexpected extra control datagram")
        if target == "server":
            check(role not in self.requests, "Duplicate registration")
            if role == "host":
                check(payload[:1] == b"H" and 129 <= len(payload) <= 513,
                      "Invalid host registration")
                der = payload[1:]
                cert = subprocess.run(
                    ["/usr/bin/openssl", "x509", "-inform", "DER", "-outform", "DER"],
                    input=der, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=2,
                )
                check(cert.returncode == 0 and cert.stdout == der, "Expected a single DER certificate")
                self.certificate = der
            else:
                check(payload == b"V", "Invalid viewer registration")
            self.requests.add(role)
            return
        check(self.requests == set(PRIVATE) and target not in self.responses,
              "Unexpected server response")
        peer = "host" if target == "viewer" else "viewer"
        address = struct.pack("!4sH", socket.inet_aton(OUTSIDE[peer]), self.homes[peer].registered)
        if target == "viewer":
            check(payload == b"H" + address + self.certificate, "Bad host endpoint or certificate")
            self.certificate = None
        else:
            check(payload == b"V" + address, "Bad viewer endpoint")
        self.responses.add(target)

    def translate(self, role, source, dest, payload):
        if role == "server":
            check(source == SERVER and dest[0] in OUTSIDE.values(), "Invalid server datagram")
            target = "host" if dest[0] == OUTSIDE["host"] else "viewer"
            translated = self.homes[target].accept(dest[1], source)
            check(translated is not None, "Server attempted unsolicited delivery")
            self.rendezvous(role, target, payload)
            return target, source, translated
        check(source[0] == PRIVATE[role], "Invalid client address")
        home = self.homes[role]
        peer = self.homes["viewer" if role == "host" else "host"]
        check(dest == SERVER or dest[0] == OUTSIDE[peer.role], "Invalid client destination")
        outside = home.send(source[1], dest)
        if dest == SERVER:
            self.rendezvous(role, "server", payload)
            return "server", outside, SERVER
        translated = peer.accept(dest[1], outside)
        if not translated:
            self.blocked += 1
            return None
        check(home.registered == outside[1] and peer.registered == dest[1],
              "Peer traffic did not use the pair registered at rendezvous")
        # Count eligible datagrams in the order they reach the two open
        # filters. Exclude NAT probes and never impair the rendezvous.
        if not self.synthetic and payload not in PROBES:
            self.quic += 1
            if self.loss and self.quic > 10 and (self.quic - 10) % 16 == 0:
                self.lost += 1
                return None
        home.direct_bytes += len(payload)
        home.direct_packets += 1
        return peer.role, outside, translated

    def forward(self, role):
        raw = os.read(self.fds[role], 65535)
        self.total += 1
        check(self.total <= 8192, "Packet limit exceeded")
        check(20 <= len(raw) <= 1500 and raw[0] == 0x45, "Unexpected IP framing")
        if raw[9] == 1:  # no ICMP delivery, e.g. after the server exits
            return
        check(raw[9] == 17 and len(raw) >= 28, "Only UDP is supported")
        _, _, size, _, flags, ttl, _, _, src, dst, sport, dport, udp_len, _ = HEADER.unpack_from(raw)
        check(size == len(raw) == 20 + udp_len and sport and dport, "Invalid UDP framing")
        check(not (flags & 0x3fff) and ttl > 2, "No fragmentation or exhausted TTL")
        route = self.translate(role, (socket.inet_ntoa(src), sport),
                               (socket.inet_ntoa(dst), dport), raw[HEADER.size:])
        if not route:
            return
        # Rewrite only the fixed IPv4/UDP headers on the three inherited
        # TUNs. The direct application payload remains opaque.
        target, (src, sport), (dst, dport) = route
        packet = bytearray(raw)
        packet[8] -= 1 if "server" in (role, target) else 2
        struct.pack_into("!H4s4sHHHH", packet, 10, 0, socket.inet_aton(src), socket.inet_aton(dst),
                         sport, dport, udp_len, 0)
        struct.pack_into("!H", packet, 10, checksum(packet[:20]))
        pseudo = packet[12:20] + struct.pack("!HH", 17, udp_len)
        struct.pack_into("!H", packet, 26, checksum(pseudo + packet[20:]) or 65535)
        check(os.write(self.fds[target], packet) == size, "Partial datagram")

    def verify(self):
        h, v = self.homes.values()
        check(self.control >= 4 and all(node.registered for node in self.homes.values()),
              "Missing registrations")
        check(min(h.direct_bytes, v.direct_bytes) > 0 and
              max(h.direct_bytes, v.direct_bytes) >= 128 * 1024,
              "Expected a direct 128 KiB exchange and a reply")
        if self.synthetic:
            check(self.blocked >= 1, "Negative control did not reach a closed filter")
        else:
            check(self.control == 4 and self.responses == set(PRIVATE),
                  "Missing rendezvous response")
            if self.loss:
                check(self.lost > 0 and self.lost == (self.quic - 10) // 16,
                      "Expected deterministic losses on the direct path")
            print(f"Direct QUIC datagrams: {self.quic}, intentionally dropped: {self.lost}.")
        for home in self.homes.values():
            print(f"{home.role}: dynamic port {home.mapping.local} -> {home.registered}, "
                  f"{home.direct_packets} direct UDP packets, {home.direct_bytes} payload bytes")
        print(f"Rendezvous: {self.control} packets, {self.control_bytes} bytes, "
              f"max {self.largest} bytes. Closed filters dropped {self.blocked}.")
        print("PASS: direct UDP across two isolated NATs, no TCP or default routes")


def main():
    check({n for _, n in socket.if_nameindex()} == {"lo"}, "Router must have no network")
    check(os.readlink("/proc/self/ns/net") != os.environ["OUTER_NET"], "Host namespace")
    for row in Path("/proc/self/status").read_text().splitlines():
        if row.startswith(("CapEff:", "CapPrm:", "CapBnd:", "CapAmb:")):
            check(int(row.split()[1], 16) == 0, "Router retained privileges")
    fds, processes, gates = {}, {}, {}
    for i in range(2, len(sys.argv), 4):
        role, pid, fd, gate = sys.argv[i:i+4]
        fd = int(fd)
        info = os.fstat(fd)
        check(stat.S_ISCHR(info.st_mode) and info.st_rdev == os.makedev(10, 200), "Invalid TUN fd")
        check(fcntl.ioctl(fd, 0x800454D2, bytes(40)).startswith(b"lab0\0"), "Unrecognized TUN")
        fds[role] = fd
        processes[role] = int(pid)
        gates[role] = int(gate)
    check(set(fds) == {"server", "host", "viewer"}, "Missing endpoints")
    print("Three private network namespaces, ephemeral TUNs, MTU 1500, no host devices")
    def start(role):
        os.write(gates[role], b"G")
        os.close(gates[role])
    start("server")
    server = Path(f"/proc/{processes['server']}/net/udp")
    deadline = time.monotonic() + 4
    while True:
        check(not os.waitpid(processes["server"], os.WNOHANG)[0], "Server exited before binding")
        if any(s in server.read_text() for s in ("010200C0:0D96", "00000000:0D96")):
            break
        check(time.monotonic() < deadline, "Server did not bind 192.0.2.1:3478")
        time.sleep(0.01)
    start("host")
    start("viewer")
    network = Network(fds, sys.argv[1] == "--self-test", os.environ["REMORA_NAT_LOSS"] == "1")
    deadline = time.monotonic() + 23
    by_fd = {fd: role for role, fd in fds.items()}
    # Drain queued datagrams even if the last process has just exited, so
    # an unexpected final registration cannot escape the four-packet check.
    while True:
        check(time.monotonic() < deadline, "Test timeout")
        ready = select.select(list(by_fd), [], [], .01 if processes else 0)[0]
        if not ready and not processes:
            break
        for fd in ready:
            network.forward(by_fd[fd])
        for role, pid in list(processes.items()):
            child, status = os.waitpid(pid, os.WNOHANG)
            if child:
                check(status == 0, f"{role} failed (status {os.waitstatus_to_exitcode(status)})")
                del processes[role]
    network.verify()


if __name__ == "__main__":
    main()
