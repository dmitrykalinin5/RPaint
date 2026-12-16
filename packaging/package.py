#!/usr/bin/env python3
"""Build a local RPaint AppImage and/or Flatpak from the same release ELF."""
from __future__ import annotations

import argparse
import datetime
from email.utils import format_datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib
import urllib.request

PACKAGING = Path(__file__).resolve().parent
PROJECT = PACKAGING.parent
APP_ID = "io.github.dmitrykalinin5.RPaint"
with (PROJECT / "Cargo.toml").open("rb") as manifest:
    VERSION = tomllib.load(manifest)["package"]["version"]
EPOCH = int(os.environ.get("SOURCE_DATE_EPOCH", "1797379200"))
GNOME = "50"
ARCH = platform.machine()
BASE = f"RPaint-{VERSION}-{ARCH}"
REPOSITORY = "dmitrykalinin5/RPaint"
UPDATE_INFO = f"gh-releases-zsync|{REPOSITORY.replace('/', '|')}|latest|RPaint-*-{ARCH}.AppImage.zsync"
IMAGE_URL = f"https://github.com/{REPOSITORY}/releases/download/v{VERSION}/{BASE}.AppImage"
# Only the AppImage path needs these. Validate both the size and official SHA-256
# before running a tool, even when supplied locally with --tool-dir.
TOOLS = {
    "appimagetool": ("1.9.1", "appimagetool-x86_64.AppImage", 15092216,
                     "ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"),
    "type2-runtime": ("20251108", "runtime-x86_64", 944632,
                      "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"),
}
APP_RUN = """#!/bin/sh
set -eu
base=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
export XDG_DATA_DIRS="$base/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
exec "$base/usr/bin/rpaint" "$@"
"""


def run(*cmd, env=None, capture=False, cwd=None, timeout=120):
    result = subprocess.run(cmd, check=True, env=env, cwd=cwd, timeout=timeout,
                            text=True, stdout=subprocess.PIPE if capture else None)
    return result.stdout.strip() if capture else ""


def check_version(*cmd, env=None):
    text = run(*cmd, "--version", capture=True, env=env, timeout=20)
    if text.lower() != f"rpaint {VERSION}":
        raise ValueError(f"{cmd[0]}: unexpected --version: {text!r}")


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def prepare_tool(project, tool_dir, work):
    tag, name, length, digest = TOOLS[project]
    if tool_dir:
        data = (tool_dir / name).read_bytes()
    else:
        url = f"https://github.com/AppImage/{project}/releases/download/{tag}/{name}"
        request = urllib.request.Request(url, headers={"User-Agent": "RPaint-Packaging"})
        with urllib.request.urlopen(request, timeout=60) as reply:
            data = reply.read(length + 1)
    if len(data) != length or hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"{name}: size or SHA-256 mismatch; refusing to run it")
    path = work / name
    path.write_bytes(data)
    path.chmod(0o755)
    return path


def put(path, data, mode=0o644):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(mode)


def cargo_notices(licenses):
    """Ship upstream attribution without leaking local paths or contacting crates.io."""
    rustc = run("rustc", "-vV", capture=True)
    target = next(row.removeprefix("host: ") for row in rustc.splitlines() if row.startswith("host: "))
    metadata = run("cargo", "metadata", "--offline", "--locked", "--format-version", "1",
                   "--filter-platform", target, capture=True, cwd=PROJECT)
    entries = []
    for package in json.loads(metadata)["packages"]:
        if package["source"] is None:
            continue
        name = f'{package["name"]}-{package["version"]}'
        root = Path(package["manifest_path"]).parent
        notices = [p for p in root.iterdir()
                   if p.name.lower().startswith(("license", "licence", "copyright", "copying", "notice"))
                   and p.is_file() and not p.is_symlink()]
        if not notices:
            raise ValueError(f"{name}: no attribution file found, review this dependency")
        for p in notices:
            put(licenses / "crates" / name / p.name, p.read_bytes())
        entries.append(f'{name}   {package["license"] or "see individual notice"}')
    title = "RPaint • Rust dependencies (including build dependencies)"
    put(licenses / "THIRD_PARTY.txt", ("\n".join([title, "", *sorted(entries), ""])).encode())


