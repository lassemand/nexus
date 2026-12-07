use serde::Serialize;

use crate::{Decide, Decided, Find, Lang, Metric, Report, Verdict};

const RUN_FALLBACK: &[u8] =
    br#"{"decision":"abstain","reason":"verdict could not be serialized","metrics":[],"drivers":[]}"#;
const FIND_FALLBACK: &[u8] = br#"{"metrics":[]}"#;
const DECIDE_FALLBACK: &[u8] =
    br#"{"decision":"abstain","reason":"decision could not be serialized","drivers":[]}"#;

#[derive(Serialize)]
struct Found<'a> {
    metrics: &'a [Metric],
}

fn write_json(value: &impl Serialize, fallback: &[u8], out: &mut Vec<u8>) {
    out.clear();
    if serde_json::to_writer(&mut *out, value).is_err() {
        out.clear();
        out.extend_from_slice(fallback);
    }
}

/// Runs `find`, then `decide` on its metrics, and writes the [`Verdict`] as
/// JSON into `out`: the metrics with `expected` filled from `decide`'s
/// drivers, and the drivers.
///
/// `out` is cleared first and its capacity reused. `lang` is a [`Lang::code`].
/// Input that is not UTF-8 gives an abstain verdict, `"input is not UTF-8"`.
pub fn run_into(find: Find, decide: Decide, input: &[u8], lang: u32, out: &mut Vec<u8>) {
    let verdict = match std::str::from_utf8(input) {
        Ok(text) => {
            let metrics = find(&Report {
                text,
                lang: Lang::from_code(lang),
            });
            let decided = decide(&metrics);
            Verdict::of(metrics, decided)
        }
        Err(_) => Verdict::abstain("input is not UTF-8"),
    };
    write_json(&verdict, RUN_FALLBACK, out);
}

/// Runs `find` and writes `{"metrics": [...]}` into `out`. Input that is not
/// UTF-8 gives no metrics.
pub fn find_into(find: Find, input: &[u8], lang: u32, out: &mut Vec<u8>) {
    let metrics = match std::str::from_utf8(input) {
        Ok(text) => find(&Report {
            text,
            lang: Lang::from_code(lang),
        }),
        Err(_) => Vec::new(),
    };
    write_json(&Found { metrics: &metrics }, FIND_FALLBACK, out);
}

/// Reads a JSON array of metrics from `input`, runs `decide` on it and writes
/// the [`Decided`] as JSON into `out`. Input that is not a valid metrics array
/// gives an abstain with the reason, never a trap.
pub fn decide_into(decide: Decide, input: &[u8], out: &mut Vec<u8>) {
    let decided = match serde_json::from_slice::<Vec<Metric>>(input) {
        Ok(metrics) => decide(&metrics),
        Err(error) => Decided::abstain(format!("metrics are not valid JSON: {error}"), Vec::new()),
    };
    write_json(&decided, DECIDE_FALLBACK, out);
}

