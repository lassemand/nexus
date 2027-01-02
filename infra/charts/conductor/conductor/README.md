# conductor

The webhook router that runs Claude Code agent sessions — one per session
group, each in its own git worktree on the pod's volume.

The old local `mcp` webhook pipeline has been removed from the repository
(NEX-140). Make sure no `hookdeck listen` is still running on any machine: what
reaches only that one never gets to conductor.

```
Linear ──┐
         ├─ Hookdeck ─→ conductor-relay ─→ Kafka topic ─→ conductor serve ─→ Postgres
GitHub ──┘              (own pod)          conductor.webhooks    │
                                                                 └─→ claude, one per group,
                                                                     in /data/worktrees/<slug>
```

## Manual prerequisite: write the Vault secret

**The chart will not start without this.** The ExternalSecret reads
`secret/nexus/conductor`; until that path exists, `conductor-secret` is never
created and the pod stays in `CreateContainerConfigError`.

The agent that wrote this chart cannot write Vault secrets. This step is yours.

```bash
export VAULT_ADDR=http://192.168.139.10:8200
export VAULT_TOKEN="$(kubectl --context orbstack -n nexus get secret vault-unseal-key \
  -o jsonpath='{.data.root-token}' | base64 -d)"

vault status   # expect Sealed: false
```

The `nexus-reader` policy already grants `secret/data/nexus/*`, so no policy
change is needed.

### Required properties

| Property | Why |
|---|---|
| `DATABASE_URL` | The session registry. **conductor exits immediately without it.** |
| `GITHUB_TOKEN` | contents rw, pull requests rw, issues rw on `lassemand/nexus` |
| `GITHUB_APP_PRIVATE_KEY` | the author app's private key, mounted as a file, its only use ("Tokens and the private key"); the pod does not start without it |
| `REVIEW_GITHUB_APP_PRIVATE_KEY` | optional: the reviewer app's private key, mounted as a file, its only use |
| `LINEAR_API_KEY` | the Linear MCP server the agent uses to move issues |
| `GITHUB_WEBHOOK_SECRET` | webhook signature verification |
| `CONDUCTOR_AUTH_MODE` | `subscription` or `api_key` — the billing choice, made explicit |
| `HOOKDECK_API_KEY` | the relay's two Hookdeck listeners, the only ones that read it; the relay does not start without it |
| `REVIEW_LINEAR_READ_API_KEY` | optional: a Linear API key for review sessions' Linear MCP, in place of `LINEAR_API_KEY` ("The review session's boundary") |

Plus **exactly one** model credential:

| Property | Lifetime |
|---|---|
| `CLAUDE_CODE_OAUTH_TOKEN` | From `claude setup-token`; valid for about a year, cannot renew. Wins over the file when both are present. Every dispatch fails once it expires. Write its expiry date next to it in `CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT` (below). |
| `CLAUDE_CODE_CREDENTIALS_JSON` | Seeds `~/.claude/.credentials.json`, which renews its access token but rotates its refresh token, so nothing else may hold a copy — see below. |
| `ANTHROPIC_API_KEY` | No expiry; metered per-token billing. |

Both a subscription credential and `ANTHROPIC_API_KEY` present without
`CONDUCTOR_AUTH_MODE` is refused at startup rather than guessed — Claude Code
resolves `ANTHROPIC_API_KEY` first, so guessing wrong would silently bill
per-token while appearing to use the subscription.

### Writing it

`DATABASE_URL` needs the operator-managed Postgres password, which lives in the
**`nexus`** namespace — Kubernetes secrets do not cross namespaces, which is
why it goes through Vault:

```bash
PGPASS="$(kubectl --context orbstack -n nexus get secret \
  nexus.nexus-postgres.credentials.postgresql.acid.zalan.do \
  -o jsonpath='{.data.password}' | base64 -d)"

cat > /tmp/conductor.json <<JSON
{
  "DATABASE_URL": "postgresql://nexus:${PGPASS}@nexus-postgres.nexus.svc.cluster.local:5432/conductor",
  "GITHUB_TOKEN": "...",
  "LINEAR_API_KEY": "...",
  "GITHUB_WEBHOOK_SECRET": "...",
  "HOOKDECK_API_KEY": "...",
  "CONDUCTOR_AUTH_MODE": "subscription"
}
JSON
vault kv put secret/nexus/conductor @/tmp/conductor.json
rm -P /tmp/conductor.json
```

Then add the subscription credential. `@file` keeps it out of shell history,
and `patch` adds the key without replacing the ones above:

```bash
vault kv patch secret/nexus/conductor \
  CLAUDE_CODE_CREDENTIALS_JSON=@"$HOME/.claude/.credentials.json"
```

Confirm without printing values:

```bash
vault kv get -format=json secret/nexus/conductor | jq -r '.data.data | keys[]'
```

The `conductor` database itself is already provisioned by the Postgres cluster
CR (`infra/charts/nexus/postgres`), and conductor runs its own migrations at
startup.

## Credential renewal

Claude Code renews its own subscription credential.
`~/.claude/.credentials.json` holds an access token (~2 hours) and a refresh
token (~21 days); when the access token expires it exchanges the refresh token
and writes the new pair back. `HOME` is `/data/home` on the volume, so that
happens in place and survives restarts.

The entrypoint seeds that file **only if it is absent** — overwriting it would
roll the credential back to the Vault snapshot and undo every renewal since.

Two consequences worth knowing:

- **The Vault copy goes stale as soon as the pod refreshes.** That is fine while
  the volume survives, but it quietly degrades the recovery path: if the PVC is
  ever recreated, the entrypoint re-seeds from Vault, and that copy may by then
  be expired. Re-run the `vault kv patch` above occasionally if you want the
  recovery copy to stay usable.
- **The refresh token is the standing deadline.** The entrypoint reports the
  remaining days at every start, warns at 5 days
  (`CONDUCTOR_CREDENTIAL_WARN_DAYS`), and **fails the pod** once past — because
  an expired credential otherwise fails every dispatch while the pod still
  reports Ready, which reads as a dispatcher bug.

### Expiry alerts

Conductor exports `conductor_claude_credential_expiry_timestamp_seconds{source}`
(`docs/guides/metrics.md`), re-read every 5 minutes:

- `source="oauth_token"` when `CLAUDE_CODE_OAUTH_TOKEN` is set: the date comes
  from the optional property `CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT`, an RFC 3339
  date or date-time (`2027-11-14`, or `2027-11-14T10:00:00Z`; a date alone is
  00:00 UTC). The token is opaque, so whoever creates it writes the date.
- `source="credentials_file"` otherwise: `claudeAiOauth.refreshTokenExpiresAt`
  of `$HOME/.claude/.credentials.json`, which moves on every renewal.

With `CONDUCTOR_AUTH_MODE=api_key` neither applies and no expiry is exported.
A missing or unparseable date is logged once per change and leaves the expiry
gauge unset, or at its last good value if it had been set (a gauge cannot be
removed); `conductor_claude_credential_expiry_known` goes to 0 either way and
`ConductorClaudeCredentialExpiryUnknown` fires after 1 hour. The
other alerts are `ConductorClaudeCredentialExpiring` (under 7 days, warning) and
`ConductorClaudeCredentialExpired` (critical). A revoked credential still
reports a valid date and is not detected by these.

### Rotating the token

```bash
nexus conductor claude-token            # stops if a set or review is busy
nexus conductor claude-token --wait     # waits (up to --wait-timeout, 30m) for them
nexus conductor claude-token --dry-run  # checks and lists busy sets, changes nothing
```

It runs `claude setup-token` (you complete the browser login), patches
`secret/nexus/conductor` (`vault kv patch`, never put) with the token and its
estimated expiry (`--valid-days`, 365, minus one day; `--expires-at <date>`
overrides), forces ExternalSecret `conductor-secret` to sync and waits for the
Secret to hold the token's SHA-256, restarts `deploy/conductor` (the
entrypoint's smoke check proves the token works) and checks that
`conductor_claude_credential_expiry_timestamp_seconds{source="oauth_token"}`
equals the date it wrote. The command never prints, logs, puts in an
argument list or writes to disk the token (`claude setup-token` itself shows it
on your terminal, so mind your scrollback); busy sets are checked again right
before the restart; the expiry is an estimate, because Claude does
not report it. `--force` restarts although turns are running; `--context`
picks the kube context (default `orbstack`), `--vault-path` the Vault path. A
failure says what was already changed and the command that finishes the job.

## Operating it

There is **no Service and no Ingress** by design. Webhooks arrive through Kafka
("Webhooks"); humans use `kubectl exec`.

```bash
# What is running
kubectl --context orbstack -n conductor exec -it deploy/conductor -c conductor -- \
  conductor sessions list

# Take a session over interactively
kubectl --context orbstack -n conductor exec -it deploy/conductor -c conductor -- \
  conductor sessions attach <group>

# Health, without a Service
kubectl --context orbstack -n conductor port-forward deploy/conductor 8788
curl -s -o /dev/null -w '%{http_code}\n' localhost:8788/health   # 200
```

`scripts/conductor` in the repository root wraps the exec form.

### Logs

`conductor serve` logs through the workspace's `telemetry::trace::init`
(NEX-338): one JSON object per line on stdout (`LOG_FORMAT=text` for plain
text), at **INFO** unless `RUST_LOG` says otherwise (`DEBUG` stays off). The
first line, `logging configured`, names the filter in use. The chart sets no
level; before NEX-338 the default was `ERROR`, so no `INFO` or `WARN` line was
ever written. The operator commands (`sessions`, `reviews`) log to stderr at
`WARN`. The `hook` subcommand keeps its own setup: stderr only, at INFO
whatever `RUST_LOG` says (it logs nothing but `warn` lines when it cannot read
stdin or reach `serve`), always exit 0 and nothing on stdout, so Claude Code
never reads it as hook output.

## Reviews

Every Linear issue that moves **into** `review.state` (default `In Review`)
gets an automatic review: a fresh Claude session running the `reviewer` agent
(`infra/agents/reviewer.md`, model `review.model`) reviews every open pull
request attached to the issue. Only a real transition counts
(`updatedFrom.stateId`), so editing an issue that sits in review starts
nothing. A review starts within seconds when a review slot is free; reviews run
off every trading path.

- **Its own set and slots.** Each review runs in the set
  `review-<identifier>` (e.g. `review-nex-270`), in a standalone clone detached
  at the pull request head (`/data/review/checkouts/review-<id>`, created by and
  owned by the reviewer uid, read-only to the author uid), never in the
  author's worktree. It has its own limit,
  `review.maxSessions` (`CONDUCTOR_MAX_REVIEW_SESSIONS`), so a review never
  takes a slot from implementation work. The set is closed once the verdict is
  handled (worktree and registry row removed, transcript kept), so every
  review starts fresh and reads earlier reviews from GitHub.
