# analyst chart

Namespace `analyst`, picked up by the ApplicationSet (`infra/charts/analyst/analyst`). Runs the
`analyst` Deployment, its Service, PodMonitor, ServiceAccount and Role, the ExternalSecrets and
two NetworkPolicies. Architecture and settings: `docs/guides/analyst.md`.

`replicaCount` is `1` (NEX-334); never more (the trade timers are in-process), and `0` stops the analyst.
ArgoCD deploys the chart through `nexus-app-charts`, and Image Updater keeps `image.tag` (`lmapwns/nexus`) and
`analyst.prepImage` (`lmapwns/nexus-analyst-prep`) on the newest releases.

## Vault keys

`nexus/analyst` (database URLs; user `nexus`, as signal's):

```bash
vault kv put secret/nexus/analyst \
  DATABASE_URL='postgres://nexus:<PASSWORD>@nexus-postgres.nexus.svc.cluster.local:5432/analyst?sslmode=require' \
  SIGNAL_DATABASE_URL='postgres://nexus:<PASSWORD>@nexus-postgres.nexus.svc.cluster.local:5432/backtest?sslmode=require'
```

No read-only role exists on the `backtest` database, so `SIGNAL_DATABASE_URL` is the same role as
signal's; the service opens that connection read-only (`default_transaction_read_only = on`).

`nexus/analyst-prep`: the Claude subscription token the preparation, test and profile Jobs run on, and its
expiry date. See "Claude subscription token" below.

Never commit a real key or token.

## Claude subscription token

The analyst's Jobs run Claude Code on a Claude subscription (NEX-330), not on metered API billing. Each Job gets
exactly one credential: `CLAUDE_CODE_OAUTH_TOKEN` from the Secret `analyst-prep-secret` (`secretKeyRef`), and
**never** `ANTHROPIC_API_KEY`: Claude Code prefers an API key when both are set, so one leftover key would bill the
API without anyone noticing. Tests of the Job specs check this for every kind of Job. The token is the analyst's
own (`claude setup-token`), not conductor's, with its own expiry and alert; both draw on the same subscription's
usage limits.

Two ExternalSecrets read Vault `nexus/analyst-prep`:

* `analyst-prep-secret`: `CLAUDE_CODE_OAUTH_TOKEN` only. Only the Jobs mount it (one key, by `secretKeyRef`).
* `analyst-credential-meta`: `CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT` only (an RFC 3339 date or date-time). The
  analyst Deployment reads it through the Kubernetes API, with a Role rule `get` on `secrets` limited by
  `resourceNames` to `analyst-credential-meta`, so it can read the date and never the token.

The analyst reads the date at startup and every 10 minutes and exports
`analyst_claude_credential_expiry_timestamp_seconds` and `analyst_claude_credential_expiry_known` (0 when the date
is missing or unreadable; the reason is logged at warn). A rotation therefore needs **no restart** of the analyst,
whose trade timers live in the process. Alerts: `AnalystClaudeCredentialExpiring` (7 days before),
`AnalystClaudeCredentialExpired`, `AnalystClaudeCredentialExpiryUnknown` (after 1 h); the "Analyst" dashboard shows
the days left.

**Store or rotate the token.** A token from `claude setup-token` is valid for about a year and cannot renew itself.
Give Vault the token on stdin, never on the command line (where it would land in the shell history and the process
list):

```bash
claude setup-token   # copy the token
read -rs TOKEN       # paste it, Enter (not echoed, not in the history)
printf '%s' "$TOKEN" | vault kv patch secret/nexus/analyst-prep \
  CLAUDE_CODE_OAUTH_TOKEN=- CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT=<YYYY-MM-DD>
unset TOKEN
```

`CLAUDE_CODE_OAUTH_TOKEN=-` makes Vault read the value from stdin; `printf` is a shell builtin, so the token is in no
process's arguments, and it adds no trailing newline (typing the token straight into `vault kv patch ... =-`
works too: paste it, then Ctrl-D twice, without Enter).

