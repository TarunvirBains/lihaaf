# Compat-mode pilots

Operational reference for the lihaaf compat-mode pilot ladder. See
`docs/compatibility-plan.md` §4 for the spec and §5 for the gate
contract.

## Enrolled pilots

Six crates are on the stage-2 ladder. None are stage-3 enrolled in
`compat/baseline.toml` yet — that table is empty.

| upstream crate | pilot fork |
| --- | --- |
| `cxx` | <https://github.com/TarunvirBains/cxx-lihaaf-pilot> |
| `serde_json` | <https://github.com/TarunvirBains/serde-json-lihaaf-pilot> |
| `anyhow` | <https://github.com/TarunvirBains/anyhow-lihaaf-pilot> |
| `thiserror` | <https://github.com/TarunvirBains/thiserror-lihaaf-pilot> |
| `derive_more` | <https://github.com/TarunvirBains/derive_more-lihaaf-pilot> |
| `axum-macros` | <https://github.com/TarunvirBains/axum-lihaaf-pilot> (workspace member; the job passes `package: axum-macros`) |

All six forks are owned by `TarunvirBains`. Naming convention:
`TarunvirBains/<upstream>-lihaaf-pilot`, where `<upstream>` is the
upstream crate, or its repository for a workspace member
(`axum-lihaaf-pilot` hosts `axum-macros`). The orchestrator at
`.github/workflows/refresh-pilots.yml` declares one explicit job per
fork (matrix expressions are forbidden in `jobs.<job_id>.uses`).

## Pilot ladder (compatibility-plan.md §4)

1. **Stage 1** — fork exists. One-time
   `gh repo fork upstream/<crate> --fork-name <crate>-lihaaf-pilot --clone=false`.
   The fork lands in the authenticated user's namespace
   (`TarunvirBains/...`). Do NOT pass `--org TarunvirBains`; `--org`
   takes an actual GitHub organization, and `TarunvirBains` is a
   personal account.
2. **Stage 2** — fork's CI produces a §3.3 envelope per run. This is
   what `compat/templates/pilot-stage2.yml` enables. The template reads
   only an envelope its own run wrote (the run deletes any earlier
   report first, and the envelope's `commit` must be the checked-out
   fork commit), checks it the way the §5 gate does, and needs lihaaf
   0.3.0 or later, the first release to record the per-fixture evidence
   (`fixtures`) it checks.
3. **Stage 3** — PR to this repo adds `[<crate-name>] n_max = <count>`
   to `compat/baseline.toml`. The ladder is complete when EVERY
   enrolled pilot fork has a merged stage-3 row.

## Execution-context essentials (read before debugging)

A cross-repo reusable workflow runs in the CALLER's run context, not
the called repo's. For this project that means, for every refresh
invocation:

- `github.repository` evaluates to `TarunvirBains/lihaaf`, not the
  pilot fork. `actions/checkout` in `pilot-stage2.yml` therefore
  receives an explicit `repository:` input (the orchestrator passes
  `fork_repo`).
- Workflow logs and uploaded artifacts appear in **lihaaf's Actions
  tab**, not each fork's Actions tab. `gh run download` examples
  below pass `--repo TarunvirBains/lihaaf`.
- The fork's resolved HEAD SHA is recorded via the native `commit`
  output of `actions/checkout` (no separate `git rev-parse` step) and
  threaded into the §3.3 envelope via `cargo lihaaf --compat-commit
  "$FORK_SHA"`. Stage-3 PR reviewers reproduce from envelope alone.

### Public-only forks

Pilot forks MUST be public repositories. The orchestrator's
GITHUB_TOKEN is scoped to `TarunvirBains/lihaaf` only; cross-repo
`actions/checkout` against a private fork returns 403 because that
token carries zero scope on the fork repo. Every fork listed above is
a fork of a public upstream repository, so it defaults to public.
Verify each fork's **Settings → General → Danger Zone** shows
"Public repository" before enrolling.

Private forks are not supported: they need a PAT-based dispatch
design (the orchestrator would need a PAT scoped across each fork,
with the corresponding rotation procedure).

## One-time fork setup

For each new pilot fork:

1. **Fork the upstream crate** (one-time):

   ```bash
   gh repo fork upstream/<crate> \
       --fork-name <crate>-lihaaf-pilot \
       --clone=false
   ```

   The fork lands at
   `https://github.com/TarunvirBains/<crate>-lihaaf-pilot`.

2. **Copy the stage-2 template** into the fork (one-time):

   ```bash
   cd /tmp && gh repo clone TarunvirBains/<crate>-lihaaf-pilot
   cd <crate>-lihaaf-pilot
   mkdir -p .github/workflows
   cp /path/to/lihaaf/compat/templates/pilot-stage2.yml \
       .github/workflows/pilot-stage2.yml
   git add .github/workflows/pilot-stage2.yml
   git commit -m "ci: add lihaaf compat stage-2 reusable workflow"
   git push origin main
   ```

