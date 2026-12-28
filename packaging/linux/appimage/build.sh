#!/usr/bin/env bash
# Package one previously built x86_64 Linux client. No root, FUSE or GUI needed.
set -euo pipefail
export LC_ALL=C
umask 022
if [[ $# != 2 ]]; then
    echo "Usage: $0 PATH_TO_REMORA OUTPUT_DIRECTORY" >&2
    exit 2
fi
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
root=$(cd "$here/../../.." && pwd -P)
binary=$(realpath -e -- "$1")
version=$(awk -F '"' '/^version *=/ {print $2; exit}' "$root/Cargo.toml")
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+([+-][A-Za-z0-9.-]+)?$ ]] || exit 2
header=$(readelf -h "$binary")
if [[ ! -x $binary || $header != *ELF64* || $header != *X86-64* ||
      ! $header =~ Type:[[:space:]]+(DYN|EXEC) ]]; then
    echo "Expected an executable x86_64 Linux ELF." >&2
    exit 2
fi

mkdir -p -- "$2"
out=$(realpath -e -- "$2")
name="Remora-$version-x86_64.AppImage"
if [[ $binary -ef $out/$name ]]; then
    echo "The output path must differ from the input executable." >&2
    exit 2
fi
tmp=$(mktemp -d "$out/.remora-appimage.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT

# AppImage/type2-runtime fedfad51acc2860b2916a1eef32ba4a500ff31ef.
# Pin both the official asset and its license. Never trust a rolling tag.
if [[ -n ${APPIMAGE_RUNTIME:-} ]]; then
    install -m644 -- "$APPIMAGE_RUNTIME" "$tmp/runtime"
    install -m644 -- "${APPIMAGE_RUNTIME_LICENSE:-$(dirname -- "$APPIMAGE_RUNTIME")/runtime-LICENSE}" "$tmp/runtime-LICENSE"
else
    curl -q --proto '=https' -fsSL --retry 2 -H 'Accept: application/octet-stream' \
        https://api.github.com/repos/AppImage/type2-runtime/releases/assets/657374641 \
        -o "$tmp/runtime"
    curl -q --proto '=https' -fsSL --retry 2 \
        https://raw.githubusercontent.com/AppImage/type2-runtime/fedfad51acc2860b2916a1eef32ba4a500ff31ef/LICENSE \
        -o "$tmp/runtime-LICENSE"
fi
(
    cd "$tmp"
    sha256sum --check <<'HASHES'
617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46  runtime
aa154fc9070614bbe7921f89db11efd1dba7a1f3a41685958110e2230f9c0ca1  runtime-LICENSE
HASHES
)

app="$tmp/AppDir"
icons=usr/share/icons/hicolor
install -Dm755 "$binary" "$app/usr/bin/remora"
install -Dm644 "$here/remora.desktop" "$app/usr/share/applications/remora.desktop"
install -Dm644 "$root/assets/remora.svg" "$app/$icons/scalable/apps/remora.svg"
install -Dm644 "$root/LICENSE" "$app/usr/share/licenses/remora/LICENSE"
install -Dm644 "$tmp/runtime-LICENSE" "$app/usr/share/licenses/remora/runtime-LICENSE"
install -Dm644 "$root/README.md" "$app/usr/share/doc/remora/README.md"
mkdir -p "$app/$icons/256x256/apps"
rsvg-convert -w 256 -h 256 -o "$app/$icons/256x256/apps/remora.png" "$root/assets/remora.svg"
ln -s usr/bin/remora "$app/AppRun"
ln -s usr/share/applications/remora.desktop "$app/remora.desktop"
ln -s "$icons/scalable/apps/remora.svg" "$app/remora.svg"
ln -s "$icons/256x256/apps/remora.png" "$app/remora.png"
ln -s remora.png "$app/.DirIcon"

SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-0}" mksquashfs "$app" "$tmp/payload" \
    -noappend -all-root -no-xattrs -no-progress -quiet -comp zstd -b 1M
cat "$tmp/runtime" "$tmp/payload" > "$tmp/$name"

# Read the embedded SquashFS directly. Never execute the supplied client.
offset=$(stat -c %s "$tmp/runtime")
check="$tmp/extracted"
unsquashfs -quiet -no-progress -no-xattrs -offset "$offset" -dest "$check" "$tmp/$name"
desktop-file-validate "$check/remora.desktop"
cmp "$here/remora.desktop" "$check/remora.desktop"
cmp "$root/assets/remora.svg" "$check/remora.svg"
cmp "$app/remora.png" "$check/.DirIcon"
cmp "$tmp/runtime-LICENSE" "$check/usr/share/licenses/remora/runtime-LICENSE"
[[ -s $check/.DirIcon && -x $check/AppRun && $check/AppRun -ef $check/usr/bin/remora ]]
sha=$(sha256sum < "$binary" | cut -d' ' -f1)
(cd "$check" && printf '%s  AppRun\n' "$sha" | sha256sum --check)
printf 'Remora SHA-256  %s\n' "$sha"
chmod 755 "$tmp/$name"
mv -fT -- "$tmp/$name" "$out/$name"
sha256sum "$out/$name"
