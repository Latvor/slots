"""Prepare the Python compatibility files for an owning installer.

Use --legacy for the loose chooser and Slots pair or --marked for the separate
provider release. The output directory must be new. This command never changes
the input directory, launches a chooser or accesses any quota state.
"""

import argparse
from hashlib import sha256
from pathlib import Path
import subprocess
import tempfile


HERE = Path(__file__).resolve().parent
SOURCES = {
    "legacy": {
        "quota.py": "862d9bb56b69b1eca18312f95bec735e64951507c0ca4b4bbf415c50154c7a56",
        "slots.py": "f2c99ddef1615c5e3f9356c0d4e7835b50b0017b296b76457471695d789ac9e2",
    },
    "marked": {
        "quota.py": "eaf3e2029cb767d346578b3eb553d87793820ac9b34471a240dd79b63c09ce8b",
    },
}


def prepare(kind, source):
    """Patch only exact editions and preserve each caller's original line endings."""
    expected = SOURCES[kind]
    originals = {name: (source / name).read_bytes() for name in expected}
    for name, digest in expected.items():
        if sha256(originals[name]).hexdigest() != digest:
            raise ValueError(f"unexpected {kind} {name} edition")

    with tempfile.TemporaryDirectory(prefix="occupancy-callers-") as scratch:
        folder = Path(scratch)
        for name, data in originals.items():
            (folder / name).write_bytes(data.replace(b"\r\n", b"\n"))
        patch = (HERE / f"{kind}_occupancy.patch").read_bytes().replace(b"\r\n", b"\n")
        subprocess.run(
            ["git", "-c", "core.autocrlf=false", "apply", "--no-index", "--whitespace=error", "-"],
            input=patch, cwd=folder, check=True,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        files = {"slots_occupancy.py": (HERE / "occupancy.py").read_bytes()}
        for name, data in originals.items():
            updated = (folder / name).read_bytes()
            files[name] = updated.replace(b"\n", b"\r\n") if b"\r\n" in data else updated
    for name, data in files.items():
        compile(data, name, "exec")
    return files


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    inputs = parser.add_mutually_exclusive_group(required=True)
    inputs.add_argument("--legacy", type=Path)
    inputs.add_argument("--marked", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    kind = "legacy" if args.legacy else "marked"
    files = prepare(kind, args.legacy or args.marked)
    args.output.mkdir()
    for name, data in files.items():
        (args.output / name).write_bytes(data)
        print(name, sha256(data).hexdigest())


if __name__ == "__main__":
    main()
