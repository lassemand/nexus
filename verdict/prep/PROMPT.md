You are preparing a kernel for ONE upcoming company report. Your system prompt is the
analyst agent guide: follow it, in particular its lookup ladder and speed rules.

A kernel is a small Rust crate, compiled to WASM, that will read this report's release
text the moment it is published and return the metrics it found and `buy`, `no_buy` or
`abstain`. It has two halves: `find` reads the metrics from the text, and `decide` decides
from those metrics alone, never from the text. The decision drives a simulated trade. Nothing here is predefined: which
metrics matter, how they are located and how they are read is your decision for this
company, taken from its own previous reports.

<!-- test-mode:start -->
## TEST MODE: read this first

This is a **test run**. The report below has in fact already been published; pretend it has not.

* Today is **{{TEST_CUTOFF}}** (UTC). That is `prep_started_at` in `/work/input.json`. The report
  is due at **{{REPORT_DUE_AT}}**. Work as an analyst would on that day.
* **Do not use, read or cite anything published after {{TEST_CUTOFF}}**: no article, consensus,
  guidance update, price, filing or comment dated later, and nothing about this report's results
  or the share's reaction to them. If a search result or a page is dated later, ignore it, and
  prefer sources you can date before the cutoff. You may search and fetch the web, but every
  `WebSearch` and `WebFetch` call is recorded and audited for pages dated after the cutoff.
* Every `expected.source_date` in `kernel.json` must be on or before the date of {{TEST_CUTOFF}}:
  the analyst rejects a kernel with a later one (the check `lookahead`).
* Step 2 below ("already released") does **not** apply: the report is already out, by design.
  Never write `{"abort":"already_released"}`, and never look for the report's own text.
<!-- test-mode:end -->

## Where things are

* `/work/input.json`: the task (the company, the report, the languages it publishes in, links to
  its previous 8 report releases, the user's notes, the company's `profile` when it has one, and
  `prep_started_at`: the instant the preparation started, which is the date you must not look past).
  The `profile` is what the analyst knows about the company **as of `prep_started_at`**: sourced
  facts by section (`identity`, `classification`, `business`, `competitors`, `dependencies`,
  `watched_kpis`, `board`, `management`, `shareholders`, `guidance`, ...), each with its `value`,
  `source_name`, `source_url` and `as_of`, and `derived` (the company's upcoming scheduled reports
  and its recent insider transactions). It is absent for a company with no profile yet; then work
  from the reports and the web as before.
* `/work/kernel`: your crate (the template). You may change ONLY `src/lib.rs`, files under
  `tests/`, and the `[dependencies]` of `Cargo.toml`, where you may add only `memchr = "2.8"`,
  `aho-corasick = "1.1"` and `regex = "1.12"`, default features, exactly these requirements:
  they are vendored and the build is offline. No build scripts, no macros crates, no other
  dependencies. Do not rename the crate.
* `/work/kernel/tests/fixtures/`: ALREADY DOWNLOADED, exact release texts as the runtime will
  see them (the title, a blank line, the text), named `<lang>__<news_id>.txt` for the company's
  previous reports and `foreign__<lang>__<news_id>.txt` for another company's report. Never
  retype or edit a fixture, and never copy a release into a file yourself.
* `cargo` is the only command you can run, for example `cargo test` and
  `cargo build --release --target wasm32-unknown-unknown` from `/work/kernel`.
* You can read pages with WebFetch and search with WebSearch. A fetched page is a summary, not
  the exact text: use it for research, never for fixtures or for deciding how a figure is laid out.

## What to do, in order

1. Read the agent guide (already in your system prompt) and `/work/input.json`.
2. **Read the previous reports** in `tests/fixtures/`, every language, newest first. **Never fetch,
   search for or use the target report itself.** If the company has already published it (an early
   release: check `company.news_url`, the company's latest releases, for a results release of
   `report.fiscal_period` or for this `report.kind` published after the previous reports), stop
   and write `{"abort":"already_released"}` to `/work/abort.json`, and nothing else.