- **The verdict.** The reviewer writes `<checkout>/.review/verdict.json`;
  conductor reads it when the turn ends (the `Stop` hook) and checks that every
  pull request is covered with the head SHA it was given. The file must belong
  to the reviewer uid (`CONDUCTOR_REVIEW_UID`, 1001) and must not be writable by
  others. Every `review_id` in it is then checked against GitHub, with the
  author app's client (`GET /repos/{repo}/pulls/{n}/reviews/{id}`): the review
  exists on that pull request, its author is Annette's bot login, and its
  `commit_id` is the entry's `head_sha`. A verdict that fails any check is a
  failed review (Linear comment `the verdict was rejected: <why>`), counted in
  `conductor_review_verdicts_rejected_total{check}` (`file`, `github`, or
  `github_error` when GitHub itself kept failing after 3 attempts). Conductor, not the
  agent, does the side effects:
  - `changes_requested`: a Linear comment starting `Review send-back k of N`
    with the summary and review links, then the issue moves to **Todo**, which
    dispatches the author's set as usual. The send-back is counted when the
    comment is posted, so a failed move never makes the next comment repeat
    `k of N`; the failed move is reported in a second comment;
  - an automatic review acts on its verdict only if the issue is still in the
    review state; an issue that went to Done or back to In Progress meanwhile is
    left alone, and an automatic trigger for such an issue starts nothing;
  - `approve`: a Linear comment, `needs-human` removed, the issue stays in
    review for you to merge;
  - **failed** (no verdict file, invalid JSON, wrong SHAs, a file the reviewer
    uid does not own, a review GitHub does not show as Annette's on that head, a turn longer than
    `review.timeout`, or a Linear write that kept failing for 10 minutes): a
    Linear comment with the reason, no state change, no send-back counted;
  - a pull request whose head moved during the review: the verdict is
    discarded and one new review is queued;
  - the issue leaving review mid-review (Done, Todo, Canceled): the session is
    interrupted and the verdict discarded.
- **Missed reviews are caught up (NEX-399).** The webhook of the move into
  review is what starts a review, and one that never reaches the relay is
  lost ("Webhooks"). So every CI poll pass (`review.ci.pollInterval`,
  60 s), the first after startup included, lists the issues in `review.state`
  and queues one automatic review for each that:
  - has had no review queued or finished since it last **entered** the state
    (Linear's history against `review_state.last_queued_at` and
    `last_review_at`, with 60 s for clock skew);
  - has at least one open pull request by an allowed author in
    `CONDUCTOR_REVIEW_REPO`, and all of those are green;
  - is under the send-back limit, while the reviewer identity and its token are
    ready.

  The rule is per entry, not per head: a push while the issue stays in review
  starts nothing, and a failed review is not retried. An issue that does not
  qualify is left alone, without a comment or a move, and looked at again on
  the next pass. So `reviews reset` on an issue that reached the limit, or an
  identity that becomes ready again, starts the review that was held back.
  Metric `conductor_review_catchup_total{outcome}` (`queued`, `linear_error`,
  `github_error`); code `conductor/src/review/catch_up.rs`.
- **The limit.** After `review.maxIterations` send-backs (default 3, so at
  most 3 automatic reviews; 0 means manual only), entering review starts no
  review. The pull requests get the label `needs-human`, and the issue gets
  one comment saying the limit is reached, once per send-back count (a
  redelivered webhook or a second entry into review adds nothing until the
  count changes or `reviews reset` runs). Only reviewer verdicts count; moving
  an issue back to Todo by hand does not.
- **Which pull requests.** Only those in the repository the worktrees come from
  (`review.repo`, `CONDUCTOR_REVIEW_REPO`, default the `origin` remote of
  `CONDUCTOR_REPO_ROOT`); others the issue lists are commented on and skipped.
  And only those by an **allowed author**, because a review session runs the
  pull request's code and reads its text: the pull request's GitHub author
  (`user.login`, read from GitHub when the review is triggered, compared
  case-insensitively) must be in `githubWebhookUsers` (`GITHUB_WEBHOOK_USERS`,
  the same list and parser as the comment filter) or be the author app's own bot
  login (e.g. `nexus-mcp[bot]`). The bot login is read from the author app at
  startup (`GET /app`, logged as `author app: <slug>[bot]`) and can be set or
  overridden with `CONDUCTOR_AUTHOR_BOT_LOGIN`; if it cannot be read and is not
  set, only `githubWebhookUsers` are reviewed and a warning names the override.
  The bot is **not** added to `githubWebhookUsers`: that would send the agent's
  own pull request comments back into its session. The check applies to every
  trigger (entering review, `/review`, the `review` label) and runs before the CI
  gate and before any side effect. Other pull requests of the issue are listed
  in a Linear comment as skipped; with none left, no session starts, the issue
  stays in review and the comment is `Review not started: no pull request by an
  allowed author (<repo> PR <n> by <login>, ...)`
  (`conductor_review_skipped_total{reason="author_not_allowed"}`).
  A pull request a `/review` names stays part of the review if it is queued
  again after a new head.
- **Waiting.** A review waits for a free review slot without a deadline. The
  "did not start" failure counts from the moment its set got a slot.
- **Reserved names.** The set `review-<identifier>` belongs to reviews: a
  `session:review-*` Linear label is ignored (the issue gets its own set), and
  a review never closes a set of another kind that has the same name.
- **`/review`.** A comment starting with `/review` on a pull request, from a
  `githubWebhookUsers` login and on a pull request by an allowed author (see
  above), queues a review for the issue that owns it (the
  `NEX-<n>` in the branch name, else the Linear link in the description),
  whatever the limit. Conductor reacts with 👀 when it is queued; the comment is
  not sent to the author's set. At most one review per issue is queued or
  running at a time; further triggers are dropped and logged.
- **`review` label.** Adding the label `review` (`review.label`,
  `CONDUCTOR_REVIEW_LABEL`; empty turns it off, matched case-insensitively) to a
  pull request from the sidebar starts the same manual review as `/review`: a
  `pull_request` `labeled` event from a `githubWebhookUsers` login, then
  everything `/review` does (author filter, `review.repo`, the owning issue, one
  review per issue, no CI gate, no send-back limit). Conductor then removes the
  label, whatever the outcome (queued, dropped, author not allowed, no issue),
  so it can be added again and its disappearance shows the click was accepted;
  a failed removal is logged and counted in
  `conductor_review_label_remove_failures_total`, never retried. A label added
  by anyone else is left alone, as is any other label, and with reviews
  disabled. GitHub cannot request a review from an app (the Reviewers box never
  offers Annette), which is why the label exists. Create it once:
  `gh label create review --repo <owner>/<repo> --description "Ask Annette for a review" --color 5319e7`.
  Needs the GitHub webhook to send `pull_request` events (below).
- **The reviewer bot.** Comments by the reviewer app's bot login are never
  dispatched to a session; a send-back reaches the author through the
  move to Todo, and any other posted review through `review_feedback` (next
  item). The login is read from the app at startup (see "The reviewer's
  GitHub identity"); `review.botLogin` (`CONDUCTOR_REVIEW_BOT_LOGIN`) overrides
  it.

- **`review_feedback` (NEX-296).** The limit only stops new automatic reviews; every posted review is answered. A
  review that does not send the issue back would otherwise go unanswered,
  because the reviewer bot's comments are never dispatched. Conductor queues a
  `review_feedback` channel event for the set that owns the PR's branch (same
  routing as `pr_comment`, but never a `gh-<repo>-pr-<n>` set) when the verdict
  is `approve` and a PR has `non_blocking > 0`, and when a verdict is
  **discarded** (for example the issue left In Review while the review ran)
  and a PR in it has a posted review (`review_id`), whatever the verdict was.
  It carries `repo`, `pr_number`, `head_sha`, `review_id`, `review_url`,
  `blocking`, `non_blocking`, `verdict`, `issue`, `discarded` and
  `discarded_reason`, and names `backend.md`, "When Annette approves with
  comments". It changes no state and counts no send-back; `changes_requested`
  is unchanged and sends none; a failed review posted nothing and sends none.
  It is queued in the step that applies the verdict, seconds after the review
  session ends. Once per `review_id`: the claim in `review_feedback_sent` and
  the queued event are one transaction. No event for a closed or merged PR or
  a branch no set owns (logged, `conductor_review_feedback_total{reason}`). A failed GitHub read or transaction is not retried; it is counted as `reason="error"`.
- **Labels as Annette.** Removing the `review` label and adding and removing
  `needs-human` are made with the reviewer app's installation token (minted by
  the credential helper from the app's key, which only conductor's uid can read,
  limited to Pull requests write; never given to the review session), so GitHub
  shows her, not the author app. Every
  other GitHub call stays on the author app. While the identity is not ready
  the label call falls back to the author app with a warning and
  `conductor_review_label_identity_fallback_total`.

- **Dependency reviews (NEX-395).** A green Dependabot pull request with a major
  update is reviewed without a Linear issue; see "Dependency reviews" below.

```bash
scripts/conductor reviews list              # send-backs, last verdict and time per issue
scripts/conductor reviews list --json
scripts/conductor reviews reset NEX-270     # send-backs back to 0
```

Settings (`values.yaml` `review`, environment in brackets): `enabled`
(`CONDUCTOR_REVIEW_ENABLED`, `false` turns every trigger off), `state`
(`CONDUCTOR_REVIEW_STATE`), `maxIterations` (`CONDUCTOR_REVIEW_MAX_ITERATIONS`),
`model` (`CONDUCTOR_REVIEW_MODEL`), `maxSessions`
(`CONDUCTOR_MAX_REVIEW_SESSIONS`), `timeout` (`CONDUCTOR_REVIEW_TIMEOUT`,
`45m`, `2700s` or `1h`), `botLogin` (`CONDUCTOR_REVIEW_BOT_LOGIN`), `label` (`CONDUCTOR_REVIEW_LABEL`), `repo` (`CONDUCTOR_REVIEW_REPO`).
`enabled` is `true` in the chart since the review session's boundary
(NEX-285, "The review session's boundary" below) closed the gaps found in the
review of PR 325. Conductor keeps reviews off, with an error in its log, when
`CONDUCTOR_REVIEW_IDENTITY_DIR` is unset, and a review whose identity is not
ready starts no session (below). Metrics
`conductor_reviews_total{trigger,verdict}`,
`conductor_review_failures_total{reason}` (`identity_not_ready`),
`conductor_review_skipped_total{reason}` (`author_not_allowed`),
`conductor_review_label_remove_failures_total`,
`conductor_review_feedback_total{reason}`,
`conductor_review_label_identity_fallback_total`,
`conductor_review_duration_seconds`, `conductor_review_limit_reached_total`,
`conductor_review_sessions{kind}`, `conductor_review_linear_identity{kind}`,
`conductor_review_linear_auth_failures_total`; alert
`ConductorReviewsFailing`; row "Reviews" on the Conductor dashboard.

### Dependency reviews

Annette reviews every green Dependabot pull request that holds a **major**
update, once per head, without a Linear issue (NEX-395). CI alone decides that
an update is major (`scripts/ci/dependabot-automerge.py`,
`docs/guides/releases.md`, "Dependency updates"): it comments on the pull request
with the list of updates and then adds the label `review` as its App. Conductor
never works out versions; it reads the list from that comment.

