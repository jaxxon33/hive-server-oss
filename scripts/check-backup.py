"""Validate outer and volume archives before touching the installation."""
import hashlib
import sys
import tarfile
from pathlib import Path, PurePosixPath


def check(member):
    path = PurePosixPath(member.name)
    if path.is_absolute() or ".." in path.parts or not (member.isfile() or member.isdir()):
        raise ValueError("unsafe archive member")
    return path


def validate(root):
    required = {"files/env", "files/state/relay.env", "files/state/s3.json",
                "files/state/agentd-token", "postgres.dump", "manifest.json"}
    files = {str(p.relative_to(root)) for p in root.rglob("*") if p.is_file()}
    if not required <= files or not (root / "postgres.dump").stat().st_size:
        raise ValueError("incomplete backup")
    files.remove("SHA256SUMS")
    for line in (root / "SHA256SUMS").read_text().splitlines():
        digest, name = line.split("  ./", 1)
        files.remove(name)  # also rejects duplicates and unlisted paths
        actual = hashlib.sha256()
        with (root / name).open("rb") as src:
            for chunk in iter(lambda: src.read(1024 * 1024), b""):
                actual.update(chunk)
        if digest != actual.hexdigest():
            raise ValueError("bad backup checksum")
    if files:
        raise ValueError("missing checksums")
    for volume in (root / "volumes").glob("*.tgz"):
        with tarfile.open(volume, "r:gz") as archive:
            for member in archive:
                check(member)


if __name__ == "__main__":
    work = Path(sys.argv[1])
    if sys.argv[1] == "--validate":
        validate(Path(sys.argv[2]))
        sys.exit(0)
    with tarfile.open(work / "backup.tar", "r:") as archive:
        seen = set()
        for item in archive:
            name = check(item)
            if name.parts[:1] != ("b",) or name in seen:
                raise ValueError("unexpected archive layout")
            seen.add(name)
        archive.extractall(work, filter="data")
    validate(work / "b")
