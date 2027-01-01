"""A bounded full-duplex byte stream with fixed delay and independent rates."""
import argparse
import asyncio
import errno
import json
import os
import re
import socket
import statistics

PORT = 48952


class RatePlan:
    """Share a recovery time, but keep independent queues in each direction."""

    def __init__(self, rate, recover=False):
        self.rate = rate
        self.recover = recover
        self.restore_at = None

    def schedule(self, now, previous, size, owner):
        if self.recover and self.restore_at is None and owner and size >= 2048:
            # The handshake and audio blocks are small. Start the weak-link
            # timer at the first large encrypted block from the screen owner.
            self.restore_at = now + 4
        if self.restore_at is not None and now >= self.restore_at:
            return now
        end = max(now, previous) + (size / self.rate if self.rate else 0)
        # A backlog waiting for serialization can drain when the cap lifts.
        return min(end, self.restore_at) if self.restore_at is not None else end


async def pipe(source, destination, delay, plan, owner=False):
    # Serialize bytes on a virtual link, then propagate them. The pipeline
    # accepts multiple packets in transit without sleeping on every read.
    queue = asyncio.Queue(128)

    async def receive():
        clock = asyncio.get_running_loop().time
        finish = clock()
        while data := await source.read(4096):
            finish = plan.schedule(clock(), finish, len(data), owner)
            await queue.put((finish + delay, data))
        await queue.put(None)

    async def deliver():
        clock = asyncio.get_running_loop().time
        while item := await queue.get():
            due, data = item
            if (wait := due - clock()) > 0:
                await asyncio.sleep(wait)
            destination.write(data)
            await destination.drain()
        try:
            destination.write_eof()
        except OSError as exc:
            if exc.errno != errno.ENOTCONN:
                raise

    async with asyncio.TaskGroup() as tasks:
        tasks.create_task(receive())
        tasks.create_task(deliver())


async def calibrate(delay, rate):
    # A local socket pair loops the same stream through one copy of pipe.
    # Require the correct bytes and the expected one-way serialization time.
    left, right = socket.socketpair()
    test_reader, test_writer = await asyncio.open_connection(sock=left)
    mirror_reader, mirror_writer = await asyncio.open_connection(sock=right)
    # Up to 64 KiB or about 100 ms of traffic at the selected rate.
    size = min(65536, int(rate / 10)) if rate else 65536
    payload = (bytes(range(256)) * 256)[:size]
    target = delay + (len(payload) / rate if rate else 0)
    try:
        start = asyncio.get_running_loop().time()
        test_writer.write(payload)
        test_writer.write_eof()
        async with asyncio.timeout(2):
            _, echo = await asyncio.gather(
                pipe(mirror_reader, mirror_writer, delay, RatePlan(rate)), test_reader.read())
        elapsed = asyncio.get_running_loop().time() - start
        if echo != payload or not target - 0.001 <= elapsed <= target + 0.1:
            raise SystemExit(f"Link calibration failed ({elapsed:.4f}s vs {target:.4f}s)")
        print(f"One-way probe: {len(payload)} bytes, {elapsed * 1000:.1f} ms "
              f"(expected {target * 1000:.1f} ms)")
    finally:
        test_writer.close()
        mirror_writer.close()


async def bridge(listener, delay, plan):
    try:
        async with asyncio.timeout(6):
            guest, _ = await asyncio.get_running_loop().sock_accept(listener)
    except TimeoutError:
        raise SystemExit("No connection. Use a --features smoke build.") from None
    listener.close()
    reader, writer = await asyncio.open_connection(sock=guest)
    other_writer = None
    try:
        other_reader, other_writer = await asyncio.open_connection("::1", PORT)
        await forward(reader, writer, other_reader, other_writer, delay, plan)
    finally:
        writer.close()
        if other_writer is not None:
            other_writer.close()


async def forward(reader, writer, other_reader, other_writer, delay, plan):
    try:
        async with asyncio.TaskGroup() as tasks:
            tasks.create_task(pipe(reader, other_writer, delay, plan))
            tasks.create_task(pipe(other_reader, writer, delay, plan, owner=True))
    except* ConnectionError:
        # Either peer can hang up first. The client must still confirm
        # receipt, revocation and graceful shutdown on both sides.
        pass