`CONDUCTOR_DEPENDENCY_REVIEW_BOTS` (`review.dependencyBots`) holds the logins
(comma-separated, any case) whose label is accepted: the App's bot,
`<app-slug>[bot]`, of `CLAUDE_CODE_UPDATE_APP_*`. Empty turns these reviews off.
They are never watched users: nothing else such a bot does reaches a session.
Do not add it to `githubWebhookUsers`. The label from a `githubWebhookUsers`
login is still the manual review above.

A label that fails a check is dropped: one log line (`review label dropped`, with
`reason`), counted as `dropped`, no comment, and the label stays. In this order:

| `reason` | Dropped because |
|---|---|
| `disabled` | no bot is configured, or reviews are off |
| `sender_not_allowed` | the label is by someone else |
| `other_repository` | not `review.repo` |
| `not_open` | the pull request is merged or closed |
| `not_dependabot` | its author is not `dependabot[bot]` |
| `foreign_commit` | a commit's author is neither Dependabot nor a configured bot |
| `no_decision` | no comment by a configured bot calls this head a major update |
| `not_green` | a check on the head is not finished and passed (the CI gate's rules) |
| `duplicate_head` | this head already has a review |

An accepted head is a row in `dependency_reviews`, kept afterwards. It runs in the
set `review-dep-<owner>-<repo>-pr-<n>` like any other review: the same uid,
checkout, Contents-read token, settings, `review.maxSessions` slots and
`review.timeout`. It counts against no send-back limit. A newer head replaces a
review still waiting or running. Afterwards:

- `approve`: the label `review` is removed. Nothing is merged.
- `changes_requested`: `needs-human` is added and `review` removed, and the pull
  request's open architect ticket, if there is one, gets one comment with the
  review link and the blocking findings. Its state, labels and assignee stay as
  they are, and no ticket is created.
- **failed** (no valid verdict, a moved head, a timeout, an identity that is not
  ready, an earlier set that cannot be closed, GitHub unreadable): logged, `needs-human` added, `review` removed, never
  run again for that head. A new head
  gets a new review.

Conductor resolves none of Annette's threads on these pull requests.
No Linear issue is read, moved or created, nothing is pushed to Dependabot's
branch, and no author set gets an event. Metric
`conductor_dependency_reviews_total{outcome}`; row "Dependency reviews" on the
Conductor dashboard.

### CI gate

No automatic review starts for an issue whose pull request checks are not all
green. Conductor moves ready pull requests into review itself when their checks
are green (next section); the gate still enforces green for every move into In
Review, including one made by hand, and recovers when someone moves too early. The check runs **inside**
`ReviewManager`'s trigger (`Reviews::trigger`, `conductor/src/review/ci_gate.rs`),
before the `review_runs` row, the `review-<id>` set, the worktree or the prompt
exist, and again right before the review is queued (the pull request heads are
read again, so a push in between means no review).

- **What counts as green.** Every check run on the head commit of every open
  pull request attached to the issue (`GET /repos/{repo}/commits/{sha}/check-runs`,
  paginated) is `completed` with conclusion `success`, `neutral` or `skipped`.
  No check runs yet is *pending*, not green. If GitHub cannot be read, CI is
  treated as not green.
- **Pending (or unreadable):** the issue is moved to **In Progress**, with the
  comment `CI not finished on <repo> PR <n>; moved back until it passes.`, and
  is added to the watch list (table `ci_watch`, kept across restarts).
- **Failed:** the issue is moved to **Todo** with a comment listing each failed
  check and a link to its log. This is not a review send-back
  (`send_backs` is unchanged).
- **Auto-promote.** When every check on a watched issue's pull requests turns
  green, conductor moves the issue to In Review; the move's webhook runs the
  gate again like any other entry into review. A failed check on a watched
  issue sends it to Todo and ends the watch. A push to a watched pull request
  moves the watch to the new head and restarts the wait. The watch is dropped
  (and nothing moved) when the issue becomes Done or Canceled or its pull
  requests close. An issue moved by hand to another state is left alone; the
  watch stays. After `review.ci.maxWait` (`CONDUCTOR_CI_MAX_WAIT`, default `2h`)
  with CI still running, conductor comments and stops watching; the issue stays
  in In Progress.
- **Events and poll.** Conductor handles `check_suite` and `check_run` events
  with action `completed` and `pull_request` `synchronize`, which arrive over
  the same Hookdeck path as the other GitHub events, so CI finishing leads to
  the state change in under 10 s. A poll every `review.ci.pollInterval`
  (`CONDUCTOR_CI_POLL_INTERVAL`, default `60s`) re-checks watched issues in
  case a webhook is lost. Redelivered webhooks make no second move or comment.
- **Shutdown (NEX-399).** Once the pod is told to stop, no CI result moves an
  issue: the poll ends, also in the middle of a pass, and a check, a push or an
  entry into review still being handled neither promotes nor bounces. A move
  being retried is given up and its records are put back. Nothing else is left
  behind (no claimed head, ended watch, queued event or comment), so the next
  pod acts as if it saw the result first. An issue that entered review
  unfinished in that moment is not bounced later; its review starts when its
  checks are green.
- **Limits.** A pull request with no check runs at all stays pending, so a PR
  that triggers no workflow (a future path-filtered workflow, a repository
  without Actions) sits in In Progress until `review.ci.maxWait` and then
  times out. Only the Checks API is read: an external CI that reports legacy
  commit statuses (`/commits/{sha}/status`) is invisible to the gate.
- **`/review` skips the gate:** a person asked for that review explicitly.
- **Setup:** subscribe the GitHub App **and** the repository webhook (the
  Hookdeck source `github`) to **Checks** events: the App needs the *Checks:
  read* permission and the `check_suite` and `check_run` events; the webhook
  needs `check_suite`, `check_run` and `pull_request`. Without them only the
  poll works.
- Metrics `conductor_ci_gate_total{outcome}` (`green`, `pending`, `failed`,
  `promoted`, `timeout`, `github_error`) and `conductor_ci_watch_issues`; row
  "CI gate" on the Conductor dashboard.

### Pull request CI results (NEX-295)

Agents cannot see CI finish, so conductor acts on it. The agent tells conductor
that its work is finished through the pull request's **draft / ready for
review** flag (GitHub MCP `create_pull_request` / `update_pull_request`, never
`gh`). Code: `conductor/src/review/pr_checks.rs`.

Who changes an issue's state:

| Transition | Who | When |
| -- | -- | -- |
| Backlog -> Todo | Human | Dispatches the task to its set. |
| Todo -> In Progress | **Agent** | When it starts a task, or a send-back. This is the agent's only state change. |
| Todo / In Progress -> In Review | **Conductor** | The PR is ready for review and its head is green, and so is every other open PR of the issue (NEX-399). |
| In Review -> Todo | Conductor | A review send-back. |
| In Review -> Todo / In Progress | Conductor | The CI gate bounces a move into In Review that a human made by hand on a red or pending PR. |
| In Review -> In Progress | Conductor | A new head of its PR went red (NEX-397). Not a send-back. |
| In Review -> Done | Merge (human) | Unchanged. |
| Any -> Canceled, any move by hand | Human | A hand move into In Review still goes through the CI gate. |

When every check run on the head of an open pull request is `completed`
(`check_suite` / `check_run` `completed`, which name the pull requests; the
poll below is the fallback), conductor finds the owning issue (`NEX-<n>` in the
branch name, else the Linear link in the PR body, as reviews do, else the issue
that has the pull request as a Linear attachment) and the owning set (below).
The head is green or red by the CI gate's own rule (`ci_gate::classify`, one
function).

**How the owning set is found (NEX-338).** Once the head's checks have
finished:

1. The set that recorded the head branch (`session_groups.branches`), most
   recently active first, never a review set or a `gh-<repo>-pr-<n>` set, so a
   CI result never creates a set. A set records the branch checked out in its
   worktree after every turn (`Stop` hook), and also every branch whose
   remote-tracking ref `refs/remotes/origin/<branch>` points at the worktree's
   `HEAD`, which is what `git push origin HEAD:<branch>` leaves; `main`,
   `HEAD` and a branch another set already owns (a review set or a
   `gh-<repo>-pr-<n>` set never counts) are not taken, the last logged at
   `warn` with both sets. While `HEAD` is still an ancestor of `origin/main`
   (a turn that committed nothing) no pushed branch is taken, because other
   sets' fresh branches point at that same commit.
2. Else through the issue: the set the issue is dispatched to, named by its
   `session:` label or `linear-<key>` without one (labels read from Linear),
   if that set exists. The branch is then recorded on the set, so the next
   lookup is the first step. Linear not answering counts `linear_error` and the
   next poll retries; an issue in Done or Canceled, no issue, or no such set is
   `no_owner`.

A pull request with finished checks and no owner is never skipped silently: it
is counted `conductor_pr_checks_total{outcome="no_owner"}` and logged at `warn`
once per head (table `pr_unowned`, one row per pull request), and after 30
minutes unowned its open issue gets **one** Linear comment per pull request (not
per head), posted with `LINEAR_API_KEY`, saying what to do. Nothing is recorded
in `pr_checks_actions`, so every poll looks again until an owner is found: the
branch lookup at every poll, the lookup through Linear for the same head at most
every 10 minutes (`pr_unowned.issue_checked_at`), so a pull request that never
gets an owner costs few Linear reads.

- **Ready PR, green:** an issue in Todo or In Progress whose head is promotable
  is moved to In Review. The move's webhook runs the gate and starts the
  automatic review, and is subject to the send-back limit and `needs-human`
  like any move. No set is woken.
- **Several pull requests on one issue (NEX-399):** the issue is moved only when
  every open pull request attached to it in `CONDUCTOR_REVIEW_REPO`, by an
  allowed author, is ready and green. While another one is a draft, pending (no
  check runs included), red or unreadable, nothing is moved or recorded for the
  green one, so each poll looks again and the last one to turn green moves the
  issue. Merged and closed pull requests do not count. The other one's own
  result is handled as usual (a red one still wakes the set).
- **Draft PR, green:** the owning set is queued one `pr_checks_passed`; nothing
  is moved.
- **Red, ready or draft:** the owning set is queued one `pr_checks_failed`; the
  state is left alone, unless the issue is in In Review (next point).
- **Issue in In Review (NEX-397):** only a head whose latest check run completed
  after the issue entered In Review counts (`issue_state_entered`, as for
  promotable below); an older head belongs to the CI gate and is `ignored`.
  - Red, ready or draft: conductor moves the issue to In Progress, queues one
    `pr_checks_failed` and comments `CI failed on <repo> PR <n> at <short sha>;
    moved back to In Progress until it passes.` with the failed runs and their
    links. The move comes first: if Linear refuses it, nothing is queued or
    recorded (`linear_error`) and the next poll tries again; if queuing fails
    after the move, the next poll wakes the set (an earlier `ignored` record of
    the head is deleted before the move, so it cannot block this). It is not a
    send-back and counts towards no limit. A review queued or running is
    discarded because the issue left review; a review already posted still
    reaches the author as `review_feedback`. The fixed head is then promoted
    like any other, which starts a new review.
  - Green draft: one `pr_checks_passed`; nothing is moved.
  - Green and ready: `ignored`. A new head is not reviewed again by itself.
