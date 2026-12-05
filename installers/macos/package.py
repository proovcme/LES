"""Build an ad-hoc signed Tauri test bundle, using locked Rust and frontend inputs."""
import argparse
import hashlib
from importlib.metadata import distribution
import json
import os
from pathlib import Path
import platform
import plistlib
import shutil
import subprocess
import sys
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from tools import build_light_frontend, light_license_audit, native_asset

QDRANT = {
    "arm64": ("aarch64", "e060209dfefc9d977ddcec48521349f505f8fd1ce21f2a3db444140870522fe4"),
    "x86_64": ("x86_64", "ba7cbada9a90aefdbd7f92de4e093cd25328206bd65e9e96657bd6133d272637"),
}


def copy(source, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, destination)


def build(output, components, archive):
    arch, digest = QDRANT[platform.machine()]
    if sys.platform != "darwin" or hashlib.sha256(archive.read_bytes()).hexdigest() != digest:
        raise ValueError("Expected the pinned macOS Qdrant 1.19.1 archive for this architecture")
    pdf = distribution("pypdfium2")
    if pdf.version != "5.8.0":
        raise ValueError("Use the locked pypdfium2 build environment")
    version = json.loads((ROOT / "config/version.json").read_text())
    output.mkdir(parents=True, exist_ok=True)
    filename = f"LES-RAG-{version['build_number']}-macOS-{arch}.zip"
    if (output / filename).exists():
        raise FileExistsError(output / filename)
    shell = ROOT / "desktop/light/src-tauri"
    subprocess.run(["cargo", "build", "--release", "--locked", "--manifest-path", str(shell / "Cargo.toml")], check=True)
    target = Path(os.environ.get("CARGO_TARGET_DIR", shell / "target"))
    with tempfile.TemporaryDirectory(dir=output) as scratch:
        app = Path(scratch) / "LES RAG.app"
        contents = app / "Contents"
        resources = contents / "Resources"
        runtime = resources / "runtime"
        copy(target / "release/les-light", contents / "MacOS/les-light")
        copy(ROOT / "config/version.json", runtime / "config/version.json")
        copy(ROOT / "LICENSE", resources / "LICENSE")
        build_light_frontend.stage(ROOT, runtime)
        for key in ("api", "runtime", "parsers"):
            name = native_asset.SPECS[key][0]
            native_asset.stage_asset(key, resources / "native" / key, components / key / name, native_asset.source_digest(key))
        qdrant = resources / "native/qdrant/qdrant"
        qdrant.parent.mkdir()
        with tarfile.open(archive) as source, qdrant.open("wb") as dest:
            member = source.getmember("qdrant")
            if not member.isfile():
                raise ValueError("Invalid Qdrant archive")
            shutil.copyfileobj(source.extractfile(member), dest)
        qdrant.chmod(0o755)
        copy(pdf.locate_file("pypdfium2_raw/libpdfium.dylib"), resources / "native/pdf/libpdfium.dylib")
        light_license_audit.collect(Path(pdf.locate_file("")), resources / "THIRD_PARTY_NOTICES/pdf", only="pypdfium2")
        light_license_audit.stage_notices(ROOT, resources, platform=f"{arch}-apple-darwin")
        vision = runtime / "native/vision/les-ocr"
        vision.parent.mkdir(parents=True)
        subprocess.run(["swiftc", "-O", str(ROOT / "forest/tools/les-ocr.swift"), "-o", str(vision)], check=True)
        (resources / "native/api/les-ocr").symlink_to("../../runtime/native/vision/les-ocr")
        subprocess.run(["sips", "-s", "format", "icns", str(shell / "icons/icon.png"), "--out", str(resources / "LES.icns")], check=True)
        with (contents / "Info.plist").open("wb") as stream:
            plistlib.dump({"CFBundlePackageType": "APPL", "CFBundleExecutable": "les-light",
                          "CFBundleIdentifier": "me.ovc.les-light", "CFBundleName": "LES RAG", "CFBundleIconFile": "LES.icns",
                          "CFBundleShortVersionString": version["product_version"], "CFBundleVersion": str(version["build_number"]),
                          "NSHighResolutionCapable": True}, stream)
        subprocess.run(["codesign", "--force", "--sign", "-", str(app)], check=True)
        subprocess.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True)
        zipped = Path(scratch) / filename
        subprocess.run(["ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", str(app), str(zipped)], check=True)
        zipped.rename(output / filename)
    print(output / filename)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("output", "components", "qdrant"):
        parser.add_argument("--" + key, type=Path, required=True)
    args = parser.parse_args()
    build(args.output.resolve(), args.components.resolve(), args.qdrant.resolve())
