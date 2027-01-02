# CI task selection with moon

CI runs only the checks a change can affect. The selection is made by
[moon](https://moonrepo.dev) (moonrepo), a task runner with affected
detection; the version is pinned in `.prototools` (`moon = "..."`, install with
`proto install moon` or the release binary of that version). CI installs that
version too: every `setup-toolchain` step sets `auto-install: true`, which
installs moon through `proto install` instead of downloading the latest. Plain `cargo`
still works for everything; moon only decides which `cargo` (and shell)
commands to run.

## Projects and tasks

| Project | Where it comes from | Tasks |
|---|---|---|
| every Cargo package at `*/`, `verdict/*/`, `verdict/kernels/*/` | its `Cargo.toml` (`.moon/workspace.yml` globs) | `lint` (`cargo clippy -p <crate> --all-targets --all-features -- -D warnings`), `test` (`cargo nextest run -p <crate>`, below), `doctest` (`cargo test --doc -p <crate>`; not in the binary-only `signal`, `insight`, `cli`), from `.moon/tasks/rust.yml` |
| `telemetry` | as above | also `test-kafka`, `test-collector-down` |
| `analyst` | as above | `test` also needs signal's migrations as input; no task is retried. The latency test `the_latency_of_a_decision_stays_far_under_the_budget` warms up before measuring and asserts p99 < 10 ms locally; when `CI` is set it asserts p50 < 10 ms and p99 < 100 ms, because a runner still flushing a cold build stalls disk and CPU |
| `verdict/kernels/sample` | as above | also `wasm`: clippy and release build of `verdict-sdk`/`verdict-sample` for `wasm32-unknown-unknown`; inputs `verdict/sdk/**`, `verdict/kernels/**` |
| `verdict/bench` (own Cargo workspace) | as above | `fmt`, `lint`, `lint-wasm`, `build`, `build-wasm`, `test` (`cargo test --workspace`, doctests included) |
| `verdict/template` (own Cargo workspace) | as above | `fmt`, `lint`, `test` (`cargo test`), `build-wasm` |
| `root` | `moon.yml` at the root | `fmt` (`cargo fmt --all -- --check`), input: every file, so it runs on every change |
| `verdict/prep` | listed in `.moon/workspace.yml` | `syntax` (`bash -n`), `test` (`test_entrypoint.sh`; also reads `verdict/sdk`, `verdict/template`, `infra/agents/analyst.md`) |
| `conductor/deploy` | listed | `shellcheck`, `test` (`entrypoint-test.sh`), `isolation` (`review-isolation-test.sh`; needs the switch helper installed with sudo and setcap first, so `moon ci` leaves it out and a separate job runs it; it refuses to start without `REVIEW_ISOLATION_SANDBOX=1`, which only CI and its throwaway container set) |
| `infra/charts/nexus/prometheus` | listed | `rules` (`test-rules.sh`): `promtool check rules` and `promtool test rules` of the three test files in parallel, with promtool 3.15.0 from `scripts/ci/promtool.sh` (pinned SHA-256, cached; `docs/guides/metrics.md`, "Alert tests"); inputs `rules/**`, `test-rules.sh`, the chart's `Chart.lock` (its kube-prometheus-stack version, whose `values.yaml` is downloaded), `scripts/ci/promtool.sh` |
| `release/nexus`, `release/conductor`, `release/analyst-prep` | listed (`infra/release/<image>/`) | `image`: a marker that runs nothing and never in CI; it decides which images a merge releases (`docs/guides/releases.md`) |

Every Cargo package also has `code`, a marker task like `image` (`runInCI:
false`, runs `true`): its inputs are the crate's `code` file group (`src/**`,
`Cargo.toml`, `build.rs`, `migrations/**`, `proto/**`) and it depends on the
`code` of the crates below. `moon ci` never runs it; only the release
selection reads it.

Project ids are the folder paths (`verdict/sdk`, `conductor/deploy`); the Rust
toolchain plugin adds the package name as an alias (`$projectAlias`, used in
`cargo -p`). `moon query projects` and `moon task <id>:<task>` show the result.

All Rust tasks use one target directory: `CARGO_TARGET_DIR` from the
environment, else `<repo>/target`. moon never caches or restores `target/`
(no task has outputs, and task caching is off), and Postgres settings
(`DATABASE_URL`, `TEST_DATABASE_URL`) come from the environment.

