# Remora

[Русский](README.md) · [Testing guide](TESTING.en.md) · [Source code](https://github.com/stepa1235/Remora)

Remora is an open-source app for sharing and controlling a desktop on Windows and Linux. It uses your system language by default. You can switch between English and Russian in **Settings**. You can connect without an account.

**0.8.0 preview.** If you use GNOME or KDE with Wayland, you can now grant the viewer mouse and keyboard access through the system portal. Both computers need Remora 0.8 or later for this feature. [See the permission steps](#sharing-through-the-wayland-portal).

To connect across networks, choose **Get an ID** on the computer sharing its screen. Versions 0.6.0 through 0.8.0 can connect directly over QUIC. If UDP is unavailable, the clients try direct TCP. Both people must compare a code and approve each session.

## Install Remora

| Platform | Options |
| --- | --- |
| Windows x64 | Run the MSI to install Remora for your user account, or extract the ZIP and open `Remora.exe`. |
| Linux x86_64 | Install the DEB or RPM, or make the AppImage executable and run it. If you downloaded the tar.gz archive, extract it and run `./remora`. Run `./install-linux.sh` to add Remora to your applications menu. |
| Arch Linux | Install the `.pkg.tar.zst` package with `pacman -U`, or build it from the [PKGBUILD](https://github.com/stepa1235/Remora/blob/main/packaging/arch/PKGBUILD). |

[GitHub Actions](https://github.com/stepa1235/Remora/actions/workflows/desktop.yml) keeps preview builds for 14 days. The builds are unsigned. Check for damaged files using the `SHA256SUMS` from the same download. See the [packaging instructions in Russian](https://github.com/stepa1235/Remora/blob/main/packaging/README.md) to build the packages yourself.

Under **Updates**, you can check [GitHub Releases](https://github.com/stepa1235/Remora/releases) for new stable versions. Daily checks are on by default. Remora checks the age of the last successful result at startup and while idle. It reuses that result for 24 hours. Select **Check now** to check immediately, even if you have turned off automatic checks. The request to GitHub excludes the other computer’s address, session code and app settings. You decide when to download and install updates.

## Start a session

The **host** shares a screen. The **viewer** connects to it. On the host, open **Connect** and choose one of the options under **Share your screen**. Send the ID, link or address privately to someone you trust. On the viewer, paste it into the field at the top of **Connect** and select **Connect**.

| Host action | What to send | When to use it |
| --- | --- | --- |
| **Get an ID** | A one-time ID such as `RM-7K2X-9F4A` | Two networks with IPv4 and a direct route over UDP or TCP. |
| **Create a link** | One `remora://join/…` link. It contains the host’s address and a one-time key. Paste it into Remora. | The viewer can reach the host’s IP address directly. |
| **Listen by IP** | A numeric IPv4 or IPv6 address without a port | A direct route is available, for example on the same home network. |

Remora listens for up to two minutes and stops accepting new requests when a session begins. All links from the same window expire together after the first request. The first successful lookup uses up an ID, even if the two computers then fail to connect. Get a fresh ID to try again.

For **ID connections**, each computer opens a temporary UDP port. If both networks allow direct traffic, Remora connects over QUIC. The code comparison screen shows the protocol in use, either `QUIC` or `TCP`. Remora can retry over TCP only before the code appears. If either person declines, the session ends.

TCP requires a direct route to port 48952 on the host. IP addresses, links and connections to version 0.5.0 use TCP only. Some routers assign a different external port for each destination. Some networks block incoming traffic. Connections can fail in either case. Remora leaves the router settings untouched and never relays a session through the server. On a shared local network, an IP address or link is usually simpler.

## Approve, control and stop sharing

1. **Compare all three groups of the code** over a voice call with someone you know. Select **Decline** if the codes differ or you don’t recognize the other person. You have one minute to approve. Remora waits for both approvals before it opens any capture or input devices.
2. Every session starts with both optional permissions off. Before approving, the host can separately select **Allow mouse and keyboard for this session** and **Share system audio**. When the codes match, the host selects **Codes match • Share** and the viewer selects **Codes match**. If the system asks, choose a monitor to share.
3. If the host allowed control, click the image in the viewer to start sending input. Switching to another window releases held keys and mouse buttons. Click the image again to resume control.
4. Press **F8** to show or hide the viewer toolbar. Under **Settings → Session toolbar**, choose **Auto-hide**, **Floating** or **Show with F8**. Drag the top row to move the floating toolbar. The host can select **Revoke control** or **Stop audio** while video continues. To grant either permission again, start a new session.
5. Select **Stop** or close the window to end the session. If a system tray is available, closing the window leaves the app in the tray. **Launch at login** is off by default. Starting Remora alone does not open a listening port.

## What the server sees

IP addresses and links connect the computers directly without contacting the ID service. For an ID, Remora checks the official service over HTTPS on port 48954. If the primary check takes more than 400 ms or fails sooner, the client asks `lumigrid.ru` for another address of the same server and checks that address too. If the alternate address responds first, Remora caches it in memory for up to five minutes and tries it first next time.

These availability checks contain no ID or key. Only the first working route handles the ID request. Remora never repeats a lookup on the other route if the reply is lost. In that case, ask the host for a new ID.

The service keeps the host’s public IPv4 address, a one-time connection key and a value for verifying cancellation requests in memory. When UDP is available, it also stores the public port and the session’s public certificate. UDP probes to port 48954 contain no ID or secret. The service accepts only the address and port it observes on the incoming probe. Each port verification is valid once for up to 15 seconds.

On the first successful lookup, the service sends the host’s connection details to the viewer and deletes the record containing the key. For QUIC, it keeps the viewer’s address and port for up to 20 seconds so the host can retrieve them. Cancelling sends a request to revoke the ID. If the connection drops, an unused ID expires two minutes after issue. The service temporarily tracks client IP addresses to limit requests. See the [ID service](https://github.com/stepa1235/Remora/blob/main/server/main.go) and [UDP verification](https://github.com/stepa1235/Remora/blob/main/server/direct.go) source code.

Screen data, audio and input travel directly between the two computers. IP connections use Noise XX. Links and IDs use Noise XXpsk2. QUIC also verifies a one-time TLS certificate. Both people must compare the code and approve the session for every connection method. A copied link may remain in your clipboard history.

Remora has yet to undergo an independent security audit. This preview has no accounts or settings sync.

## Video, audio and input

Choose a **Sharing profile** on the host. Remora preserves the source aspect ratio and never enlarges the desktop before encoding. The actual frame rate depends on capture speed, both computers and the network. The toolbar shows the codec, resolution, processed frames per second and measured video bitrate.

| Profile | Maximum resolution | Maximum FPS | Target H.264 bitrate |
| --- | --- | ---: | ---: |
| Balanced | 1920 × 1080 | 60 | 10 Mb/s |
| Games | 1920 × 1080 | 144 | 24 Mb/s |
| Detail | 2560 × 1440 | 60 | 18 Mb/s |
| Economy | 1280 × 720 | 30 | 3 Mb/s |

The host adjusts how many frames it sends before waiting for a reply. If delivery slows, it reduces the target bitrate. If bandwidth stays low or frames take too long to arrive, it can also reduce the resolution to 720p or 360p. Quality recovers gradually when the link improves. Only the computer sharing its screen needs version 0.7.0 or later for these adjustments.

**Frame response** on the host shows the mean time from starting to send a frame to receiving the viewer’s acknowledgment. This includes transmission, decoding, updating the frame in the viewer app and the return trip. It excludes capture, encoding and monitor latency. **Frames in flight** shows the current limit on unacknowledged frames. **H.264 target** is the encoder’s target bitrate. A still desktop can use far less bandwidth.

- With a compatible NVIDIA driver, the host can use NVENC. If disabled or unavailable, Remora tries OpenH264 on the CPU at up to 60 FPS. JPEG is the fallback at up to 15 FPS. AMD and Intel systems currently use CPU encoding. H.264 decoding runs on the CPU.
- Audio uses stereo Opus at 48 kHz and 96 kb/s. Sharing sends all system audio from the default output. Remora does not request microphone access. The viewer can mute local playback.
- Mouse input uses absolute coordinates. Games that require relative mouse movement are currently unsupported.

## Platform support

| Platform | Screen capture and control | System audio |
| --- | --- | --- |
| Windows x64 | Primary monitor via DXGI Desktop Duplication with GDI fallback. Protected screens and privilege elevation are unsupported. | WASAPI loopback |
| Wayland on Hyprland or Sway | One unrotated monitor via wlr-screencopy. Control requires virtual keyboard and pointer support. | PulseAudio or PipeWire with PulseAudio compatibility |
| Wayland on GNOME or KDE | One monitor via the ScreenCast portal and PipeWire. Optional control requires the RemoteDesktop portal and Remora 0.8 or later on both computers. | Same as Hyprland |
| Linux X11 | One monitor with RandR 1.5 and XFixes. Control requires XTEST. | Same as Hyprland |

On Hyprland, Remora defaults to Slint’s software renderer to keep the interface responsive on hidden workspaces.

### Sharing through the Wayland portal

On GNOME, KDE and other Wayland desktops that use the system picker, the host needs a working ScreenCast portal and PipeWire support for frames in system memory. The picker opens only after both people approve in Remora. Choose one monitor within a minute.

1. For **viewing only**, leave **Allow mouse and keyboard for this session** off. Use this option with a viewer running Remora 0.6 or 0.7. A control request to an older viewer ends the attempt before the system picker opens.
2. For **control**, enable that option before approving in Remora. Allow both the pointer and keyboard in the system dialog. Remora requests these permissions for this session only. It never restores a previous grant.
3. Check the host’s status. **Peer has control** means input is enabled. **Control unavailable. View only.** means the viewer can watch but cannot send input. This can happen when the portal supports only screen sharing, grants only one input device or omits reliable coordinates for the selected monitor.

Selecting **Revoke control** in Remora keeps the video running. Cancelling the system dialog or revoking the system sharing permission ends the entire session, including audio. A declined request does not open a second picker.

The automated checks use a simulated portal. Behavior on individual GNOME and KDE versions still needs testing on those desktops.

## Build from source

Run the commands from the repository root. Use a current stable Rust toolchain with Cargo, CMake, Perl and a C++ compiler. NASM is recommended for OpenH264 optimizations. You can build the client without FFmpeg or a separate server.

### Linux

On Arch Linux, install `base-devel`, `cmake`, `nasm`, `pkgconf`, `libpipewire`, `libxkbcommon` and the graphics libraries for your desktop. On Debian or Ubuntu, install the `libpipewire-0.3-dev` and `libspa-0.2-dev` development headers. Tests require `dbus-daemon`. For audio, install the PulseAudio tools `parec` and `pacat`.

```sh
cargo test --locked
./install-linux.sh
```

The installer builds an optimized client, installs it in `~/.local/bin/remora` and adds an icon and launcher to your applications menu. Preferences live in `$XDG_CONFIG_HOME/remora/preferences.json`, or `~/.config/remora/preferences.json` by default.

### Windows

For MSVC, install Visual Studio Build Tools with the C++ components and Windows SDK. Run these commands in a developer terminal.

```powershell
cargo test --locked
cargo build --release --locked
```

With the default Cargo output directory, the executable is `target\release\remora.exe`. Check the session settings before first use. Remote access permissions never carry over to a new session.

## Test and contribute

The [testing guide](TESTING.en.md) covers synthetic sessions, performance measurements and checks on two computers. Builds with the `smoke` feature use synthetic video, audio and input on the loopback interface. For everyday use, build without this feature.

Remora is licensed under [GPL-3.0-only](LICENSE).
