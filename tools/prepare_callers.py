"""Prepare the Python compatibility files for an owning installer.

Use --legacy for the loose pair, --marked for the separate provider or
--timer with --fleet for the forwarder. The new output directory contains
only the changed and required companion files. An installer must retain the
other members of its release. No chooser is launched or quota state read.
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
    "timer": {
        "quota.py": "8112f62e0c153846ceb57e279166b08410b3259aea40be1c58477aa25c32f014",
        "slots.py": "f2c99ddef1615c5e3f9356c0d4e7835b50b0017b296b76457471695d789ac9e2",
    },
    "marked": {
        "quota.py": "eaf3e2029cb767d346578b3eb553d87793820ac9b34471a240dd79b63c09ce8b",
    },
}
FLEET_SHA256 = "0e20a1a962fae7770ca10bf41b54472596fe520c7aac1948baceb3953622e223"


def _apply_patch(folder, kind):
    """Apply the entire caller change in one Git process."""
    patch = (HERE / f"{kind}_occupancy.patch").read_bytes().replace(b"\r\n", b"\n")
    subprocess.run(
        ["git", "-c", "core.autocrlf=false", "apply", "--no-index", "--whitespace=error", "-"],
        input=patch, cwd=folder, check=True,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )


def prepare(kind, source, *, fleet=None):
    """Patch only exact editions and preserve each caller's original line endings."""
    binary = None
    if kind == "timer":
        # The timer reads this sibling directly. A missing tool leaves cached
        # observations unable to retire stale charges.
        if fleet is None:
            raise ValueError("timer requires --fleet")
        binary = fleet.read_bytes()
        if sha256(binary).hexdigest() != FLEET_SHA256:
            raise ValueError("unexpected Fleet edition")
    elif fleet is not None:
        raise ValueError("--fleet is only valid with --timer")

    expected = SOURCES[kind]
    originals = {name: (source / name).read_bytes() for name in expected}
    for name, digest in expected.items():
        if sha256(originals[name]).hexdigest() != digest:
            raise ValueError(f"unexpected {kind} {name} edition")

    with tempfile.TemporaryDirectory(prefix="occupancy-callers-") as scratch:
        folder = Path(scratch)
        for name, data in originals.items():
            (folder / name).write_bytes(data.replace(b"\r\n", b"\n"))
        _apply_patch(folder, "legacy" if kind == "timer" else kind)
        files = {"slots_occupancy.py": (HERE / "occupancy.py").read_bytes()}
        for name, data in originals.items():
            updated = (folder / name).read_bytes()
            files[name] = updated.replace(b"\n", b"\r\n") if b"\r\n" in data else updated
    for name, data in files.items():
        compile(data, name, "exec")
    if binary is not None:
        files["fleet.exe"] = binary
    return files


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    inputs = parser.add_mutually_exclusive_group(required=True)
    inputs.add_argument("--legacy", type=Path)
    inputs.add_argument("--marked", type=Path)
    inputs.add_argument("--timer", type=Path, help="unmodified forwarder directory")
    parser.add_argument("--fleet", type=Path, help="installed Fleet executable for the timer")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if bool(args.timer) != bool(args.fleet):
        parser.error("--timer and --fleet must be provided together")
    kind = next(k for k in SOURCES if getattr(args, k) is not None)
    files = prepare(kind, getattr(args, kind), fleet=args.fleet)
    args.output.mkdir()
    for name, data in files.items():
        (args.output / name).write_bytes(data)
        print(name, sha256(data).hexdigest())


if __name__ == "__main__":
    main()