/// Exports a kernel's `find` and `decide` functions over the WASM ABI.
///
/// Expands to nothing unless the target is `wasm32`. There it exports:
///
/// * `verdict_input(len: u32) -> *mut u8`: resizes a reusable input buffer to
///   `len` bytes and returns where the host writes the input;
/// * `verdict_run(len: u32, lang: u32) -> u64`: `find` then `decide` on the
///   release text in that buffer, the [`Verdict`] JSON;
/// * `verdict_find(len: u32, lang: u32) -> u64`: `find` only, `{"metrics": [...]}`;
/// * `verdict_decide(len: u32) -> u64`: `decide` on the JSON metrics array in
///   that buffer, the [`Decided`] JSON.
///
/// Each returns `(ptr << 32) | len` of its output, which stays valid until the
/// next call; the output buffer is reused. The module exports `memory` and
/// imports nothing.
///
/// ```ignore
/// verdict_sdk::export_kernel!(crate::find, crate::decide);
/// ```
#[macro_export]
macro_rules! export_kernel {
    ($find:path, $decide:path) => {
        #[cfg(target_arch = "wasm32")]
        const _: () = {
            ::std::thread_local! {
                static VERDICT_INPUT: ::core::cell::RefCell<::std::vec::Vec<u8>> =
                    const { ::core::cell::RefCell::new(::std::vec::Vec::new()) };
                static VERDICT_OUTPUT: ::core::cell::RefCell<::std::vec::Vec<u8>> =
                    const { ::core::cell::RefCell::new(::std::vec::Vec::new()) };
            }

            fn with_buffers(len: u32, write: impl FnOnce(&[u8], &mut ::std::vec::Vec<u8>)) -> u64 {
                VERDICT_INPUT.with(|input| {
                    VERDICT_OUTPUT.with(|output| {
                        let input = input.borrow();
                        let mut output = output.borrow_mut();
                        let len = (len as usize).min(input.len());
                        let bytes = input.get(..len).unwrap_or(&[]);
                        write(bytes, &mut output);
                        ((output.as_ptr() as usize as u64) << 32) | output.len() as u64
                    })
                })
            }

            #[no_mangle]
            extern "C" fn verdict_input(len: u32) -> *mut u8 {
                VERDICT_INPUT.with(|input| {
                    let mut input = input.borrow_mut();
                    input.resize(len as usize, 0);
                    input.as_mut_ptr()
                })
            }

            #[no_mangle]
            extern "C" fn verdict_run(len: u32, lang: u32) -> u64 {
                with_buffers(len, |bytes, output| {
                    $crate::run_into($find, $decide, bytes, lang, output)
                })
            }

            #[no_mangle]
            extern "C" fn verdict_find(len: u32, lang: u32) -> u64 {
                with_buffers(len, |bytes, output| {
                    $crate::find_into($find, bytes, lang, output)
                })
            }

            #[no_mangle]
            extern "C" fn verdict_decide(len: u32) -> u64 {
                with_buffers(len, |bytes, output| {
                    $crate::decide_into($decide, bytes, output)
                })
            }
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decimal, Decision, Driver, Effect};

    fn find(report: &Report) -> Vec<Metric> {
        let mut metric = Metric::new("len");
        metric.current = Some(report.text.len().to_string());
        metric.unit = Some(format!("lang {}", report.lang.code()));
        vec![metric]
    }

    fn decide(metrics: &[Metric]) -> Decided {
        let four = Decimal::from(4);
        match metrics.iter().find(|m| m.key == "len") {
            Some(metric) if metric.current.as_deref() == Some("5") => Decided::new(
                Decision::Buy,
                "len five",
                vec![Driver::compare(
                    "len",
                    Some(four),
                    Some(Decimal::from(5)),
                    "chars",
                    Decimal::ONE,
                    true,
                )
                .with_effect(Effect::SupportsBuy)],
            ),
            Some(_) => Decided::new(Decision::NoBuy, "len not five", Vec::new()),
            None => Decided::abstain(
                "len missing",
                vec![Driver::missing("len", Some(four), Effect::Veto)],
            ),
        }
    }

    fn text(out: &[u8]) -> &str {
        std::str::from_utf8(out).expect("json is UTF-8")
    }

    #[test]
    fn run_writes_the_verdict_and_reuses_the_buffer() {
        let mut out = Vec::with_capacity(1024);
        let capacity = out.capacity();
        run_into(find, decide, b"hello", 2, &mut out);
        assert_eq!(
            text(&out),
            r#"{"decision":"buy","reason":"len five","metrics":[{"key":"len","current":"5","prior":null,"expected":"4","unit":"lang 2"}],"drivers":[{"key":"len","expected":"4","found":"5","surprise":"25","verdict":"beat","effect":"supports_buy"}]}"#
        );
        run_into(find, decide, b"hi", 1, &mut out);
        assert!(out.starts_with(br#"{"decision":"no_buy","reason":"len not five""#));
        assert_eq!(out.capacity(), capacity);
    }

    #[test]
    fn find_writes_only_the_metrics() {
        let mut out = Vec::new();
        find_into(find, b"hello", 1, &mut out);
        assert_eq!(
            text(&out),
            r#"{"metrics":[{"key":"len","current":"5","prior":null,"expected":null,"unit":"lang 1"}]}"#
        );
        find_into(find, &[0xff], 1, &mut out);
        assert_eq!(text(&out), r#"{"metrics":[]}"#);
    }

    #[test]
    fn decide_reads_a_metrics_array() {
        let mut out = Vec::new();
        decide_into(decide, br#"[{"key":"len","current":"5"}]"#, &mut out);
        assert_eq!(
            text(&out),
            r#"{"decision":"buy","reason":"len five","drivers":[{"key":"len","expected":"4","found":"5","surprise":"25","verdict":"beat","effect":"supports_buy"}]}"#
        );
        decide_into(decide, b"[]", &mut out);
        assert_eq!(
            text(&out),
            r#"{"decision":"abstain","reason":"len missing","drivers":[{"key":"len","expected":"4","found":null,"surprise":null,"verdict":"missing","effect":"veto"}]}"#
        );
    }

    #[test]
    fn invalid_json_to_decide_abstains_with_the_reason() {
        let mut out = Vec::new();
        decide_into(decide, b"{not json", &mut out);
        let decided: Decided = serde_json::from_slice(&out).expect("valid JSON");
        assert_eq!(decided.decision, Decision::Abstain);
        assert!(
            decided.reason.starts_with("metrics are not valid JSON"),
            "{}",
            decided.reason
        );
        assert!(decided.drivers.is_empty());
    }

    #[test]
    fn run_equals_find_then_decide() {
        for input in [&b"hello"[..], b"hi", b""] {
            let mut run = Vec::new();
            run_into(find, decide, input, 1, &mut run);
            let mut found = Vec::new();
            find_into(find, input, 1, &mut found);
            #[derive(serde::Deserialize)]
            struct Found {
                metrics: Vec<Metric>,
            }
            let metrics = serde_json::from_slice::<Found>(&found)
                .expect("find JSON")
                .metrics;
            let mut decided = Vec::new();
            decide_into(
                decide,
                &serde_json::to_vec(&metrics).expect("metrics JSON"),
                &mut decided,
            );
            let decided: Decided = serde_json::from_slice(&decided).expect("decide JSON");
            let expected = serde_json::to_vec(&Verdict::of(metrics, decided)).expect("json");
            assert_eq!(run, expected);
        }
    }

    #[test]
    fn the_fallbacks_are_valid_json_of_their_types() {
        let decided: Decided = serde_json::from_slice(DECIDE_FALLBACK).expect("decide fallback");
        assert_eq!(decided.decision, Decision::Abstain);
        let verdict: serde_json::Value =
            serde_json::from_slice(RUN_FALLBACK).expect("run fallback");
        assert_eq!(verdict["drivers"], serde_json::json!([]));
        let mut out = Vec::new();
        run_into(find, decide, b"hello", 1, &mut out);
        let verdict: serde_json::Value = serde_json::from_slice(&out).expect("verdict");
        assert_eq!(verdict["drivers"][0]["verdict"], "beat");
    }

    #[test]
    fn invalid_utf8_abstains() {
        let mut out = Vec::new();
        run_into(find, decide, &[0xff, 0xfe], 1, &mut out);
        assert_eq!(
            text(&out),
            r#"{"decision":"abstain","reason":"input is not UTF-8","metrics":[],"drivers":[]}"#
        );
    }
}