def report(lines, args):
    for line in lines:
        if line.startswith(("STATS ", "LINK ", "PASS ")):
            print(line)
    if not ("PASS direct TCP" in lines and "PASS approval, stop, clear (reject=false)" in lines
            and any(re.match(r"PASS 127\.0\.0\.1, events=[1-9]\d*, opus=[1-9]", s) for s in lines)):
        raise SystemExit("Smoke did not verify TCP, control, audio and clean shutdown")
    if args.profile == "small":
        # The short scenario stops as soon as the first FPS readout is ready.
        stats = [line for line in lines if line.startswith("PASS 127.0.0.1, ")]
    else:
        stats = [line.split(" | viewer ")[1] for line in lines
                 if line.startswith("STATS sender ") and " | viewer " in line]
        # The first snapshot includes startup. The last can straddle Stop.
        stats = stats[1:-1]
    sample = []
    by_resolution = {}
    for line in stats:
        fps = re.search(r"(\d+) FPS", line)
        rate = re.search(r"(\d+(?:\.\d+)?) (Mb/s|kb/s)", line)
        size = re.search(r"(\d+)×(\d+)", line)
        if fps and rate and size:
            sample.append((int(fps[1]), float(rate[1]) / (1000 if rate[2] == "kb/s" else 1)))
            by_resolution.setdefault(f"{size[1]}x{size[2]}", []).append(int(fps[1]))
    if len(sample) < (1 if args.profile == "small" else 3):
        raise SystemExit("Too few complete viewer samples")
    print(json.dumps({
        "profile": args.profile,
        "rtt_ms": args.rtt_ms, "limit_mbps_per_direction": args.mbps,
        **({"uncapped_after_seconds": 4} if args.recover else {}),
        "samples": len(sample),
        "viewer_fps_by_resolution": by_resolution,
        "viewer_fps_median": statistics.median(fps for fps, _ in sample),
        "viewer_mbps_median": round(statistics.median(rate for _, rate in sample), 3),
    }))


async def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--rtt-ms", type=float, default=50)
    parser.add_argument("--mbps", type=float, default=0)
    parser.add_argument("--recover", action="store_true")
    profile = parser.add_mutually_exclusive_group()
    for name in ("game", "detail", "small"):
        profile.add_argument("--" + name, action="store_const", const=name, dest="profile")
    parser.set_defaults(profile="game")
    args = parser.parse_args()
    if not (0 <= args.rtt_ms <= 500 and (args.mbps == 0 or 0.1 <= args.mbps <= 1000)):
        parser.error("Expected 0–500 ms RTT and 0.1–1000 Mbit/s (0 = unlimited)")
    if args.recover and (args.profile != "game" or not args.mbps):
        parser.error("--recover needs --game and a positive --mbps")
    if (os.geteuid() == 0 or os.readlink("/proc/self/ns/net") == os.environ["OUTER_NET"]
            or socket.if_nameindex() != [(1, "lo")]):
        raise SystemExit("A private unprivileged loopback network is required")
    delay = args.rtt_ms / 2000
    rate = args.mbps * 125_000
    await calibrate(delay, rate)
    plan = RatePlan(rate, args.recover)
    # Reserve IPv4 before launch. The smoke owner now binds IPv6 only,
    # while the smoke viewer still connects to its usual IPv4 loopback.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", PORT))
        listener.listen(1)
        listener.setblocking(False)
        command = ["/opt/remora", "--smoke", "--control", "--audio"]
        if args.profile != "small":
            command.append("--" + args.profile)
        if args.recover:
            command.append("--extended")
        proc = await asyncio.create_subprocess_exec(*command, stdout=asyncio.subprocess.PIPE)
        try:
            async with asyncio.timeout(30):
                _, result = await asyncio.gather(
                    bridge(listener, delay, plan),
                    proc.communicate())
            if proc.returncode:
                raise SystemExit(f"Smoke exit code {proc.returncode}")
            if args.recover:
                if plan.restore_at is None or asyncio.get_running_loop().time() < plan.restore_at:
                    raise SystemExit("No recovery interval observed")
                print("Limit lifted 4 s after first owner block >= 2048 bytes. Delay retained.")
            report(result[0].decode().splitlines(), args)
        finally:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()


if __name__ == "__main__":
    asyncio.run(main())