`<YYYY-MM-DD>` is the expiry `claude setup-token` reports (about a year from today). The ExternalSecrets refresh
within an hour (`kubectl --context orbstack -n analyst annotate externalsecret analyst-prep-secret
analyst-credential-meta force-sync=$(date +%s) --overwrite` to do it now); the next Job uses the new token, and the
gauge follows within 10 minutes.

**Rollout** (two steps, `docs/guides/ci.md`, "Chart and image"):

1. The code PR is merged, and `nexus` and `nexus-analyst-prep` are released.
2. Store the token as above. Then a chart PR bumps both image tags and switches the chart: `analyst-prep-secret`
   reads `CLAUDE_CODE_OAUTH_TOKEN` instead of `ANTHROPIC_API_KEY`, the ExternalSecret `analyst-credential-meta` and
   the Role rule are added. Done in NEX-334 (`nexus` 0.32.0, `analyst-prep` 0.4.0).

**Remove the API key** after the first Job that succeeded on the subscription. `vault kv patch` cannot delete one
key, so write the path again with only the keys that stay (`vault kv put` replaces the whole secret; the token
again on stdin):

```bash
vault kv get -field=CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT secret/nexus/analyst-prep   # note the date
vault kv get -field=CLAUDE_CODE_OAUTH_TOKEN secret/nexus/analyst-prep | tr -d '\n' \
  | vault kv put secret/nexus/analyst-prep CLAUDE_CODE_OAUTH_TOKEN=- CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT=<YYYY-MM-DD>
vault kv get secret/nexus/analyst-prep   # only the two keys are left
```

On a KV v2 mount `vault kv metadata get secret/nexus/analyst-prep` lists the versions; older versions still hold
the key until they are destroyed (`vault kv destroy -versions=<n> secret/nexus/analyst-prep`).

**Usage limits.** There is no API-key fallback. A Job whose Claude Code run ends on a usage or rate limit (Claude
Code's own error fields: the API's 429, an assistant message with error `rate_limit`, or a rejected
`rate_limit_event`; never the model's text) reports it in its abort with `failure_reason: "rate_limited"`. The run
is stored as failed with `failure_reason = 'rate_limited'` in `prep_runs` or `profile_runs`, counted under outcome
`rate_limited` in `analyst_prep_runs_total`, `analyst_profile_runs_total` and `analyst_test_runs_total` (and reason
`rate_limited` in `analyst_prep_failed_total`, so `AnalystPrepFailing` sees it), and retried by the existing rules.
A live preparation can therefore miss its report while the subscription is exhausted; the "Analyst" dashboard shows
the count of the last 24 hours.

**Budgets.** `PREP_MAX_BUDGET_USD` (15, in the image), `PROFILE_STATIC_BUDGET_USD` (10) and
`PROFILE_DYNAMIC_BUDGET_USD` (3) keep their settings and defaults. On a subscription nothing is billed: they cap how
much work one run may do, measured in Claude Code's own cost estimate. Claude Code 2.1.355 (the version the prep
image pins) checks `--max-budget-usd` against that estimate the same way whatever the credential (it ends the run
with `error_max_budget_usd`); this was read from the 2.1.285 client (the changelog up to 2.1.355 changes only the
prices), not yet seen in a live run on the token. If a run on
the token shows otherwise (`total_cost_usd` 0 and no `error_max_budget_usd` past the budget), the turn limit
(`--max-turns`) and the Job's deadline (`PREP_TIMEOUT`, `PROFILE_*_TIMEOUT`) are the cap.

`nexus/analyst` also takes the Linear key the analyst files **data requests** with (NEX-320; profile Jobs list the
sources they cannot reach, the service files one de-duplicated Linear issue per source domain for the owner,
`analyst/README.md`, "Data requests"). Add it without touching the other keys:

```bash
vault kv patch secret/nexus/analyst LINEAR_API_KEY=<LINEAR_API_KEY>
```

