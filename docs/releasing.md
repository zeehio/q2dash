# Releasing q2dash

This document is the release checklist for q2dash. Follow it in order and do
not skip the CI gates. Releases touch two repositories:

- **q2dash** — the Rust workspace, CLI, Python package and website; releases
  are tagged `vX.Y.Z` and the tag publishes the Python distributions to PyPI.
- **q2dash-assets** — the prebuilt browser runtime bundle embedded by
  `q2dash export` and `q2dash`'s Python wheel; releases are tagged `vX.Y.Z`
  and published by q2dash's **Publish browser assets** workflow.

Use the same `X.Y.Z` for the q2dash-assets tag and the q2dash release unless
there is an explicit reason not to. A version that has already been tagged in
either repository is never reused or moved; if a release was made by mistake,
fix what is needed and publish the next patch version.

## Rules that prevent release mistakes

1. **Never build, copy, commit, tag or push `q2dash-assets` by hand.** The only
   supported way to publish the browser bundle is q2dash's
   `.github/workflows/publish-assets.yml` workflow ("Publish browser assets").
   It builds from a pushed q2dash branch, syncs the bundle, updates the
   q2dash-assets crate version, tests it, commits and tags it, and opens the
   q2dash dependency-bump PR.
2. **Work on a branch and merge through a PR.** Do not tag or release from an
   uncommitted working tree and do not push release changes straight to
   `main`.
3. **Wait for CI before merging or tagging.** A PR is not ready to merge just
   because the code works locally: every required check must be green. Check
   with `gh pr checks <number>`.
4. **A workflow-created PR may have no checks.** PRs opened with the workflow's
   `GITHUB_TOKEN` do not trigger `pull_request` workflows. Close and reopen the
   PR with your own token to trigger CI (or push an empty commit with your
   token), then wait for the checks.
5. **Never tag q2dash before its release PR is merged and green.** The tag push
   itself triggers the Python wheels/sdist build and the PyPI publish job.
6. **Do not rerun or paper over failures.** Fix failures on the branch, push,
   and wait again. If a post-merge run fails only because a runner cancelled a
   job, inspect it and rerun that job; do not assume the release is healthy
   until all publish jobs have finished successfully.

## 1. Prepare and test the change on a branch

Start from an up-to-date `main`:

```sh
git switch main
git pull --ff-only
git switch -c feat/<short-name>
```

Make the change and run the local checks relevant to it:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On memory-limited machines, keep build/test concurrency low (for example
`CARGO_BUILD_JOBS=2` or `jobs = 2` under `[build]` in `~/.cargo/config.toml`).
Do not put Cargo settings in `~/.bashrc`; use `~/.cargo/config.toml`.

For browser runtime changes also run:

```sh
(cd crates/dash-wasm && npm ci && npm test)
```

For Shiny target changes regenerate the demo apps and run both server tests
(`crates/dash-shiny/tests/shiny_server_test.R` and
`crates/dash-shiny/tests/shiny_python_test.py`).

Commit the change, push the branch, and open a PR (or keep the branch ready for
the asset workflow, which creates a PR containing these commits):

```sh
git push -u origin feat/<short-name>
```

## 2. Publish new browser assets (when the bundle changed)

Required whenever `crates/dash-wasm`, `crates/dash-wasm/client`, or the pinned
`ggsql-wasm` version changes, or whenever the bundle needs a fresh release.

1. Pick the release version `vX.Y.Z` and confirm it does not already exist in
   q2dash-assets:

   ```sh
   git ls-remote --tags https://github.com/zeehio/q2dash-assets.git | grep "vX.Y.Z"
   ```

   If it exists, choose the next version; never overwrite or reuse a tag.

