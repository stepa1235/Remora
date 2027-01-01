#!/usr/bin/env python3
"""Build portable Remora archives from prebuilt x86-64 clients with Python 3.11+."""

import argparse
import gzip
from pathlib import Path
import re
import tarfile
from tempfile import TemporaryDirectory
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parents[1]
DOCS = ("README.md", "README.en.md", "TESTING.md", "TESTING.en.md", "LICENSE")


def check_binary(path, platform):
    with path.open("rb") as stream:
        header = stream.read(64)
        if platform == "windows":
            stream.seek(int.from_bytes(header[60:64], "little"))
            pe = stream.read(26)
            if (
                header[:2] != b"MZ"
                or pe[:6] != b"PE\0\0\x64\x86"
                or pe[24:26] != b"\x0b\x02"
            ):
                raise ValueError(f"{path} is not a Windows x64 PE32+ executable")
        elif (
            header[:6] != b"\x7fELF\x02\x01"
            or header[18:20] != b"\x3e\x00"
            or header[16:18] not in (b"\x02\x00", b"\x03\x00")
        ):
            raise ValueError(f"{path} is not an x86-64 Linux ELF executable")


def windows_zip(path, files):
    with zipfile.ZipFile(path, "w") as archive:
        for name, source in files.items():
            info = zipfile.ZipInfo(name)
            info.create_system = 3
            info.external_attr = (0o100755 if name.endswith(".exe") else 0o100644) << 16
            archive.writestr(info, source.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)
    with zipfile.ZipFile(path) as archive:
        if archive.namelist() != list(files):
            raise ValueError("Unexpected ZIP contents")
        for name, source in files.items():
            if archive.read(name) != source.read_bytes():
                raise ValueError(f"ZIP round trip failed for {name}")


def linux_tar(path, files):
    # Explicit headers keep local user names, source paths and timestamps out.
    with (
        path.open("wb") as stream,
        gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=0, compresslevel=6) as gz,
        tarfile.open(fileobj=gz, mode="w") as archive,
    ):
        for name, source in files.items():
            info = tarfile.TarInfo(name)
            info.mode = 0o755 if name.endswith(("/remora", "/install-linux.sh")) else 0o644
            info.size = source.stat().st_size
            with source.open("rb") as data:
                archive.addfile(info, data)
    with tarfile.open(path, "r:gz") as archive:
        for item, (name, source) in zip(archive, files.items(), strict=True):
            if not item.isfile() or item.name != name:
                raise ValueError("Unexpected tar contents")
            with archive.extractfile(item) as data:
                if data.read() != source.read_bytes():
                    raise ValueError(f"Tar round trip failed for {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--windows", type=Path, help="Prebuilt Windows release EXE")
    parser.add_argument("--linux", type=Path, help="Prebuilt Linux release ELF")
    parser.add_argument("--out", type=Path, required=True, help="Destination directory")
    args = parser.parse_args()
    if not (args.windows or args.linux):
        parser.error("Pass --windows, --linux or both")
    with (ROOT / "Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["package"]["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?", version):
        parser.error(f"Invalid version {version!r}")
    folder = f"Remora-{version}"
    args.out.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=args.out) as staging:
        for platform, binary in (("windows", args.windows), ("linux", args.linux)):
            if binary is None:
                continue
            check_binary(binary, platform)
            files = {f"{folder}/{doc}": ROOT / doc for doc in DOCS}
            if platform == "windows":
                files[f"{folder}/Remora.exe"] = binary
                windows_zip(Path(staging) / f"{folder}-windows-x86_64.zip", files)
            else:
                files[f"{folder}/remora"] = binary
                for name in ("install-linux.sh", "assets/remora.svg"):
                    files[f"{folder}/{name}"] = ROOT / name
                linux_tar(Path(staging) / f"{folder}-linux-x86_64.tar.gz", files)
        for archive in sorted(Path(staging).iterdir()):
            print(archive.replace(args.out / archive.name))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, tarfile.TarError, zipfile.BadZipFile) as exc:
        raise SystemExit(f"Cannot package Remora: {exc}")