- **Draft -> ready** (`pull_request` `ready_for_review`): a new chance to
  promote that head. Green and promotable promotes at once; otherwise it
  promotes when CI turns green. It never wakes a set a second time.
- **Promotable**, for the pull request whose checks finished and not for the
  issue's other ones, means both: no review sent that head back (the reviewed heads
  are kept in `review_state.sent_back_heads`), and the head's latest check run
  completed after the issue entered its current state. The entry time is
  conductor's own record of the Linear state-change webhook
  (`issue_state_entered`); for an issue it has not seen move (before this was
  deployed) it is the issue's Linear `updatedAt`, which is never earlier than
  the real entry. So a human who moves an issue back to Todo on a green PR keeps
  control, and deploying promotes no old green PR.
- **An issue in the gate's watch (`ci_watch`):** the gate's paths win; no
  `pr_checks_*` event, no second move.
- **Once per head:** table `pr_checks_actions` `(repo, pr_number, head_sha,
  action, at)`. A wake-up is recorded in the same transaction that queues it, a
  promotion as `promoting` before the Linear move (released if the move fails)
  and as `promoted` after it. A head found `promoting` was cut short by a crash:
  the next webhook or poll makes the move if the issue still qualifies, else
  only records `promoted`. A duplicate
  webhook, the poll or a restart finds the row and does nothing. The one
  exception is promotion: a non-draft head recorded `woken_passed` or
  `woken_failed` (a draft made ready, or a red run re-run to green) may still
  be promoted by `ready_for_review`, a check event or the poll. That is a move,
  never a second wake-up. A head that is no longer the PR's head is ignored.
- **Poll:** every `review.ci.pollInterval`, next to the watch poll, for the
  open pull requests of `CONDUCTOR_REVIEW_REPO` whose head has no recorded
  action, or is recorded `ignored` or `promoting`, or is not a draft and is recorded
  `woken_passed` or `woken_failed`;
  an unowned pull request is included, so its owner lookup is retried. Such a recorded head is re-read every interval until it is
  promoted, retargeted `not_promotable` (sent back, or green before the issue
  entered its state, or issue in In Review, Done or Canceled), or
  replaced by a new head; a red one costs one check-runs read per interval and
  no Linear read. Calls are bounded: one list call per hundred open pull
  requests, one check-runs read per such pull request, and Linear reads only
  after its checks have finished (for an unowned pull request, every interval
  until it has an owner). A webhook for a
  head recorded `promoted` costs no GitHub call; for any other recorded head it
  reads the pull request and its check runs.
- **A head recorded `ignored`** woke nobody, so it stays open: once it is red, or
  green on a draft, with checks newer than the issue's entry into In Review, it
  is acted on as above (a late check that fails, or a head recorded before
  NEX-397). Until then it costs one check-runs read per interval, plus the
  Linear reads unless it is ready and green.
- **Events** queued for the set, in `<channel source="webhook" event="...">`:
  `pr_checks_failed` and `pr_checks_passed`, with `repo`, `pr_number`,
  `head_ref`, `head_sha` and `issue`; `pr_checks_failed` also carries
  `failed_runs` (each `name` and `html_url`).
- Needs reviews on (`CONDUCTOR_REVIEW_ENABLED`) and the GitHub App/webhook
  subscribed to `check_suite`, `check_run` and `pull_request` (the
  `ready_for_review` action is part of `pull_request`).
- Metrics `conductor_pr_checks_total{outcome}` (`promoted`, `woken_failed`,
  `woken_passed`, `not_promotable`, `gate_watching`, `duplicate`, `stale`,
  `no_owner`, `github_error`, plus `ignored` and `linear_error`); panel "Pull
  request CI results (per hour)" on the Conductor dashboard. The wake-ups for an
  issue in In Review are also counted in
  `conductor_pr_checks_in_review_total{outcome}` (`woken_failed`,
  `woken_passed`); panel "CI wake-ups while In Review (per hour)".

### CI on main (NEX-398)

A red `CI` run on `main` belongs to no open pull request, so nothing above sees
it, and no image is released until `main` is green. Conductor watches the
workflow file `ci.yml` on `main` (runs for a `push` or a `schedule`) of
`CONDUCTOR_REVIEW_REPO`. Code: `conductor/src/review/main_ci/`.

1. **Which run counts.** Only the newest run that finished red or green. A
   cancelled run and a newer run that is still going are skipped, so a red
   commit with a newer green one causes nothing.
2. **Re-run once.** A red first attempt has its failed jobs re-run. A green
   re-run was a flaky failure: counted, the failed job names logged, nothing
   else. A red later attempt (this re-run, or one somebody started by hand) is
   forwarded. Two kinds of first attempt are forwarded without a re-run, and
   the issue says so: a run without a failed job (a broken workflow file, for
   example), at once, and a run GitHub refused to re-run three times, after
   about 3 minutes.
3. **Who gets it.** Conductor collects the pull requests merged after the last
   green push run, with their issues and sets (the set that recorded the branch,
   else the one the issue is dispatched to, also when the issue is Done).
   - **Exactly one of them has a set that still exists:** that set is queued
     one `main_checks_failed` event with `repo`, `sha`, `run_url`,
     `failed_runs` (`name`, `html_url`) and `prs` (`number`, `title`, `issue`;
     every pull request in the range).
   - **Otherwise** (none, several, a nightly run, a commit without a pull
     request, Dependabot): one Linear issue `CI red on main: <failed checks>`,
     label `Bug`, no `session:` label, in `mainCi.issueState`. `Todo` dispatches
     it to a session of its own.
4. **One open issue.** While it is open, another red commit comments on it (the
   commit and the checks not reported before). A set is not woken again for
   checks it was already woken for; if a pull request it merged after the
   wake-up left them red, the Linear issue is created instead. An issue in
   Linear's trash counts as closed. When `main` turns green the open issue gets
   one comment `main is green again at <sha>`; its pull request closes it.

- **Latency:** the failure reaches a session about one CI duration (the re-run)
  plus at most a minute after the first red run. A `check_suite` event for
  `main` triggers a look at once; the poll (`review.ci.pollInterval`) is the
  fallback.
- **Shutdown:** a pod that is shutting down re-runs, wakes, creates and comments
  nothing and records nothing; the next pod acts.
- **Once per attempt:** table `main_ci_runs` (`repo`, `run_id`, `run_attempt`);
  the open failure is in `main_ci_failures`. The issue's id is stored before
  the issue is created, so a lost answer or a restart does not create a second
  one. A GitHub, Linear or database error records nothing and is retried, with
  a wait that starts at `review.ci.pollInterval` and doubles with every failure
  in a row up to 15 minutes, for webhooks too: a pass reads one page per commit
  since the last green run and shares the author app's rate limit with the CI
  gate. So after a long outage it can take up to 15 minutes to notice that the
  error is gone.
- **Metric** `conductor_main_ci_total{outcome}`: `flaky`, `woken`,
  `issue_created`, `issue_commented`, `github_error`, `linear_error`; panel "CI
  on main (per hour)".
- **Not covered:** failures of the `Release` workflow (they get a ticket,
  "Architect tickets") and Dependabot's own jobs.

| Value | Variable | Default | Meaning |
|---|---|---|---|
| `mainCi.assignee` | `CONDUCTOR_MAIN_CI_ASSIGNEE` | empty | Name or email of the issue's assignee. Empty turns the watch off. |
| `mainCi.team` | `CONDUCTOR_MAIN_CI_TEAM` | `NEX` | Key of the issue's team. |
| `mainCi.issueState` | `CONDUCTOR_MAIN_CI_ISSUE_STATE` | `Todo` | State the issue is created in; `Backlog` only files it. |

**Turning it on**, in this order:

1. Release and deploy a conductor image that has NEX-398.
2. Give the **author** GitHub App the repository permission **Actions: Read and
   write**, and accept it on the installation. Without it GitHub refuses every
   re-run (403): each red run is forwarded without one after three refusals, so
   flaky failures are forwarded too, and each refusal counts `github_error`.
3. Subscribe the webhook behind the Hookdeck source `github` to `check_suite`.
   Without it only the poll runs, which adds up to `review.ci.pollInterval`.
4. Set `mainCi.assignee`. Reviews must be on and `LINEAR_API_KEY` set.

### Tokens and the private key

Both GitHub App private keys are mounted read-only from `conductor-secret`, in
the `conductor` container only (NEX-371):

| Vault property | File | Variable |
|---|---|---|
| `GITHUB_APP_PRIVATE_KEY` (author app) | `/etc/conductor/github-app/private-key.pem` | `GITHUB_APP_PRIVATE_KEY_PATH` |
| `REVIEW_GITHUB_APP_PRIVATE_KEY` (Annette, optional) | `/etc/conductor/review-app/private-key.pem` | `CONDUCTOR_REVIEW_KEY_DIR` |

The files are `root:1000`, mode 0440: conductor's uid reads them through its
group, the reviewer uid 1001 cannot read them (the uid switch drops every
supplementary group), and nothing in the pod can write them. The mount is the
only source (NEX-377): the entrypoint validates the files and holds no code that
writes a key. In app mode a
missing or unusable author key stops the pod; a missing or unusable review key
only makes the reviewer identity not ready. Without `CONDUCTOR_GITHUB_MODE=app`,
an unreadable author key with `GITHUB_TOKEN` set falls back to the token, with a
warning in the log. The keys are also still in the container's environment,
through `envFrom`, but nothing reads them there.

**Outside the chart** (a local `docker run`), mount the keys as files too, and
set both variables; `GITHUB_APP_PRIVATE_KEY` in the environment has no effect.
The files must be readable by uid 1000 or gid 1000 and by no one else:

```bash
docker run --user 1000:1000 \
  -v "$PWD/github-app.pem:/etc/conductor/github-app/private-key.pem:ro" \
  -v "$PWD/review-app.pem:/etc/conductor/review-app/private-key.pem:ro" \
  -e GITHUB_APP_PRIVATE_KEY_PATH=/etc/conductor/github-app/private-key.pem \
  -e CONDUCTOR_REVIEW_KEY_DIR=/etc/conductor/review-app \
  ... <image>
```

**Rotating a key** is a Vault change. The ExternalSecret refreshes
`conductor-secret` within an hour and the kubelet then updates the mounted file.
The credential helper, and with it conductor's minting of review tokens, reads
the file on every call, so git and reviews use the new key without a restart. A
restart is needed for the entrypoint's validation, for a review key that was
missing or unusable when the pod started, and for running author sessions, whose
`github-mcp-server` is started with the key. Restart the pod after a rotation
(`kubectl -n conductor rollout restart deploy/conductor`), before deleting the old
key on GitHub.

