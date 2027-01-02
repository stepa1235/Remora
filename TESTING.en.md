# Testing Remora

[Русский](TESTING.md) · [User guide](README.en.md)

Run these commands from the repository root. Start with the basic checks, then choose the tests for your platform. The live service checks require internet access. The two-computer checklist at the end uses real desktops.

A build with `--features smoke` uses synthetic screen and audio data, records input events in memory and restricts connections to the loopback interface. It cannot run a regular desktop session. After testing, rebuild the normal client with `cargo build --release --locked`.

## Basic checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --release --locked
cargo test --release --locked --features smoke
```

The default tests cover settings, decoder limits, codecs, the input queue, code comparison and two-way data transfer. The Windows startup test uses a temporary folder. Tests marked `ignored` require extra tools, hardware or network access. Run them individually as described below.

## Update checks

Local test responses cover version comparison, filtering out drafts and prereleases, cache expiry and manual refresh. To test the live GitHub endpoint, run the following command.

```sh
cargo test --release --locked updates::tests::official_release_feed -- --ignored --exact --nocapture
```

An empty list of stable releases is valid. In a normal build, turn off **Check for updates daily** under **Updates**, restart Remora and confirm the setting stayed off. Select **Check now** to verify manual checks still work. Smoke builds skip update requests.

## One-time IDs and links

Client tests cover address parsing, invalid and expired links, and cancellation during a network request. They check that a key mismatch cannot cause a retry without the invitation key.

To test HTTPS route selection without contacting the ID service, run the simulated checks below.

```sh
cargo test --release --locked directory::official::paths::tests::
```

By default, the client tries the primary address first. If that check stalls for 400 ms or fails sooner, the client also checks the alternate route. A working alternate address can take priority for up to five minutes. Reusing the cache leaves its original expiry unchanged. The tests cover a stalled primary, expired cache, cancellation and failed checks. Only public availability and address requests can run in parallel. The client sends the ID request over the first working route and never repeats a lost claim on the other route.

The server tests require Go 1.24 or newer. They use a local handler and test addresses, with no calls to the live ID service.

```sh
(cd server && go vet ./... && go test -race -count=1 ./...)
```

### Live ID service

These optional tests contact the official service using your public IPv4 address. They never share a screen or start a TCP listener. The second and third tests require access to UDP port 48954.

1. `official_temporary_id` creates two temporary IDs and checks single use, host notification and cancellation.
2. `official_udp_candidates` verifies that each peer receives the other peer’s UDP address and port.
3. `official_legacy_compatibility` tests the directory requests for both combinations of a newer client and a TCP-only client.

```sh
cargo test --release --locked directory::official::tests::official_temporary_id -- --ignored --exact
cargo test --release --locked directory::official::tests::official_udp_candidates -- --ignored --exact
cargo test --release --locked directory::official::tests::official_legacy_compatibility -- --ignored --exact
```

All three tests together request five IDs. The service allows six ID creation requests per IP address per minute. If you reach the limit, wait a minute before retrying.

### Two networks behind NAT

The [isolated NAT lab](https://github.com/stepa1235/Remora/blob/main/tests/nat-lab/README.md) runs two clients and a coordination service in three separate Linux network namespaces. Two virtual routers map ports and block unexpected incoming traffic. The test compares session codes and verifies a direct 128 KiB transfer and reply.

Set `REMORA_NAT_LOSS=1` to drop every sixteenth QUIC datagram after the first ten. The lab has no access to the external network or physical devices. It models one type of NAT. Use two real connections to check how specific providers handle traffic.

## Two windows on one computer

Run these commands in a graphical session or on a dedicated virtual display. Each run opens a host and viewer and closes them at the end.

```sh
cargo run --release --locked --features smoke -- --smoke
cargo run --release --locked --features smoke -- --smoke --control --audio --panel=1
cargo run --release --locked --features smoke -- --smoke --ipv6 --english --panel=2
cargo run --release --locked --features smoke -- --smoke --control --audio --reject
cargo run --release --locked --features smoke -- --smoke --early-reject
cargo run --release --locked --features smoke -- --smoke --withdraw
cargo run --release --locked --features smoke -- --smoke --invite --ipv6 --audio
cargo run --release --locked --features smoke -- --smoke --invite --reject
cargo run --release --locked --features smoke -- --smoke --id --control --audio
cargo run --release --locked --features smoke -- --smoke --id --early-reject
cargo run --release --locked --features smoke -- --smoke --id --quic --audio --control
cargo run --release --locked --features smoke -- --smoke --id --quic --early-reject
cargo run --release --locked --features smoke -- --smoke --id --quic --udp-blocked --control
```

- `--id` uses an in-memory directory in the same process. `--invite` creates a loopback link.
- `--id --quic` exercises connection setup and media transfer over QUIC. Adding `--udp-blocked` makes the direct UDP path unavailable after a successful probe. The client must fall back to direct TCP with the same invitation.
- `--control` and `--audio` add synthetic input and Opus audio. The default session is view-only.
- `--reject`, `--early-reject` and `--withdraw` test cancellation at different stages.

The tests compare codes and verify that no media or input arrives before the second approval. They also check the F8 shortcut, revoking permissions while video continues and clearing the last frame when sharing stops. To save images of the test windows, set `REMORA_SNAPSHOTS` to an output directory.

With control enabled, the test sends events through the Slint window. It checks pointer motion with no button held, releasing a key when focus is lost and suppressing further input after focus returns until the viewer clicks again.

### Simulated system picker

These runs simulate the host’s permission dialog in memory. They use the normal session messages between two smoke clients. They never open the desktop’s real picker or send input to the operating system.

```sh
cargo run --release --locked --features smoke -- --smoke --portal
cargo run --release --locked --features smoke -- --smoke --portal --control --audio
cargo run --release --locked --features smoke -- --smoke --portal --control --portal-view-only --audio
cargo run --release --locked --features smoke -- --smoke --portal --control --portal-cancel --audio
```

Each run should print `PASS waiting for system permission` after both approvals. At that point the viewer has received no video or audio, control is off on both computers and the input queue is empty.

| Scenario | Expected result |
| --- | --- |
| `--portal` | Ordinary view-only stream. No input events. |
| `--portal --control --audio` | Synthetic video, input and Opus audio start after the simulated grant. Revoking control leaves video running. |
| `--portal --control --portal-view-only --audio` | An incomplete grant leaves control off. The viewer receives video and audio. The report shows `events=0`. |
| `--portal --control --portal-cancel --audio` | The viewer stops while the host is choosing a screen. Both clients exit the session without sending media or input. |

Expect `PASS approval, stop, clear` at the end of each run. The test checks that the last image, peer details, comparison code and both optional permissions are cleared.

### Two separate processes

```sh
cargo build --release --locked --features smoke
bin="${CARGO_TARGET_DIR:-target}/release/remora"
python3 tests/interop.py --host "$bin" --viewer "$bin"
```

Pass the paths of two smoke builds to `--host` and `--viewer`. You can use different executables. The script starts both on one computer, compares codes via standard input and output, then approves the synthetic session only if the codes match. It checks video, audio, input, permission revocation and shutdown on both sides. Add `--nvenc` to require hardware encoding on the host.

## Adaptive video on a limited link

The [Linux test setup](https://github.com/stepa1235/Remora/tree/main/tests/link-lab) runs two synthetic clients in Xvfb on a private TCP loopback network. It requires Bubblewrap, iproute2, Bash, GNU coreutils, Xvfb, Python 3.11 or newer and IPv6 loopback. Run as an ordinary user. The first command below tests the CPU encoder. The optional NVIDIA test requires a compatible GPU and driver.

```sh
cargo test --release --locked video::tests::software_lowers_and_restores_rate_in_one_gop -- --exact --nocapture
cargo test --release --locked video::tests::nvenc_lowers_and_restores_rate_in_one_gop -- --ignored --exact --nocapture
cargo build --release --locked --features smoke
binary=$(realpath -e "${CARGO_TARGET_DIR:-target}/release/remora")
tests/link-lab/run.sh "$binary" --small --rtt-ms 130
tests/link-lab/run.sh "$binary" --game --rtt-ms 50 --mbps 4
tests/link-lab/run.sh "$binary" --game --rtt-ms 50 --mbps 2 --recover
```

Compare the viewer’s FPS at the same resolution across repeated runs. Check `STATS` for actual resolution and bitrate, and `LINK` for the frame response in milliseconds, target bitrate in kb/s and limit on outstanding frames. With `--recover` the rate limit is removed after four seconds of video, keeping the added delay constant. Check that the target and picture size recover, both users can stop the session and no frames remain visible after shutdown. The simulation covers TCP on one computer. Verify QUIC, monitor latency and home network behavior separately.

## NVIDIA and performance measurements

```sh
cargo test --release --locked nvenc::tests::hardware_roundtrip -- --ignored --nocapture
cargo test --release --locked video::bench::nvenc_profiles -- --ignored --nocapture --test-threads=1
cargo run --release --locked --features smoke -- --smoke --game --nvenc --control --audio
cargo run --release --locked --features smoke -- --smoke --detail --nvenc --control --audio
```

The first test exercises the NVIDIA driver. The second measures RGB to H.264 encoding and H.264 to RGB decoding separately on a moving synthetic scene. It reports the median and 95th percentile, plus the number of frames that exceeded the time budget for the selected frame rate.

The last two commands run both clients locally and include transfer, encryption, decoding and updating the image in the UI. The viewer’s FPS counter measures video processing throughput. These tests do not measure display refresh rate or end-to-end delay to the physical screen. Test on two computers before drawing conclusions about network performance.

## Isolated Linux devices

### X11 capture and input

Use a dedicated Xvfb server with XTEST, RandR and XFixes. The test verifies the process at the other end of the X11 socket before it captures the virtual screen or sends input.

```sh
env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET XDG_SESSION_TYPE=x11 REMORA_TEST_XVFB=1 \
  xvfb-run -a -s "-screen 0 1920x1080x24" \
  cargo test --release --locked linux_capture::xvfb::capture_and_release -- --exact --ignored
