"""Shared occupancy evidence for the installed Python chooser and capacity pass."""

from contextlib import contextmanager
from contextvars import ContextVar
from hashlib import sha256
from pathlib import Path


INACTIVE = frozenset(("idle", "waiting", "shell"))


_sample = ContextVar("occupancy_sample", default=None)


@contextmanager
def capture_sample():
    """Keep one in-process preview local to the pass, outside the public response."""
    sample = {}
    token = _sample.set(sample)
    try:
        yield sample
    finally:
        _sample.reset(token)


def record_sample(live, state, profiles, charged):
    current = _sample.get()
    if current is not None:
        current.update(live=live, state=state, profiles=set(profiles), charged=charged)


def inactive(live, row):
    """Only a complete current inventory establishes inactivity."""
    return getattr(live, "basis", None) == "fleet" and row.get("status") in INACTIVE


def inventory(live):
    """A duplicate inactive sighting cannot erase positive busy evidence."""
    observed = {}
    for profile, rows in live.items():
        for row in rows:
            key = profile, row.get("session")
            if key not in observed or not inactive(live, row):
                observed[key] = row
    return observed


def sessions(live):
    """Count each identified session once per profile, retaining unnamed demand."""
    for profile, rows in live.items():
        seen = set()
        for row in rows:
            sid = row.get("session")
            if inactive(live, row) or (sid and sid in seen):
                continue
            if sid:
                seen.add(sid)
            yield profile, row


def observed_counts(live):
    if getattr(live, "basis", None) != "fleet":
        return {profile: len(rows) for profile, rows in live.items()}
    counts = dict.fromkeys(live, 0)
    for profile, _ in sessions(live):
        counts[profile] += 1
    return counts


def started_or_finished(choice):
    """An observed start ends pending occupancy, independently of permit custody."""
    return bool(choice.get("claimed") or choice.get("permit_seen_live")
                or choice.get("permit_released") or choice.get("released")
                or choice.get("launch_state") == "ended")


def retained_index(retained):
    """Assignments and observations with equal fields can have different owners."""
    return {id(row) for row in retained}


def absent_observation(row, observed, skipped, fresh):
    """Require positive prior sighting and an unskipped, complete negative reading."""
    sid = row.get("session")
    return (fresh and row.get("permit_seen_live") is True and bool(sid)
            and sid not in skipped and (row.get("profile"), sid) not in observed)


def stopped(instance, read):
    """A stopped runtime can outlive its last ledger entry. Unknown stays unknown."""
    config = read(instance, {})
    if not isinstance(config, dict):
        return False
    try:
        root = Path(config.get("runs") or Path(instance).parent / "runs")
        status = read(root / "keepgoing.json", {})
    except (OSError, TypeError, ValueError):
        return False
    return isinstance(status, dict) and status.get("state") == "stopped"


def current_shares(shares, read):
    """Protect the static shares fallback when the weights file is unavailable."""
    result = dict(shares)
    for resource, weights in shares.items():
        if (resource == "order" or not isinstance(weights, dict)
                or not all(type(v) in (int, float) for v in weights.values())):
            continue
        result[resource] = {key: value for key, value in weights.items()
                            if not stopped(key, read)}
    if isinstance(shares.get("unseated"), dict):
        result["unseated"] = {
            resource: {k: v for k, v in entries.items() if not stopped(k, read)}
            for resource, entries in shares["unseated"].items() if isinstance(entries, dict)
        }
    return result


def pass_evidence(rows, basis):
    """Keep the attribution and measured burn without session names or folders."""
    evidence = []
    for row in rows:
        identity = str(row.get("profile") or "") + "\0" + str(row.get("session") or "")
        evidence.append({
            "identity": sha256(identity.encode()).hexdigest() if row.get("session") else None,
            "owner": row["kind"],
            "counts": row["counts"],
            "weighted_tokens_last_hour": row.get("weighted_tokens_last_hour"),
            "week_pct_per_hour": row.get("week_pct_per_hour"),
            "burn_unknown": row.get("burn_unknown"),
        })
    return {"basis": basis, "rows": evidence}
