# Releases

Every merge to `main` that changes what an image contains releases **that
image, and only that image**, as soon as CI passes on the merge commit. No one
pushes a tag. argocd-image-updater then commits the chart bump and ArgoCD
deploys it.

| Image | Release workflow | Git tag | Contents |
|---|---|---|---|
| `lmapwns/nexus` | `release.yml` | `v<x.y.z>` | `infra/Dockerfile`: every service binary (chronicle, market, earnings, filings, pdmr, nordic-reports, nordic-calendar, nordic-live, saxo_stream, signal, insight, analyst), sqlx-cli, chronicle's migrations |
| `lmapwns/nexus-conductor` | `release-conductor.yml` | `conductor-v<x.y.z>` | `infra/Dockerfile.conductor`: conductor plus the scripts and files from `conductor/deploy/` |
| `lmapwns/nexus-analyst-prep` | `release-analyst-prep.yml` | `analyst-prep-v<x.y.z>` | `infra/Dockerfile.analyst-prep`: `verdict/sdk`, `verdict/template`, `verdict/prep`, `infra/agents/analyst.md` |

## When

`.github/workflows/release-auto.yml` ("Release") starts when the `CI` workflow
**completes successfully on a push to `main`** (`workflow_run`), for that exact
commit. A red CI run releases nothing; the next green one catches up, because
each image is compared with its last successful release, not with the previous
commit. Pull requests never release, and neither does a manual CI run or the
nightly full run (`schedule`): every job's `if:` requires
`workflow_run.event == 'push'`.

Latency from merge to running pod: CI on `main` (only the tasks affected since
the last green main run, so about as long as the pull request's own CI;
everything, 20 to 50 minutes, when the merge changes a run-everything file,
`docs/guides/ci.md`, "What a push to main runs"), the image build (a few minutes; conductor's and analyst-prep's
include smoke checks), argocd-image-updater's poll (about 2 minutes) and the
ArgoCD sync. The target is under 20 minutes, with no human step. Releases go
out at once, also during market hours, and every service in the `nexus` image
restarts on each nexus release.

## What: only affected images

Each image has a moon project, `infra/release/<image>/moon.yml` (ids
`release/nexus`, `release/conductor`, `release/analyst-prep`), with one task,
`image`, which runs nothing and never runs in CI (`runInCI: false`). It exists
so that moon can answer "does this change affect the image?" with the same
project graph CI uses (`docs/guides/ci.md`):

- The project **depends on the crates whose binaries the image contains**, and
  `image` depends on `^:code`. Every Cargo package has a `code` task
  (`.moon/tasks/rust.yml`) whose inputs are its `code` file group and which
  depends on the `code` of every crate it depends on, so moon's crate graph
  (from `Cargo.toml`) adds every transitive dependency.
- **Only code counts.** The `code` file group of a crate is `src/**`,
  `Cargo.toml`, `build.rs`, `migrations/**` and `proto/**`. Its tests, README
  and docs never release anything.
- The task's own inputs are the other files the image is built from:

