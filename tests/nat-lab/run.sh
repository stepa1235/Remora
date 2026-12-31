#!/usr/bin/env bash
# Synthetic point-to-point tests. No host network, writable mounts or GUI.
set -euo pipefail
umask 077
ulimit -c 0
ulimit -t 25
ulimit -n 128
ulimit -f 2048

here=$(dirname -- "$(realpath -e -- "$0")")
bind=()
loss=${REMORA_NAT_LOSS:-0}
[[ $loss == 0 || $loss == 1 ]] || { echo "REMORA_NAT_LOSS must be 0 or 1" >&2; exit 2; }
if [[ $# == 1 && $1 == --self-test ]]; then
    name=--self-test
    loss=0
elif [[ $# == 2 && $1 == /* && $2 =~ ^[[:alnum:]_]+(::[[:alnum:]_]+)*$ ]]; then
    exe=$(realpath -e -- "$1")
    [[ -f $exe && -x $exe ]] || exit 2
    bind=(--ro-bind "$exe" /test-bin)
    name=$2
else
    echo "Usage: $0 --self-test | /absolute/path/to/rust-test-binary module::tests::name" >&2
    exit 2
fi
# TUN must already be registered. No attempts to load kernel modules.
if [[ $EUID == 0 || ! -c /dev/net/tun || $(stat -c '%t:%T' /dev/net/tun) != a:c8 ]] ||
   ! grep -Eq '^ *200 +tun$' /proc/misc; then
    echo 'Requires an unprivileged user and an already active Linux TUN driver' >&2
    exit 1
fi
exec env -i PATH=/usr/bin:/bin LANG=C.UTF-8 LC_ALL=C.UTF-8 /usr/bin/timeout -k 2s 32s \
    /usr/bin/bwrap --unshare-all --die-with-parent --new-session --cap-drop ALL \
    --setenv OUTER_NET "$(readlink /proc/self/ns/net)" \
    --setenv OUTER_MNT "$(readlink /proc/self/ns/mnt)" \
    --setenv OUTER_PID "$(readlink /proc/self/ns/pid)" \
    --setenv OUTER_USER "$(readlink /proc/self/ns/user)" \
    --setenv REMORA_NAT_LOSS "$loss" \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --dir /etc --dir /var --dev /dev --dir /dev/net --dev-bind /dev/net/tun /dev/net/tun \
    --proc /proc --tmpfs /tmp --dir /home --dir /run --dir /opt \
    --ro-bind "$here" /lab "${bind[@]}" --chdir /tmp -- \
    /usr/bin/unshare --user --map-current-user --net --keep-caps \
    /usr/bin/python3 -I -B -u /lab/setup.py "$name" </dev/null
