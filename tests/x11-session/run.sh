#!/usr/bin/env bash
# End-to-end test of the normal desktop executable. The virtual desktops,
# clipboard, app state and loopback addresses disappear with the sandbox.
set -euo pipefail
umask 077
ulimit -c 0

if [[ $0 != /fixture/run.sh ]]; then
    if [[ $# != 1 || $1 != /* ]]; then
        echo "Usage: $0 /absolute/path/to/remora" >&2
        exit 2
    fi
    here=$(dirname "$(realpath -e "$0")")
    binary=$(realpath -e "$1")
    xvfb=${REMORA_XVFB:-$(command -v Xvfb || true)}
    [[ -f $binary && -x $binary ]] || { echo "Missing desktop executable" >&2; exit 2; }
    if [[ $xvfb != /* || ! -f $xvfb || ! -x $xvfb ]]; then
        echo "Install Xvfb or set REMORA_XVFB=/absolute/path/to/Xvfb" >&2
        exit 2
    fi

    report=$(mktemp -d "${TMPDIR:-/tmp}/remora-x11-session.XXXXXXXX")
    echo "Session test report $report/report.txt"
    # No writable host mounts. Only the test runner's progress goes into
    # the report. Never forward the clients' output or record their screens.
    env -i PATH=/usr/bin:/bin LANG=C.UTF-8 LC_ALL=C.UTF-8 /usr/bin/timeout 90s \
        /usr/bin/bwrap --unshare-all --die-with-parent --new-session --cap-drop ALL \
        --setenv OUTER_NET "$(readlink /proc/self/ns/net)" \
        --setenv OUTER_MNT "$(readlink /proc/self/ns/mnt)" \
        --setenv OUTER_PID "$(readlink /proc/self/ns/pid)" \
        --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
        --dir /etc --ro-bind /etc/fonts /etc/fonts --dir /var --dev /dev --proc /proc --tmpfs /tmp \
        --dir /home --dir /run --dir /opt --ro-bind "$here" /fixture \
        --ro-bind "$xvfb" /opt/Xvfb --ro-bind "$binary" /opt/remora --chdir /tmp -- \
        /usr/bin/unshare --user --map-current-user --net --keep-caps /bin/bash /fixture/run.sh \
        </dev/null | tee "$report/report.txt"
    exit 0
fi

# The inner user/network namespace lets this test configure its own lo.
# Require a fresh network with no addresses before making any change.
[[ -n ${OUTER_NET-} && -n ${OUTER_MNT-} && -n ${OUTER_PID-} ]]
[[ $(readlink /proc/self/ns/net) != "$OUTER_NET" ]]
[[ $(readlink /proc/self/ns/mnt) != "$OUTER_MNT" ]]
[[ $(readlink /proc/self/ns/pid) != "$OUTER_PID" ]]
[[ -z ${DISPLAY-}${WAYLAND_DISPLAY-}${XAUTHORITY-}${DBUS_SESSION_BUS_ADDRESS-} ]]
[[ ! -e /run/user && ! -e /tmp/.X11-unix && ! -e /run/dbus && ! -e /dev/dri ]]
[[ ! -e /dev/nvidia0 && ! -e /dev/snd && ! -e /dev/input ]]
[[ $(ip -o link | awk -F': ' '{print $2}') == lo && -z $(ip -o address) ]]

ip link set lo up
# The normal client omits 127.0.0.1 and ::1 from shareable links.
# Use a documentation address on lo only, with no external routes.
ip address add 192.0.2.1/32 dev lo
[[ -z $(ip -o route show table main) && -z $(ip -6 -o route show table main) ]]
printf 'test:x:%d:%d:Test:/home/test:/bin/bash\n' "$(id -u)" "$(id -g)" > /etc/passwd
printf 'test:x:%d:\n' "$(id -g)" > /etc/group
printf '127.0.0.1 localhost\n::1 localhost\n' > /etc/hosts
mkdir -p /home/test /var/lib/xkb /tmp/.X11-unix
chmod 1777 /tmp/.X11-unix
export HOME=/home/test TMPDIR=/tmp LIBGL_ALWAYS_SOFTWARE=1
exec setpriv --no-new-privs --bounding-set=-all --inh-caps=-all --ambient-caps=-all -- bash -ec '
    grep -q "^CapEff:[[:space:]]*0000000000000000$" /proc/self/status
    cc -std=gnu11 -Wall -Wextra -Werror -fPIC -shared -O2 /fixture/display.c -o /tmp/display.so -lX11 -lXtst
    exec python3 -I -B -u /fixture/runner.py
'
