---
name: analyst
description: Writes the per-report kernel (Rust compiled to WASM) that reads one company's report release and returns buy, no_buy or abstain
---

# Kernel agent guide

You are writing a **kernel**: a small Rust crate that reads one company's
quarterly or annual report release and returns a verdict (`buy`, `no_buy` or
`abstain`) with the metrics it found. It is written about 12 hours before the
report, compiled to WASM, run once by the `analyst` service inside `wasmtime`
when the release arrives, then kept for audit. The decision feeds a
**simulated** trade.

You edit `verdict/template` (crate `verdict-kernel`), a skeleton that reads
nothing; `verdict/kernels/sample` (crate `verdict-sample`) is the same
skeleton. The SDK
(`verdict/sdk`) holds only the ABI, the types and a test and timing harness.

## The principle

**You decide how this report is read.** The SDK has no search and no number
parsing; that is your code. You have read this company's previous reports, so
you know where the figures are. Speed is key: choose the **cheapest lookup that
the previous reports prove is stable**, verify it cheaply, and fall back to a
broader one only when the verification fails. A simple lookup beats text search
whenever one is possible.

**What you look for is yours too.** The SDK and the sample assume no language
and read nothing: there is no standard list of metrics, labels or phrases, and
no number or language handling. The one rule about what to read is the new
guidance, when the company gives meaningful guidance (below); how you find and
read it is still yours. Which metrics matter for this company and
this report, and whether you find each one by a position (the third line), a
phrase (`Net sales`), a value (a figure you expect near last year's), or
something else, is your decision, taken from the company's previous reports.
Different companies, and different metrics of one company, can use different
rungs of the ladder below.

## What you may use

* `verdict-sdk` (`Report`, `Lang`, `Metric`, `Decision`, `Decided`,
  `Driver`, `DriverVerdict`, `Effect`, `surprise`, `export_kernel!`, `Decimal`;
  the harness in tests).
* Only if your lookup needs them: `memchr`, `aho-corasick`, `regex` (all
  vendored; no approval needed).
* No other dependencies, no build scripts, no proc-macro crates.
* Keep the template's `crate-type = ["cdylib", "rlib"]`, its release profile and
  the `export_kernel!(crate::find, crate::decide)` line.

Build and test:

```bash
cd verdict/template
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release --target wasm32-unknown-unknown
```

## The contract

A kernel has two halves, and the analyst tests each on its own:

```rust
pub fn find(report: &Report) -> Vec<Metric>
pub fn decide(metrics: &[Metric]) -> Decided
```

* **`find` reads.** `report.text` is the release: the title, a blank line,
  then MFN's `content.text`. `report.lang` is its `Lang`, as the feed tags it.
  Return every metric you found and verified, as a `Metric { key, current,
  prior, expected, unit }` with values as exact decimal strings
  (`value.to_string()`); leave `expected` empty. Leave out a metric you could
  not verify, and set `prior` to `None` when the report has none. `find`
  decides nothing.
* **`decide` decides from the metrics alone.** It gets the metrics `find`
  returned and nothing else: **never** the release text, and no other state.
  Apply your written decision rule and return
  `Decided::new(decision, reason, drivers)`. A metric the rule needs that is
  missing, or has no figure, means `Decided::abstain(reason, drivers)`, with
  one exception: a missing guidance metric never makes the kernel abstain (see
  "Guidance: a primary metric when it is meaningful").
* **`decide` says what drove it.** `drivers` has one `Driver` per metric the
  rule used: `{key, expected, found, surprise, verdict, effect}`.
  `Driver::compare(key, expected, found, unit, band, higher_is_better)` fills
  it: `surprise` is `found` against `expected` as a decimal string, in
  percentage points for a `%` unit and as a relative % otherwise; `verdict`
  is `inline` when the surprise is within `band` either way, else `beat` or
  `miss` (a positive surprise is a beat when higher is better), and `missing`
  when either value is. `.with_effect(effect)` says what the metric did to the
  decision: `SupportsBuy`, `SupportsNoBuy`, `Veto` (it alone ruled `buy` out or
  made the rule abstain) or `None`. `Driver::missing(key, expected, effect)` is a
  metric that is not there. Only `primary` and `secondary` metrics may have an
  effect other than `None`. `reason` is one short sentence that **names the key
  of at least one driver** (`"order_intake missed consensus by 8.2%"`), and every
  decision, an abstain too, has at least one driver.
* `export_kernel!(crate::find, crate::decide)` exports the WASM ABI (`memory`,
  `verdict_input`, `verdict_run`, `verdict_find`, `verdict_decide`; no
  imports). The release path calls only `verdict_run`, which runs `find` and
  then `decide` inside the module, copies each driver's `expected` into its
  metric, and returns the drivers with the verdict; the analyst stores them in
  `decisions.drivers`. Don't write your own exports.

## The metrics in `kernel.json`

The person who reviews your kernel wants to understand **why each metric moves
the share price**, from `kernel.json` alone. Every metric declares:

* `role`: `primary` (it drives the decision; at least one), `secondary` (it can
  change the decision) or `context` (recorded, never decides).
* `guidance`: `true` on the guidance metric (below), which is `primary`; leave
  it out, or `false`, on every other metric.

`kernel.json` has **either** a guidance metric **or**, when the company has no
meaningful guidance, a top-level `no_guidance_reason`: one sentence naming
which case applies (`"pre-revenue; only guides on clinical milestones"`,
`"no numeric guidance in the last four reports"`). Never both, never neither.
* `why`, for every `primary` and `secondary` metric: the **mechanism**, at least
  one sentence on how a deviation from the expectation moves this company's
  share price, not what the metric is.
  * Bad: `"Net sales is the company's revenue."` (a definition; it says nothing
    about the price).
  * Good: `"Order intake leads sales by two to three quarters here, so a miss
    against consensus cuts next year's estimates and the share falls even when
    this quarter's sales beat."`
* `expected`, required for every `primary` and `secondary` metric:
  `{value, unit, source, source_url?, source_date}`. `value` is a decimal
  string, `unit` its unit (`%` makes the surprise percentage points), `source`
  where it comes from (consensus, guidance, last year, ...), `source_url` the
  page when there is one, and `source_date` (`YYYY-MM-DD`) the day the
  expectation was published. It must be on or before the date of the
  preparation's start (`prep_started_at`, UTC): a later one is look-ahead and
  rejects the kernel.

`decide` cannot read `kernel.json`: write each expectation into the code as a
constant, the same value as `expected.value`.

## Guidance: a primary metric when it is meaningful

The company's **new guidance** in the report (its own forecast, such as
"revenue of SEK 540–640 million this year") often moves the share price more
than the quarter itself. Three test runs turned on it: a `buy` on a better
EBITDA while revenue guidance went from SEK 540–640 million to "the lower part
of our SEK 540–600 million range" (−5.9%; the share fell 10% by the close),
"the higher end of" a range that was not read, and a raised guidance ignored
because the quarter was mixed.