Anyone holding Annette's private key can mint a token with every permission the
app has, so the key never reaches the review session:

- Her key is only at the mounted path above. No copy exists under `/data/review`,
  and the entrypoint deletes the old `identity/private-key.pem` and `app.env` at
  startup.
- **The session's token.** Before every review session starts (the checkout
  fetches with it, and again right before the session) conductor mints an
  installation token for the app limited to `contents: read`,
  `pull_requests: write`, `issues: read`, `metadata: read`, and checks GitHub's
  answer: a response with `contents` above read, or any `administration` or
  `workflows` permission, fails closed. No session starts, the Linear comment is
  `Review not started: the reviewer identity is not ready (<reason>)`, and
  `conductor_review_token_rejected_total` counts it. The token goes to the
  session through `identity/token` (replaced atomically). It is world-readable
  because conductor cannot hand a file to uid 1001 without privileges; the
  directory is writable only by conductor and the token is read-only on the
  repository. Deviation from "readable by uid 1001 only": a third uid in the pod
  would read it (Pull requests write, so it could post a review as Annette); the
  pod has only conductor's uid and 1001 today, and conductor's uid can read her
  key anyway.
- **Who reads it.** `github-mcp-server` is started by
  `conductor-review-github-mcp`, which passes the file's content as
  `GITHUB_PERSONAL_ACCESS_TOKEN` (the deployed version, 1.12.2, reads it once at
  start and does not reread it). The git credential helper
  (`conductor-review-git-credential`) and `conductor-review-gh` read the file on
  every call. `gh api` stays blocked.
- **Expiry.** A token lasts one hour. Conductor replaces the file every 30
  minutes (`conductor_review_token_renewals_total{outcome}`), which covers git
  and `gh`. The MCP server cannot reread, so its token is the one minted right
  before the session starts, and the timeout ends the session before it
  expires: at startup conductor checks that `CONDUCTOR_REVIEW_TIMEOUT` (45 min)
  plus the session start timeout (60 s) plus the 10 min stuck grace leaves at
  least 2 min of the hour, and refuses to start otherwise.
- **Resolving threads.** `.review/verdict.json` may list `resolved_threads`
  (`PRRT_…` ids) per PR. After the verdict passes its checks, conductor mints a
  token limited to `contents: write` and `pull_requests: write`, holds it in
  memory only, and resolves each listed thread with `resolveReviewThread`. A
  thread is skipped, logged and counted unless it belongs to the PR it was listed
  under, its first comment was written by Annette's bot, and it is unresolved.
  Both verdicts resolve. A failed resolve never fails the review; the Linear
  comment lists the threads still open. Metric
  `conductor_review_threads_resolved_total{outcome}` (`resolved`, `not_hers`,
  `wrong_pr`, `already_resolved`, `github_error`).

**Rollout order.** If the app gets Contents write while a key is still in the
session, the session can push (and a pushed `*-v*` tag builds and deploys an
image).

1. Merge and deploy with the app still on Contents read-only. Reviews work with
   read-only tokens; resolve calls fail as "Resource not accessible by
   integration", are logged, and the verdict comment lists the threads as open.
2. On the cluster, check that `/data/review` holds no key
   (`grep -rl 'PRIVATE KEY' /data/review` prints nothing) and that
   `/data/review/identity/ready` exists.
3. Only then: Settings → Developer settings → GitHub Apps → `annette-review` →
   Permissions → **Contents: Read and write**, and accept the new permissions on
   the installation.
4. On the next re-review, check that her accepted threads show as resolved by
   `annette-review[bot]`.

### The reviewer's GitHub identity (Annette)

The pull requests are authored by the author app (`nexus-mcp[bot]`), and GitHub
never lets an author approve its own pull request, so the reviewer is a second
GitHub App. The app has **Contents: Read and write**, which GitHub requires for
anyone to resolve a conversation, but a review session never holds anything
that can use it (see "Tokens and the private key" below). One-time setup:

1. **Create the app** (GitHub → Settings → Developer settings → GitHub Apps →
   New): name it `annette-review` (plain `annette` is taken; any free name
   works, its bot login becomes `<slug>[bot]`), upload Annette's avatar.
   - Permissions: **Pull requests** read and write, **Contents** read and
     write, **Issues** read and write (labels and comments), **Metadata**
     read-only. Contents write is what lets conductor resolve the threads
     Annette accepts; the review session still cannot push, because it only
     ever gets a token limited to Contents read and never the key (below).
     **Do not grant Contents write before the rollout order below is done.**
   - **Webhook: off.** Conductor gets every event through the existing
     repository webhook.
2. **Generate a private key** (downloads a `.pem`), and note the App ID.
3. **Install it** on `lassemand/nexus` only; the installation id is the
   number at the end of the installation's settings URL.
4. **Store the credentials**, with `patch` so the other properties stay:

   ```bash
   vault kv patch secret/nexus/conductor REVIEW_GITHUB_APP_ID=<id> REVIEW_GITHUB_APP_INSTALLATION_ID=<installation id> REVIEW_GITHUB_APP_PRIVATE_KEY=@<file.pem>
   ```

   `<id>` is the app's client ID (`Iv…`, GitHub's recommended JWT issuer) or
   its numeric App ID; both work. The installation id is always a number.

   Then delete the `.pem`. Never paste the key into a pull request, issue or
   chat. The ExternalSecret picks the properties up within an hour; restart
   the pod (`kubectl -n conductor rollout restart deploy/conductor`).
5. **Subscribe the repository webhook to `pull_request` events** (repository
   → Settings → Webhooks → the Hookdeck one → "Let me select individual
   events" → add **Pull requests**). Needed for the `review` label and, for the CI gate, `synchronize`.

At every start the entrypoint (`configure_review_identity`) prepares
`/data/review` (`CONDUCTOR_REVIEW_IDENTITY_DIR` is `/data/review/identity`):

| Path | What | Reviewer uid |
|---|---|---|
| `identity/` | the session's read-only token, a git config, an MCP config (GitHub as the reviewer app, Linear with `LINEAR_API_KEY` or the optional `REVIEW_LINEAR_READ_API_KEY`), the Claude settings (`conductor/deploy/reviewer-settings.json` plus the four conductor hooks), `bot-login`, and last `ready` (or `not-ready` with the reason) | read |
| `home/` | its `HOME`: `.claude.json`, the `reviewer` agent, transcripts, a copy of the model login | read and write |
| `cargo/`, `target/` | its own `CARGO_HOME` and `CARGO_TARGET_DIR` | read and write |

It mints a token to prove the credentials work and reads the app's slug
(`GET /app`) for the bot login, which it logs (`reviewer app:
annette-review[bot]`).

### The review session's boundary (NEX-285)

A review session reads untrusted text (the diff, comments) and runs the pull
request's code. So that a prompt injection in a pull request cannot merge,
close or edit pull requests, push, write to Linear as the author, or run
arbitrary commands as the author, the session is separated from conductor and
the author sessions in five ways.

**1. A separate uid, 1001 `reviewer`.** Conductor and the author sessions run
as uid 1000 and the container never runs as root. A review set's tmux pane
runs `conductor-review-launch claude ...` as uid 1000, which hands over to
`/usr/local/libexec/conductor-review-switch`, which becomes uid/gid 1001 and
execs `conductor-review-session` with an allow-listed environment. As 1001 the
session cannot read either app's private key (`/etc/conductor/github-app` and
`/etc/conductor/review-app`, `root:1000`, mode 0440), the
git credential cache socket, `/data/home/.claude.json` or `~/.claude`
credentials, a conductor process's `/proc/<pid>/environ`, or the tmux server's;
and cannot write any author worktree, the author's home, or the identity
directory (so it cannot rewrite its own settings). It can read and write its
own review checkout (`/data/review/checkouts/<set>`), `home/`, `cargo/` and `target/` (so a review compiles in
its own target directory, not the shared `CARGO_TARGET_DIR`: a build artifact
the reviewer can write must not be one the author builds from. The cost is one
more workspace build on `/data` per crate set touched, the first time, and
cargo's registry cache, a few hundred MB to a few GB; `rm -rf /data/review/target`
reclaims it).

- *Mechanism, and why it is the smaller surface.* A C program, 90 lines
  (`conductor/deploy/review-switch.c`), with the file capabilities
  `cap_setuid,cap_setgid+ep` set in the image. It can only become uid/gid 1001
  (compiled in; it cannot name root or anyone else), only runs for uid 1000 (the
  file is `root:agent 0750` and it checks its real uid), execs one fixed
  program, clears the environment down to an allow-list, drops supplementary
  groups, sets `no_new_privs` and `umask 022`, and has two more fixed modes (`--checkout <slug> <owner/name> <commit>`, `--remove <slug>`) that run `conductor-review-session` as 1001 with arguments validated in C against fixed character sets, never a shell. The alternative, a second
  container running the review tmux server as another uid, would need a shared
  volume with the author's container, a second set of credentials and probes,
  a way for conductor to drive a tmux server in another container (a socket
  both can write, which is itself an attack surface) and a different
  `sessions attach`; the helper changes none of that. The pod needs
  `allowPrivilegeEscalation: true` (the chart sets it explicitly) and keeps the
  default capability set; the entrypoint runs the switch with `--probe` and
  keeps the identity not ready if it does not reach uid 1001.
- *`/data` is made sticky.* The volume provisioner creates `/data` as `0777`
  without the sticky bit, which would let uid 1001 rename `/data/home` or
  `/data/worktrees` away and put its own in place. An init container
  (`data-sticky-bit`, root, all capabilities dropped but `FOWNER`, read-only
  root filesystem, one `chmod 1777 /data`) sets the bit before conductor
  starts; the entrypoint refuses to declare the reviewer ready while `/data` is
  world-writable without it. `/data/home` and `/data/state` are `0700`.
