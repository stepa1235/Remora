#!/usr/bin/env bash
# One private dual-stack loopback, two smoke clients and a virtual display.
set -euo pipefail
umask 077
ulimit -c 0
if [[ $0 != /lab/run.sh ]]; then
    if [[ $EUID == 0 || $# == 0 || $1 != /* ]]; then
        echo "Run without root: $0 /absolute/path/to/smoke [--rtt-ms 50] [--mbps 4] [--recover] [--game | --detail | --small]" >&2
        exit 2
    fi
    here=$(dirname "$(realpath -e "$0")")
    binary=$(realpath -e "$1")
    shift
    xvfb=${REMORA_XVFB:-$(command -v Xvfb || true)}
    [[ -f $binary && -x $binary ]] || { echo "Missing smoke binary" >&2; exit 2; }
    if [[ $xvfb != /* || ! -f $xvfb || ! -x $xvfb ]]; then
        echo "Install Xvfb or set REMORA_XVFB=/absolute/path/to/Xvfb" >&2
        exit 2
    fi
    exec env -i PATH=/usr/bin:/bin LANG=C.UTF-8 LC_ALL=C.UTF-8 /usr/bin/timeout -k 2s 40s \
        /usr/bin/bwrap --unshare-all --die-with-parent --new-session --cap-drop ALL \
        --setenv OUTER_NET "$(readlink /proc/self/ns/net)" \
        --setenv OUTER_MNT "$(readlink /proc/self/ns/mnt)" \
        --setenv OUTER_PID "$(readlink /proc/self/ns/pid)" \
        --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
        --dir /etc --ro-bind /etc/fonts /etc/fonts --dir /var --dev /dev --proc /proc --tmpfs /tmp \
        --dir /home --dir /run --dir /opt --ro-bind "$here" /lab \
        --ro-bind "$xvfb" /opt/Xvfb --ro-bind "$binary" /opt/remora --chdir /tmp -- \
        /bin/bash /lab/run.sh "$@" </dev/null
fi

[[ $EUID != 0 && -n ${OUTER_NET-} && -n ${OUTER_MNT-} && -n ${OUTER_PID-} ]]
[[ $(readlink /proc/self/ns/net) != "$OUTER_NET" ]]
[[ $(readlink /proc/self/ns/mnt) != "$OUTER_MNT" ]]
[[ $(readlink /proc/self/ns/pid) != "$OUTER_PID" ]]
[[ -z ${DISPLAY-}${WAYLAND_DISPLAY-}${XAUTHORITY-}${DBUS_SESSION_BUS_ADDRESS-} ]]
[[ ! -e /run/user && ! -e /tmp/.X11-unix && ! -e /run/dbus && ! -e /dev/dri ]]
[[ ! -e /dev/nvidia0 && ! -e /dev/snd && ! -e /dev/input ]]
grep -q '^CapEff:[[:space:]]*0000000000000000$' /proc/self/status
[[ $(ip -o link | awk -F': ' '{print $2}') == lo ]]
ip -4 -o addr show dev lo | grep -qw 127.0.0.1
ip -6 -o addr show dev lo | grep -qw ::1
[[ -z $(ip -o route show default) && -z $(ip -6 -o route show default) ]]

printf 'test:x:%d:%d:Test:/home/test:/bin/bash\n' "$(id -u)" "$(id -g)" > /etc/passwd
printf 'test:x:%d:\n' "$(id -g)" > /etc/group
printf '127.0.0.1 localhost\n::1 localhost\n' > /etc/hosts
mkdir -p /home/test /var/lib/xkb /tmp/.X11-unix /run/test
chmod 1777 /tmp/.X11-unix
export HOME=/home/test XDG_RUNTIME_DIR=/run/test XDG_SESSION_TYPE=x11
export SLINT_BACKEND=winit-software LIBGL_ALWAYS_SOFTWARE=1
/opt/Xvfb -displayfd 1 -screen 0 1920x1080x24 -nolisten tcp -extension GLX >/tmp/display &
xpid=$!
trap 'kill "$xpid" 2>/dev/null || true; wait "$xpid" 2>/dev/null || true' EXIT
for n in {1..100}; do
    kill -0 "$xpid"
    if [[ -s /tmp/display ]]; then break; fi
    sleep .05
done
read -r display </tmp/display
[[ $display =~ ^[0-9]+$ && -S /tmp/.X11-unix/X$display ]]
export DISPLAY=:$display
/usr/bin/python3 -I -B -u /lab/link.py "$@"