3. **Enable cross-repo `workflow_call` access** from
   `TarunvirBains/lihaaf`. This is required for BOTH public and
   private forks — the "Allow access" gate is independent of fork
   visibility. In the fork repo:

   `Settings -> Actions -> General -> Access` -> verify that
   `workflow_call` invocations from `TarunvirBains/lihaaf` are
   permitted. The simplest setting is
   "Accessible from repositories owned by the user 'TarunvirBains'",
   or specifically permit `TarunvirBains/lihaaf`.

4. **Pin the cross-repo `uses:` SHA** in the orchestrator (one-time
   per fork) — see the "SHA-rotation workflow" section below.

5. **Add the fork to the orchestrator** by declaring a new job in
   `.github/workflows/refresh-pilots.yml` in this repo (PR-reviewed
   change — pilot enrollment is intentionally not dynamic). The new
   job mirrors the existing ones; the `fork_repo`,
   `pilot_name`, and `uses:` paths change per fork. Matrix
   expressions are forbidden in `jobs.<job_id>.uses`, so each fork is
   its own job.

## SHA-rotation workflow

Cross-repo reusable workflows should be SHA-pinned (per
https://docs.github.com/en/actions/security-guides/security-hardening-for-github-actions),
and every `uses:` line in the orchestrator is. A newly enrolled fork
can start on `@main` until its first `pilot-stage2.yml` commit
exists — a SHA that does not exist cannot be pinned.

When a fork lands its first copy of `pilot-stage2.yml` (or when the
lihaaf template updates and the fork copies the new version), the
SHA needs to be rotated in the orchestrator:

1. User copies `compat/templates/pilot-stage2.yml` (latest from
   lihaaf main) into the fork's `.github/workflows/pilot-stage2.yml`.
2. User commits and pushes to the fork's `main`.
3. User reads the commit's SHA:

   ```bash
   cd <fork-clone>
   git rev-parse HEAD
   ```

4. User opens a PR to `TarunvirBains/lihaaf` updating
   `refresh-pilots.yml`'s `uses:` line for that fork to
   `@<SHA>`.
5. When the lihaaf template itself updates (e.g., a hardening
   change), each fork copies the new template, commits, and
   the user opens a follow-up PR to lihaaf updating the SHA.

Why a temporary `@main` is acceptable:

- The user owns every pilot fork. The threat model is "user's GitHub
  credentials are compromised", which would compromise BOTH the
  orchestrator and any pinned SHA strategy.
- The follow-up "pin SHAs after fork setup" task is naturally
  bounded and one-time per fork.

## Running a refresh

Manual only (workflow_dispatch).

1. Navigate to <https://github.com/TarunvirBains/lihaaf/actions> ->
   "refresh pilots (stage-2 cross-repo)".
2. Click "Run workflow". Optionally override `lihaaf_version`
   (default pins to the version released alongside this PILOTS.md
   revision).
3. The orchestrator dispatches parallel jobs — one per pilot
   fork. Each job invokes the fork's `pilot-stage2.yml` via
   cross-repo `workflow_call`. The called workflow runs in the
   orchestrator's run context but checks out the fork via
   `repository: ${{ inputs.fork_repo }}`.

Independent jobs (no `needs:`): one fork's failure does not cancel
the others. Inspect each pilot job in the orchestrator's
Actions run.

## Inspecting results

Every pilot's logs and artifacts live in lihaaf's Actions tab
under one orchestrator run.

1. Open <https://github.com/TarunvirBains/lihaaf/actions> -> the
   most recent "refresh pilots (stage-2 cross-repo)" run.
2. Each job (`refresh-cxx`, `refresh-serde-json`, `refresh-anyhow`,
   `refresh-thiserror`, `refresh-derive_more`, `refresh-axum-macros`)
   shows:
   - the step summary table (fork SHA, mismatch_count, exit codes,
     and whether the run can score);
   - the envelope artifact
     (`compat-envelope-<pilot-name>-<run-id>`), 30-day retention.
3. To pull an envelope locally for review:

   ```bash
   gh run download <run-id> \
       --repo TarunvirBains/lihaaf \
       --name compat-envelope-<pilot-name>-<run-id> \
       --dir /tmp/envelope-<pilot-name>
   ```

   `<pilot-name>` is one of `cxx`, `serde-json`, `anyhow`,
   `thiserror`, `derive_more`, `axum-macros`. Artifact names include
   `<pilot-name>` because all shards share the orchestrator's
   `github.run_id` and `actions/upload-artifact@v4.6.2` (the SHA
   pinned in `pilot-stage2.yml`) rejects duplicate names within a run.

## Opening a stage-3 PR

After a fork produces a clean envelope:

1. **Review the envelope** at
   `/tmp/envelope-<pilot-name>/compat-report.json`.
   - `errors` must be empty.
   - `fixtures` lists every recognized fixture with both sides'
     results; none may be `incomplete`, and the counts,
     `mismatch_count`, `mismatch_examples`, and `excluded_fixtures` are
     derived from it (the gate checks that they match).
   - `results.baseline.pass + .fail` should equal
     `results.lihaaf.pass + .fail` (or the delta accounted for by
     `excluded_fixtures` — see `compat/KNOWN_DIFFS.md`).
   - Each exit code must agree with its own side's `fixtures` entries:
     `results.lihaaf.exit_code` is the one lihaaf's verdicts imply (the
     most severe verdict's code, `0` exactly when every run fixture is
     `OK` or `BLESSED`), and `results.baseline.exit_code` is `0` exactly
     when trybuild failed no recognized fixture. The two need not be
     equal: a fixture both sides fail is a match, and one only lihaaf
     fails is a mismatch that counts against `n_max`.
   - `commit` should be the fork's HEAD SHA at the time of the run
     (passed to lihaaf via `--compat-commit`). This is the SHA
     reviewers reproduce against.

   The run's step summary does these checks for you: it proposes a row
   only when they hold.
