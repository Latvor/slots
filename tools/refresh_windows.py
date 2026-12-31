"""Refresh the two Slots event windows once. No service or persistent config.

Preview by default. --publish invokes the native owner only after both previews
pass. --check verifies resident data without reading journals. Exit zero means
the requested operation succeeded for both sources. A nonzero publication may
have committed either window. Check the resident versions before retrying.
"""

import argparse
import base64
import ipaddress
import json
import math
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

HORIZONS = {"quota": 3600, "rotation": 7200}
EVENTS = {
    "quota": {"choose", "choose-wait", "rotation-request", "opened", "closed"},
    "rotation": {"rotate", "rotate-refused", "rotate-failed", "rotation-committed",
                 "rotation-held", "safety-net-catch"},
}
MAX_ROWS = 4096
FRESHNESS = 60


class Refusal(Exception):
    """Only controlled diagnostics cross the process boundary."""


def require(ok, reason):
    if not ok:
        raise Refusal(reason)


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON field")
    return obj


def parse(data):
    return json.loads(data, object_pairs_hook=unique)


def invoke(command, request=None):
    run = subprocess.run(
        command, input=b"" if request is None else json.dumps(request).encode(),
        capture_output=True, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    require(run.returncode == 0, f"{Path(command[0]).name} exited {run.returncode}")
    return parse(run.stdout)


def batch(endpoint, queries):
    reply = invoke(["membus-cli", "--origin", f"http://{endpoint}", "get-batch"], queries)
    rows = reply["results"]
    require(reply["ok"] is True and len(rows) == len(queries), "incomplete batch")
    for index, row in enumerate(rows):
        require(row["ok"] is True and row["position"] == index
                and row["kind"] in queries[index], "invalid batch item")
    return rows


def decode(row):
    version = row["meta"]["version"]
    require(type(version) is int and version > 0, "invalid record version")
    key = base64.b64decode(row["key"], validate=True).decode()
    return key, version, parse(base64.b64decode(row["value"], validate=True))


def timestamp(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def validate(source, value, now=None):
    start, end, count = value["since"], value["until"], value["rows"]
    require(value["protocol"] == "native-source-window/v1" and value["source"] == source
            and value["complete"] is True, f"{source} coverage identity or completeness")
    require(type(count) is int and 0 <= count <= MAX_ROWS, f"{source} row count")
    require(timestamp(start) and timestamp(end) and start == end - HORIZONS[source],
            f"{source} horizon")
    if now is not None:
        require(end <= now <= end + FRESHNESS, f"{source} stale or ahead")


def heads(endpoint):
    queries = [{"point": {"namespace": s, "key": f"coverage/{s}"}} for s in HORIZONS]
    result = {}
    for source, reply in zip(HORIZONS, batch(endpoint, queries), strict=True):
        if reply.get("miss") is True and reply.get("status") == 404:
            continue
        key, version, coverage = decode(reply["result"])
        require(key == f"coverage/{source}", f"{source} coverage key")
        validate(source, coverage)
        result[source] = version, coverage
    return result


def event_range(source, start, end):
    return {"range": {
        "namespace": source,
        "start_key_utf8": f"event/{math.floor(start * 1000):016d}",
        "end_key_utf8": f"event/{math.floor(end * 1000):016d}~",
        "limit": MAX_ROWS, "max_bytes": 4 * 1024 * 1024,
    }}


def verify_rows(source, head, page, at):
    version, coverage = head
    require(page["truncated"] is False and page["next_cursor"] is None,
            f"{source} truncated window")
    seen = set()
    for row in page["records"]:
        key, committed, value = decode(row)
        stamp = value["at"]
        require(timestamp(stamp) and re.fullmatch(
            rf"event/{math.floor(stamp * 1000):016d}/[0-9]{{20}}-[0-9a-f]{{64}}", key),
            f"{source} event key")
        # The first and last millisecond buckets can straddle the exact bounds.
        if stamp < coverage["since"] or stamp > at:
            continue
        require(stamp <= coverage["until"] and committed <= version,
                f"{source} event beyond attestation")
        field = "profile" if source == "quota" else "pillar"
        require(value["event"] in EVENTS[source]
                and (value.get(field) is None or isinstance(value[field], str)),
                f"{source} event projection")
        require(key not in seen, f"{source} duplicate event")
        seen.add(key)
    require(len(seen) == coverage["rows"], f"{source} resident row count")


def verify(endpoint, current):
    at = time.time()
    require(current.keys() == HORIZONS.keys(), "missing source coverage")
    queries = []
    for source in HORIZONS:
        coverage = current[source][1]
        validate(source, coverage, at)
        queries.append(event_range(source, coverage["since"], at))
    pages = batch(endpoint, queries)
    for source, page in zip(HORIZONS, pages, strict=True):
        verify_rows(source, current[source], page["result"], at)
    require(heads(endpoint) == current, "coverage moved during readback")
    checked = time.time()
    for source in HORIZONS:
        validate(source, current[source][1], checked)
    return at


def configuration(home, endpoint, offset):
    sources = {"quota_journal": str(home / "quota" / "events.jsonl"),
               "rotation_journal": str(home / "events.jsonl")}
    if offset:
        require(re.fullmatch(r"[+-](?:0[0-9]|1[0-4]):[0-5][0-9]", offset),
                "invalid legacy rotation offset")
        sources["rotation_legacy_offset"] = offset
    return {"entry": "slots", "membus_v2_endpoint": endpoint,
            "native_stage": {"quota_namespace": "quota", "rotation_namespace": "rotation",
                             "event_sources": sources}}


def publish_pair(host, config, previous, publish, progress):
    results = {}
    # The owner holds a separate lease for each journal. Never replay a write
    # here, including when its confirmation or the second operation failed.
    for live in ([False, True] if publish else [False]):
        for source in HORIZONS:
            progress["phase"] = ("publish " if live else "preview ") + source
            command = [host, str(config), "publish-events", source]
            if live:
                progress["attempted"].append(source)
            else:
                command.append("--dry-run")
            receipt = invoke(command)
            require(receipt["published"] is live and receipt["namespace"] == source,
                    f"{source} publisher identity")
            window = receipt["coverage"]
            validate(source, window, time.time())
            if source in previous:
                require(window["until"] > previous[source][1]["until"],
                        f"{source} sample did not advance")
            results[source] = window
    return results


def report(current, at, previous=None):
    summary = {}
    for source, (version, window) in current.items():
        item = {key: window[key] for key in ("since", "until", "rows")}
        item["version"] = version
        if previous is not None:
            prior = previous.get(source)
            item["previous_version"] = prior[0] if prior else None
            # Continuity of snapshots also depends on the pass-time cutoff.
            # This measures the gap for this read, never for a later pass.
            item["gap_s"] = (max(0, at - HORIZONS[source] - prior[1]["until"])
                             if prior else None)
        summary[source] = item
    return summary


def run(args, progress):
    address, port = args.endpoint.rsplit(":", 1)
    ip = ipaddress.IPv4Address(address)
    require(ip.is_loopback and port.isascii() and port.isdecimal() and 0 < int(port) < 65536,
            "expected a loopback IPv4 socket")
    previous = heads(args.endpoint)
    if args.check:
        return report(previous, verify(args.endpoint, previous))
    host = shutil.which("slots-host")
    require(host is not None, "slots-host unavailable")
    config = configuration(args.home.resolve(strict=True), args.endpoint, args.rotation_legacy_offset)
    with tempfile.TemporaryDirectory(prefix="slots-refresh-") as root:
        path = Path(root) / "source.json"
        path.write_text(json.dumps(config), encoding="utf-8")
        receipts = publish_pair(host, path, previous, args.publish, progress)
    at = time.time()
    for source, value in receipts.items():
        validate(source, value, at)
    if not args.publish:
        return report({s: (None, v) for s, v in receipts.items()}, at, previous)
    progress["phase"] = "confirm pair"
    current = heads(args.endpoint)
    for source, value in receipts.items():
        require(source in current and current[source][1] == value
                and current[source][0] > previous.get(source, (0,))[0],
                f"{source} publication readback mismatch")
    return report(current, verify(args.endpoint, current), previous)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", required=True, help="loopback IPv4:port")
    parser.add_argument("--home", type=Path, help="journal root containing events.jsonl and quota/")
    parser.add_argument("--rotation-legacy-offset", help="offset for unzoned rotation times")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--publish", action="store_true")
    mode.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if not args.check and not args.home:
        parser.error("--home is required for journal acquisition")
    progress = {"phase": "read coverage", "attempted": []}
    try:
        windows = run(args, progress)
    except (Refusal, OSError, ValueError, OverflowError, TypeError, KeyError, RecursionError) as exc:
        reason = str(exc) if isinstance(exc, Refusal) else type(exc).__name__
        print(json.dumps(dict(ok=False, reason=reason, **progress)), file=sys.stderr)
        return 1
    operation = "check" if args.check else "publish" if args.publish else "preview"
    print(json.dumps(dict(ok=True, operation=operation, windows=windows)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
