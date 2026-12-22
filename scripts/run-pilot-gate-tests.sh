#!/usr/bin/env bash
# Run the pilot workflow's envelope validator — the Python script of the
# "Parse and validate" step in compat/templates/pilot-stage2.yml, run as
# the workflow runs it — over the evidence corpus the §5 gate's own tests
# read (tests/fixtures/compat-gate/corpus.json, checked against
# `compat_check_gate` by tests/compat/gate_smoke.rs), and check that it
# scores or refuses each envelope as the corpus says. A refusal must be
# the script's own (an `::error::` annotation, exit 1), never a crash.
#
# Then the checks only the workflow makes: an envelope this run did not
# write, one for another fork commit, and none at all are refused.
#
# Used in CI. Needs python3 (3.11 or later, as the workflow's runner).
set -euo pipefail
ROOT="$(git rev-parse --show-toplevel)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

python3 - "$ROOT/compat/templates/pilot-stage2.yml" \
    "$ROOT/tests/fixtures/compat-gate/corpus.json" "$WORK" <<'PY'
import json
import os
import subprocess
import sys

template_path, corpus_path, work = sys.argv[1:4]

# The parse step's script: the heredoc after `python3 - <<'PY'`, with the
# indentation of the YAML block it sits in removed, as the runner sees it.
lines = open(template_path, encoding="utf-8").read().split("\n")
starts = [i for i, line in enumerate(lines) if line.strip() == "python3 - <<'PY'"]
if len(starts) != 1:
    sys.exit(f"expected one `python3 - <<'PY'` in {template_path}, found {len(starts)}")
indent = lines[starts[0]][: len(lines[starts[0]]) - len(lines[starts[0]].lstrip())]
script = []
for line in lines[starts[0] + 1 :]:
    if line == indent + "PY":
        break
    if line.strip() and not line.startswith(indent):
        sys.exit(f"a line of the parse step's script leaves its block: {line!r}")
    script.append(line[len(indent) :])
else:
    sys.exit("the parse step's script has no closing `PY` line")
script = "\n".join(script) + "\n"

corpus = json.load(open(corpus_path, encoding="utf-8"))


def judge(name, envelope, outcome="success", fork_sha=corpus["commit"]):
    """Run the script on `envelope` (None: no file) as the workflow does;
    return "scores" or "refused"."""
    case_dir = os.path.join(work, str(judge.count))
    judge.count += 1
    report_dir = os.path.join(case_dir, "target", "lihaaf-compat")
    os.makedirs(report_dir)
    if envelope is not None:
        with open(os.path.join(report_dir, "compat-report.json"), "w", encoding="utf-8") as f:
            json.dump(envelope, f)
    output_file = os.path.join(case_dir, "github-output")
    env = dict(os.environ, COMPAT_OUTCOME=outcome, FORK_SHA=fork_sha, GITHUB_OUTPUT=output_file)
    run = subprocess.run(
        [sys.executable, "-"], input=script, text=True, cwd=case_dir, env=env, capture_output=True
    )
    outputs = {}
    if os.path.exists(output_file):
        for line in open(output_file, encoding="utf-8"):
            key, _, value = line.rstrip("\n").partition("=")
            outputs[key] = value
    if run.returncode == 0 and outputs.get("scoreable") == "true":
        return "scores"
    if run.returncode == 1 and outputs.get("scoreable") == "false" and "::error::" in run.stdout:
        return "refused"
    sys.exit(
        f"{name}: the script neither scored nor refused it (exit {run.returncode}, outputs "
        f"{outputs}):\n{run.stdout}{run.stderr}"
    )


judge.count = 0

failures = 0
checked = 0


def expect(name, wanted, got):
    global failures, checked
    checked += 1
    if got != wanted:
        failures += 1
        print(f"FAIL: {name}: expected {wanted}, got {got}")


for case in corpus["cases"]:
    expect(case["name"], case["verdict"], judge(case["name"], case["envelope"]))

scoring = next(case["envelope"] for case in corpus["cases"] if case["verdict"] == "scores")
expect("an envelope the compat step did not write", "refused",
       judge("not written", scoring, outcome="failure"))
expect("an envelope for another fork commit", "refused",
       judge("stale", scoring, fork_sha="f" * 40))
expect("no envelope at all", "refused", judge("missing", None))

print(f"pilot gate corpus: {checked - failures}/{checked} judged as expected")
sys.exit(1 if failures else 0)
PY
