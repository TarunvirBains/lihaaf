# lihaaf release playbook

General publish steps and the per-release checklist.

## General publish steps

These steps apply to every release and should be followed in order.

1. **Verify all milestone issues are closed.** Check the GitHub milestone
   for the target version; every issue must be either closed or explicitly
   moved to a future milestone with user authorization.

2. **Verify CI is fully green on the release branch.** All check suites
   must pass — do not publish with a failing CI lane.

3. **Bump `Cargo.toml` version.** Change the pre-release version (for
   example `version = "X.Y.Z-beta.N"`) to the target release version
   (`version = "X.Y.Z"`). Commit with message
   `chore(release): bump version to X.Y.Z`.

4. **Update `CHANGELOG.md`.** Move the `## [Unreleased]` section contents
   into a new dated section (e.g. `## [X.Y.Z] — YYYY-MM-DD`). Leave an
   empty `## [Unreleased]` section at the top for post-release commits.

5. **Merge the release branch to `main` via PR.** Require all reviewers and
   CI to pass before merging. Do not push directly to `main`.

6. **Tag the release commit.** After merge: `git tag vX.Y.Z <sha>` and
   `git push origin vX.Y.Z`. The tag triggers the crates.io publish workflow
   if one is wired; otherwise continue to step 7.

7. **`cargo publish --dry-run`.** Run from the repo root against the tagged
   commit. All warnings are treated as errors at publish time; the dry-run
   catches them locally first.

8. **`cargo publish`.** With an active crates.io login (`cargo login`).
   Publishes are irreversible (yank ≠ delete) — verify the dry-run output
   before this step.

9. **Verify docs.rs build.** After crates.io indexes the crate (usually
   within a few minutes), confirm the docs.rs build succeeds and the crate
   page renders the README and API docs correctly.

10. **Close the GitHub milestone.** Mark the milestone closed after the
    crate is live on crates.io.

---

## Release checklist

Work through this list for every release, with `X.Y.Z` standing for the
version being published.

- [ ] All issues in the release's milestone closed (verify current status
      on GitHub before publishing)
- [ ] CI fully green on the release branch (no failing lanes), including
      every release-toolchain lane (Rust 1.95 through 1.100) and the
      integration corpus's exact exit status
- [ ] `Cargo.toml` `version` bumped from `X.Y.Z-beta.N` to `X.Y.Z`
- [ ] `CHANGELOG.md` `[Unreleased]` section converted to
      `[X.Y.Z] — YYYY-MM-DD`
- [ ] `cargo publish --dry-run` clean (run from repo root, zero warnings)
- [ ] crates.io login active (`cargo login`)
- [ ] docs.rs build clean (`RUSTDOCFLAGS="-D warnings" cargo +stable doc --no-deps --all-features`)
- [ ] README renders correctly on crates.io (no broken intra-doc links,
      code blocks display as expected)
- [ ] Git tag `vX.Y.Z` pushed after merge to `main`
- [ ] docs.rs page live and showing the correct crate summary and README
- [ ] GitHub milestone `vX.Y.Z` closed

### Pre-publish verification commands

```bash
# Format
cargo fmt --all -- --check

# Lint (jobs=2 to stay within WSL2 RAM budget)
cargo clippy --all-targets --jobs 2 -- -D warnings
cargo clippy --all-targets --all-features --jobs 2 -- -D warnings

# Published text: no review or build-process vocabulary anywhere
bash scripts/check-public-docs.sh --all

# Library unit tests (safe on WSL2 — does NOT run OOM-prone integration tests)
cargo test --lib --jobs 2

# Docs — must build clean; broken intra-doc links fail docs.rs at publish
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --jobs 2
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features --jobs 2
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --document-private-items --jobs 2

# The files that ship, then the dry run
cargo package --list

# Publish dry-run
cargo publish --dry-run
```

> **WSL2 OOM warning:** Do NOT run `cargo test --all-features`,
> `cargo test --test cli_mode_errors`, `cargo test --test cleanup_dirty_worktree`,
> `cargo test --test baseline_conservative`, or `cargo lihaaf --compat ...`
> locally. These spawn subprocesses or link large binaries and will crash
> WSL2. CI handles them.
