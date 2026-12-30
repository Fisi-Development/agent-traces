#!/usr/bin/env python3
"""Check source binding, run the real CLI properties, compare all verdicts."""
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile

skill = Path(__file__).resolve().parents[1]
crate = skill.parents[2]
MUTATIONS = {
    "HexSubstring": (b"!c.is_alphanumeric()", b"!c.is_ascii_hexdigit()"),
    "ShortToken": (b"(7..=40).contains(&t.len())", b"(6..=40).contains(&t.len())"),
    "ResolveAmbiguous": (b'_ => "ambiguous",', b'_ => "resolved",'),
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def preflight(root, source):
    errors = []
    evidence = b""
    active = None
    for name, expected in source["files"].items():
        try:
            data = (root / name).read_bytes()
        except OSError as exc:
            errors.append(f"{name}: {exc}")
            continue
        if name == "src/evidence.rs":
            active = source["mutations"].get(digest(data))
            if active in MUTATIONS:
                old, new = MUTATIONS[active]
                if data.count(new) == 1:
                    data = data.replace(new, old)
            evidence = data
        if digest(data) != expected:
            errors.append(name)

    for name, (old, new) in MUTATIONS.items():
        fingerprint = digest(evidence.replace(old, new))
        if evidence.count(old) != 1 or source["mutations"].get(fingerprint) != name:
            errors.append(f"mutation fingerprint: {name}")
    return errors, active


def main(argv=None):
    argv = sys.argv[1:] if argv is None else list(argv)
    source = json.loads((skill / "model/source.json").read_text(encoding="utf-8"))
    errors, active = preflight(crate, source)
    if errors:
        for error in errors:
            print(f"SOURCE DRIFT: {error}")
        print("Review coverage before renewing model/source.json")
        return 2
    if "--check-only" in argv:
        return 0
    if active:
        print(f"REAL SOURCE MUTATION: {active}")

    cache = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "harbor-verify-commit-evidence"
    cache.mkdir(parents=True, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix="check-", dir=cache))
    print(f"Evidence: {evidence}", flush=True)
    command = [sys.executable, str(Path.home() / "git/skills/delegation-skills/shared/scripts/preflight.py"),
               "build", "--crate", "agent-traces", "--", "cargo", "test", "--locked",
               "--test", "commit_evidence_properties", "--", "--include-ignored", "--nocapture", "--test-threads=1"]
    with (evidence / "cargo.log").open("w", encoding="utf-8") as log:
        proc = subprocess.Popen(command, cwd=crate, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            status = proc.wait(timeout=150)
        except subprocess.TimeoutExpired:
            if os.name == "nt":
                proc.kill()
            else:
                os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
            print("INFRASTRUCTURE ERROR: 150-second build/run budget exhausted")
            return 2
    output = (evidence / "cargo.log").read_text(encoding="utf-8")
    expected = json.loads((skill / "model/expectations.json").read_text(encoding="utf-8"))
    observed = dict(re.findall(r"test (generated_\w+) \.\.\. .*?(ok|FAILED)(?:\n|$)", output, re.S))
    if set(observed) != set(expected) or status not in (0, 101):
        print(output)
        print(f"INFRASTRUCTURE ERROR: missing/unexpected test results or cargo exit {status}")
        return 2
    matched = True
    for name, expectation in expected.items():
        verdict = "holds" if observed[name] == "ok" else "violates"
        print(f"{name}: {verdict}; expected {expectation}")
        matched &= verdict == expectation
    (evidence / "verdicts.json").write_text(json.dumps(observed, indent=2) + "\n", encoding="utf-8")
    if not matched:
        print(output)
    return 0 if matched else 1


if __name__ == "__main__":
    sys.exit(main())