Which key: a dedicated Linear OAuth app token (actor `app`, access token starting `lin_oauth_`) with only the
scopes `read`, `issues:create` and `comments:create` is the narrowest that works: the service reads a team, a
user, a label, a workflow state and an issue's state, creates issues and comments, and nothing else. Two things
need more: creating the `data-request` label needs `write`, so **create the label `data-request` in the team
first** (an issue is filed without a label, with a warning in the log, when it is missing and the key may not
create it); and a personal API key has no scopes at all, so it can do everything its owner can. Whichever key,
it is read by the analyst process only: the Job spec builder passes a Job its own environment and the Claude
subscription token, and tests check that no Linear key or setting reaches a Job.

The Deployment reads `LINEAR_API_KEY` (and optionally `PROFILE_REQUEST_ASSIGNEE`, `PROFILE_REQUEST_TEAM`,
`PROFILE_REQUEST_MAX_NEW_PER_DAY`) from the environment; with no key the service stores data requests and files
none. The chart wiring (the ExternalSecret key and the environment variable) comes in a second pull request, after the
`nexus` image that reads it is released (`docs/guides/ci.md`, "Chart and image"). Before the first real filing,
check in Linear: the issue lands in team `NexusBoard`'s Backlog, assigned to the owner, with label `data-request`
and no `session:` label.

## Rotating the Claude token

The analyst's Jobs run on their own Claude subscription token (`CLAUDE_CODE_OAUTH_TOKEN` and
`CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT` in `nexus/analyst-prep`, NEX-330). A token from `claude setup-token`
lasts about a year and cannot renew itself. When `AnalystClaudeCredentialExpiring` fires, run on your own
machine (your `claude`, `vault` and `kubectl` logins):

```bash
nexus analyst claude-token            # --dry-run first to see the steps; --expires-at 2027-11-14 to set the date
```

It runs `claude setup-token`, patches `secret/nexus/analyst-prep` (token on stdin, never an argument, log or
file), force-syncs the ExternalSecrets `analyst-prep-secret` and `analyst-credential-meta`, waits until the
Secret `analyst-prep-secret` holds the token (compared by SHA-256) and checks
`analyst_claude_credential_expiry_timestamp_seconds` on the analyst's `/metrics` through a `kubectl port-forward` (the image has no `curl`). **Nothing is restarted**: each
Job reads the Secret when it starts, and restarting the analyst would drop its in-process trade timers. The new
token is used by the next Job as soon as the Secret has synced (about a minute). The analyst re-reads the expiry
date every 10 minutes; if the metric still shows the old date, the command says so and how long to wait (up to 11
minutes). Every failure says what state things are in and the command that finishes the job.

## Quote stream settings

`analyst.quoteStreamUrl` (`QUOTE_STREAM_URL`, the `saxo-quotes` WebSocket `/quotes/stream`), `analyst.quoteStreamHeartbeatTimeout`
(`QUOTE_STREAM_HEARTBEAT_TIMEOUT`, `3s`), `analyst.quoteMaxAge` (`QUOTE_MAX_AGE`, `1h`, fallback quotes only) and
`analyst.watchLead` (`WATCH_LEAD`, `12h`) are in `values.yaml`; meanings in `analyst/README.md`. The analyst pod reaches
`saxo-quotes` on port 8080 for both `GET /quote` and the WebSocket; the `analyst` NetworkPolicy restricts only ingress.

## Network isolation

`analyst-prep` selects pods labelled `app.kubernetes.io/name: analyst-prep`: no ingress; egress to
kube-dns, the `analyst` Service on 8081 and TCP 443 to `0.0.0.0/0` except the pod CIDR, service CIDR
and the MetalLB range (`networkPolicy.*` in `values.yaml`), so a Job reaches Anthropic (Claude), MFN and the web and
nothing in the cluster (no Kafka, Postgres, Vault or Alloy). The Jobs have no `OTEL_*` variables and run with
`automountServiceAccountToken: false`.

Check enforcement before the first live preparation (a policy no CNI enforces does nothing):

```bash
kubectl --context orbstack -n analyst run np-check --rm -it --restart=Never \
  --labels=app.kubernetes.io/name=analyst-prep --image=nicolaka/netshoot -- sh -c \
  'nc -z -w 3 nexus-kafka-bootstrap.nexus.svc 9092; echo "kafka exit=$? (must not be 0)"; curl -sI -m 5 https://api.anthropic.com | head -1'
```