## How selection works

1. **Files to tasks.** A task is affected when a touched file matches its
   inputs. A Rust task's inputs are its project folder plus the run-everything
   files below. A file in a nested project (`conductor/deploy/`) is excluded
   from the outer crate's inputs except for the files its tests read.
2. **Crates to dependents.** The Rust plugin reads each project's
   `Cargo.toml` and turns every `path = ...` dependency (normal, dev, build,
   per target, `workspace = true`) into a project dependency. Every task of a
   Rust project depends on the `lint` of the projects it depends on
   (`deps: ['^:lint']` on `lint` and `test` in `.moon/tasks/rust.yml`, and on
   the project tasks that extend them or declare it; not `implicitDeps`,
   which moon would also inject into `code`), and `--include-relations --downstream deep`
   adds every task above an affected `lint`, transitively. So a change to
   `model` selects `verdict/bench`, which reaches `model` only through
   `analyst`. A change seen only by tests (a migration read by another crate's
   tests) affects those tests, not the crates above them.
3. **Nothing upstream.** `--upstream none` keeps those deps from running: they
   express "depends on", not "must run first".

The command CI runs is `scripts/ci/moon-ci.sh`:

```bash
git diff --name-only --no-renames $(git merge-base origin/main HEAD) HEAD |
  moon ci --stdin --include-relations --downstream deep --upstream none
```

`moon ci` runs every affected task with `runInCI` (all but
`conductor/deploy:isolation`). `MOON_BASE`/`MOON_HEAD` change the range; extra
arguments go to `moon ci` (targets such as `:test`, `--job`/`--job-total`).
`MOON_CI_ALL=<reason>` runs every task. `MOON_CI_IGNORE_CI_CHECKS=1` also runs
tasks with `runInCI: false` (through `moon exec --ci --ignore-ci-checks` with
the same flags, as `moon ci` has no such option); the isolation job uses it.

**When in doubt, everything.** The script runs `moon ci --force` (every task)
when the base or head is missing, they have no merge base (a shallow clone or
a missing fetch), the diff is empty, or moon fails before it starts a task. It
never runs nothing.

Do not decide what runs from `moon query tasks --affected`: it can disagree
with what `moon run --affected` executes in CI (moon issue 2706). The tests
and the workflow's plan read what moon actually ran from its report, which
`moon-ci.sh` keeps in `.moon/cache/moon-ci/report.json` with `mode` and
`touched`.

## The workflow

`.github/workflows/ci.yml`, on every pull request, every push to main, a
manual run and every night:

