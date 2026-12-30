#!/usr/bin/env python3
"""Build and unpack verified amd64 DEB and x86_64 RPM packages, without root."""

import argparse
import filecmp
import os
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
import tomllib


HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
URL = "https://github.com/stepa1235/Remora"
BIN = "usr/bin/remora"
ICON = "usr/share/icons/hicolor/scalable/apps/remora.svg"
DESKTOP = "usr/share/applications/remora.desktop"
DEB_LICENSE = "usr/share/doc/remora/copyright"
RPM_LICENSE = "usr/share/licenses/remora/LICENSE"

# Libraries loaded at runtime by winit, glutin and the input backends.
DESKTOP_LIBS = {
    "libX11.so.6": "libx11-6", "libX11-xcb.so.1": "libx11-xcb1",
    "libXcursor.so.1": "libxcursor1", "libXi.so.6": "libxi6",
    "libXrender.so.1": "libxrender1", "libxcb.so.1": "libxcb1",
    "libxkbcommon-x11.so.0": "libxkbcommon-x11-0",
    "libwayland-client.so.0": "libwayland-client0",
    "libwayland-egl.so.1": "libwayland-egl1",
    "libEGL.so.1": "libegl1", "libGL.so.1": "libgl1",
}
DEB_LIBS = {
    **DESKTOP_LIBS,
    "ld-linux-x86-64.so.2": "libc6", "libc.so.6": "libc6",
    "libm.so.6": "libc6", "libdl.so.2": "libc6", "librt.so.1": "libc6",
    "libpthread.so.0": "libc6", "libgcc_s.so.1": "libgcc-s1",
    "libstdc++.so.6": "libstdc++6", "libfontconfig.so.1": "libfontconfig1",
    "libxkbcommon.so.0": "libxkbcommon0", "libopus.so.0": "libopus0",
}

# libstdc++6 package versions follow the GCC release, not the ELF symbol tag.
# Indexed by the last component of GLIBCXX_3.4.n or CXXABI_1.3.n.
# https://gcc.gnu.org/onlinedocs/libstdc++/manual/abi.html
GCC = {
    "GLIBCXX_3.4": (
        "3.4 3.4.1 3.4.2 3.4.3 4.0 4.0.1 4.0.2 4.0.3 4.1.1 4.2 "
        "4.3 4.4 4.4.1 4.4.2 4.5 4.6 4.6.1 4.7 4.8 4.8.3 4.9 "
        "5.1 6.1 7.1 7.2 8.1 9.1 9.2 9.3 11.1 12.1 13.1 13.2 14.1 15.1"
    ).split(),
    "CXXABI_1.3": (
        "3.4 4.0 4.3 4.4 4.5 4.6 4.7 4.8 4.9 5.1 6.1 7.1 9.1 11.1 13.1 14.1 15.1 16.1"
    ).split(),
}


def version(value):
    return tuple(map(int, value.split(".")))


def gcc_release(tag):
    for base, releases in GCC.items():
        if tag == base:
            return releases[0]
        if tag.startswith(base + "."):
            index = int(tag[len(base) + 1:])
            if 0 <= index < len(releases):
                return releases[index]
    raise ValueError(f"Unknown libstdc++ ABI tag: {tag}")


def command(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).strip()


def requirements(binary):
    # Read the file, never run it. Check all versioned imports, including libm.
    with binary.open("rb") as stream:
        header = stream.read(20)
    if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b"\x3e\x00":
        raise ValueError("Expected an x86-64 Linux ELF")
    elf = command("readelf", "-W", "-d", "-V", binary)
    needed = set(re.findall(r"\(NEEDED\).*?\[([^]]+)\]", elf))
    if "libc.so.6" not in needed or needed - DEB_LIBS.keys():
        raise ValueError(f"Unsupported ELF dependencies: {sorted(needed)}")
    imports = []
    library = None
    for line in elf.splitlines():
        if match := re.search(r"File: (\S+)\s+Cnt:", line):
            library = match[1]
        if match := re.search(r"Name: (\S+)\s+Flags: (\S+)", line):
            if library in needed and match[2] != "WEAK":
                imports.append((library, match[1]))
    libraries = needed | DESKTOP_LIBS.keys()
    deb = {DEB_LIBS[lib]: [] for lib in libraries}
    rpm = {f"{lib}()(64bit)" for lib in libraries}
    for lib, tag in imports:
        if not re.fullmatch(r"[a-zA-Z0-9._]+", tag):
            raise ValueError(f"Unexpected version tag: {tag}")
        rpm.add(f"{lib}({tag})(64bit)")
        package = DEB_LIBS[lib]
        if package == "libc6":
            deb[package].append("2.36" if tag == "GLIBC_ABI_DT_RELR" else tag.removeprefix("GLIBC_"))
        elif package == "libstdc++6":
            deb[package].append(gcc_release(tag))
        elif package == "libxkbcommon0":
            deb[package].append(tag.removeprefix("V_"))
    if not deb["libc6"] or ("libstdc++6" in deb and not deb["libstdc++6"]):
        raise ValueError("Missing versioned libc or libstdc++ requirements")
    depends = [
        f"{package} (>= {max(values, key=version)})" if values else package
        for package, values in sorted(deb.items())
    ]
    return ", ".join(depends), sorted(rpm)


def install(source, path, mode=0o644):
    path.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, path)
    path.chmod(mode)