- *The review checkout is a clone, made and owned by the reviewer.* A `git
  worktree` shares the author's `.git`, which uid 1001 must not write, so the
  checkout is a standalone clone. Conductor runs
  `conductor-review-switch --checkout <set> <owner/name> <commit>`, and
  `conductor-review-session` then clones from GitHub as 1001 with the reviewer
  app's read-only credentials (`git init`, `fetch` of the commit, `checkout
  --detach`, verified against the commit asked for) into
  `/data/review/checkouts/<set>`, and creates `.review/`. Directory and files
  belong to 1001 with umask 022: only 1001 can write them, the author uid can
  read them (it needs only `.review/verdict.json`), and the only world-writable
  directory in the path is the sticky `/data` that the chart already needs.
  `/data/review` is the author's (0750, group reviewer, so the architect uid
  cannot enter it) and `/data/review/checkouts` is 1001's
  (0755); the root `data-sticky-bit` init container creates both with
  `conductor/deploy/data-init.sh` (the author uid cannot make a directory 1001
  owns). It has only CHOWN and FOWNER, no DAC_OVERRIDE, so the script hands
  `/data/review` to root while it makes `checkouts` and back to uid 1000 last;
  the image verification and release workflows run it with exactly those
  capabilities on a fresh volume and on one where `/data/review` already
  exists. The entrypoint keeps the identity not ready while `checkouts` is not
  owned by 1001. A clone runs outside the dispatcher's repository lock. Its
  network steps are bounded inside the session script with `timeout` (120 s and
  150 s, running as 1001, which conductor cannot signal), git aborts a transfer
  slower than 1 kB/s for 60 s, and conductor stops waiting after 5 minutes (a
  removal after 1). `--remove` needs no
  identity, so a set can be closed while the identity is not ready.
  Conductor never runs git inside the checkout, removes it with `--remove`
  (the author uid cannot), still removes a checkout from before the move under
  `/data/worktrees/review-*`, and refuses a checkout or `checkouts` directory the
  reviewer does not own. The verdict file is read as a regular file of bounded
  size, never through a link, and must be owned by the reviewer uid. Because the
  author owns `/data/review`, it could still rename `checkouts` away and put its
  own directory there; such a tree is refused (wrong owner), and a verdict file
  it wrote fails the ownership check. Git trusts the checkout because 1001 owns
  it; the identity gitconfig no longer sets `safe.directory "*"`.
- *The model login.* The reviewer cannot read `/data/home/.claude`, so
  `conductor-review-launch` copies the current `~/.claude/.credentials.json` into
  `home/.claude/` before each switch (subscription mode); with
  `ANTHROPIC_API_KEY` the key is passed through the switch's environment
  allow-list. A subscription login that refreshes in the reviewer's copy while
  the author's refreshes too can leave one of them stale until the next launch
  copies it again; a review is at most 45 minutes.
- *Tested.* `conductor/deploy/review-isolation-test.sh` starts sessions through
  tmux and the real switch and asserts every denial above plus that the
  operator's tmux (`sessions attach`, `send-keys`, `kill-session`) still
  drives the pane. CI job `review-isolation` runs it on a runner; the release
  and image-verification workflows run it inside the image.

**2. No raw GitHub API.** `Bash(gh api:*)` is gone. The reviewer app has Pull
requests: write, so `gh api` could close, edit or retitle any pull request.
Instead `conductor-review-gh` exposes `pr view|diff|checks <n>`, `reviews`,
`threads` (a fixed GraphQL query) and `post-review` (a `POST` of one
`.review/review-<n>.json` with only the keys `commit_id`, `event`, `body`,
`comments`), building every request itself, so the method and endpoint cannot be
chosen; replies and thread resolution use the GitHub MCP tools
(`add_reply_to_pull_request_comment`, `pull_request_review_write`). The wrapper
mints the reviewer app's token per call; no token sits in the session's
environment. Merge, close and edit paths (`merge_pull_request`,
`update_pull_request`, `issue_write`, `label_write`, ...) are not allowed and
are also on the deny list.

**3. No command injection through allowed tools.** `reviewer-settings.json`
allows only `conductor-review-git` (`log`, `diff`, `show`, `fetch origin`,
`checkout`, `status`, `rev-parse`, `blame`, `ls-files`), `conductor-review-cargo`
(`check`, `clippy`, `test`) and `conductor-review-gh`; raw `git`, `gh` and
`cargo` are denied. The wrappers reject `--config`, `-Z`, `--manifest-path`
outside the worktree, `--upload-pack`, `--receive-pack`, `-c`, `--exec-path`,
`--no-index`, `--output`, `ext::` remotes and more; clear `CARGO_*` (keeping
`CARGO_TARGET_DIR`), `RUSTC*`, `RUSTFLAGS`, `GIT_*`, `LD_PRELOAD` and the tokens;
refuse a worktree with a `.cargo/config` (a pull request controls it, and it can
name a runner or wrapper); and pin the toolchain to `stable`. Building a pull
request still runs its `build.rs` and proc macros: that is inherent to running
tests, and the uid is what contains it. Tests, one per rejected form, check the
exit code and that a marker file the injected command would have written is
absent (`conductor/tests/review_wrappers.rs`); `review_settings.rs` evaluates the
settings the way Claude Code's `dontAsk` mode does.

**4. Linear: the existing key, with only read tools allowed.** The reviewer's
`mcp.json` uses `LINEAR_API_KEY` (the decision recorded on NEX-285: reuse the
existing write key rather than issue a separate one), or
`REVIEW_LINEAR_READ_API_KEY` when that optional property is set.
`reviewer-settings.json` allows these Linear tools, one by one and only because
Linear marks each `readOnlyHint: true`: `SearchEntities`, `RetrieveEntities`,
`DescribeEntityTypes`, `ReadSkillGuide`, `ListIssues`, `QueryIssueActivity`,
`ExtractImages`, `ViewImage`, `ReadFile` and `ListDocuments`. The write
tools (`UpdateIssue`, `PostComment`, `MergePullRequest`, ...) are not listed,
and `dontAsk` refuses every tool that is not allowed; never deny `mcp__linear`
as a whole, because deny wins over allow. But **the
key itself is readable by the review session**, so a prompt injection that runs
code (through a pull request's `build.rs`, say) could use it with `curl` to write
to Linear as the author. This is an accepted risk. To close it, create a Linear
API key with the **Read** permission only and store it, with `patch` so the other
properties stay (never `put`):

```bash
vault kv patch secret/nexus/conductor REVIEW_LINEAR_READ_API_KEY=<read-only key>
```

and restart the pod after the ExternalSecret's 1h refresh. Conductor's own review
writes (comments, state moves) are unchanged and run in conductor, not in the
session.

Linear can rename its tools at any time (it did in December 2026, NEX-381), and
the session refuses every tool the settings do not name. The reviewer then
reviews without the issue and says `Linear issue not read: acceptance criteria
not checked.` in the review and the verdict. To fix it, update
`conductor/deploy/reviewer-settings.json` (needs a conductor image release) and
`infra/agents/reviewer.md`.

The settings also deny reading `/data/home`, `/data/state`, `/data/review/identity`,
`/proc` and the two GitHub App key mounts (`/etc/conductor/github-app`,
`/etc/conductor/review-app`). For the keys this is a second guard: their mode and
group already keep uid 1001 out.

**5. Fail closed.** There is no fallback to the author's credentials any more.
Every failure in `configure_review_identity` logs `review identity NOT ready:
<reason>`, keeps `ready` absent and writes the reason to `identity/not-ready`.
`StartSpec::for_key` refuses a review set with no ready identity (and never sets
`--dangerously-skip-permissions` on a review). A review trigger that finds the
identity not ready starts no session, posts one Linear comment `Review not
started: the reviewer identity is not ready (<reason>)`, counts
`conductor_review_failures_total{reason="identity_not_ready"}` and leaves the
issue in review. Startup keeps reviews off, with an error, when
`CONDUCTOR_REVIEW_IDENTITY_DIR` is unset.

**Not covered.** There is no per-uid network egress control inside one pod, so a
review session can reach the network, and holds the model credential it needs
(`ANTHROPIC_API_KEY`, or its copy of the subscription login) and the reviewer
app's read-only token (Contents read, Pull requests write; never the key). Conductor's loopback
listeners (hook port, webhook port) accept connections from any uid in the pod;
the hook endpoint is unauthenticated, so a review session could forge a hook
event for a set. Sandboxing `build.rs` and proc macros beyond the uid is out of
scope.

Without the three `REVIEW_GITHUB_APP_*` properties, a Linear key, or a working
switch, the identity is not ready and reviews start nothing.

Known limit: GitHub does not let anyone request a review from an app (see the
**`review` label**).

### The reviewer's own name in Linear (Annette)

Review comments and the move back to Todo are made by a Linear OAuth app
acting as itself, so they appear under the app's name and icon and use no paid
seat. Conductor uses Linear's **client-credentials grant** (an `app`-actor
token, valid 30 days, no refresh token): it fetches the token from the client
id and secret, renews it a day before expiry or when Linear rejects it, and
keeps it only in memory. Everything else conductor does in Linear still uses
`LINEAR_API_KEY`. One-time setup:

1. In Linear, **Settings → API → OAuth applications → New**: name it
   **Annette** and upload her icon.
2. In the app's settings, turn on **client credentials** (the app actor).
   Without it Linear answers
   `Client does not support the client_credentials grant type`.
3. Install the app on the NexusBoard workspace. The token covers every public
   team.
4. Store the credentials with `patch`, so the other properties stay:

   ```bash
   vault kv patch secret/nexus/conductor REVIEW_LINEAR_CLIENT_ID=<id> REVIEW_LINEAR_CLIENT_SECRET=<secret>
   ```

   The `dataFrom: extract` ExternalSecret turns them into environment
   variables with no chart change (within its 1h refresh, then restart the
   pod). Never paste them into a pull request, issue or chat.

Without `REVIEW_LINEAR_CLIENT_ID`, review writes fall back to `LINEAR_API_KEY`,
one warning is logged at startup, and
`conductor_review_linear_identity{kind="fallback"}` is 1. If the app token
fails (renewal fails or a 401), the write is retried with backoff and counted
in `conductor_review_linear_auth_failures_total`; it never switches to
`LINEAR_API_KEY` mid-flight.

## Architect tickets

Conductor files a Linear ticket when a Dependabot pull request is stuck
(NEX-386) or the release of an image failed (NEX-387). One short Claude Code session per job, agent `architect`
(`infra/agents/architect.md`, "Unattended mode"), writes it. Code:
`conductor/src/architect/`.

**Trigger.** When every check run on the head of an open Dependabot pull
request from this repository has completed, seen through `check_suite` /
`check_run` or the CI poll, like every other pull request's CI result:

| Checks on the head | Job kind |
|---|---|
| Any `failure`, `timed_out`, `cancelled` or `action_required` | `dependabot-ci-failed` |
| All green, and a dependency is a major update | `dependabot-major` |
| All green, minor and patch only | none (it merges itself, `docs/guides/releases.md`) |

One ticket per pull request (`dependabot-pr-<n>`), found again by the line
`<!-- architect-ticket:dependabot-pr-<n> -->` at the end of its description.
There is at most one job per head and kind, so a rerun does nothing; a new head
that needs a ticket gets a comment on the open one. When the pull request is
merged or closed conductor comments `PR #<n> merged` or `PR #<n> closed` on it,
without a session and without changing its state. A Dependabot pull request a
set already works on is that set's, as any other. A ticket is expected within
about 10 minutes of the last check; a missed webhook is picked up within
`CONDUCTOR_CI_POLL_INTERVAL`.

**Failed releases.** Conductor looks at each completed run of a workflow in
`CONDUCTOR_RELEASE_WORKFLOWS`, on `main` or a release tag, and decides per image
(`release-auto.yml` can release several):