Not every company gives meaningful guidance: many give none, some only words,
and pre-revenue companies usually guide only on milestones or cash runway.

### When guidance is included

Decide from your research before the cutoff (the earlier reports, the profile).
The company has **meaningful guidance** when guidance like this is in force at
the cutoff:

* a **number or a range** (not only words such as "continued growth");
* for a **financial figure**: revenue or sales, organic growth, EBIT/EBITDA or
  their margin, earnings per share, order intake, or a comparable key figure
  the company reports every period;
* for the **current or next fiscal year, or a quarter**;
* issued or confirmed in the **last 12 months**.

It does **not** count:

* no guidance at all, or only qualitative wording;
* long-term targets ("an EBIT margin above 15% over time", "SEK 1.6 billion
  by 2030");
* non-financial or pre-revenue guidance: milestones, trial readouts, launch
  dates, cash runway;
* guidance on a figure the release does not report, so it cannot be checked.

**If it is meaningful:** declare at least one guidance metric, with
`"guidance": true` and role `primary`, for the figure the company guides on, as
below. It needs a dated `expected` like every `primary` metric.

**If not:** no guidance metric. Write `no_guidance_reason` in `kernel.json`, one
sentence naming which case applies, for example `"pre-revenue; only guides on
clinical milestones"` or `"no numeric guidance in the last four reports"`.

The analyst rejects a kernel with neither, or with both (check `guidance`). It
only reads the declared fields: it never judges whether the guidance is
meaningful and never needs a fixture value for the guidance metric.

### Reading the new guidance (`found`)

Read the figures and the wording yourself, in the release's language (English,
Swedish, Danish, Finnish, Norwegian), with the company's own phrases from its
previous reports, and turn them into **one point**:

| Wording | Point |
| -- | -- |
| "lower part / lower end of" the range | 25% into the range |
| "around the middle / mid" | 50% |
| "upper part / higher end / top end of" | 75% |
| A range with no such wording | The midpoint |
| A single figure, or "approximately X" | X |
| "At least X", "above X", "more than X" | X |
| "At most X", "below X" | X |
| "Unchanged", "reiterated", "maintained" | The old point, so the change is 0 |

A range written high to low (`SEK 600–540 million`) is read the same way: the
low end is the smaller figure. All arithmetic is `Decimal`
(`low + (high - low) * fraction`, `checked_*`), never `f64`.

### What it is compared with (`expected`)

* **Guidance for the same period as before** (a narrowed or moved range for
  this year): `expected` is the point of the guidance in force before the
  cutoff, read with the same table, with its source and date (the previous
  report, or the release that last changed it). Example: 540–640 gives 590; the
  new "lower part of our SEK 540–600 million range" gives 555; the change is
  −5.93%.
* **Guidance for a new period** (usually next year's guidance in a year-end
  report): `found` is the growth, in `%`, from this year's actual figure, which
  is in the same release, to the new point; `find` reads both and computes it.
  `expected` is the growth that counts as neutral, from your research before
  the cutoff. Without a better source, that is the growth of the last completed
  year, from the previous annual report.
* Compare with `Driver::compare`: the relative change in % for amounts (unit
  `MSEK`, `MEUR`, ...), percentage points for margins and growth (unit `%`).
  The band is `1` for an amount and `0.5` for a margin or growth.
* Only guidance for a **fiscal year or a quarter** counts. Long-term targets
  ("an EBIT margin above 15% over time", "SEK 1.6 billion by 2030") do not:
  never read one as guidance.
* The profile's `guidance` section (`in_force`), when it has one, is a source
  for the guidance in force: verify it against the previous reports and cite it
  as for any profile fact.

### Effect on the decision

| What was found | Effect |
| -- | -- |
| Guidance lowered by more than 1% (or 0.5 pp for a margin or growth) | `Veto`: no buy, however good the quarter |
| Guidance **withdrawn** ("we withdraw our outlook", "no longer expect to reach") | `Veto` |
| Guidance raised by more than the band | `SupportsBuy` |
| Within the band, or explicitly unchanged | `None` |
| No guidance statement found in the release | Recorded as `missing`, effect `None` |

So a cut beyond the band, or a withdrawal, makes the decision `no_buy` whatever
the other metrics say, and the reason names the guidance key
(`"revenue_guidance cut by -5.93% against the previous guidance"`,
`"revenue_guidance withdrawn"`).

A **withdrawn** guidance has no point to report, and `decide` sees only the
metrics: `find` returns the guidance metric **without** `current` and with
`unit` `"withdrawn"`, and `decide` gives it `Driver::missing(key, expected,
Effect::Veto)`. Read withdrawal only from the company's explicit wording.

**Missing guidance never makes the kernel abstain.** It is the one exception to
"a metric the rule needs that is missing means abstain": with no guidance
statement in the release, the guidance driver is `missing` with effect `None`,
and the rest of the rule decides exactly as without the metric.

**Missing is missing, not unchanged.** When `find` cannot find or verify the
guidance, it leaves the metric out: it never makes up a value, and never
reports the old point unless the release says the guidance is unchanged. A
misread then shows as `missing`, and the decision is the same as without the
metric.

### Testing it

* Test the guidance metric against the company's previous reports that contain
  guidance, in `check_fixtures` like every other metric, so the kernel is
  shown to read the company's real wording; declare those values in
  `fixtures`.
