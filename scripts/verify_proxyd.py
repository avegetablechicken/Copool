"""Match each shipped Linux daemon to its sources and compressed bytes."""
import argparse
import hashlib
import json
import zlib
from pathlib import Path

RESOURCES = Path(__file__).resolve().parents[1] / "resources"
# ELF e_machine values for the two Linux deployment targets.
MACHINES = {"x86_64-unknown-linux-musl": 62, "aarch64-unknown-linux-musl": 183}


def source_digest():
    root = RESOURCES / "proxyd-src"
    files = [root / "proxyd/Cargo.toml", root / "proxyd/Cargo.lock"]
    for folder in ("src", "proxyd/src"):
        files.extend((root / folder).rglob("*.rs"))
    digest = hashlib.sha256()
    for path in sorted(files, key=lambda p: p.relative_to(root).as_posix()):
        # A Windows checkout of the same sources must match the build host.
        data = path.read_bytes().replace(b"\r\n", b"\n")
        digest.update(path.relative_to(root).as_posix().encode() + b"\0")
        digest.update(hashlib.sha256(data).digest())
    return digest.hexdigest()


def verify(target, source, record=False, local=False):
    folder = RESOURCES / "proxyd-prebuilt-archives" / target
    archive = (folder / "codex-tools-proxyd.zlib").read_bytes()
    binary = zlib.decompress(archive)
    if binary[:6] != b"\x7fELF\x02\x01" or int.from_bytes(binary[18:20], "little") != MACHINES[target]:
        raise ValueError(f"Incorrect Linux binary for {target}")
    if local and (RESOURCES / "proxyd-prebuilt" / target / "codex-tools-proxyd").read_bytes() != binary:
        raise ValueError(f"Local binary differs from archive for {target}")
    stamp = folder / "build.json"
    expected = {"source_sha256": source, "archive_sha256": hashlib.sha256(archive).hexdigest()}
    if record:
        stamp.write_text(json.dumps(expected, indent=2) + "\n", encoding="utf-8")
    elif json.loads(stamp.read_text(encoding="utf-8")) != expected:
        raise ValueError(f"Outdated proxyd archive for {target}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--local-target", choices=MACHINES, help="also match the uncompressed local build")
    parser.add_argument("--source-digest", action="store_true")
    parser.add_argument("--record-build", metavar="SOURCE_DIGEST")
    args = parser.parse_args()
    source = source_digest()
    if args.source_digest:
        print(source)
        return
    if args.record_build is not None and (not args.local_target or args.record_build != source):
        parser.error("A target and the unchanged pre-build source digest are required")
    for target in [args.local_target] if args.local_target else MACHINES:
        try:
            verify(target, source, record=args.record_build is not None, local=bool(args.local_target))
        except (OSError, ValueError, zlib.error) as error:
            raise SystemExit(f"{error}. Rebuild with scripts/build_proxyd_prebuilt.sh") from error


if __name__ == "__main__":
    main()
