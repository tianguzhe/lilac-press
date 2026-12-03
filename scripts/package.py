"""Package the native release executable for the current system."""

import argparse
import hashlib
import os
from pathlib import Path
import platform
import plistlib
import shutil
import struct
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile


ROOT = Path(__file__).resolve().parent.parent
README = ROOT / "README.md"
APP_NAME = "LilacPress"
MACOS_MINIMUM = "14.0"


def macos_archive(binary: Path, archive: Path, version: str) -> None:
    bundle_version = version.split("-", 1)[0].split("+", 1)[0]
    with TemporaryDirectory() as temporary:
        app = Path(temporary) / f"{APP_NAME}.app"
        contents = app / "Contents"
        executable = contents / "MacOS" / binary.name
        executable.parent.mkdir(parents=True)
        shutil.copy2(binary, executable)

        resources = contents / "Resources"
        resources.mkdir()
        icon = bytearray(b"icns\0\0\0\0")
        for chunk_type, filename in ((b"ic07", "ToolbarIcon.png"), (b"ic10", "AppIcon.png")):
            png = (ROOT / "assets" / filename).read_bytes()
            icon.extend(chunk_type + struct.pack(">I", len(png) + 8) + png)
        struct.pack_into(">I", icon, 4, len(icon))
        (resources / "AppIcon.icns").write_bytes(icon)

        with (contents / "Info.plist").open("wb") as plist:
            plistlib.dump(
                {
                    "CFBundleIdentifier": "io.github.tianguzhe.lilac-press",
                    "CFBundleName": APP_NAME,
                    "CFBundlePackageType": "APPL",
                    "CFBundleExecutable": binary.name,
                    "CFBundleIconFile": "AppIcon",
                    "CFBundleShortVersionString": bundle_version,
                    "CFBundleVersion": bundle_version,
                    "LSMinimumSystemVersion": MACOS_MINIMUM,
                    "NSHighResolutionCapable": True,
                },
                plist,
            )

        subprocess.run(["plutil", "-lint", contents / "Info.plist"], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", app], check=True)
        subprocess.run(["codesign", "--verify", "--strict", app], check=True)
        subprocess.run(["ditto", "-c", "-k", "--keepParent", app, archive], check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Path to an existing native release binary")
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    arguments = parser.parse_args()

    with (ROOT / "Cargo.toml").open("rb") as manifest:
        package = tomllib.load(manifest)["package"]
    version = package["version"]
    system = platform.system().lower()
    architecture = platform.machine().lower()
    architecture = {"amd64": "x86_64", "aarch64": "arm64"}.get(architecture, architecture)
    platforms = {"darwin": "macos", "windows": "windows", "linux": "linux"}
    if system not in platforms:
        parser.error(f"Unsupported system: {system}")

    binary_name = package["name"] + (".exe" if system == "windows" else "")
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    binary = (arguments.binary or target_dir / "release" / binary_name).resolve()
    if not binary.is_file():
        parser.error(f"Release executable missing: {binary}")

    output = arguments.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    name = f"{package['name']}-{version}-{platforms[system]}-{architecture}"
    if system == "darwin":
        archive = output / f"{name}.zip"
        macos_archive(binary, archive, version)
    elif system == "windows":
        archive = output / f"{name}.zip"
        with ZipFile(archive, "w", compression=ZIP_DEFLATED) as zip_file:
            zip_file.write(binary, f"{name}/{binary_name}")
            zip_file.write(README, f"{name}/README.md")
    else:
        archive = output / f"{name}.tar.gz"
        with tarfile.open(archive, "w:gz") as tar_file:
            tar_file.add(binary, arcname=f"{name}/{binary_name}")
            tar_file.add(README, arcname=f"{name}/README.md")

    with archive.open("rb") as packaged:
        digest = hashlib.file_digest(packaged, "sha256").hexdigest()
    archive.with_name(archive.name + ".sha256").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
    print(archive)


if __name__ == "__main__":
    main()