| Job | What it does |
|---|---|
| `plan / fmt` | Light (no Postgres, no system packages, no Rust cache). `scripts/ci/ci-range.py` decides the range for every job (`MOON_BASE`, or `MOON_CI_ALL` with the reason; passed on as job outputs, and shown in the summary under "range"). `scripts/ci/moon-plan.sh` lets `moon-ci.sh` choose as the real run will, then runs it in the stubbed copy (`scripts/ci/stub-workspace.sh`, the selection test's copy) and reads moon's report: does anything beyond the light tasks run (`heavy`), does `conductor/deploy:isolation` (`isolation`)? It splits the planned targets into shards (`shards`, below), and says whether the run builds dependencies from scratch (`cold`). The light tasks are `root:fmt` and `infra/argocd:coverage` (rustfmt and python3 only); when only they run, they run here and no shard starts. Any error means both are true and one shard, `all`, runs what `moon-ci.sh` chooses. |
| `moon config checks` | `cargo update --workspace --locked` (`Cargo.lock` is up to date), `check-moon-graph.py`, `check-cross-crate-inputs.py`, `check-single-version.py`, `shards.py check`, `test-affected.sh` (which also proves each case's targets land in exactly one shard), `test_ci_range.py`, the release and chart checks. |
| `moon ci (<shard>)` | When `heavy`, one job per shard with a target, in parallel: Postgres and the system packages when the shard needs them, the toolchain, `Swatinem/rust-cache` with the shard's own key, then `scripts/ci/moon-ci.sh <the shard's targets>` with the plan's range. |
| `review session isolation` | When `isolation`: builds and installs the uid-switch helper (sudo, setcap), then `MOON_CI_IGNORE_CI_CHECKS=1 scripts/ci/moon-ci.sh conductor/deploy:isolation`. |
| `image build (<image>)`, `image smoke` | Only on a pull request that changes `CLAUDE_CODE_VERSION` or `.github/actions/**`: see "Image smoke" below. Skipped otherwise. |
| `ci-ok` | `needs:` all of the above, `if: always()`; passes only when each is `success` or `skipped` (one failed or cancelled shard fails the matrix job, and so `ci-ok`). The one check to look at, and the one to require in the `main` ruleset. Its summary has the timing table (below). |

- **Pull request:** `MOON_BASE=origin/<base branch>` (checkout with
  `fetch-depth: 0`), so only the affected tasks run, with deep dependents.
  Every task when it changes a run-everything file of the workflow
  (`FULL_RUN_FILES` in `ci-range.py`, listed below), so a bump of moon in
  `.prototools` runs every task with the new moon. For `Cargo.lock` this adds
  little: it was already an input of every Rust task. What it adds are the
  shell, chart and isolation tasks.
- **Push to main:** only the tasks affected since the last successful main
  run (next section).
- **Every task** (`MOON_CI_ALL`, `moon ci --force`): a manual run
  (`workflow_dispatch`), the nightly run (`schedule`, 02:00 UTC, on main), and
  a pull request or push to main that changes a run-everything file or whose
  range is unknown.
- **A full run of a pull request:** Actions → CI → "Run workflow" on the PR's
  branch (`workflow_dispatch`). Its check runs land on the same commit, so
  conductor's CI gate sees them.
- `moon ci` runs one task at a time (`MOON_CONCURRENCY=1`): parallel cargo
  processes oversubscribe the 4-vCPU runner and break wall-clock tests, and
  cargo parallelises each build itself. nextest's `serial-timing` group
  (below) only keeps the other tests of the same run away from a timing test;
  with 2 and 4 moon tasks at a time (NEX-340) the analyst and chronicle
  latency tests failed, so it stays at 1.
- Each job's summary lists the mode (affected, or everything and why), the
  touched files, the tasks moon ran with result and time, and the tasks it did
  not run (`scripts/ci/moon-summary.py`).

## Shards

The heavy work runs in parallel jobs, one per **shard**, so a run takes as
long as its slowest shard, not the sum. The shards are in
`scripts/ci/shards.json`, with the times that justify each:

| Shard | Projects | Postgres | Rust cache |
|---|---|---|---|
| `analyst` | `analyst` (`lint`, `doctest`, `test-part-1`) | yes | own key |
| `analyst-2` | the target `analyst:test-part-2` | yes | `analyst`'s |
| `analyst-3` | the target `analyst:test-part-3` | yes | `analyst`'s |
| `conductor` | `conductor`, `conductor/deploy` | yes | own key |
| `chronicle-signal` | `chronicle`, `signal` | yes | own key |
| `crates` | `alpha`, `model`, `telemetry`, `insight`, `cli`, `verdict/*` | yes | own key |
| `checks` | `root` (fmt), `infra/argocd`, `infra/charts/nexus/prometheus` | no | none |

- `moon-plan.sh` gives each planned target to the shard that lists it in
  `targets`, else to the shard of its project (`scripts/ci/shards.py assign`), so a shard runs only the affected targets
  of its projects, and a shard with none does not start. In the everything
  mode every target is planned. `moon-ci.sh` passes `--upstream none` in both
  modes, so a target's `^:lint` deps, which belong to other shards, are not
  run twice.
- Each shard restores and saves its own `rust-cache` (`prefix-key: v1-moon`,
  `key: <shard>`, or its `cache`), only the dependencies of its crates. As before, only a run
  of every task on main saves it, so an affected-only run never overwrites a
  complete cache with a partial one.
- **A new crate or project** goes into one shard's `projects`.
  `shards.py check` (job `moon config checks`) fails until every project with
  a CI task is in exactly one shard. Until then its targets run in the
  default shard (`crates`) with a warning. A new shard needs only an entry
  (`name`, `projects` or `targets`, `postgres`, `rust`, `why`, and `cache` to
  share another shard's rust-cache key); keep each under about 2.5 minutes of
  build plus test.
- **analyst's tests run in three parts.** `analyst:test` (the whole suite, for
  `moon run analyst:test`) has `runInCI: false`; CI runs `analyst:test-part-1`,
  `-2` and `-3` instead (`analyst/moon.yml`, nextest's `--partition
  count:1/3` to `count:3/3`, every third test of each binary), in the shards
  `analyst`, `analyst-2` and `analyst-3`. Each builds the test binaries; together
  they run exactly the tests of `analyst:test`. One crate's tests in one
  shard took longer than the 5-minute target allows.

**The 5-minute target.** A run, from its start to `ci-ok`, should take at most
5 minutes with a warm cache. `ci-ok`'s summary has each shard's wall time,
setup (from the job's start in the Actions API, so starting the Postgres
container counts, until `moon ci` starts) and slowest task, and the run's wall time
(`scripts/ci/shard-report.py`). A run over 5 minutes gets a warning
annotation naming the slowest shard and task; it never fails the run. A run
that changes `Cargo.lock`, `rust-toolchain.toml` or `.cargo/config.toml`
builds every dependency from scratch and is exempt (`cold`, a notice instead).

## Image smoke

The release builds `nexus-conductor` and `nexus-analyst-prep` and checks them
before it publishes them, but that is after the merge. A pull request that
changes `CLAUDE_CODE_VERSION` in either Dockerfile, or the actions below (step `Claude Code version`
of `plan`, against the merge base) therefore builds both for arm64 in the jobs
`image build (conductor)` and `image build (analyst-prep)`, and runs the
release's checks on them: the version `claude --version` prints, the toolchain,
conductor, the review session's boundary, and `verdict/prep/smoke.sh`.

- Build and checks are the composite actions `.github/actions/conductor-image`
  and `.github/actions/analyst-prep-image`, which the two release workflows use
  as well, then push. The release workflows themselves cannot be called from a pull
  request: they use the `production` environment and the Docker Hub secrets.
- The jobs have no secret, publish nothing, and read the release's build
  cache without writing to it.
- The check **`image smoke`** is green when both passed. `ci-ok` needs it, so
  conductor's gate and the auto-merge (`docs/guides/releases.md`) wait for it. On
  any other pull request it is skipped, which counts as passing.
- Such a run takes longer than the 5-minute target above, because of the images.

## Tests with nextest

A crate's `test` task runs [cargo-nextest](https://nexte.st)
(`cargo nextest run -p <crate>`): every test is its own process, and the tests
of all the crate's binaries (unit tests, each `tests/*.rs`) run in parallel.
`cargo test` ran the binaries one after another, so a crate with many
integration-test files waited on each binary's slowest test in turn. Targets
and features are the same as `cargo test -p <crate>` (default features; the
`--all-features` runs are `telemetry:test-kafka` and clippy). nextest does not
run doctests, so every crate with a library has a `doctest` task as well.

Configuration: `.config/nextest.toml`, an input of every crate's `test` task, so
a change to it runs all of them.

- **`serial-timing`**: the tests whose assertion is an upper bound on wall
  time (a p50/p99 or an elapsed time under a second). They run one at a time,
  and each takes every test thread (`threads-required = "num-test-threads"`),
  so nothing else of the run runs beside them. A new test like that goes into
  the filter there; a test that only waits for something (an elapsed time of
  5 s or more, a lower bound) does not need to.
- **`ci` profile** (`NEXTEST_PROFILE=ci` in `ci.yml`): no fail-fast, no
  retries (a flaky test fails), tests over 30 s reported as slow, JUnit in
  `target/nextest/ci/junit.xml`.
- Each test being a process also means a test cannot rely on a `static` that
  another test set, and environment variables set by a test stay in its own
  process. Databases are per test already (`#[sqlx::test]`, and chronicle's
  `TestDb` names each database after the process id and a counter).

CI installs a pinned nextest with `taiki-e/install-action` (a prebuilt,
checksum-verified binary). Locally, `moon run <crate>:test` needs it too:

```bash
cargo install cargo-nextest --locked     # or the prebuilt binary: https://nexte.st/docs/installation/pre-built-binaries/
cargo nextest run -p analyst             # what the moon task runs
cargo nextest run -p analyst -E 'test(/latency/)'   # a filter
cargo test -p analyst                    # still works, binaries one after another
```

## What a push to main runs

Main CI is kept, although every change was tested in its pull request, for
three reasons:

1. **It gates releases.** `release-auto.yml` releases only after CI succeeded
   on a push to main (`docs/guides/releases.md`). Until the `main` ruleset
   requires `ci-ok`, a red pull request can be merged, and main CI is the only
   gate.
2. **It verifies merges.** Two pull requests that each pass can break `main`
   together, because each was tested against the `main` of its own time.
3. **It fills the Rust cache** for pull requests (below).

But it no longer runs everything. `scripts/ci/ci-range.py` sets `MOON_BASE`
to the commit of the **last successful CI run on main**, read from the Actions
API (`GET /repos/<repo>/actions/workflows/ci.yml/runs?branch=main&status=success`,
the workflow has `actions: read`): a run with conclusion `success`, from a
push, the schedule or a manual run (never a pull request run), on main of this
repository, not this run, whose commit is an ancestor of the pushed commit; the
nearest one wins. `moon-ci.sh` then runs the affected tasks of
`<that commit>..<pushed commit>` with deep dependents, as for a pull request.

It does not use the push's own `before`, which is the previous push, not the
last tested commit. The `ci-refs/heads/main-push` concurrency group runs one
push at a time and never cancels a running one, but keeps only the newest
pending run, so a quick series of merges drops runs (shown as cancelled).
A dropped, cancelled or red run never becomes the base, so its commits are in
the next run's range. Without that, a red run followed by a docs-only merge
would pass on fmt alone and release the broken image.

Every task runs instead, with the reason in `.moon/cache/moon-ci/mode` and the
summaries, when:

- `before` is all zeros (a new branch);
- the Actions API cannot be read, or no successful main run's commit is in
  this push's history (a force push, which the ruleset forbids; the first run);
- the clone is shallow (every job checks out with `fetch-depth: 0`), or
  `moon-ci.sh` finds no merge base;
- the diff is empty;
- moon fails before it starts a task;
- the range touches a run-everything file of the workflow: `Cargo.lock`,
  `rust-toolchain`, `rust-toolchain.toml`, `.prototools`, `.moon/**`,
  `.github/workflows/**` (`FULL_RUN_FILES` in `ci-range.py`). A change there can
  affect what every task does, or what the cache holds. The same files make a
  pull request run every task.

An Image Updater commit (one `infra/charts/<ns>/<chart>/values.yaml`) runs only
the light tasks, `root:fmt` and `infra/argocd:coverage`, in the `plan / fmt`
job, plus the always-run `moon config checks`; `moon ci` is skipped.

The selection checks (`check-moon-graph.py`, `check-cross-crate-inputs.py`,
`test-affected.sh`) prove that affected selection is complete; the nightly
full run is the backstop for anything they miss, and it shows as a red `ci-ok`
on the `schedule` run, which never releases.

## The Rust cache

`Swatinem/rust-cache`, prefix `v1-moon`, one key per shard (`key: <shard>`).
Per-crate `cargo test -p` builds dependencies in other feature sets than
`cargo test --all`, so each shard's cache must come from a moon run of every
crate in it. It is saved only on main by a run of **every** task (the nightly
run, a manual run, a push that changes a run-everything file): `save-if`
requires the range's run-everything reason (`ci-range.py`, the plan job's
`all` output), not the plan's mode, which a planning error also sets to
everything. An affected-only main run never saves, so it cannot
store a partial cache.

The key holds the rustc version, `Cargo.lock`, the job and the shard, and rust-cache never
overwrites an exact key hit. A `Cargo.lock` change runs everything on its
merge, which saves a complete cache under the new key at once. A new stable
rustc (the toolchain step installs `stable`) changes the key without a commit;
until the nightly run saves a new one, pull requests restore the previous key
by prefix and build what changed. Workspace crates are not cached.

**No `paths:` filter.** Conductor's CI gate (`conductor/src/review/ci_gate.rs`)
treats a pull request with no check runs as pending and waits up to 2 h for
them. A workflow-level `paths:` filter would leave a docs-only PR with none.
Without it, every PR ends with finished check runs: at least `plan / fmt` and
`ci-ok`, and skipped jobs count as passing.

The old `smoke-test.yml` (chronicle's `smoke_test`, `nordic`, `daily_bars`
and `nordic_live` test targets) and `alert-rules.yml` are gone: those targets
run in `chronicle:test` (`cargo test -p chronicle`, with `TEST_DATABASE_URL`),
and the alert rules in `infra/charts/nexus/prometheus:rules`.

Locally:

```bash
moon run :test :lint --affected --include-relations --downstream deep --upstream none                    # uncommitted changes
moon run :test :lint --affected --base origin/main --include-relations --downstream deep --upstream none  # the branch
MOON_BASE=origin/main scripts/ci/moon-ci.sh                                                              # as CI
```

Without `--include-relations --downstream deep` moon only runs the changed
crate's own tasks, not the crates above it.

## Run-everything files

These are inputs of every Rust `lint` and `test` task (`fileGroups.globals` in
`.moon/tasks/all.yml`), so a change to any of them runs every crate, both
other workspaces, the WASM task and the prep test:

- `Cargo.toml` (root), `Cargo.lock`, `rust-toolchain.toml`
- `.cargo/**`
- `.moon/**`
- `.github/workflows/ci.yml`

`.github/workflows/ci.yml` is also an input of every other task
(`implicitInputs` in `.moon/tasks/all.yml`): the workflow installs what the
non-Rust tasks need too (the review isolation helper, packages, Docker), so a
change to it runs everything, `conductor/deploy:isolation` included.

A `Cargo.lock` change is not narrowed to the crates whose dependencies changed.

## Adding a crate

Add it to the root Cargo workspace. Nothing else: a folder at `*/` or
`verdict/kernels/*/` with a `Cargo.toml` is a project, it inherits `lint` and
`test`, and its `path` dependencies become project dependencies. If it lives
elsewhere, add a glob to `projects.globs` in `.moon/workspace.yml`;
`scripts/ci/check-moon-graph.py` fails until every workspace member is a
project.

## Declaring a cross-crate input

A crate that reads a file from another project's folder at build or test time
has to declare it, or a change there will not run it. Add the path,
workspace-relative with a leading `/`, to that crate's `moon.yml`:

```yaml
tasks:
  test:
    inputs:
      - '/signal/migrations/**/*'
  lint:            # only if the file is compiled in (include_str!, include_bytes!, #[path])
    inputs:
      - '/signal/migrations/**/*'
```

Today: `analyst`, `chronicle` and `insight` tests read `signal/migrations/`
(insight through `#[sqlx::test(migrations = "../signal/migrations")]`); `signal`
compiles in `chronicle/tests/fixtures/mfn/e2e/*.pb`; `verdict-sdk`'s
`tests/wasm_abi.rs` builds `verdict/kernels/sample`; `conductor`'s tests read
`conductor/deploy/reviewer-settings.json` and `conductor/deploy/review-bin/`.

`scripts/ci/check-cross-crate-inputs.py` scans every Rust project for
`include_str!`/`include_bytes!` and `#[path]` (relative to the file),
`sqlx::migrate!("...")`, `#[sqlx::test(migrations = "...")]` and
`CARGO_MANIFEST_DIR` joined with a path (relative to the package), and fails when one resolves outside the project and is not
covered by its inputs. A read that names a wider folder than it uses (the
workspace root, in `wasm_abi.rs`) is narrowed in the script's `NARROWED` table.
Reads it cannot see (a path built at run time, a `cargo build -p` of another
crate) still have to be declared by hand.

## Checks

| Script | Fails when |
|---|---|
| `scripts/ci/check-moon-graph.py` | moon's project dependencies differ from the `path` dependencies in `cargo metadata` (root workspace, `verdict/bench`, `verdict/template`), or a workspace member is not a project |
| `scripts/ci/check-cross-crate-inputs.py` | a file read from another project's folder is not a declared input |
| `scripts/ci/test-affected.sh` | `moon ci`, through `moon-ci.sh`, runs other tasks than expected for a fixed list of touched files (given on stdin, no commits), or does not run everything when the base is unknown, the diff is empty or the clone is shallow; or a push to main, through `ci-range.py` with a canned Actions API answer, runs other tasks than expected (one crate, an Image Updater `values.yaml`, a dropped run, run-everything files, no green run); or the release selection (`scripts/release/release.py affected`) picks other images than expected (cases `release, ...`) |
| `scripts/ci/check-release-projects.py` | a Dockerfile copies a binary or a file that its release project does not cover (`docs/guides/releases.md`) |
| `scripts/ci/check-chart-image-compat.py` (tests: `test_chart_image_compat.py`) | a chart template under `infra/charts/` refers to an absolute path (`/usr/local/bin`, `/usr/local/libexec`, `/usr/local/share`, `/app`) that the image the chart **pins** does not provide (see "Chart and image: two steps") |
| `scripts/ci/check-argocd-chart-coverage.py` (tests: `test_argocd_chart_coverage.py`; moon task `infra/argocd:coverage`) | a chart folder `infra/charts/<ns>/<chart>/` is deployed by no ArgoCD ApplicationSet (and is not on the script's `ALLOWLIST` with a reason) or by both, a generator `directories` entry matches no folder, a generated folder has no `Chart.yaml`, or two folders give the same Application name (`infra/argocd/README.md`) |
| `scripts/ci/test_ci_range.py` | `ci-range.py` picks the wrong base for a push to main (not the nearest green ancestor; a failed, cancelled, pull request, fork or own run counted), or does not run everything when it should |
| `scripts/release/test_release.py` | the release planner's version rules, base or ordering are wrong |
| `scripts/ci/test_claude_code_update.py` | the daily Claude Code and moon bumps (`claude-code-update.yml`, `docs/guides/releases.md`, "Dependency updates") would bump wrongly, lower a version, open a second pull request or bump without a checksum |

`test-affected.sh` works in the scratch copy of `stub-workspace.sh`, where the
moon configuration, `Cargo.toml`s and `Cargo.lock` are real, every other file
is empty, and `cargo`, `docker` and `shellcheck` are stubs, so it builds
nothing (about 10 s). CI runs all of these in the `moon config checks` job, except
`infra/argocd:coverage`, a moon task (inputs `infra/argocd/**` and
`infra/charts/**`) that `moon ci` runs when an ApplicationSet, a chart or the
script changes; `stub-workspace.sh` keeps `infra/argocd/apps/` real so it runs
there too.
Update its expected sets when a project or a dependency changes on purpose.

## Chart and image: two steps

ArgoCD applies a chart as soon as it merges, but an image changes only after a
release tag is pushed, built and picked up by Image Updater. A chart change
therefore runs against the image the chart pins **now**, not the one the same
pull request builds (NEX-297 took conductor down for 35 minutes this way: a new
init container ran a script the pinned image did not have, and Hookdeck does
not retry the webhooks lost meanwhile).

A chart may only rely on what its currently pinned image provides. A change
that needs something new in the image ships in two pull requests:

1. Change the image (Dockerfile, scripts, binaries), merge, release; Image
   Updater bumps the pin.
2. Then change the chart to use it.

The alternative is a template that works with both images (the init container
runs the script only if it exists), acceptable only when the old image really
does not need the step.

`scripts/ci/check-chart-image-compat.py` enforces the file part. For each chart
whose `image.repository` is `lmapwns/nexus`, `nexus-conductor` or
`nexus-analyst-prep`, it reads the pinned tag, finds the git tag (`v<x>`,
`conductor-v<x>`, `analyst-prep-v<x>`), reads the Dockerfile at that tag with
`git show` (no Docker) and collects the last stage's `COPY`/`ADD` destinations,
`-o` outputs and `ln`/`cp`/`mv`/`install` targets. Every such path the chart's
templates mention (comments and `mountPath` lines excluded) must be provided or
be in the script's `BASE_IMAGE_PATHS`. A pinned tag with no git tag is an
error, not a pass; the job checks out with `fetch-depth: 0` for that reason.
The automatic release creates the git tag after it pushes the image, and Image
Updater can commit the chart bump in between, so a missing tag is fetched again
from origin every 10 s for up to 3 minutes before it is an error (NEX-307). It
runs in the `moon config checks` job on every pull request (it is quick), not as
a moon task.

Only the top-level `image.repository`/`image.tag` of a chart is read; an image pinned elsewhere in the values (the analyst chart's `analyst.prepImage`) is not covered.

Not covered: new CLI flags, subcommands or environment variables a chart passes
to a binary the old image does not understand. The two-step rule still applies
to them.