```

### Wayland capture

On Arch Linux, install Bubblewrap, Sway, wtype and Python 3. The script runs Sway with one virtual output in a private namespace without access to physical input devices, the GPU or your desktop sockets. Keep the `binary` variable for the next test.

```sh
binary=$(cargo test --release --locked --no-run --message-format=json | \
  python3 -c 'import json,sys; print(next(m["executable"] for m in map(json.loads,sys.stdin) if m.get("executable") and m["target"]["name"] == "remora"))')
tests/wayland-headless.sh "$binary" linux_capture::wayland::headless_screencopy --ignored --exact
```

### ScreenCast and RemoteDesktop on a private D-Bus

On Linux, install `dbus-daemon` and run the portal tests without the `smoke` feature. The [test fixture](https://github.com/stepa1235/Remora/blob/main/tests/portal/fixture.rs) starts a private bus and provides a simulated portal. The real desktop portal is disabled in this test build.

```sh
cargo test --release --locked linux_capture::portal:: -- --test-threads=1
```

The regular tests should pass without a system dialog or physical input. The separate PipeWire integration test stays marked `ignored` here. Check the following behavior when changing the portal code.

- A combined session requests exactly the keyboard and pointer for one selected monitor. It passes no restore token. Absolute pointer events use the monitor’s logical dimensions even when captured pixels use a different resolution.
- Partial grants, missing device support and invalid or conflicting logical dimensions leave a valid screen stream view-only. A rejected request closes the session without opening another picker.
- When the host revokes control in Remora, held keys and buttons are released and video continues. Revoking the system permission or replacing the portal stops input, audio and the connection even if no new frame arrives. A stalled input call ends the grant without retrying.

### PipeWire video on a virtual monitor

This additional test runs PipeWire with a synthetic 320 × 180 source inside Bubblewrap. It requires a C compiler, pkg-config, PipeWire and SPA development headers, dbus-daemon, pw-dump, pw-link and Python 3. The script assumes Arch Linux library paths. Use the `binary` variable from the Wayland capture test in the same shell.

```sh
for format in '' --rgbx --bgra --rgba --still; do
    tests/pipewire-screen/run.sh $format "$binary" \
        linux_capture::pipewire::tests::isolated_video \
        linux_capture::portal::tests::isolated_portal_video \
        --exact --ignored --test-threads=1