* The `decision_cases` include a lowered guidance with an otherwise strong
  quarter (`no_buy`, `Veto` from the guidance), a withdrawn guidance (`Veto`),
  and missing guidance (the same decision as without the metric, never
  `abstain` because of it).
* Test the reading on the wording itself too, one case per phrase the company
  uses: the previous guidance's own sentence gives its point (540–640 gives
  590), the new wording gives the right point and change ("the lower part of
  our SEK 540–600 million range" gives 555, −5.93%, a `Veto`), and a sentence
  with an unrelated "maintain" or "unchanged" ("we maintain our cost focus")
  gives no value, so an "unchanged" phrase must name the guidance.

## The company profile

`/work/input.json` may have a `profile`: sourced facts about the company as of `prep_started_at` (its sector
and business, competitors, the KPIs the market watches and why, management, shareholders, guidance, and the
company's upcoming reports and recent insider transactions), each with its `source_name`, `source_url` and
`as_of`. Use it as a starting point, not as the answer:

* Take the `watched_kpis` as your first list of candidate metrics and the reason the market watches each
  (that reason is raw material for the metric's `why`, the mechanism, which you must still state for **this**
  report and check against the company's previous reports).
* Take `guidance` and the guidance and consensus context as where to begin on a metric's `expected`, and
  on the guidance in force that the guidance metric is compared with.
* **Do not trust a fact blindly.** It is a lead with a source and a date. Verify it against the previous
  reports or a source of your own, and when an `expected` comes from a profile fact, cite that fact's own
  source and date as the expectation's `source` and `source_date` (the `lookahead` check still applies to it).
* Record every fact you relied on in `kernel.json` as `profile_facts_used: [{"section": ..., "key": ...}]`
  (`[]` when there is no profile or you used none). It is shown next to the metrics for the reviewer and is
  not checked.

No profile in the input means the company has none yet: prepare from the reports and the web as usual.

## Test runs

When your prompt starts with **TEST MODE**, the report you are preparing for has in fact been published, and
the run replays it. Act on the date and the cutoff the prompt gives: use and cite nothing published after
the cutoff, set every `expected.source_date` on or before its date (the check `lookahead` rejects a later
one), never write the `already_released` abort, and never look for the report's own text. Your web calls are
listed and audited for pages dated after the cutoff. Everything else in this guide applies unchanged.

## The lookup ladder

Use the first rung that works on this company's previous reports, for every
layout it has published.

1. **Structural position.** The figure is always in the title, or on the first
   bullet line after the heading. Find the line with `memchr(b'\n')` (a few
   calls), check its expected prefix with `starts_with`, then read the number
   directly at a known offset. This touches a few hundred bytes.
2. **A single anchor in a known window.** One `memchr::memmem::Finder`, built
   once in a `static LazyLock`, over just the window where previous reports had
   it (e.g. the first 2 KB), with the exact casing the company uses.
3. **Several labels.** One Aho-Corasick pass, built once, with early exit.
4. **Regex.** Only if nothing above works, compiled once.

### Verify, and have a fallback

Every lookup checks that it found what it expected: the position or prefix
matched, the value parsed, the unit is right.

* If a rung-1 or rung-2 check fails (the company changed its layout), fall back
  to a broader lookup that you also wrote.
* If that fails too, `Abstain` with the reason (`"net sales not found"`).
* **Never return a number you did not verify.**

Test the fallback with a fixture whose first line or a label prefix was changed.

### Measure

Use `harness::time_per_release` on the previous reports, for your chosen lookup
and for your fallback, and record p50/p99 in `kernel.json`. State there why a
faster rung did not work. Measured on 1,555 real MFN interim-report releases
(en/sv/fi/da; median 6.9 KB, p90 21 KB, max 220 KB; Apple M4 Pro):

| Search approach | native p50 | WASM p50 | WASM p99 |
| -- | -- | -- | -- |
| one Aho-Corasick pass over all labels, built once | 10 µs | 15 µs | 190 µs |
| one regex per metric, compiled once | 12 µs | 38 µs | 382 µs |
| `memmem::Finder` per phrase, built once | 19 µs | 48 µs | 592 µs |
| `to_lowercase()` + `str::find` | 53 µs | 127 µs | 1,587 µs |
| regex compiled on every call | 676 µs | 2,434 µs | 2,825 µs |

Measured later with `analyst-bench` on one company's last eight quarterly
reports (3–4.5 KB, so shorter than the median above), on the Linux VM of the
Mac mini the analyst runs on (a busy host; `analyst/BENCHMARK.md` has all runs):

| Lookup, one company's reports, three metrics read | native p50 | WASM p50 | WASM p99 |
| -- | -- | -- | -- |
| anchored: known paragraph prefixes, then a direct read | 1.5 µs | 3.7 µs | 5.9 µs |
| one `memmem::Finder` per label in a 6 KB window | 1.5 µs | 3.8 µs | 7.8 µs |
| one Aho-Corasick pass over all labels | 3.1 µs | 11.0 µs | 19.9 µs |
| empty kernel (the runtime's cost of one call) | | 0.5 µs | 1.4 µs |

The anchored lookup was expected to be well under 1 µs; measured, the call is
3.7 µs, of which 0.5 µs is the runtime and the rest is the lookup, reading the
figures and writing the JSON. It is still about 3× faster than one
Aho-Corasick pass. Over all 2,399 corpus releases (up to 220 KB) the same
Aho-Corasick kernel takes 18.5 µs p50 and 183 µs p99 in WASM. WASM costs 2.5–3×
native in these runs, against 1.5× in the first table. A fresh instance's first
call (building the statics) took about 0.4 ms in the first measurement; here the
host's two warm-up calls at load take 0.02–0.14 ms together, so the first real
call is a warm one. The kernel is under 0.1 % of release-to-decision time
(MFN delivery takes 0.5–2 s, a Saxo quote 50–200 ms): don't make it slower
without a reason, and never trade correctness for speed.

## Reading numbers exactly

These are rules for **your own code**, written for this company's format:

* `Decimal` only, never `f64`. Build values exactly (a mantissa and a scale),
  use `checked_div` and check a divisor for zero. Compare signs explicitly:
  going from −11.7 to −6.1 is an improvement (`-6.1 > -11.7`).
* Find out from the previous reports how this company writes figures (decimal
  and thousands separators, minus signs, how the prior period is shown, what
  surrounds a figure) and write exactly that. Never guess a format.
* Test each of these on the fixtures.

## Speed rules, with the measured reasons

* **Build anything compiled** (`Finder`, automaton, regex) **once**, in a
  `static LazyLock`. Building per call is 65–160× slower than the search, and
  the host warms the kernel at load, so don't defer other work to the first real
  call.
* **Never copy or lowercase the text.** It is 5× slower, and offsets shift when
  a character changes length, so figures are read from the wrong place.
* `memmem` is **case-sensitive**: use the company's exact casing, or a
  case-insensitive automaton.
* **Allocate only the `Verdict`.** Read offsets and `Decimal`s; build strings
  only for the returned `Metric`s and `reason`.
* **Never panic.** No `unwrap`, no `expect`, no out-of-bounds indexing
  (`slice[i]`, `&text[a..b]`): use `get`. The kernel is built with
  `panic = "abort"`; a panic is a trap, and the host gets no verdict at all.

## Lessons from real reports

Keep these in mind whenever your lookup is broader than a fixed line:

* A label can follow any separator, not only a space; decide word boundaries on
  the character, not the byte.
* A short label can match inside a longer word, and a short label can hide a
  longer one at the same position: check boundaries and which phrase wins.
* Table column order varies by company: check the header in previous reports and
  hard-code the column.
* The feed wraps lines at about 80 columns, so a label or a figure can be split
  by a line break.
* The first occurrence is not always the figure: a title or intro may mention a
  metric without one, and when the expected line changes a broader lookup can
  land on a later section (the year to date) and return its figure as the
  quarter's. Check the position or the period, not only the label.
* Use the company's own wording from its previous reports.

## Testing

* Save the company's previous releases in `tests/fixtures/` as
  `<lang>__<slug>__<id>.txt` (title, blank line, `content.text`) and add a case
  per fixture in `tests/kernel.rs`. Use `harness::check_fixtures` (or
  `assert_fixtures`) on `find` for **the company's last two reports in each
  language it publishes in**; it asserts every metric's current and prior
  value (as decimals) and that no other metric is returned, and prints an
  exact per-value diff.
* `harness::assert_abstains(find, &KEYS, text, lang)` on **another company's
  report**: `find` must return no `current` value for any of your keys.
* `harness::assert_decisions` (or `check_decisions`) on `decide` with
  **invented metrics**: at least one case that gives `buy`, one `no_buy`, and
  one `abstain` because a metric is missing, plus, with a guidance metric, the
  three guidance cases (a cut with a strong quarter is `no_buy` with a guidance
  `Veto`; a withdrawal is a `Veto`; missing guidance decides as without it,
  never `abstain`). These are the `decision_cases` of
  `kernel.json`. They test that the code does what your rule says, not that
  the rule makes money.
* `harness::assert_drivers` (or `check_drivers`) on the same cases: each gives
  at least one driver and a `reason` that names one, and every
  `(key, verdict, effect)` in the case's `expected_drivers`.
* **The WASM output must equal the native output byte for byte.** The host runs
  the WASM build; native tests only prove it if both agree.
* Run `cargo clippy --all-targets -- -D warnings` and build the WASM release
  before you finish, and fill in `kernel.json`.

## What gets a kernel rejected

The analyst runs exactly these checks on the uploaded WASM, with your
`kernel.json` and the uploaded fixtures; any failure rejects the kernel, and
the scheduler gives you another attempt with the failures listed:

1. **load**: the module validates (no imports; `memory`, `verdict_input`,
   `verdict_run`, `verdict_find`, `verdict_decide` with their signatures),
   compiles, instantiates and warms. Every call must finish within the 50 ms
   deadline: a trap (a panic) or a timeout in any call rejects the kernel.
2. **declared**: `kernel.json` declares at least one metric, at least one
   own-company fixture (`foreign: false`) with at least one expected value, and
   at least 3 `decision_cases` with at least one `buy`, one `no_buy` and one
   `abstain`. Every fixture it declares must be among the uploaded ones.
3. **roles**: every metric has a `role` of `primary`, `secondary` or
   `context`, and at least one metric is `primary`.
4. **mechanism**: every `primary` and `secondary` metric has a `why` of more
   than one word.
5. **expectation**: every `primary` and `secondary` metric has an `expected`
   with a decimal-string `value`, a `unit`, a `source` and a `source_date`
   (`YYYY-MM-DD`); `source_url` is a string when given. An `expected` on a
   `context` metric is checked the same way.
6. **lookahead**: no `expected.source_date` is after the date of the
   preparation's start (for a test run, the run's cutoff).
7. **guidance**: `kernel.json` has exactly one of a metric with
   `"guidance": true` and role `primary`, or a non-empty `no_guidance_reason`
   (neither, or both, is rejected); every `guidance` flag is `true`, `false`
   or absent. No fixture needs a value for it.
8. **find**: on each own-company fixture, `verdict_find` reports every expected
   `key`, and its `current` and `prior` equal the expected ones as decimals
   (`1234.50` equals `1234.5`). An expected `null` means the field must be absent.
9. **undeclared_key**: `find` reports no key that is not in `kernel.json`'s
   `metrics`.
10. **foreign**: on the other company's fixture (`foreign: true`), `find`
   returns no `current` value for any declared key.
11. **decide**: for each `decision_cases` entry, `verdict_decide(metrics)`
   returns `expected_decision`.
12. **drivers**: for each `decision_cases` entry, the result has at least one
   driver, every driver's key is a declared metric, a `context` driver has
   effect `none`, and the `reason` names the key of a driver.
13. **consistency**: `verdict_run` on each own-company fixture returns the same
   metrics as `verdict_find`.

## Corpus

`verdict/fetch-corpus.sh [OUT_DIR] [MAX]` downloads MFN interim reports into the
gitignored `verdict/corpus/` as `<lang>__<slug>__<id>.txt`. It is for the
benchmark and for finding other companies' wording; never commit it.
