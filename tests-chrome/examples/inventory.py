"""Check Cargo and libtest discovery. Optionally run one or more example groups."""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[2]
CARGO = ["cargo", "test", "-p", "webrtc", "--test", "chrome_examples", "--", "--ignored"]
GROUPS = list("ABCDEF")
# Chrome cannot take the passive ICE-TCP role, so the active-offer binary is
# covered only by running it against the passive-answer binary.
PAIRS = {
    "ice::b08_b09_ice_tcp_native_pair": {"B08", "B09"},
}


def check(label, planned, actual):
    missing = sorted(set(planned) - set(actual))
    new = sorted(set(actual) - set(planned))
    if missing or new or not actual:
        raise SystemExit(f"{label} mismatch. Missing {missing}, unlisted {new}")


def output(cmd):
    return subprocess.check_output(cmd, cwd=ROOT, text=True)


def inventory():
    plan = tomllib.loads((ROOT / "tests-chrome/coverage.toml").read_text())
    metadata = json.loads(output(["cargo", "metadata", "--no-deps", "--format-version=1"]))
    package, = (p for p in metadata["packages"]
                if Path(p["manifest_path"]).resolve() == ROOT / "Cargo.toml")
    examples = {t["name"] for t in package["targets"] if "example" in t["kind"]}
    check("Example targets", [row["target"] for row in plan.values()], examples)
    if len(plan) != len(examples):
        raise SystemExit("Duplicate example target")

    owners = {}
    for group, row in plan.items():
        if not any(t.split("::")[-1].startswith(group.lower() + "_") for t in row["tests"]):
            raise SystemExit(f"{group} needs a positive case")
        for test, count in Counter(row["tests"]).items():
            if count != 1:
                raise SystemExit(f"Duplicate {test} in {group}")
            owners.setdefault(test, set()).add(group)
    if {k: v for k, v in owners.items() if len(v) > 1} != PAIRS:
        raise SystemExit("Only the ICE-TCP binary pair should share a case")
    discovered = [s.removesuffix(": test") for s in output(CARGO + ["--list"]).splitlines()
                  if s.endswith(": test")]
    check("Example cases", owners, discovered)
    print(f"Verified {len(examples)} targets and {len(discovered)} cases", flush=True)
    return plan, owners


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", nargs="+", choices=GROUPS, help="groups to execute")
    args = parser.parse_args()
    plan, cases = inventory()
    if args.run:
        selected = sorted(test for test, groups in cases.items()
                          if any(g[0] in args.run for g in groups))
        if not selected:
            raise SystemExit("Empty Chrome example selection")
        print(f"Running {len(selected)} cases", flush=True)
        # Keep cold compilation outside per-case deadlines.
        build = ["cargo", "build", "-p", "webrtc"]
        for group, row in plan.items():
            if group[0] in args.run:
                build.extend(["--example", row["target"]])
        subprocess.run(build, cwd=ROOT, check=True)
        if "B" in args.run:
            subprocess.run(["cargo", "build", "--manifest-path", "rtc/Cargo.toml", "-p", "rtc-turn",
                            "--example", "turn_server_udp"], cwd=ROOT, check=True)

        cmd = CARGO + ["--nocapture", "--test-threads=1", "--exact", *selected]
        summary = f"test result: ok. {len(selected)} passed;"
        verified = False
        limits = []
        with subprocess.Popen(cmd, cwd=ROOT, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, text=True) as run:
            for line in run.stdout:
                print(line, end="", flush=True)
                if "this Chrome cannot" in line:
                    limits.append(line.strip())
                if summary in line:
                    verified = True
        if run.returncode or not verified:
            raise SystemExit(f"Expected {len(selected)} passing cases")
        print(f"{len(selected) - len(limits)} cases ran as requested, "
              f"{len(limits)} used codec rejection checks instead")
        if limits and "GITHUB_STEP_SUMMARY" in os.environ:
            with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as report:
                print("### Chrome codec limitations", file=report)
                for limit in limits:
                    print(f"- {limit}", file=report)