2. **Pick `n_max`** >= `results.mismatch_count`. Picking exactly
   `mismatch_count` is the strictest gate; picking a small headroom
   (e.g. `mismatch_count + 2`) is acceptable per §5 review.
3. **Open a PR** to `TarunvirBains/lihaaf` adding the row:

   ```toml
   [<crate-name>]
   n_max = <chosen-count>
   ```

   Use the upstream crate's `[package].name` exactly as it appears in
   the envelope's `crate_name` field — that is the §5 gate's
   baseline.toml key.

4. **Reference the envelope artifact URL** in the PR body so
   reviewers can reproduce. Include the `lihaaf_version` and `commit`
   fields from the envelope.

## Operational notes

### Trigger surface

The orchestrator at `.github/workflows/refresh-pilots.yml` triggers
on **`workflow_dispatch` only**. There is NO `pull_request` /
`pull_request_target` trigger. Reasoning:

- A PR-triggered cross-repo `workflow_call` would expose
  orchestrator inputs (and the orchestrator's GITHUB_TOKEN) to PR
  authors. Manual `workflow_dispatch` requires `repo` write scope,
  which PR authors don't have — so the dispatch surface stays gated
  to maintainers.
- Drift detection is manual (Mondays-after-release cadence, or
  ad-hoc on lihaaf releases). A `schedule:` trigger can be added
  once the dispatch surface has been re-audited under load.

### Per-pilot vs aggregated summary

The orchestrator does not aggregate per-pilot output. Matrix-job
outputs in GitHub Actions retain only the LAST matrix entry's
values (silent overwrite); separate jobs sidestep this but a clean
cross-pilot summary still needs either an artifact-collection step
or a downstream JS aggregation, both of which are fragile enough
that the orchestrator does without them.

Operators inspect each job's step summary in the orchestrator's
Actions run. Each pilot's step summary includes a ready-to-paste
TOML row for the stage-3 PR only when the envelope is from that run,
shows a complete comparison, and has exit codes the gate accepts, so a
missing, stale, or incomplete envelope never produces a TOML row. A run
whose envelope is missing, stale, malformed, or incomplete fails its
job; a complete one with an exit code that disagrees with its own side's
per-fixture results passes with a warning and no row.

### Auth

Each cross-repo `workflow_call` shard runs in the ORCHESTRATOR's run
context (`TarunvirBains/lihaaf`). The GITHUB_TOKEN available to the
called workflow is the orchestrator's, scoped by the orchestrator's
`permissions: contents: read` block. No PAT required for any of the
pilots; every fork is owned by `TarunvirBains`, so cross-org
governance does not apply.

### Not yet supported

- **Windows runner**: the KNOWN_DIFFS Windows-cleanup divergence is
  open, so stage-2 runs `ubuntu-24.04` only.
- **Scheduled refresh**: `schedule: - cron: '0 6 * * 1'` is the
  intended cadence (Mondays 06:00 UTC), gated on the
  dispatch-surface audit above.
- **Aggregated summary**: a downstream summarize job could re-download
  each pilot's envelope artifact and emit a single-page summary,
  designed around the Actions matrix-output limits.

### Exit codes no longer need to agree (issue #80)

The gate used to require both exit codes to be `0`, or both to equal a
row's `expected_exit_code`. trybuild's `cargo test` exits 101 when a
fixture fails while lihaaf exits with the code of its most severe
verdict (`1` for `SNAPSHOT_DIFF`), so a pilot with any failing fixture
could not score at all, and per-side expectations were not supported
(issue #80). The gate now checks each side's exit code against that
side's own per-fixture results instead, so fixture-level differences
count against `n_max`. `compat/baseline.toml` no longer accepts
`expected_exit_code`; a row that sets it is rejected with a message
saying to remove it.