def verify(root, files):
    unpacked = {str(p.relative_to(root)) for p in root.rglob("*") if not p.is_dir()}
    if unpacked != files.keys():
        raise ValueError(f"Unexpected payload: {unpacked ^ files.keys()}")
    for name, source in files.items():
        target = root / name
        mode = 0o755 if name == BIN else 0o644
        if (target.is_symlink() or target.stat().st_mode & 0o7777 != mode
                or not filecmp.cmp(source, target, shallow=False)):
            raise ValueError(f"Payload mismatch: {target}")


def deb_package(tmp, files, release, deps):
    root = tmp / "deb"
    files = {**files, DEB_LICENSE: REPO / "LICENSE"}
    for name, source in files.items():
        install(source, root / name, 0o755 if name == BIN else 0o644)
    size = sum((p.stat().st_size + 1023) // 1024 for p in files.values())
    (root / "DEBIAN").mkdir()
    (root / "DEBIAN/control").write_text(f"""Package: remora
Version: {release}-1
Architecture: amd64
Maintainer: Remora <stepa1235@users.noreply.github.com>
Section: net
Priority: optional
Homepage: {URL}
Installed-Size: {size}
Depends: {deps}
Recommends: pulseaudio-utils, pipewire, xdg-desktop-portal
Description: Remote desktop with per-session approval
 Direct screen sharing with optional system sound and input control.
""")
    out = tmp / f"remora_{release}-1_amd64.deb"
    command("dpkg-deb", "--root-owner-group", "-Zxz", "-z3", "--build", root, out)
    if command("dpkg-deb", "-f", out, "Depends") != deps:
        raise ValueError("Incorrect Debian dependencies")
    command("dpkg-deb", "-x", out, tmp / "deb-check")
    verify(tmp / "deb-check", files)
    return out


def rpm_package(tmp, files, release, deps):
    # Keep both the build and the verification independent of the host's
    # package database (in particular on non-RPM distributions).
    db = tmp / "rpmdb"
    db.mkdir()
    dbflag = ["--define", f"_dbpath {db}"]
    files = {**files, RPM_LICENSE: REPO / "LICENSE"}
    for name, source in files.items():
        install(source, tmp / "payload" / name, 0o755 if name == BIN else 0o644)
    spec = tmp / "remora.spec"
    spec.write_text(f"""%global debug_package %{{nil}}
%global __os_install_post %{{nil}}
%global _build_id_links none
%global _rpmformat 4
%global _binary_payload w3.xzdio
Name: remora
Version: {release}
Release: 1
Summary: Remote desktop with per-session approval
License: GPL-3.0-only
URL: {URL}
BuildArch: x86_64
AutoReqProv: no
Requires: {', '.join(deps)}
Recommends: /usr/bin/parec, /usr/bin/pacat, pipewire, xdg-desktop-portal

%description
Direct screen sharing with optional system sound and input control.

%install
cp -a "%{{_topdir}}/payload/usr" "%{{buildroot}}/"

%files
%defattr(-,root,root,-)
/{BIN}
/{ICON}
/{DESKTOP}
%license /{RPM_LICENSE}
""")
    subprocess.run([
        "rpmbuild", *dbflag, "-bb", "--quiet", "--define", f"_topdir {tmp}",
        "--define", "_buildhost localhost", spec,
    ], check=True)
    out, = (tmp / "RPMS").glob("*/*.rpm")
    requires = command("rpm", *dbflag, "-qp", "--requires", out).splitlines()
    if set(deps) - set(requires):
        raise ValueError(f"Missing RPM dependencies: {set(deps) - set(requires)}")
    unpacked = tmp / "rpm-check"
    unpacked.mkdir()
    with (tmp / "payload.cpio").open("w+b") as archive:
        subprocess.run(["rpm2cpio", out], stdout=archive, check=True)
        archive.seek(0)
        subprocess.run(["cpio", "-idm", "--quiet", "--no-absolute-filenames"],
                       stdin=archive, cwd=unpacked, check=True)
    verify(unpacked, files)
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--tools", type=Path, help="Local Arch tool prefix containing usr/")
    args = parser.parse_args()
    if args.tools:
        usr = args.tools.resolve() / "usr"
        os.environ.update(PATH=f"{usr}/bin:{os.environ['PATH']}",
                          LD_LIBRARY_PATH=str(usr / "lib"), RPM_CONFIGDIR=str(usr / "lib/rpm"))
    release = tomllib.loads((REPO / "Cargo.toml").read_text())["package"]["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", release):
        raise ValueError("Expected a numeric major.minor.patch version")
    files = {BIN: args.binary.resolve(strict=True), ICON: REPO / "assets/remora.svg",
             DESKTOP: HERE / "remora.desktop"}
    os.umask(0o022)
    with TemporaryDirectory(prefix="remora-pkg-") as workdir:
        tmp = Path(workdir)
        os.environ.update(LC_ALL="C", HOME=workdir, XDG_CONFIG_HOME=workdir)
        command("desktop-file-validate", files[DESKTOP])
        deb, rpm = requirements(files[BIN])
        print(f"Debian dependencies: {deb}", flush=True)
        packages = [deb_package(tmp, files, release, deb), rpm_package(tmp, files, release, rpm)]
        args.output.mkdir(parents=True, exist_ok=True)
        for package in packages:
            target = args.output / package.name
            install(package, target)
            print(f"Verified {target}")


if __name__ == "__main__":
    main()