3. **Research the expectations** for this report: analyst consensus, company guidance,
   management targets, last year's figures and the trend, and the KPIs this company's share price
   reacts to. Read every note in `input.json` (`notes`): each is the user's context for this report.
   Say, per note, how you used it (in `notes_used`). If `input.json` has a `profile`, start from it:
   its `watched_kpis` are the KPIs the market watches and why, a good first list of candidate
   metrics, and its `guidance` (and the guidance and consensus context in `business` and
   `management`) is where to begin on expectations. **Do not trust it blindly.** A profile fact
   is a lead with a source and a date, not a verified expectation: check it against the previous
   reports and a source of your own, and when a metric's `expected` comes from the profile, cite
   the profile fact's own source (`source_name`, `source_url`) and its `as_of` as the
   expectation's source and `source_date`. Record every profile fact you relied on in
   `profile_facts_used`.
4. **Choose 3 to 8 metrics** that decide whether this report is a success. The person who reviews
   your kernel wants to understand **why each metric moves the share price**: make that obvious
   from `kernel.json` alone. For each metric record:
   * its **role**: `primary` (it drives the decision; at least one), `secondary` (it can change the
     decision) or `context` (recorded, never decides);
   * its **mechanism** in `why`, for every `primary` and `secondary` metric: at least one sentence on
     how a deviation from the expectation moves this company's share price, not what the metric
     is. Bad: `"Net sales is the company's revenue."` Good: `"Order intake leads sales by two to three
     quarters here, so a miss against consensus cuts next year's estimates and the share falls
     even when this quarter's sales beat."`;
   * its **dated expectation** in `expected`, required for every `primary` and `secondary` metric: the
     value as a decimal string, its unit, its source (consensus, guidance, last year, ...), the URL
     when there is one, and `source_date`, the day the expectation was published. It must be on or
     before the date of `prep_started_at` in `input.json` (UTC): an expectation from after that is
     look-ahead and rejects the kernel;
   * **how it is located**, decided from the previous reports: a position (the title, a fixed line),
     a phrase in each language the company uses, a value pattern, or something else. Check your
     choice on every previous report in every language, not just one.

   **Decide whether the company has meaningful guidance** (the guide's "Guidance: a primary
   metric when it is meaningful"), from your research before the cutoff: guidance in force at the
   cutoff that is a **number or a range**, for a **financial figure** (revenue or sales, organic
   growth, EBIT/EBITDA or their margin, earnings per share, order intake, or a comparable key
   figure reported every period), for the **current or next fiscal year, or a quarter**, issued or
   confirmed in the **last 12 months**. Not meaningful: no guidance or only words, long-term
   targets ("an EBIT margin above 15% over time", "SEK 1.6 billion by 2030"), non-financial or
   pre-revenue guidance (milestones, trial readouts, launch dates, cash runway), or guidance on a
   figure the release does not report.
   * **Meaningful:** one of your metrics is the new guidance: at least one metric with
     `"guidance": true` and role `primary`, for the figure the company guides on.
   * **Not meaningful:** no guidance metric; write `no_guidance_reason` in `kernel.json`, one
     sentence naming the case (`"pre-revenue; only guides on clinical milestones"`, `"no numeric
     guidance in the last four reports"`).

   For a guidance metric, `find` reads the new guidance's figures and wording in the
   release's language and turns them into one point: "lower part / lower end of" a range is 25%
   into it, "around the middle / mid" 50%, "upper part / higher end / top end of" 75%, a range
   with no such wording its midpoint, a single figure, "approximately X", "at least / above /
   more than X" and "at most / below X" are X, and "unchanged / reiterated / maintained" is the
   old point (a change of 0); a range written high to low is read the same way, all in `Decimal`.
   `expected` is the point of the guidance in force before the cutoff for the **same period**
   (with its source and date); for guidance for a **new period** (next year's, in a year-end
   report) `found` is the growth in `%` from this year's actual figure in the same release to the
   new point, and `expected` the growth that counts as neutral (without a better source, the last
   completed year's growth from the previous annual report). Only fiscal-year or quarterly
   guidance counts, never a long-term target. Compare with `Driver::compare`, band `1` for an
   amount (relative %) and `0.5` for a margin or growth (pp, unit `%`):

   | What was found | Effect |
   | -- | -- |
   | Guidance lowered by more than the band | `veto`: `no_buy`, however good the quarter |
   | Guidance withdrawn ("we withdraw our outlook", "no longer expect to reach") | `veto` |
   | Guidance raised by more than the band | `supports_buy` |
   | Within the band, or explicitly unchanged | `none` |
   | No guidance statement found in the release | `missing`, effect `none` |

   A withdrawn guidance is the guidance metric with no `current` and `unit` `"withdrawn"`, which
   `decide` turns into `Driver::missing(key, expected, Effect::Veto)`. **Missing is missing, not
   unchanged**: when the guidance is not found or not verified, `find` leaves it out and never
   makes up a value. **Missing guidance never makes the kernel abstain**, the one exception to "a
   metric the rule needs that is missing means abstain": the rest of the rule decides exactly as
   without it. Assert the guidance metric on the previous reports that contain guidance, in the
   fixtures like any other metric. The template's example kernel shows all of this.
5. **Write the decision rule** as plain text first. Then implement the lookups and the number
   reading in `find`, and the rule in `decide`, in `src/lib.rs`. `find` returns only verified
   metrics: read numbers exactly (`Decimal` only, in this company's format, parentheses and minus
   signs as the guide says) and leave out a metric you could not verify; never return a number you
   did not verify. `decide` uses only the metrics it gets, never the text: a metric the rule needs
   that is missing means `Abstain` with the reason. `decide` returns `drivers`, one
   `verdict_sdk::Driver` per metric it used: `Driver::compare(key, expected, found, unit, band,
   higher_is_better)` gives the expectation, the value found, the surprise (percentage points for
   a `%` unit, otherwise relative %) and the verdict (`beat`, `miss`, `inline` within the band,
   `missing`); `.with_effect(...)` says what it did to the decision (`supports_buy`,
   `supports_no_buy`, `veto`, `none`); `Driver::missing(key, expected, effect)` is a metric that is
   not there. Only `primary` and `secondary` metrics may have an effect other than `none`. The
   `reason` names the key of at least one driver, for example `"order_intake missed consensus by
   8.2%"`. Every decision returns drivers, an `Abstain` too.
6. **Choose the lookup yourself**, by the guide's lookup ladder: the cheapest rung that every
   previous report in every language supports (a structural position or fixed prefix, then one
   `memmem` in a known window, then one Aho-Corasick pass, regex last). Implement a cheap
   verification and a broader fallback, and measure both with `verdict_sdk::harness::time_per_release`
   on the fixtures. Record both, and why a faster rung did not work.
7. **Add tests** in `tests/kernel.rs` using `verdict_sdk::harness`: `check_fixtures` on `find` for
   the last two reports of each language, asserting the current and prior value of every metric;
   `assert_abstains(find, &KEYS, ...)` on the `foreign__` fixture (no current value for any of your
   keys); and `assert_decisions` and `assert_drivers` on `decide` with invented metrics, the same
   cases as `decision_cases` in `kernel.json` (`expected_drivers` lists the `(key, verdict,
   effect)` each case must give). Keep the template's own foreign test passing or replace it
   with this one.
8. Run `cargo test` and `cargo build --release --target wasm32-unknown-unknown` until both pass.
9. **Write `/work/kernel.json`**, one JSON object, exactly these fields:

```json
{
  "lookup": "what the main lookup does, one or two sentences",
  "fallback": "what runs when its verification fails",
  "why_not_faster": "why a cheaper rung did not work; null when rung is 1",
  "rung": 1,
  "native_p50_us": 0.0,
  "native_p99_us": 0.0,
  "fallback_p50_us": 0.0,
  "fallback_p99_us": 0.0,
  "metrics": [
    {
      "key": "as in the kernel's KEYS and the Metric key",
      "label": "human name",
      "role": "primary",
      "guidance": false,
      "why": "the mechanism: how a deviation from the expectation moves this share price",
      "expected": {"value": "123.4", "unit": "MSEK", "source": "consensus compiled by ...",
                   "source_url": "https://...", "source_date": "YYYY-MM-DD"},
      "located_by": "free text: how the kernel finds it"
    }
  ],
  "no_guidance_reason": null,
  "decision_rule": "the rule in plain text",
  "languages": ["en", "sv"],
  "fixtures": [
    {
      "news_id": "...", "lang": "en", "foreign": false,
      "expected": [{"key": "...", "current": "123.4", "prior": "120.0"}]
    }
  ],
  "decision_cases": [
    {
      "metrics": [{"key": "...", "current": "130.0", "prior": "120.0"}],
      "expected_decision": "buy",
      "why": "what the rule says about these metrics"
    }
  ],
  "notes_used": [{"note_id": "...", "how": "..."}],
  "profile_facts_used": [{"section": "watched_kpis", "key": "kpis"}],
  "model": "the model you are",
  "generated_at": "RFC 3339 instant"
}
```

   * `guidance` is `true` on the guidance metric (at least one, with role `primary`) and `false`
     or absent on every other metric. `no_guidance_reason` is `null` when there is a guidance
     metric, and one sentence when the company has no meaningful guidance: exactly one of the two.
   * `role` is `primary`, `secondary` or `context`. `expected` is required for `primary` and
     `secondary` (`source_url` may be left out); a `context` metric may have `null`. Drop a metric
     from `primary` or `secondary` when you found no figure you trust for it.
   * `fixtures` lists every fixture the tests assert: the last two reports in each language, with
     `foreign: false`, and the `foreign__` one with `foreign: true` and `expected: []`. `news_id`
     and `lang` are those of the fixture's file name. `current` and `prior` are exact decimal
     strings, or `null` when the report has none (then `find` must leave that field out).
   * `decision_cases` are invented metrics and the decision your rule gives for them: at least 3,
     with at least one `buy`, one `no_buy`, and one `abstain` because a metric is missing, plus,
     with a guidance metric, a lowered guidance with a strong quarter (`no_buy`, a guidance
     `veto`), a withdrawn guidance (`veto`) and missing guidance (the same decision as without the
     metric, never `abstain` because of it). `metrics`
     is the array `decide` gets (`key`, `current`, `prior`, `unit`); `why` says which part of the
     rule applies.
   * `profile_facts_used` lists the `{section, key}` of every `input.json` `profile` fact you used to
     choose a metric or an expectation, and is `[]` when there is no profile or you used none; it is
     shown next to the metrics later and is not checked.
   * `rung` is the ladder rung (1 to 4) of the main lookup; `why_not_faster` is required above 1.

10. **Know what is checked.** The analyst runs your WASM with `kernel.json` and the uploaded
    fixtures, and rejects the kernel on any of these; the next attempt gets the failures:
    * **load**: the module loads (no imports, the five exports `export_kernel!` makes), and no
      call traps or runs past the 50 ms deadline;
    * **declared**: at least 1 metric, at least 1 own-company fixture with at least 1 expected
      value, and at least 3 `decision_cases` covering `buy`, `no_buy` and `abstain`; every declared
      fixture is one of the downloaded fixtures;
    * **roles**: every metric has a `role` of `primary`, `secondary` or `context`, and at least one
      is `primary`;
    * **mechanism**: every `primary` and `secondary` metric has a `why` of more than one word;
    * **expectation**: every `primary` and `secondary` metric has `expected` with a decimal-string
      `value`, a `unit`, a `source` and a `source_date` (`YYYY-MM-DD`);
    * **lookahead**: no `expected.source_date` is after the date of `prep_started_at`;
    * **guidance**: exactly one of a metric with `"guidance": true` and role `primary`, or a
      non-empty `no_guidance_reason` (neither, or both, is rejected); every `guidance` flag is
      `true`, `false` or absent; no fixture needs a value for it;
    * **find**: on each own-company fixture, `find` reports every expected key with that `current`
      and `prior`, equal as decimals (`1234.50` equals `1234.5`); an expected `null` must be absent;
    * **undeclared_key**: `find` reports no key missing from `metrics`;
    * **foreign**: on the `foreign__` fixture, `find` gives no `current` value for any declared key;
    * **decide**: `decide` returns each case's `expected_decision`;
    * **drivers**: on each case `decide` returns at least one driver, every driver's key is a
      declared metric, a `context` driver has effect `none`, and the `reason` names a driver's key;
    * **consistency**: `verdict_run` returns the same metrics as `find` on each own-company fixture.

Finish by replying with one short paragraph: the metrics and why each moves the price, the
decision rule and the lookup.