| The image in the run | What conductor does |
|---|---|
| A job failed or timed out | Job `release-failed`: ticket `Release failed: <image> <version>`, label `release-failure`, marker `<!-- architect-ticket:release-<image> -->`; while that is open, a comment on it |
| Released | Comments `Released <image> <version>: <run url>` on the open ticket, if there is one. No session, no state change: a person closes the ticket |
| Cancelled, a dry run, or nothing to release or build (the run an automatic release's own tag starts) | Nothing |

The image and version come from the notice `release-plan` the plan job of
`release-image.yml` leaves on the run, or from the tag of a run started by one;
a release that failed before its version was planned says `unknown version`. One
job per image and attempt of a run, so running a failed release again gives a
comment, never a second ticket. A failure gets no ticket when another run
released that version, or released the image later, and neither does a run that fails before it
has any job (an invalid workflow file): conductor logs a warning. The session
gets the failed jobs' logs and the release plan (base tag, bump and the titles of
the pull requests in it); for a release nothing planned, such as a pushed tag,
the commits since the image's previous release tag instead.

Runs arrive as `workflow_run` webhooks. The GitHub App **and** the Hookdeck
source `github` must be subscribed to `workflow_run`, and the App needs the
*Actions: read* permission. At start and every `CONDUCTOR_RELEASE_POLL_INTERVAL`
conductor also lists the runs that finished since its stored watermark, which
moves only when every one was handled; the first start ever only sets it, so
older failures get no ticket. **While conductor is down nothing is filed**; the
poll catches up when it is back (a run started again more than a day after it
was created is seen through the webhook only). A ticket is expected about 10
minutes after the run failed, plus the poll interval if the webhook was missed.

The ticket goes to Backlog in team `NEX`, assigned to `Backend`, with the label
`dependabot` or `release-failure` (create them in Linear; a missing label is left
out) and never a
`session:` label. After the session conductor checks in Linear that exactly one
open ticket carries the marker and puts a new one's state, assignee and labels
right. A job is tried three times (again after 2 and 10 minutes), then `failed`:
alert `ConductorArchitectFailing`. Claude's usage limit puts the job back
without using an attempt and pauses the queue.

`scripts/conductor architect list` shows the queue, each job's ticket and why
one failed. Metrics are in `docs/guides/metrics.md`; dashboard "Conductor", row
"Architect".

**Settings.** Always on. It needs reviews on (they watch the pull requests),
`LINEAR_API_KEY`, the GitHub App and `CLAUDE_CODE_OAUTH_TOKEN` or
`ANTHROPIC_API_KEY` (no credentials-file mode). Without one of the first three
conductor logs an error at start and files nothing; without a model credential
each job fails.

| Variable | Default | Meaning |
|---|---|---|
| `CONDUCTOR_MAX_ARCHITECT_SESSIONS` | `1` | Sessions at once, apart from every other limit. |
| `CONDUCTOR_ARCHITECT_TIMEOUT` | `20m` | Longest session. |
| `CONDUCTOR_ARCHITECT_MODEL` | `opus` | Model; turns are capped at 30. |
| `CONDUCTOR_RELEASE_WORKFLOWS` | `release-auto.yml,release.yml,release-conductor.yml,release-analyst-prep.yml` | Workflow files whose runs release images. |
| `CONDUCTOR_RELEASE_POLL_INTERVAL` | `10m` | How often missed release runs are looked for. |

**Isolation.** The session reads logs, diffs and release notes that others
wrote, so it can do very little:

- Its own uid, 1002 `architect`, reached only through
  `conductor-architect-switch` (file capabilities, like the reviewer's). It
  cannot read the author's home, either GitHub App key, `/data/review` (mode
  0750, group reviewer) or any process environment but its own.
- No shell, no write tool, no GitHub token, `--permission-mode dontAsk`. It
  reads a copy of `main` without `.git` and the job's context, which conductor
  collects with the author app. It has Linear's read tools, `CreateIssue` and
  `PostComment`.
- `conductor architect guard` runs before every tool call and allows one Linear
  write: creating the ticket with exactly the decided team, state, assignee and
  labels, or commenting on the open one, never both.
- Fresh conversation per job, no worktree, never a session set.

**Accepted risk.** The session's environment holds `LINEAR_API_KEY` and the
Claude credential. Nothing it is allowed to run can send them anywhere but
Linear and Anthropic, but the key is not limited to the one ticket by Linear
itself, only by the settings and the guard.

## Webhooks

```
GitHub / Linear → Hookdeck → conductor-relay (two `hookdeck listen` + a receiver)
                           → Kafka topic conductor.webhooks → conductor
```

A webhook that arrives while conductor restarts waits in the topic (7 days) and
is handled as soon as the new pod reads (NEX-405). Before this, every rollout
lost the webhooks of its drain and start, because Hookdeck delivers nothing
later when no listener was connected.

