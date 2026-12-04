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

You edit `verdict/template` (crate `verdict-kernel`). The worked example is
`verdict/kernels/sample` (crate `verdict-sample`) is the same skeleton. The SDK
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
no number or language handling. Which metrics matter for this company and
this report, and whether you find each one by a position (the third line), a
phrase (`Net sales`), a value (a figure you expect near last year's), or
something else, is your decision, taken from the company's previous reports.
Different companies, and different metrics of one company, can use different
rungs of the ladder below.

## What you may use

* `verdict-sdk` (`Report`, `Lang`, `Metric`, `Decision`, `Decided`,
  `Expected`, `export_kernel!`, `Decimal`; the harness in tests).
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
  Apply your written decision rule and return `Decided { decision, reason,
  expected }`: `reason` is one short sentence, and `expected` lists, per key,
  the value the rule compared against (`Expected { key, value }`). A metric the
  rule needs that is missing, or has no figure, means `Decision::Abstain` with
  the reason.
* `export_kernel!(crate::find, crate::decide)` exports the WASM ABI (`memory`,
  `verdict_input`, `verdict_run`, `verdict_find`, `verdict_decide`; no
  imports). The release path calls only `verdict_run`, which runs `find` and
  then `decide` inside the module and copies each `expected` into its metric.
  Don't write your own exports.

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
  one `abstain` because a metric is missing. These are the `decision_cases` of
  `kernel.json`. They test that the code does what your rule says, not that
  the rule makes money.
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
3. **find**: on each own-company fixture, `verdict_find` reports every expected
   `key`, and its `current` and `prior` equal the expected ones as decimals
   (`1234.50` equals `1234.5`). An expected `null` means the field must be absent.
4. **undeclared_key**: `find` reports no key that is not in `kernel.json`'s
   `metrics`.
5. **foreign**: on the other company's fixture (`foreign: true`), `find`
   returns no `current` value for any declared key.
6. **decide**: for each `decision_cases` entry, `verdict_decide(metrics)`
   returns `expected_decision`. The reason is not compared.
7. **consistency**: `verdict_run` on each own-company fixture returns the same
   metrics as `verdict_find`.

## Corpus

`verdict/fetch-corpus.sh [OUT_DIR] [MAX]` downloads MFN interim reports into the
gitignored `verdict/corpus/` as `<lang>__<slug>__<id>.txt`. It is for the
benchmark and for finding other companies' wording; never commit it.
