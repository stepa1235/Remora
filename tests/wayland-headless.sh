#!/usr/bin/env bash
set -euo pipefail
umask 077
if [[ $0 != /wl-test ]]; then
    # Mount only the test executable and read-only system libraries.
    exe=$(realpath -e "$1")
    shift
    [[ -f $exe && -x $exe ]]
    tools=$(realpath -e "${REMORA_WLR_PREFIX:-/usr}")
    exec env -i PATH=/usr/bin:/bin LANG=C.UTF-8 LC_ALL=C.UTF-8 /usr/bin/timeout 100s \
      /usr/bin/bwrap --unshare-all --die-with-parent --new-session --cap-drop ALL \
      --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
      --ro-bind /etc/fonts /etc/fonts --dir /etc --dev /dev --proc /proc --tmpfs /tmp \
      --dir /run --dir /home --dir /var --ro-bind "$tools" /tools \
      --ro-bind "$(realpath "$0")" /wl-test --ro-bind "$exe" /test-bin \
      --chdir /tmp -- /bin/bash /wl-test "$@"
fi
export PATH=/tools/bin:/usr/bin:/bin LD_LIBRARY_PATH=/tools/lib
export HOME=/home/test XDG_RUNTIME_DIR=/run/remora-test XDG_SESSION_TYPE=wayland
export XDG_CONFIG_HOME=$HOME/config XDG_CACHE_HOME=$HOME/cache XDG_DATA_HOME=$HOME/data
export WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_HEADLESS_OUTPUTS=1
export WLR_RENDERER_ALLOW_SOFTWARE=1 WLR_NO_HARDWARE_CURSORS=1 SLINT_BACKEND=winit-software
mkdir -p -m700 "$HOME" "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME"
[[ ! -e /dev/dri && ! -e /dev/input && ! -e /dev/snd && ! -e /tmp/.X11-unix && ! -e /run/user ]]
[[ -z ${WAYLAND_DISPLAY-}${DISPLAY-}${WAYLAND_SOCKET-}${DBUS_SESSION_BUS_ADDRESS-} ]]
printf 'test:x:%d:%d:Test:/home/test:/bin/bash\n' "$(id -u)" "$(id -g)" > /etc/passwd
cat >/tmp/config <<'CONF'
xwayland disable
output HEADLESS-1 mode 1280x720
seat * hide_cursor 100
CONF
sway -c /tmp/config -d >/tmp/sway.log 2>&1 &
sway_pid=$!
trap 'kill "$sway_pid" 2>/dev/null || true; wait "$sway_pid" 2>/dev/null || true' EXIT
for n in {1..120}; do
  kill -0 "$sway_pid" 2>/dev/null || { tail -50 /tmp/sway.log; exit 1; }
  for f in "$XDG_RUNTIME_DIR"/wayland-*; do if [[ -S $f ]]; then export WAYLAND_DISPLAY=${f##*/}; fi; done
  for f in "$XDG_RUNTIME_DIR"/sway-ipc.*.sock; do if [[ -S $f ]]; then export SWAYSOCK=$f; fi; done
  if [[ -n ${WAYLAND_DISPLAY-} && -n ${SWAYSOCK-} ]] && swaymsg -r -t get_outputs >/tmp/outputs.json 2>/dev/null; then break; fi
  sleep .05
done
[[ -s /tmp/outputs.json ]] || { tail -60 /tmp/sway.log; exit 1; }
export REMORA_TEST_SWAY_PID=$sway_pid
/usr/bin/python3 - <<'PY'
import os, json, socket, struct
from pathlib import Path
rt = Path(os.environ["XDG_RUNTIME_DIR"])
assert rt == Path("/run/remora-test") and rt.stat().st_mode & 0o777 == 0o700
path = rt/os.environ["WAYLAND_DISPLAY"]
assert path.parent == rt and path.is_socket()
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(str(path))
pid, uid, gid = struct.unpack("3i", s.getsockopt(socket.SOL_SOCKET,socket.SO_PEERCRED,12))
assert pid == int(os.environ["REMORA_TEST_SWAY_PID"]) and uid == os.getuid()
assert Path(f"/proc/{pid}/exe").resolve() == Path("/tools/bin/sway")
out, = json.loads(Path("/tmp/outputs.json").read_text())
assert out["name"] == "HEADLESS-1" and out["active"]
assert out["rect"]["width"] == 1280 and out["rect"]["height"] == 720
print(f"Verified Sway pid={pid} socket={path} virtual {out['name']} 1280x720")
for l in Path("/tmp/sway.log").read_text().splitlines():
    if "pixman" in l.lower() or "headless backend" in l.lower(): print(l)
PY
unset SWAYSOCK
# A headless seat has no physical keymap. Supply a virtual keyboard that
# waits without sending any keystrokes, only inside this private compositor.
wtype -s 15000 &
keyboard_pid=$!
sleep .25
kill -0 "$keyboard_pid"
/test-bin "$@"