- **The relay** is the Deployment `conductor-relay`: the containers
  `hookdeck-linear` and `hookdeck-github`, and the receiver `relay`
  (`conductor-relay` from conductor's image). The receiver listens on localhost
  only, writes each request unchanged to Kafka and answers 200 once the broker
  has it, 503 after 30 s, 413 over 2 MiB. It verifies nothing; conductor checks
  the signatures. The listeners hold `HOOKDECK_API_KEY` and nothing else from
  `conductor-secret`; the receiver holds no secret, and nothing mounts `/data`.
- **Its updates overlap.** Every conductor release updates it too. The new pod
  is up for 15 s (`minReadySeconds`; the Hookdeck CLI has no readiness endpoint)
  before the old one stops. An event may then arrive twice, and conductor
  ignores the second copy by its delivery id. When a pod stops, the listeners
  end first and the receiver, a native sidecar (Kubernetes 1.29 or later), last,
  after answering what is in flight.
- **Order of a sync:** the secret (wave -2), the relay (-1), then conductor (0).
  If the relay does not become available, ArgoCD does not update conductor.
- **Conductor** reads the topic as consumer group `conductor` while
  `kafka.brokers` is set. Kafka being down does not stop it.
- **Still lost:** webhooks sent while the relay itself is down, and those
  answered 503 if the Hookdeck connection has no retry rule. Check that the
  connections `linear` and `github` have one. Retry lost requests by hand in
  Hookdeck.
- **To look:** `kubectl --context orbstack -n conductor logs deploy/conductor-relay -c relay`
  (one line per webhook), row "Webhook relay" on the Conductor dashboard, alerts
  `ConductorWebhookLag`, `ConductorRelayProduceFailing` and `ConductorRelayDown`.

**Rollback:** revert the pull request that added the relay Deployment. The
listeners return to the conductor pod and deliver to its HTTP routes, which
still work. Messages left in the topic are not handled until the consumer is on
again; it then goes on from its committed offset and skips deliveries already
handled. Look at `ConductorWebhookLag`'s metric first, so that nothing is left
behind.

`hookdeck.enabled: false` removes the relay and with it all intake. The second
argument to `hookdeck listen` is the Hookdeck **source** name (`linear`, `github`), not the
destination name (`cli-linear`, `cli-github`) — the wrong one makes the CLI
prompt interactively, which in a container means it hangs with no useful log.

## Memory, and why `maxSessions` is the dial

Each concurrent session may run a workspace `cargo build`, peaking around
2–3 GiB. So `maxSessions × 3Gi` has to fit inside `resources.limits.memory`
**and** inside the OrbStack VM's memory setting.

If both do not hold, lower `maxSessions`. Raising the limit past what the VM
actually has just moves the failure from a cargo OOM to the pod being
OOMKilled — which takes every running agent session with it.

## Lost turns are resumed (NEX-323)

A turn whose Claude session dies before `Stop` is recorded `Lost`. That
happens when the container is OOMKilled or restarted without a clean shutdown,
or when the kernel OOM killer takes the Claude process and its tmux pane
disappears. Conductor no longer drops the task: it resumes the same
conversation in the same worktree.

- **Detection.** At startup every tmux session has died with the previous
  container, so a turn still recorded `Busy` or `Delivering` was lost to a
  **pod restart**. While conductor runs, the tmux reconciliation on every
  scheduler pass finds a set whose session is gone: **session vanished**.
  Metric `conductor_lost_turns_total{path="startup|tmux"}`.
- **What is resumed.** A task (`issue_todo`) or an author follow-up
  (`review_feedback`, `pr_checks_failed`, `pr_checks_passed`, a pull request
  comment). In the same transaction that records `Lost`, a `resume_lost` event
  wrapping the original is queued at the **front** of the set's queue
  (`pending_events.priority`), not to be delivered before
  `CONDUCTOR_LOST_RESUME_DELAY` (default `2m`). Review sets (`review-*`) are
  not resumed. A clean shutdown (`Interrupted`), a timeout, `SessionEnd`, and
  `sessions interrupt`/`kill`/`release`/`reset` are not resumed either.
- **Before delivery** conductor reads the issue in Linear (`LINEAR_API_KEY`).
  Done, Canceled, In Review, or any state other than In Progress or Todo drops
  the resume with a log line and no comment; a Linear error keeps it queued
  and checks again after 30 s. Without `LINEAR_API_KEY` resumes go ahead
  unchecked (one warning at startup). A pull request comment has no issue and
  is not checked.
- **The resumed turn** starts with `--resume` on the set's session id, in the
  same worktree (uncommitted changes kept) with the set's effective model. If
  that fails to start, conductor starts a fresh session once with the same
  prompt. The prompt is a fixed preamble (issue, cause, attempt; run
  `git status` and `git log`; find the existing PR with
  `gh pr list --head <branch>`; continue; push to that PR; never open a second
  one) followed by the original task.
- **Attempt limit.** At most `CONDUCTOR_LOST_RESUME_MAX` (default 2, `0` turns
  resuming off) resumes per issue in a row (table `lost_resumes`). The count
  resets when a turn for the issue completes, or when the issue enters Todo
  again. Past the limit conductor posts one comment, `Run lost N times in a
  row (last cause: …); not restarted automatically. Likely out of memory —
  move the issue to Todo to retry.`, and starts nothing.
- **Comments.** Each loss posts `Run interrupted (<cause>) at <time>; resuming
  in <delay> (attempt k of N).` as `LINEAR_API_KEY`. Comments go through an
  outbox (`recovery_notices`) written with the loss, so a crash neither loses
  nor repeats one.
- **Seeing it.** `scripts/conductor sessions list` has a `RESUME` column
  (`NEX-1 1/2 in 1m`, `checking`, `ready`, or `NEX-1 gave up (3 lost)`);
  `--json` adds `resume` and `lost_resumes`. Metric
  `conductor_lost_resume_total{outcome="resumed|dropped_issue_moved|limit|linear_error"}`;
  row "Lost turns" on the Conductor dashboard.

Latency: a resumed turn starts within `CONDUCTOR_LOST_RESUME_DELAY` plus one
scheduler pass (5 s) after conductor is back up or the session is found gone.

The chart does not set `CONDUCTOR_LOST_RESUME_DELAY` or
`CONDUCTOR_LOST_RESUME_MAX` yet; the binary's defaults apply. Values for them
follow in a separate change, after the image that understands them is
released (`docs/guides/ci.md`, "Chart and image: two steps"). A bad value is a
startup error.

## One shared cargo build directory

Every session gets `CARGO_TARGET_DIR=/data/target` (`cargoTargetDir`), so the
worktrees share one workspace build instead of each keeping its own `target/`,
which reached 4–40 GB per worktree and filled the disk. The cost: cargo locks
the build directory, so two sessions building at the same moment run one
after the other ("Blocking waiting for file lock on build directory"). Branches
that differ only in workspace crates reuse every dependency artifact.

Set `cargoTargetDir: ""` to go back to one `target/` per worktree. Space is
reclaimed by the nightly cache sweep (below, "Disk"); deleting `/data/target`
by hand while no session is building still works, but every set then
rebuilds from scratch.

## Disk

`/data` is declared at 100Gi (`persistence.size`), but local-path does not
enforce the size, so a full volume fills the OrbStack VM's disk instead.
Conductor's build caches are the bulk of it and nothing else ever removes
anything from them, so a CronJob, `conductor-cache-sweep`
(`templates/cronjob-cache-sweep.yaml`, NEX-324), sweeps them every night at
03:30 Europe/Copenhagen (`cacheSweep.schedule`, `cacheSweep.timeZone`).
`cacheSweep.enabled: false` turns it off. `concurrencyPolicy: Forbid`, a
missed run is dropped after `startingDeadlineSeconds` (1 h), and a run is
killed after `activeDeadlineSeconds` (30 min).

| Path | Container | Budget (`cacheSweep.budgetGiB`) |
| -- | -- | -- |
| `/data/target`, the authors' shared `CARGO_TARGET_DIR` | `sweep-author`, uid 1000 | `author`: 60 |
| `/data/worktrees/*/target`, leftovers from before the shared target dir | `sweep-author`, uid 1000 | none: the stale rule below |
| `/data/review/target`, the reviewer's builds (`conductor-review-cargo`) | `sweep-review`, uid 1001 | `review`: 15 |

**Least privilege.** One container per uid, matching the reviewer boundary.
Each mounts only its own area of the PVC through `subPath`: `sweep-author`
gets `target` and `worktrees`, `sweep-review` gets `review/target`. Neither
sees `/data/home`, `/data/state`, `/data/review/identity` or the other's area.
Neither has root, an added capability, a secret or a service-account token,
and both have a read-only root filesystem with an `emptyDir` on `/tmp` for the
toolchain probe. The pod uses the conductor image at the chart's pinned tag.
On an image without the bin (`conductor-v0.6.0` and older), the command logs
that and exits 0.

**Never under a running build.** Before touching a target dir, the sweep takes
cargo's own exclusive `flock` locks: every lock file in every profile dir
(`target/debug`, `target/release`, `target/<triple>/debug`, nested target
dirs). Cargo 1.100 has three lock files per profile dir: `.cargo-lock`,
`.cargo-build-lock` and `.cargo-artifact-lock`. `cargo build` holds all three
for the whole build, and `cargo check` and `clippy` hold the first two.
`flock` locks live in the node's kernel, so they exclude builds in the
conductor pod. The sweep takes all the locks or none, tries again every 5 s
and waits at most `cacheSweep.lockWaitMinutes` (20). If it still can't get
them, the dir is skipped for the night and counted
(`conductor_cache_sweep_skipped_total`). It never deletes without the locks.
A build that starts while the sweep holds them waits ("Blocking waiting for
file lock").

**Rules, in order.** Before each step the sweep checks the target dir's size,
and stops as soon as it is under budget. A dir already under budget is not
touched.

1. `old_toolchain`: units whose fingerprint `rustc` hash belongs to no
   installed toolchain. The hashes come from building a one-line crate with
   each toolchain in `$RUSTUP_HOME/toolchains`. If units built within the
   unused window carry a rustc hash and none of them is installed, the probe
   is assumed wrong and this step is skipped.
2. `unused`: units not used for `cacheSweep.unusedDays` (14).
3. `budget`: the least recently used units until under budget, every
   `incremental/` dir before any other unit.

A unit is removed whole: a `build/<package>/<hash>/` dir (cargo 1.100's layout:
fingerprint, outputs and build script run together), or every
`.fingerprint/`, `deps/` and `build/` entry of one hash in the older layout.
So cargo never sees half a unit; it just rebuilds it. Lock files, the profile
dirs and `CACHEDIR.TAG` are never removed. Files uplifted into the profile dir
(`target/debug/<bin>`) are hard links to a unit's output. Each is a unit of its
own, and only the bytes of inodes with no other link count as freed.

**"Last used" (`cacheSweep.timeRule`, `auto`).** `/data` is btrfs mounted
`noatime`, so read times never change. On a `noatime` mount (read from
`/proc/self/mountinfo`) the **fingerprint rule** is in use: a unit's last use
is the newest modification time of its `fingerprint/` files, which cargo
rewrites whenever it (re)builds the unit. "Unused" therefore means "not rebuilt
for 14 days": a dependency reused unchanged for longer than that can be removed
while the dir is over budget, and then rebuilds once. On a mount with access
times, the newest access or modification time of the unit's files is used.
The sweep reads fingerprints with `O_NOATIME`, so it never makes a unit look
used itself.

**Worktree `target/` dirs (`stale_worktree`).** With `CARGO_TARGET_DIR` set,
nothing should build inside a worktree. A `worktrees/<set>/target` whose
newest file or dir was modified more than `cacheSweep.staleWorktreeDays` (3)
ago is deleted whole, under its locks taken without waiting. A more recent one
is left alone and logged at `warn` ("something builds inside a worktree despite
CARGO_TARGET_DIR"), because that is a bug worth seeing.

**Metrics.** Pushed to the Pushgateway at the end of each run with
`telemetry::run_batch`, one job per container (`conductor-cache-sweep-author`,
`conductor-cache-sweep-review`), so neither push replaces the other's series:

* `conductor_cache_bytes{path,phase="before|after"}`;
* `conductor_cache_removed_bytes_total{path,rule="old_toolchain|unused|budget|stale_worktree"}` (this run's bytes);
* `conductor_cache_sweep_skipped_total{path,reason="locked"}`;
* `conductor_cache_sweep_last_success_timestamp`, set only when every removal
  succeeded.

The "Disk" row on the Conductor dashboard shows them, with the VM disk usage.
Alerts: `ConductorCacheSweepStale` fires once the CronJob is 3 days old, on
any of: no success for 3 days, never a push, or a target dir skipped as locked
on every run for 3 days. A skip is not a failure, so the run still sets its
last success; the alert reads the skip gauge,
`min_over_time(conductor_cache_sweep_skipped_total[3d]) >= 1`. The other alert
is `ConductorDataDiskFull` (node-exporter's
`node_filesystem_avail_bytes` for `/var/lib/rancher/k3s`, the btrfs filesystem
behind local-path, over 85 % for 15 minutes; local-path has no kubelet volume
stats). The conductor namespace has no NetworkPolicy, so the Pushgateway in
`nexus` is reachable.

**By hand.**

```bash
kubectl --context orbstack -n conductor create job --from=cronjob/conductor-cache-sweep cache-sweep-manual
kubectl --context orbstack -n conductor logs job/cache-sweep-manual -c sweep-author
kubectl --context orbstack -n conductor logs job/cache-sweep-manual -c sweep-review
```

A dry run deletes nothing and pushes nothing. Run it in the conductor pod as
the agent:
`conductor-cache-sweep --role author --target /data/target --worktrees /data/worktrees --probe-dir /tmp --dry-run`.

## Closing finished sets

The close sweep (`closeSweepMins`, `CONDUCTOR_CLOSE_SWEEP_MINS`, every 30
minutes) closes a set once its work is over. It always goes through the same
automatic close: never forced, queued events never discarded, and a dirty
worktree left alone and shown as `close blocked`. A set with a Linear label
closes when every issue in it is Done or Canceled.

A per-pull-request set (`gh-<repo>-pr-<n>`, made for a comment on a pull
request no set owns) has no Linear issues. The sweep closes it (NEX-325) once
all three of these hold:

* GitHub (`GET /repos/{owner}/{repo}/pulls/{n}` as the author app) says the
  pull request is merged or closed;
* the set has been idle (no turn, nothing queued) for
  `CONDUCTOR_PR_SET_CLOSE_GRACE` (default `24h`; also `90m`, `3600s` or plain
  minutes);
* no tmux client is attached.

A GitHub error never closes, and the next sweep tries again. The repo and
number are stored on the set (`session_groups.pr_repo`, `pr_number`) when its
first comment is queued. A set made before that column existed is matched only
if its slug is exactly `fallback_key(<CONDUCTOR_REVIEW_REPO>, n)`. Any other
set stays until `scripts/conductor sessions close <set>`. A new comment, or a
reopened pull request, after the close starts a fresh set. Review sets
(`review-*`) are closed by the review flow, as before. Outcomes are counted in
`conductor_set_closes_total{kind="linear"|"pr",outcome}`.

## Single replica is a correctness requirement

`replicas: 1` with `strategy: Recreate`, and both matter.

The dispatcher verifies each group's recorded PID against its own `/proc` to
decide whether a run is still alive. A second pod reads the first pod's live
runs as dead, marks them `Lost`, resets those groups to `Idle`, and starts
duplicate runs in them — two concurrent resumes of one Claude conversation,
the exact failure conductor replaced the old local watchdog to eliminate.

`Recreate` is part of the requirement: the default `RollingUpdate` briefly runs
two pods, and that window is long enough for the new pod's startup reconcile to
do precisely that to the old pod's work.

Making this genuinely multi-replica would mean scoping liveness by host
(storing a node or boot id alongside the PID). Not planned.

## Known gaps

- **`GITHUB_WEBHOOK_SECRET` is only honoured if set.** With it absent,
  conductor logs a warning and accepts unsigned payloads — while binding
  `0.0.0.0:8788` and spawning `claude --dangerously-skip-permissions` from
  webhook content. Set it.
- **No Postgres backups.** The cluster runs a single instance on local-path
  storage with `archive_command = /bin/true`. It now holds the session
  registry as well as `chronicle` and `backtest`.
- **MCP tokens land in plaintext on the volume.** `claude mcp add` takes the
  header as an argument, so the tokens appear in that process's argv and are
  then stored in `~/.claude.json`. Inherent to the CLI, not to this chart.
- **Runtime worktree trust is unverified.** The entrypoint pre-trusts
  `/data/repo` and `/data/worktrees`, but `hasTrustDialogAccepted` is keyed by
  absolute path and worktrees appear at runtime as `/data/worktrees/<slug>`. If
  parent trust does not cascade, `sessions attach` will hang on a trust prompt.

## Agent definitions

`infra/agents/*.md` are shipped as the ConfigMap `conductor-agents`, mounted
as a directory at `/etc/conductor/agents` (never `subPath`, which Kubernetes
does not update). The entrypoint copies them at pod start, and conductor
copies them again, atomically (temporary file, then rename; unchanged files
are left alone), right before every session start and resume: `*.md` to
`$HOME/.claude/agents/` and `reviewer.md` to the reviewer's home with mode
0666. A running turn is never touched; a merged change is in effect for the
next session start or resume, within a minute or two of ArgoCD's sync (the
time Kubernetes takes to update the mount). No pod restart is needed. A
missing or empty mount only logs a warning.