2. Trigger the workflow **on your q2dash branch** (not on `main`), with the tag
   and `open_pr=true`:

   ```sh
   gh workflow run publish-assets.yml \
     --ref feat/<short-name> \
     -f tag=vX.Y.Z \
     -f open_pr=true
   ```

   The workflow needs the `Q2DASH_ASSETS_TOKEN` repository secret (a
   fine-grained PAT with `contents: write` on `zeehio/q2dash-assets`). It
   builds `target/dash-assets` from the branch, syncs it into q2dash-assets,
   bumps `q2dash-assets/Cargo.toml` to `X.Y.Z`, runs the q2dash-assets tests,
   commits and pushes `main` plus the tag, and opens a q2dash PR that bumps
   `crates/dash-mcp/Cargo.toml` and `Cargo.lock`.

3. Watch the workflow finish, then inspect the PR it opened (normally
   `chore/q2dash-assets-vX.Y.Z`):

   ```sh
   gh run watch <run-id> --exit-status
   gh pr list --state open
   ```

4. If the PR shows **no checks reported**, trigger CI by closing and reopening
   it with your own credentials:

   ```sh
   gh pr close <number> --comment "Reopening to trigger pull_request CI workflows."
   gh pr reopen <number>
   ```

   Then wait for every check, including all wheel targets, to pass:

   ```sh
   gh pr checks <number> --watch --interval 30
   ```

5. Verify the PR contents before merging: the q2dash-assets tag is the intended
   new version, `crates/dash-mcp/Cargo.toml` pins that tag, and `Cargo.lock`
   points at the matching commit.

## 3. Prepare the release version in q2dash

Do this on the release PR branch (before or after the asset workflow has
opened the combined PR), and push again to trigger CI:

1. Bump the version consistently. At minimum:
   - `Cargo.toml` (`[workspace.package] version`)
   - `crates/dash-python/pyproject.toml` (`[project] version`)
   - `site/index.html` (the displayed version and `pip install q2dash==X.Y.Z`)
   - `CONTRIBUTING.md` if the pinned q2dash-assets tag is mentioned there
   - `Cargo.lock` workspace package versions (run a Cargo check/update so the
     lockfile records the new versions).

2. Search for stale version strings:

   ```sh
   rg -n 'previous-version' --glob '!target/**'
   ```

3. Commit as `chore: release X.Y.Z` and push. If the asset workflow already
   created the PR branch, push the release commit to that PR branch.

4. Wait for the PR checks again and only merge after they are green. Prefer a
   merge commit (the repository keeps the PR history):

   ```sh
   gh pr merge <number> --merge --delete-branch
   git switch main
   git pull --ff-only
   ```

## 4. Tag q2dash and publish

After the release PR is merged and `main` is green:

```sh
git tag -a vX.Y.Z -m "q2dash X.Y.Z"
git push origin vX.Y.Z
```

The tag push triggers the **Python wheels** workflow. On `v*` tags it builds
all wheels and the sdist, smoke-tests them, and runs the `publish` job to PyPI
via trusted publishing.

Verify the release end to end:

```sh
gh run list --limit 10
gh run watch <tag-run-id> --exit-status --interval 30
gh run view <tag-run-id> --json status,conclusion,jobs
pip index versions q2dash
```

Check that:

- the tag workflow's `Publish to PyPI (tags only)` job succeeded;
- PyPI lists the new version;
- CI and GitHub Pages runs for the merged `main` commit succeeded (rerun a job
  only if the failure is a transient runner cancellation and the same commit
  passed in the tag workflow).

## Final checklist

- [ ] Change developed and tested on a branch, with local checks passing.
- [ ] Release version `vX.Y.Z` is new in both q2dash and q2dash-assets.
- [ ] If the browser bundle changed, **Publish browser assets** was run on the
      branch with `tag=vX.Y.Z` and `open_pr=true` (never published by hand).
- [ ] q2dash PR includes the feature change, `chore: release X.Y.Z`, and the
      q2dash-assets `vX.Y.Z` pin bump in `Cargo.toml` + `Cargo.lock`.
- [ ] PR checks (Rust, coverage, Shiny, WASM, sdist and every wheel) passed
      before merging (reopen workflow-created PRs if they had no checks).
- [ ] Release PR merged to `main`; `main` CI and Pages passed.
- [ ] Annotated tag `vX.Y.Z` pushed; tag workflow passed and PyPI shows the
      version.
