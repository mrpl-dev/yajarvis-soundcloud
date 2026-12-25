"""Packs dist/jarvis-plugin-arm64.zip (plugin.json + the binary) and checks what YaJarvis checks at install."""
import hashlib
import json
import re
import struct
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DIST = ROOT / "dist"
MANIFEST = ROOT / "plugin.json"


def fail(message: str) -> None:
    print(f"pack: {message}", file=sys.stderr)
    sys.exit(1)


def main() -> None:
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    # "android-arm64": the same plugin built for Android Stations (bionic instead of musl).
    arch = sys.argv[1] if len(sys.argv) > 1 else "arm64"
    if arch not in ("arm64", "android-arm64"):
        fail(f"unknown arch {arch}")
    binary = DIST / manifest["main"]
    if not binary.is_file():
        fail(f"no binary {binary}, build first")
    data = binary.read_bytes()

    # The core reads the ELF header: 64-bit little endian, machine 183 (aarch64) for arch "arm64".
    if data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1 or struct.unpack_from("<H", data, 18)[0] != 183:
        fail("the binary is not a 64-bit little endian aarch64 ELF")
    if manifest["arch"] != "arm64":
        fail('plugin.json must say "arch": "arm64"')
    manifest["arch"] = arch

    # Manifest rules of YaJarvis (jarvis/core/src/plugins/mod.rs, Manifest::validate).
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{1,31}", manifest["id"]):
        fail("bad id")
    if manifest["kind"] != "rust" or manifest["api"] != 1:
        fail('need "kind": "rust" and "api": 1')
    if manifest["main"] in ("data", "data.json", "plugin.json", ".") or not re.fullmatch(r"[A-Za-z0-9._-]+", manifest["main"]):
        fail("bad main")
    # Only these need an official package (YaJarvis 0.10.28, Manifest::validate, plugins/mod.rs:153-182);
    # "music" is open to any plugin since 0.10.28 (docs/PLUGINS.md 5.6b).
    for cap in manifest.get("provides", []):
        if cap in ("vpn", "homeassistant", "xiaomi", "smartlife", "yandexhome"):
            fail(f"provides {cap!r} is allowed for official packages only")
    if "music" in manifest.get("provides", []) and manifest.get("min_core", "0") < "0.10.28":
        fail('"provides": ["music"] needs "min_core": "0.10.28"')

    archive = DIST / f"jarvis-plugin-{arch}.zip"
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("plugin.json", json.dumps(manifest, ensure_ascii=False, indent=2) + "\n")
        info = zipfile.ZipInfo(manifest["main"])
        info.compress_type = zipfile.ZIP_DEFLATED
        info.external_attr = 0o755 << 16
        zf.writestr(info, data)

    print(f"binary  {len(data) / 1024:.0f} KB  sha256 {hashlib.sha256(data).hexdigest()[:16]}")
    print(f"archive {archive.stat().st_size / 1024:.0f} KB  {archive}")


if __name__ == "__main__":
    main()