def stage(prefix, binary):
    put(prefix / "bin/rpaint", binary.read_bytes(), 0o755)
    share = prefix / "share"
    desktop = share / f"applications/{APP_ID}.desktop"
    put(desktop, (PACKAGING / desktop.name).read_bytes())
    run("desktop-file-validate", desktop)
    put(share / f"mime/packages/{APP_ID}.xml", (PACKAGING / f"{APP_ID}.xml").read_bytes())
    svg = PACKAGING / f"{APP_ID}.svg"
    icons = share / "icons/hicolor"
    put(icons / f"scalable/apps/{APP_ID}.svg", svg.read_bytes())
    for size in (64, 128, 256):
        target = icons / f"{size}x{size}/apps/{APP_ID}.png"
        target.parent.mkdir(parents=True, exist_ok=True)
        run("rsvg-convert", "-w", str(size), "-h", str(size), "-o", target, svg)
        target.chmod(0o644)
    cargo_notices(share / "licenses/rpaint")
    for name in ("LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.md"):
        path = PROJECT / name
        if path.is_file():
            put(share / "licenses/rpaint" / name, path.read_bytes())


def prepare_zsync(image):
    """Validate pinned zsyncmake's output, normalizing only its wall-clock timestamp."""
    sidecar = image.with_suffix(".AppImage.zsync")
    header, separator, blocks = sidecar.read_bytes().partition(b"\n\n")
    if not separator or not blocks:
        raise ValueError("Missing zsync header or block checksums")
    fields = {}
    for line in header.decode("ascii").split("\n"):
        key, sep, value = line.partition(": ")
        if not sep or key in fields:
            raise ValueError("Invalid or duplicate zsync header")
        fields[key] = value
    # The zsync protocol uses SHA-1 for comparison, not for authenticating
    # downloads. Both files also go in the independent SHA-256 manifest.
    with image.open("rb") as stream:
        digest = hashlib.file_digest(stream, lambda: hashlib.sha1(usedforsecurity=False))
    length = image.stat().st_size
    expected = {"zsync": "0.6.2", "Filename": image.name, "Length": str(length),
                "URL": IMAGE_URL, "SHA-1": digest.hexdigest()}
    if (fields.keys() != expected.keys() | {"MTime", "Blocksize", "Hash-Lengths"}
            or any(fields[k] != v for k, v in expected.items())):
        raise ValueError("Unexpected zsync metadata, release URL or image digest")
    size = int(fields["Blocksize"])
    seq, weak, strong = (int(n) for n in fields["Hash-Lengths"].split(","))
    if (size <= 0 or size & (size - 1) or seq not in (1, 2)
            or not (1 <= weak <= 4 and 1 <= strong <= 16)
            or len(blocks) != ((length + size - 1) // size) * (weak + strong)):
        raise ValueError("Invalid zsync block table")
    fields["MTime"] = format_datetime(datetime.datetime.fromtimestamp(EPOCH, datetime.timezone.utc))
    normalized = "\n".join(f"{key}: {value}" for key, value in fields.items())
    sidecar.write_bytes(normalized.encode("ascii") + separator + blocks)
    return sidecar


def appimage(work, binary, tool_dir, updates=False):
    builder = prepare_tool("appimagetool", tool_dir, work)
    runtime = prepare_tool("type2-runtime", tool_dir, work)
    tree = work / "RPaint.AppDir"
    stage(tree / "usr", binary)
    notice = PACKAGING / "AppImage-runtime.LICENSE"
    put(tree / "usr/share/licenses/rpaint" / notice.name, notice.read_bytes())
    put(tree / "AppRun", APP_RUN.encode(), 0o755)
    launcher = (PACKAGING / f"{APP_ID}.desktop").read_text(encoding="utf-8")
    keys = f"[Desktop Entry]\nX-AppImage-Version={VERSION}\n"
    put(tree / f"{APP_ID}.desktop", launcher.replace("[Desktop Entry]\n", keys, 1).encode())
    run("desktop-file-validate", tree / f"{APP_ID}.desktop")
    put(tree / f"{APP_ID}.svg", (PACKAGING / f"{APP_ID}.svg").read_bytes())
    (tree / ".DirIcon").symlink_to(f"{APP_ID}.svg")
    output = work / f"{BASE}.AppImage"
    # Keep both extract-and-run caches inside this build's private temporary
    # directory; do not reuse an extraction left by another build in /tmp.
    env = dict(os.environ, ARCH=ARCH, APPIMAGE_EXTRACT_AND_RUN="1", TMPDIR=str(work),
               SOURCE_DATE_EPOCH=str(EPOCH))
    for k in ("APPDIR", "APPIMAGE", "APPIMAGE_EXTRACT_AND_RUN_NO_CLEANUP", "NO_CLEANUP"):
        env.pop(k, None)
    feed = ["--updateinformation", UPDATE_INFO, "--file-url", IMAGE_URL] if updates else []
    run(builder, "--runtime-file", runtime, "-n", *feed, "--mksquashfs-opt=-no-xattrs",
        "--mksquashfs-opt=-processors", "--mksquashfs-opt=2", tree, output, env=env, cwd=work)
    # Runtime queries must not be forwarded to the editor by extract-and-run.
    runtime_env = env.copy()
    runtime_env.pop("APPIMAGE_EXTRACT_AND_RUN")
    offset = int(run(output, "--appimage-offset", env=runtime_env, capture=True))
    with output.open("rb") as stream:
        header = stream.read(20)
        stream.seek(offset)
        if header[8:11] != b"AI\x02" or stream.read(4) != b"hsqs":
            raise ValueError("Invalid AppImage v2 header or SquashFS")
    unpacked = work / "verify-appimage"
    run("unsquashfs", "-processors", "2", "-o", str(offset), "-d", unpacked, output, capture=True)
    for source in tree.rglob("*"):
        target = unpacked / source.relative_to(tree)
        if source.is_symlink():
            valid = target.is_symlink() and source.readlink() == target.readlink()
        elif source.is_file():
            valid = (target.is_file() and not target.is_symlink() and sha(source) == sha(target)
                     and stat.S_IMODE(source.stat().st_mode) == stat.S_IMODE(target.stat().st_mode))
        else:
            valid = target.is_dir()
        if not valid:
            raise ValueError(f"AppImage extraction mismatch: {source.relative_to(tree)}")
    check_version(output, env=env)
    embedded = run(output, "--appimage-updateinformation", env=runtime_env, capture=True)
    if embedded != (UPDATE_INFO if updates else ""):
        raise ValueError("Unexpected AppImage update source")
    return output


def flatpak(work, binary):
    tree, repo, check = work / "flatpak", work / "repo", work / "import-check"
    runtime = "org.gnome.Platform"
    # Cargo has already built the binary. Only the local Platform is needed
    # to stage and smoke-test this bundle; no SDK install, network or builder.
    run("flatpak", "build-init", tree, APP_ID, runtime, runtime, GNOME)
    stage(tree / "files", binary)
    run("flatpak", "build-finish", "--command=rpaint", "--share=ipc", "--socket=wayland",
        "--socket=fallback-x11", "--device=dri", f"--sdk=org.gnome.Sdk/{ARCH}/{GNOME}", tree)
    check_version("flatpak", "build", "--runtime", "--readonly", tree, "/app/bin/rpaint")
    stamp = datetime.datetime.fromtimestamp(EPOCH, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    run("flatpak", "build-export", f"--timestamp={stamp}", repo, tree, "stable")
    output = work / f"{BASE}.flatpak"
    run("flatpak", "build-bundle", repo, output, APP_ID, "stable",
        env=dict(os.environ, SOURCE_DATE_EPOCH=str(EPOCH)))
    # Import the just-built bundle into an empty repository and compare the
    # actual commit, not only the file extension. This never installs an app.
    for folder in ("objects", "refs/heads", "refs/remotes", "tmp", "extensions"):
        (check / folder).mkdir(parents=True, exist_ok=True)
    shutil.copyfile(repo / "config", check / "config")
    run("flatpak", "build-import-bundle", check, output)
    ref = f"refs/heads/app/{APP_ID}/{ARCH}/stable"
    if (repo / ref).read_bytes() != (check / ref).read_bytes():
        raise ValueError("Flatpak bundle commit does not match the exported build")
    return output


def publish(files, output):
    output.mkdir(parents=True, exist_ok=True)
    for path in files:
        dest = output / path.name
        if dest.is_symlink() or (dest.exists() and sha(dest) != sha(path)):
            raise ValueError(f"Refusing to overwrite {dest}; choose a different --output directory")
    for path in files:
        dest = output / path.name
        if not dest.exists():
            with dest.open("xb") as target, path.open("rb") as source:
                shutil.copyfileobj(source, target)
            dest.chmod(0o755 if dest.suffix == ".AppImage" else 0o644)
        if sha(dest) != sha(path):
            raise ValueError(f"Copy mismatch: {dest}")
        print(f"{sha(dest)}  {dest}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--format", choices=("appimage", "flatpak", "both"), default="both")
    parser.add_argument("--appimage-updates", action="store_true",
                        help="embed the official GitHub stable feed and produce a .zsync file")
    parser.add_argument("--binary", type=Path, default=PROJECT / "target/release/rpaint")
    parser.add_argument("--output", type=Path, default=PROJECT / "dist")
    tools = parser.add_mutually_exclusive_group()
    tools.add_argument("--tool-dir", type=Path, help="directory with the two pinned AppImage tools")
    tools.add_argument("--download-tools", action="store_true", help="download and verify the pinned tools")
    args = parser.parse_args()
    if args.appimage_updates:
        if args.format == "flatpak":
            parser.error("--appimage-updates requires an AppImage build")
        if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", VERSION):
            parser.error("AppImage updates are for stable X.Y.Z versions only")
    binary = args.binary.resolve(strict=True)
    if platform.system() != "Linux":
        parser.error("build these packages on Linux")
    if args.format != "flatpak" and ARCH != "x86_64":
        parser.error("AppImage tools are currently pinned for x86_64 only; use --format flatpak")
    if args.format != "flatpak" and not args.tool_dir and not args.download_tools:
        parser.error("specify --tool-dir or --download-tools for the AppImage")
    with binary.open("rb") as stream:
        header = stream.read(20)
    if not header.startswith(b"\x7fELF") or not os.access(binary, os.X_OK):
        parser.error("expected a native executable; run cargo build --release --locked first")
    if ARCH == "x86_64" and int.from_bytes(header[18:20], "little") != 62:
        parser.error("not an x86_64 ELF")
    check_version(binary)
    with tempfile.TemporaryDirectory(prefix="rpaint-build-") as directory:
        work = Path(directory).resolve()
        outputs = []
        if args.format != "flatpak":
            outputs.append(appimage(work, binary, args.tool_dir, args.appimage_updates))
        if args.format != "appimage":
            outputs.append(flatpak(work, binary))
        if args.appimage_updates:
            outputs.append(prepare_zsync(outputs[0]))
        format_suffix = "" if args.format == "both" else f".{args.format}"
        sums = work / f"SHA256SUMS-{VERSION}-{ARCH}{format_suffix}"
        sums.write_text("".join(f"{sha(p)}  {p.name}\n" for p in outputs), encoding="utf-8")
        publish([*outputs, sums], args.output.resolve())


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as err:
        sys.exit(f"RPaint: {err}")