| Image | Crates (plus everything below them) | Other inputs |
|---|---|---|
| nexus | `chronicle`, `signal`, `insight`, `analyst` (so also `model`, `alpha`, `telemetry`, `verdict-sdk`: `analyst` depends on it) | `infra/Dockerfile`, `.dockerignore`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/**` |
| conductor | `conductor` (so also `telemetry`) | `infra/Dockerfile.conductor`, `.dockerignore`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/**`, `conductor/deploy/**` except its tests, READMEs and `moon.yml` |
| analyst-prep | `verdict/sdk` | `infra/Dockerfile.analyst-prep`, `.dockerignore`, `rust-toolchain.toml`, `infra/agents/analyst.md`, `verdict/template/**` (all of it: the agent edits its tests and `kernel.json` too, and its `Cargo.lock` decides the vendored crates), `verdict/prep/**` except `README.md`, `test_entrypoint.sh` and `moon.yml` |

So:

- `Cargo.lock`, the root `Cargo.toml` or `.cargo/**` changed: nexus and
  conductor (moon cannot narrow a lock file change per crate). Not
  analyst-prep: it builds nothing from the root workspace.
- `rust-toolchain.toml` changed: all three.
- `verdict/sdk/src` changed: analyst-prep **and nexus** (the analyst binary
  links `verdict-sdk`).
- `infra/charts/**`, `docs/**`, READMEs, crate tests, `infra/agents/backend.md`
  and `architect.md` (they reach conductor through a ConfigMap), `cli`, the bench and the sample
  kernel: nothing.
- `.github/**` and `.moon/**` never release anything: moon adds the CI
  workflow and its own configuration to the inputs of every task, so the
  planner drops those paths before asking moon.

The base is **per image: the commit of its last successful release**. That is
the newest git tag of the image whose image exists on Docker Hub (a hand tag
whose build failed, like `conductor-v0.1.16`, is skipped). Everything since,
including anything that failed or was skipped, is in the next release. The
new version is above every tag and every image of that stream, so it never
collides with a failed one. A stream needs at least one tag, pushed by hand.

An image with tags but **no image on Docker Hub for any of them** is not
released automatically: the planner cannot tell a stream that never built
(the first `analyst-prep-v0.1.0`) from an answer it cannot trust (a wrong
namespace, a renamed or private repository), and trusting the latter would
release every image on every run. The run fails and gets a ticket.
Release such an image once by hand: Actions → Release → Run workflow with the
image and `first_release` (the version goes above every tag); from then on it
is released automatically. The planner reads the Docker Hub namespace the
build workflows push to (`DOCKERHUB_USERNAME`; `lmapwns` locally, or
`DOCKERHUB_NAMESPACE`).

If anything cannot be determined (moon fails, a ref or tag cannot be read,
GitHub or Docker Hub fails), the run fails and gets a ticket: never a guess.

The selection is proven by `scripts/ci/test-affected.sh` (cases
`release, ...`: fixed touched-file lists, the same function the planner uses),
and `scripts/ci/check-release-projects.py` fails when a Dockerfile copies a
binary or a file its release project does not cover. Both run in CI's
`moon config checks` job. Add a crate whose binary goes into an image to the
project's `dependsOn`; the check tells you.

## Version

The bump comes from the titles of the pull requests merged between the
image's base and the released commit, **counting only those whose changes
touch the image**: each first-parent commit of `main` in that range is asked
alone, and its pull request is `GET /repos/{repo}/commits/{sha}/pulls`. Titles
follow `infra/agents/backend.md`: `<prefix>(<scope>): <description>`.

| Pull request | Bump |
|---|---|
| `feature` | minor |
| `bug`, `fix`, `chore`, `migration`, `test`, `perf`, `refactor` | patch |
| `docs` | patch (it is only counted when it touched the image's code, for example doc comments in `src/`) |
| breaking: `!` before the colon (`feature(x)!:`), or a non-empty `## Breaking changes` section in the body (`None`, `N/A` or only a comment count as empty) | below 1.0 **minor**, called out in the release notes; from 1.0 **major** |
| a commit without a pull request, or an unknown prefix | patch, with a warning in the release notes |

The highest bump wins. **1.0.0 is never reached automatically**: below 1.0 the
highest bump is a minor one, and a `major` override below 1.0 is refused. 1.0.0
only comes from a tag pushed by hand. All three images are below 1.0.

## How a release runs

`release-auto.yml` calls `release-image.yml` once per image, each in its own
concurrency group (`release-image-<image>`, `cancel-in-progress: false`):

1. **plan**: `scripts/release/release.py plan` with the image and the commit,
   recomputing the base when the job starts. The step summary shows the plan.
2. **build**: the image's own release workflow, through its `workflow_call`
   entry (inputs `version` and `sha`). The automatic path never relies on a
   tag push to build.
3. **tag and GitHub Release**, only after the image is pushed: the annotated
   tag `v<x.y.z>` / `conductor-v<x.y.z>` / `analyst-prep-v<x.y.z>` on the
   commit, then a GitHub Release with the version, the bump and the pull
   request that decided it, and every counted pull request. The tag is what
   makes this release the base of the next one. The tag is pushed with the
   update App's token ("The tag token" below).

Two merges in quick succession: the second image run waits for the first, then
computes its base from the tag the first created, so the versions are ordered
with no gap or duplicate. A third run replaces a waiting second one (GitHub
keeps one pending run per group), and its release contains both. When the
second merge's CI finishes first, its release contains both merges and the
first merge's run then finds its commit already released and does nothing.

The build workflows never overwrite an image: called with a version whose
image exists, they fail; started by a tag whose image exists, they build
nothing. The automatic release's own tag starts such a run too (an App's push
starts workflows): it asks Docker Hub, finds the image, builds nothing and
is not noted on a failure ticket. A tag run is noted there only when it built and
pushed the image itself.

## The tag token

`release-image.yml` mints an installation token of the update App
(`nexus-dependabot`, Actions secrets `CLAUDE_CODE_UPDATE_APP_CLIENT_ID` and
`CLAUDE_CODE_UPDATE_APP_PRIVATE_KEY`) just before the tag push, limited to:

- `contents: write`, to push the tag;
- `workflows: write`, because GitHub refuses a push of a ref whose commit has
  other workflow files than `main` **at the moment of the push** from a token
  without it. That happens whenever a workflow change is merged while a release
  is building (v0.43.12, NEX-393). `GITHUB_TOKEN` can never have it.

Removing `workflows` (or `contents`) from the App, or from its installation,
makes the token step fail: the image is pushed and nothing is tagged ("When a
release fails" says how to tag it by hand). The GitHub Release still uses
`GITHUB_TOKEN`; creating a release for an existing tag pushes no ref.

## Hand releases and dry runs

- **Push a tag** (`v0.15.0`, `conductor-v0.2.0`, `analyst-prep-v0.2.0`) on the
  commit to release: the image's workflow builds it as before, and the tag
  becomes the next base. When it builds the image, conductor notes it on an
  open failure ticket of the image.
- **Actions → Release → Run workflow** (`workflow_dispatch`, on `main`):
  `image` (one or all), `bump` (`auto`, or force `patch`/`minor`/`major`),
  `force` (release even if unaffected, as a patch unless a bump is chosen),
  `first_release` (allow an image none of whose tags has an image yet, see
  above) and
  `dry_run` (only print the plan; any branch; never cancels a waiting
  release).
- **Locally**, nothing is built or tagged:

  ```bash
  scripts/release/release.py plan                                # every image, HEAD against its last release
  scripts/release/release.py plan --image conductor --head origin/main
  scripts/release/release.py plan --base v0.14.0 --head origin/main --json plan.json
  ```

  It prints each image: released or not and why, the base, the pull requests,
  the bump and the next version. It needs moon (the version in `.prototools`),
  the tags (`git fetch --tags`), and reads Docker Hub and GitHub's API
  (anonymously, rate limited, unless `GITHUB_TOKEN`/`GH_TOKEN` is set).

## When a release fails

The run fails, and about 10 minutes later conductor has filed the Linear ticket
**`Release failed: <image> <version>`** in Backlog (label `release-failure`),
with the logs read and a proposed fix, or commented on the one that is open
already. Without a tag, the next green CI run on `main` retries with every
change since the last successful release. The next successful release of that
image (automatic, or a hand release that builds) is noted on the ticket; a
person closes it. Conductor files nothing while it is down and catches up when it
is back; a failed conductor release does not stop the running one. How it works:
conductor chart README, "Architect tickets".

1. Open the run linked in the ticket and read the failed job. If only `tag and
   GitHub Release` failed, "Re-run failed jobs" finishes the release: it keeps
   a tag that is already on the commit and a GitHub Release that exists.
2. A broken build or smoke check: fix it in a pull request; its merge releases
   everything that was waiting.
3. A flaky failure: Actions → Release → Run workflow with that image.
4. "no tag ... has an image ... on Docker Hub": either the image was never
   built (run the workflow once with `first_release`) or the planner reads the
   wrong namespace or repository (fix that; do not use `first_release`).
5. "cannot tell whether ... exists": Docker Hub did not answer (rate limit,
   network, auth). Re-run; the step never treats that as a missing image.
6. The image is on Docker Hub but has no tag (the token or tag step failed):
   re-run the failed jobs, finish it by hand as below, or leave it: the next run
   picks the next version above it and includes the same changes. A failed token step means a
   missing secret or a permission withdrawn from the App ("The tag token").
   Push a hand tag over SSH, or over HTTPS with a token that has the `workflow`
   scope (`gh auth refresh -s workflow`; `gh auth login` does not ask for it),
   else GitHub can refuse it for the same reason.

   ```bash
   git fetch origin <sha>
   git tag -a <tag> <sha> -m "<image> <version>"
   git push origin refs/tags/<tag>
   gh release create <tag> --verify-tag --title "<image> <version>" --notes "See <run url>" --latest=false
   ```

   Use `--latest=true` for the newest `nexus` release. This builds nothing, so
   conductor does not note it on the ticket: close the ticket yourself.

   "already exists; a release never overwrites an image" means an image was
   pushed between the plan and the build.
7. The plan failed (moon, a tag, Docker Hub or GitHub): the job log says what
   could not be read. Re-run once it is fixed.

## Dependency updates

What updates itself, and what does not (NEX-370, NEX-382):

- **Cargo** (`.github/dependabot.yml`): weekly, for the workspace (`/`) and
  `verdict/bench` (its own workspace). Each directory gets one pull request
  for all minor and patch updates, and one per major update. Open pull
  requests are capped at 5 for cargo (3 for `/`, 2 for the bench); Dependabot
  security updates have their own limit.
  - The group **`metrics`** of `/` holds `metrics` and `metrics-*`, majors
    included. `metrics-exporter-prometheus` must be built on the `metrics` version
    our crates record with: with two versions in `Cargo.lock`, `alpha` and `insight` do not
    compile and `/metrics` is empty (PR #465). Its pull request does not update
    `verdict/bench/Cargo.lock`; run `cargo update -w` in `verdict/bench` on the branch.
  - `scripts/ci/check-single-version.py` (job `moon config checks`) fails when a
    `Cargo.lock` holds more than one version of a crate in its list
    `SINGLE_VERSION`, today only `metrics`. Add another crate there. It also
    fails when a `Cargo.lock` holds any crate of its list `FORBIDDEN`, today
    `aws-lc-rs`: the images build the workspace in one `cargo build`, so a
    crate that turns on rustls' `aws_lc_rs` gives every binary two crypto
    providers next to `ring`, and the analyst's kube client panics at startup
    (NEX-392, slack-morphism 2.36). Use the dependency's `ring` feature instead
    (chronicle: `slack-morphism` with `hyper-base` and `rustls-native-certs-ring`).
- **GitHub Actions** (`.github/dependabot.yml`): weekly, one pull request for
  all of them, at most 5 open.
- **Claude Code** (`.github/workflows/claude-code-update.yml`,
  `scripts/ci/claude-code-update.py`): daily at 06:17 UTC and by hand. When the
  `stable` channel of `downloads.claude.ai` has a version newer than
  `CLAUDE_CODE_VERSION` in both Dockerfiles, and its manifest has a checksum for
  linux-arm64 and linux-x64, it opens `chore(claude-code): bump Claude Code to
  <version>` on `chore/claude-code-<version>`. It never lowers a version raised
  by hand to a `latest` release, never opens a second pull request for one
  version (an open pull request, or a branch that already had one, means it
  does nothing; a branch left without one, when opening it failed after the
  push, gets it on the next run), and closes an older open bump with a pointer
  to the new one. It fails, opening
  nothing, when the Dockerfiles disagree or a checksum is missing. Dependabot
  has no ecosystem for a version downloaded with `curl`, hence the workflow.
- **moon** (the same workflow and script): the latest release of `moonrepo/moon`
  against `moon` in `.prototools`, as `chore(deps): bump moon to <version>` on
  `chore/moon-<version>`, with the same rules. A failure of one tool does not
  stop the other.
- **Helm charts** (`.github/dependabot.yml`, `helm`): weekly, the charts under
  `infra/charts/` with a `Chart.lock`, one pull request per chart dependency, at
  most 5 open. A new umbrella chart must be added to the entry's `directories`.
  See "Helm bumps" below: **merging one deploys it**.
- **Docker images** (`docker` for `/infra`): weekly, one pull request for the
  tools taken from an image, `cargo-chef` and `github-mcp-server`, each on a
  version tag. Dependabot reads only `FROM` lines, never
  `COPY --from=<image>`, so a tool copied out of an image has a named stage of
  its own. The `cargo-chef` tag `<version>-rust-bookworm` names no Rust version;
  only its binary is used.
- **Hookdeck CLI** (`docker` for `/infra/charts/conductor/conductor`): the
  image of the relay's listeners in `values.yaml`. Merging deploys it like a chart bump; check
  that the CLI still derives the destination name the comment there describes.
  `lmapwns/*` is ignored, because Image Updater bumps our own images.
- **Not covered:**
  - `verdict/template`, because its crates are vendored into the prep image and
    a kernel's dependencies change only together with the agent definition; the
    three crates `Dockerfile.analyst-prep` adds for kernels belong to it.
  - Versions Dependabot has no ecosystem for and that must follow something
    else: `PROMETHEUS_VERSION` and the promtool sums (follow
    kube-prometheus-stack, below), the Kafka `version` (follows Strimzi), the
    Postgres major version (a migration) and the moon Rust plugin in
    `.moon/toolchains.yml` (follows moon).
  - The Rust toolchain: `rust-toolchain.toml` follows `stable` on purpose, so there
    is no version to bump. CI and the image builds install the newest stable; a
    new release can turn CI red without a commit (a new clippy lint).
  - The base images `rust:bookworm` and `debian:bookworm-slim`: they carry no
    version on purpose, so a build uses the newest one. A new Debian release is a
    change by hand.
  - ArgoCD itself (`infra/argocd/install/`), applied by hand, and
    `cargo-nextest` in `ci.yml`, which the update workflow cannot push: the
    token it mints has no Workflows permission.
  - `docker-compose.yml`, for local use only.

Every title starts with `chore(deps)` or `chore(claude-code)`, so a merge
releases the images it touches as a patch: a Claude Code bump releases
`nexus-conductor` and `nexus-analyst-prep`, a cargo bump whatever image holds a
crate it touches, a Docker bump the images whose Dockerfile it changes. Helm,
Hookdeck and moon bumps release nothing. Conductor does not own these pull
requests (no Linear issue), and reviews only the major ones (below). Helm and
Hookdeck bumps and every major update are merged by hand; the other minor and
patch updates, Claude Code's and moon's included, merge themselves:

**Auto-merge (NEX-385, NEX-389).** When `CI` completes on a pull request,
`.github/workflows/dependabot-automerge.yml` (`scripts/ci/dependabot-automerge.py`)
squash-merges it with its title as the commit title, if all of this holds:

- the run succeeded, and `ci-ok` is still green on the head when read again right
  before the merge;
- the pull request is open, by `dependabot[bot]` or the update App (below), from a branch of this
  repository, and its head is the commit CI ran on (GitHub also refuses the merge
  if the head moves);
- every commit is Dependabot's own, with a verified signature, or by the GitHub App
  below. Any other commit, "Update branch" included, means a merge by hand;
- **every** dependency is a minor or patch update, as Dependabot states it in its
  commit message, or by the version numbers where it states none (indirect
  dependencies). One major update in a group stops the whole pull request, which
  gets one comment per head: `Not auto-merged: major update of <dep>.` Dependabot
  counts 0.23 to 0.24 as minor, though cargo treats it as breaking;
- it has no **`no-automerge`** label, the owner's opt-out. `.github/dependabot.yml`
  sets it on every Helm and Hookdeck bump, because merging one deploys it at once;
- GitHub says it is mergeable (`mergeable_state` `clean`; re-read for up to 25 s
  while GitHub has not settled it);
- merged into `main` as it is now, its `Cargo.lock` is what cargo wants (next paragraph).

**`Cargo.lock` (NEX-414).** Two updates that are each green can leave `Cargo.lock` out of
date once both are merged, without a conflict. CI does not see it, because cargo
repairs the file silently; the image builds use `--locked` and fail (NEX-412). So
before the merge the script (`scripts/ci/dependabot-automerge-lock.py`) merges the pull
request with the current `main` locally and lets cargo resolve it, when both changed
`Cargo.lock` or a `Cargo.toml`. If cargo would change the file, the App pushes a merge of
`main` with the corrected `Cargo.lock` to the pull request instead; CI runs on it, and it merges
itself once green. Every push to `main` that changes `Cargo.lock` does the same for all open
Dependabot pull requests, majors included, so that one merged by hand is right too: wait for
that run (`Correct Cargo.lock of the open updates`) when you merge several in a row. The
commit says `[dependabot skip]`, so Dependabot still rebases the branch; on a
conflict the script does nothing and leaves it to that. Cargo runs in a container that
gets the manifests and sources on stdin and no token. Only the workspace's `Cargo.lock`
is checked, not the one of `verdict/bench`.

**Claude Code and moon** come from the update App, with no Dependabot commit message to
read, so these rules replace the ones on commits and dependencies:

- the author is the App's bot. Its login is read from the App each time (the
  `app-slug` of `actions/create-github-app-token`), so renaming the App breaks nothing;
- the branch is `chore/moon-<x.y.z>` or `chore/claude-code-<x.y.z>`, and every commit
  is authored and committed by that bot. The App's commits are not signed, so an
  author can be forged; what decides is the next rule;
- the pull request changes exactly `.prototools`, or exactly the two Dockerfiles,
  and each file is the one it started from with only the version replaced by the
  branch's. A fix pushed to the branch therefore means a merge by hand;
- that version is a minor or patch update, by its numbers. A downgrade is refused,
  and a major gets the same comment as above;
- for Claude Code, the check `image smoke` is green on the head: both images were
  built with the new version and passed the release's smoke checks (`docs/guides/ci.md`,
  "Image smoke"). `ci-ok` needs it too.

**Merging a Claude Code bump restarts conductor**: the release of `nexus-conductor`
replaces its pod, and an interrupted turn is resumed afterwards. It also releases
`nexus-analyst-prep`, which the next preparation Job uses. The owner accepts both for
minor and patch updates; `no-automerge` on the pull request holds one back. A moon
bump releases nothing.

Otherwise it does nothing, and the run's log names the reason. It looks only when a
CI run completes: after removing `no-automerge`, re-run CI on the pull request
or merge by hand.

The run **fails** only on an API error or when GitHub refuses the merge; its log has
GitHub's answer. If `main` moved at that moment, everything is checked again and
the merge retried, up to 4 attempts. **GitHub Actions updates are expected to fail this
way**: they edit `.github/workflows/`, which GitHub should refuse from an App token
without `workflows: write`. Merge them by hand, or add that permission to the
token the workflow mints (the App has it, for the release tag).

**Reviews of major updates (NEX-395).** When `ci-ok` is green on a Dependabot pull
request with a major update, the same script adds the label `review` right after that
comment, once per head, also when the pull request has `no-automerge`. The comment
also carries the updates in a hidden marker. Conductor answers with a review by
Annette (conductor chart README, "Dependency reviews"): an approval means it is safe to
merge as it is, by hand; `needs-human` means it needs a change, or that the review
failed. If adding the label fails, the comment is deleted and the run fails; re-run it.
The App's own majors (moon, Claude Code) get the comment but no review.

**Tickets (NEX-386).** For a Dependabot pull request that does not merge itself
because a check failed, or because it holds a major update and is green, conductor
files one Linear ticket in Backlog and comments on it as the pull request changes
(conductor chart README, "Architect tickets"). It files none for the other reasons
a pull request can stay open: a commit by someone else, `no-automerge` on a minor
or patch update, or a merge GitHub refused. Look for those in the pull request list.

The merge is an ordinary push to `main`: CI runs there, and then
the images it touches are released.

**Helm bumps.** ArgoCD deploys every chart from `main`, so **merging a helm bump
deploys it at once**, to the cluster that runs everything. Before merging, read
the chart's changelog between the two versions and its CRD changes, and never
let one merge by itself: Dependabot labels it `no-automerge`. The chart archives
are not in git: ArgoCD downloads the versions in `Chart.lock` when it renders a
chart (`infra/argocd/README.md`, "Helm dependencies"), so the pull request is
complete as Dependabot opens it.
A `kube-prometheus-stack` bump that changes Prometheus also needs
`PROMETHEUS_VERSION` in `infra/charts/nexus/prometheus/moon.yml` and the sums in
`scripts/ci/promtool.sh`; `infra/charts/nexus/prometheus:rules` fails until then.

**Reviewing a github-mcp-server bump.** Minor and patch updates merge themselves;
a major one waits for a person. Conductor starts it with App flags and
filters its tools by name (`conductor/deploy/entrypoint.sh`,
`conductor/deploy/reviewer-settings.json`, `infra/agents/`): check the release
notes for renamed flags and tools.

**Reviewing a Claude Code bump.** Read the changelog entries the pull request
lists (every version after the pinned one up to the new one), as in NEX-369, and
check what we depend on: the conductor hooks (`Stop`, lost turns), `--resume`
and session ids, the flags the sessions and the prep Jobs pass, the `-p`
stream-json fields `verdict/prep/common.sh` reads (turns, tokens, model, the
rate-limit fields), the reviewer settings keys, the agent frontmatter, the MCP
config and `CLAUDE_CODE_OAUTH_TOKEN`. Adapt a breaking change on the same
branch, and say in the pull request what changed for us, or "none".

**Operator setup.**

1. Repository settings → Code security: turn on Dependabot alerts and
   Dependabot security updates. `.github/dependabot.yml` only schedules the
   version updates.
2. A GitHub App for the Claude Code workflow and the auto-merge, installed on this repository with
   Contents, Pull requests and Workflows read and write (Workflows only for the
   release tag, "The tag token"). Add its client ID as the secret
   `CLAUDE_CODE_UPDATE_APP_CLIENT_ID` and its private key as
   `CLAUDE_CODE_UPDATE_APP_PRIVATE_KEY` (Actions secrets). The workflow fails
   at its first step while either is missing: a pull request opened with the
   workflow's own `GITHUB_TOKEN` would start no CI. The installation token the
   update workflow mints is limited to `contents: write` and `pull-requests: write`.
3. After the merge, Insights → Dependency graph → Dependabot shows a "Check for
   updates" log per entry; a configuration error is reported there.

CI needs no secret: `ci.yml` uses only the run's `GITHUB_TOKEN` (`contents:
read`, `actions: read`), which a Dependabot pull request also gets, so its
checks run there as on any pull request.

## Setup

- The build jobs use the GitHub environment `production`, whose deployment
  policy must admit the automatic path: the **branch `main`** (calls from
  `release-auto.yml` run on `main`), and the tags `v*.*.*`, `conductor-v*`
  and **`analyst-prep-v*`** for hand releases. Without `main` every automatic
  build is rejected before it starts; without `analyst-prep-v*` a hand prep
  release is (that is why `analyst-prep-v0.1.0` never built).
- Secrets: the existing `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN`, and for the
  tag the update App's `CLAUDE_CODE_UPDATE_APP_CLIENT_ID` and
  `CLAUDE_CODE_UPDATE_APP_PRIVATE_KEY` ("The tag token"). The GitHub Release
  uses `GITHUB_TOKEN` (`contents: write`).
- Deployment: argocd-image-updater (`infra/charts/argocd/argocd-image-updater`)
  tracks `lmapwns/nexus` (semver) for signal, chronicle, market, insight and
  analyst, `lmapwns/nexus-conductor` for conductor, and
  `lmapwns/nexus-analyst-prep` into the analyst chart's `analyst.prepImage`
  (with `forceUpdate`, because only the analyst's Jobs run that image, NEX-363),
  so their releases deploy with no chart change.