done
```

The portal test checks the image dimensions and corner colors with and without control. With control enabled, the 320 × 180 image represents a 1920 × 1080 logical monitor. Moving to the lower-right corner should send coordinates `(1919, 1079)` for that monitor. When control ends, the held mouse button should be released and the next frame should still be available. After the portal revokes screen access, reading another frame must fail. These automated tests use a virtual display and simulated portal. Check real GNOME and KDE desktops separately.

### Full X11 session

This test runs two regular desktop clients on separate virtual displays in an isolated network. It requires Bubblewrap, Xvfb, libX11, libXtst, iproute2, util-linux, a C compiler and Python 3. It checks that codes match, video waits for both approvals, a copied link works, the picture changes, the host can revoke control and the listening port closes. Pass an absolute path to the executable.

```sh
cargo build --release --locked
bin=$(realpath -e "${CARGO_TARGET_DIR:-target}/release/remora")
tests/x11-session/run.sh "$bin"
```

### System audio

Install Python 3, Rust, PipeWire with its Pulse module, WirePlumber and the `pactl`, `pacat` and `parec` tools. The test starts a private audio server with a single virtual stereo output and its monitor.

```sh
python3 tests/pipewire-loopback.py
```

## Manual checks on GNOME and KDE

Use a test desktop with permission from both people. Run these checks on GNOME and KDE separately and record the desktop and portal versions.

1. Use Remora 0.8 or later on both computers. Leave control off, approve on both computers and select one monitor. Confirm that the viewer can watch without sending input.
2. Start a fresh session with control enabled. To check audio too, share a test tone from an isolated output. Check that the picker waits for both approvals. Allow the monitor, keyboard and pointer in the system dialog. On the viewer, click the image and test pointer positions near the corners, scrolling, typing and focus loss. Repeat with display scaling if available.
3. Use **Revoke control** in Remora. Video should continue and further input should have no effect. Revoke the system sharing permission and check that both clients end the session, including audio.
4. Reconnect and verify that neither optional permission carries over. Cancel the picker and check that it closes without a second prompt. If the desktop lets you grant only one input device while still sharing the screen, check for **Control unavailable. View only.**
5. With a 0.6 or 0.7 viewer, leave control off and verify view-only sharing. A separate attempt with portal control requested should stop before the picker opens. Both computers need version 0.8 or later for portal control.

## Checklist for two computers

1. Build normal clients with `cargo build --release --locked`. Start on a trusted local network. Use a test desktop with no passwords or personal data visible.
2. Test Linux and Windows in both directions. Repeat with two Windows computers and two Linux computers. For each pair, try declining a request and accepting a view-only session. Test audio and control permissions separately.
3. Check keyboard and mouse input. Switch away from the viewer while holding a key or button and verify that it is released. Revoke control during the session. Reconnect and confirm that both optional permissions are off again.
4. Use moving content at the selected display refresh rate. Record the resolution, actual codec, FPS, video bitrate, CPU and GPU load, and any audio delay. Repeat with **Prefer NVIDIA NVENC when available** turned off.
5. On separate networks, request a fresh ID. Record the protocol shown during code comparison (`QUIC` or `TCP`). Check both approvals and try declining before granting access. Swap roles and repeat.

If the connection fails, leave the firewall enabled. Include the app versions, operating systems, which computer was sharing and the error message in your report. Remove IP addresses, IDs, invitation links and session codes before sharing the report.