## Alerts

Rules are in `infra/charts/nexus/prometheus/rules/nexus.rules.yml` (group `nexus.analyst`), tested in
`nexus.rules.test.yml`. Metric names of the release path (`analyst_release_to_decision_seconds`,
`analyst_quotes_total{source,purpose,outcome}`, and on the dashboard `analyst_publish_to_decision_seconds`,
`analyst_decisions_total{decision}`, `analyst_entry_delay_seconds`, `analyst_quote_lateness_seconds`,
`analyst_quote_age_seconds{source}`, `analyst_quote_stream_connected`, `analyst_quote_stream_reconnects_total`, `analyst_watched_instruments`,
`analyst_prep_duration_seconds`, `analyst_prep_cost_usd_total`) belong to NEX-254/255/253 and must match
what those tasks register.

| Alert | Expression | Runbook |
|---|---|---|
| `AnalystDown` | `kube_deployment_spec_replicas{namespace="analyst",deployment="analyst"} > 0 unless on () max(up{job="analyst"}) == 1` for 5 m | `kubectl -n analyst describe pod -l app=analyst`, logs; the Recreate strategy means a bad rollout leaves no pod. Replicas 0 never alerts. |
| `AnalystKernelMissingSoon` | `analyst_next_report_seconds` in `[0, 3600)` and `analyst_targets{status=~"waiting\|preparing\|failed"}` summing above 0, for 5 m | The next report has no accepted kernel and will abstain. Look at `prep_runs` and the Job logs; add a note (`nexus expect`) for a failed target to get one more attempt. |
| `AnalystPrepFailing` | `sum(increase(analyst_prep_failed_total[6h])) >= 3` | Split by `reason`: `launch` (RBAC, image), `failed`/`timed_out` (Job logs, the token in `analyst-prep-secret`), `rate_limited` (the Claude subscription's usage limit; wait or free usage, no fallback), `rejected` (the upload failed validation). |
| `AnalystClaudeCredentialExpiring` | `analyst_claude_credential_expiry_timestamp_seconds - time() < 7d` for 1 h | Rotate the token ("Claude subscription token"). No restart needed. |
| `AnalystClaudeCredentialExpired` | the same `<= 0` for 5 m (critical) | Every Job fails until a new token is stored. |
| `AnalystClaudeCredentialExpiryUnknown` | `analyst_claude_credential_expiry_known == 0` for 1 h | `CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT` is missing from Vault or not a date, the Secret `analyst-credential-meta` is missing, or the Role rule is; the analyst log says which ("Claude credential expiry unknown"). |
| `AnalystDecisionSlow` | p99 of `analyst_release_to_decision_seconds` above 0.05 for 10 m | CPU throttling of the pod (limits 2 CPU), kernel run times, a slow database write on the release path. |
| `AnalystQuoteErrors` | share of `analyst_quotes_total{source="request"}` (the `GET /quote` fallback; stream reads are not counted) whose outcome is not `ok`, `accepted` or `rejected` (a retry while the quote is not tradable is not an error) over 20 % (at least 5 quotes in 10 m), Mon-Fri 07:00-16:00 UTC, for 10 m | Outcome split on the dashboard; then the Saxo dashboard and `saxo_quote_requests_total{outcome}`. |
| `AnalystQuoteFallbackUsed` | `increase(analyst_quotes_total{source="request"}[15m]) > 0`, Mon-Fri 07:00-16:00 UTC (severity info) | The analyst fell back to `GET /quote`, which should be rare. Check the Analyst dashboard and the Saxo "Quote stream" row (`SaxoQuoteStreamDown`), or a thin share without a watch. |
| `SaxoQuotesDown` | `increase(saxo_quote_requests_total{outcome="no_token"}[5m]) > 0` for 5 m | Re-authenticate saxo-stream (`docs/guides/saxo-oauth-setup.md`); entries fail until it has a token. |
