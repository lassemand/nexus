# analyst chart

Namespace `analyst`, picked up by the ApplicationSet (`infra/charts/analyst/analyst`). Runs the
`analyst` Deployment, its Service, PodMonitor, ServiceAccount and Role, two ExternalSecrets and
two NetworkPolicies. Architecture and settings: `docs/guides/analyst.md`.

`replicaCount` is `0` until the preparation launcher, releases and trades (NEX-253 to NEX-255) are
merged and the Vault keys below exist. Set it to `1` then; never more (the trade timers are in-process).

## Vault keys

`nexus/analyst` (database URLs; user `nexus`, as signal's):

```bash
vault kv put secret/nexus/analyst \
  DATABASE_URL='postgres://nexus:<PASSWORD>@nexus-postgres.nexus.svc.cluster.local:5432/analyst?sslmode=require' \
  SIGNAL_DATABASE_URL='postgres://nexus:<PASSWORD>@nexus-postgres.nexus.svc.cluster.local:5432/backtest?sslmode=require'
```

No read-only role exists on the `backtest` database, so `SIGNAL_DATABASE_URL` is the same role as
signal's; the service opens that connection read-only (`default_transaction_read_only = on`).

`nexus/analyst-prep` (needed before the first live preparation):

```bash
vault kv put secret/nexus/analyst-prep ANTHROPIC_API_KEY=<YOUR_ANTHROPIC_API_KEY>
```

Never commit a real key.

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
it is read by the analyst process only: the Job spec builder passes a Job its own environment and the Anthropic
key, and tests check that no Linear key or setting reaches a Job.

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
and the MetalLB range (`networkPolicy.*` in `values.yaml`), so a Job reaches Anthropic, MFN and the web and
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
| `AnalystPrepFailing` | `sum(increase(analyst_prep_failed_total[6h])) >= 3` | Split by `reason`: `launch` (RBAC, image), `failed`/`timed_out` (Job logs, API key, quota), `rejected` (the upload failed validation). |
| `AnalystDecisionSlow` | p99 of `analyst_release_to_decision_seconds` above 0.05 for 10 m | CPU throttling of the pod (limits 2 CPU), kernel run times, a slow database write on the release path. |
| `AnalystQuoteErrors` | share of `analyst_quotes_total{source="request"}` (the `GET /quote` fallback; stream reads are not counted) whose outcome is not `ok`, `accepted` or `rejected` (a retry while the quote is not tradable is not an error) over 20 % (at least 5 quotes in 10 m), Mon-Fri 07:00-16:00 UTC, for 10 m | Outcome split on the dashboard; then the Saxo dashboard and `saxo_quote_requests_total{outcome}`. |
| `AnalystQuoteFallbackUsed` | `increase(analyst_quotes_total{source="request"}[15m]) > 0`, Mon-Fri 07:00-16:00 UTC (severity info) | The analyst fell back to `GET /quote`, which should be rare. Check the Analyst dashboard and the Saxo "Quote stream" row (`SaxoQuoteStreamDown`), or a thin share without a watch. |
| `SaxoQuotesDown` | `increase(saxo_quote_requests_total{outcome="no_token"}[5m]) > 0` for 5 m | Re-authenticate saxo-stream (`docs/guides/saxo-oauth-setup.md`); entries fail until it has a token. |
