#!/usr/bin/env bash
set -euo pipefail
umask 077
here=$(dirname "$(realpath -e "$0")")
if [[ $0 != /fixture/run.sh ]]; then
    format=BGRx
    case ${1-} in
        --rgbx) format=RGBx; shift ;;
        --bgra) format=BGRA; shift ;;
        --rgba) format=RGBA; shift ;;
    esac
    still=0
    if [[ ${1-} == --still ]]; then still=1; shift; fi
    [[ $# -ge 1 ]] || { echo "Usage: $0 [--rgbx | --bgra | --rgba] (--self-test | [--still] TEST_BINARY [ARGS...])" >&2; exit 2; }
    bind=()
    if [[ $1 == --self-test ]]; then
        [[ $# == 1 && $still == 0 ]] || exit 2
    else
        exe=$(realpath -e "$1")
        [[ -x $exe && -f $exe ]]
        bind=(--ro-bind "$exe" /test-bin)
        shift
        set -- /test-bin "$@"
    fi
    exec env -i PATH=/usr/bin:/bin LANG=C.UTF-8 LC_ALL=C.UTF-8 /usr/bin/timeout 45s \
      /usr/bin/bwrap --unshare-all --die-with-parent --new-session --cap-drop ALL \
      --setenv REMORA_TEST_PW_FORMAT "$format" --setenv REMORA_TEST_PW_STILL "$still" \
      --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
      --dir /etc --dev /dev --proc /proc --tmpfs /tmp --dir /run --dir /home --dir /var \
      --ro-bind "$here" /fixture "${bind[@]}" --chdir /tmp -- /bin/bash /fixture/run.sh "$@"
fi
[[ ! -e /dev/dri && ! -e /dev/input && ! -e /dev/snd && ! -e /run/user && ! -e /tmp/.X11-unix ]]
[[ -z ${DISPLAY-}${WAYLAND_DISPLAY-}${DBUS_SESSION_BUS_ADDRESS-} ]]
export HOME=/home/test XDG_RUNTIME_DIR=/run/remora-test
export PIPEWIRE_RUNTIME_DIR="$XDG_RUNTIME_DIR" PIPEWIRE_REMOTE=pipewire-remora
export REMORA_TEST_PW_SOCKET="$XDG_RUNTIME_DIR/$PIPEWIRE_REMOTE"
mkdir -m700 "$HOME" "$XDG_RUNTIME_DIR"
printf 'test:x:%d:%d:Test:/home/test:/bin/bash\n' "$(id -u)" "$(id -g)" > /etc/passwd
cc -std=gnu11 -Wall -Wextra -O2 /fixture/fixture.c -o /tmp/video $(pkg-config --cflags --libs libpipewire-0.3)
exec python3 -u /fixture/runner.py "$@"
