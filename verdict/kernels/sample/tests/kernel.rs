//! The skeleton kernel's contract: it finds nothing, always abstains, and its
//! JSON is stable.

use verdict_sample::{decide, find};
use verdict_sdk::harness::assert_abstains;
use verdict_sdk::{decide_into, find_into, run_into, Decision, Lang, Report};

#[test]
fn finds_nothing_on_any_release() {
    assert_abstains(find, &[], "any text at all", Lang::Other);
    let report = Report {
        text: "text",
        lang: Lang::Other,
    };
    assert!(find(&report).is_empty());
    assert_eq!(decide(&[]).decision, Decision::Abstain);
}

#[test]
fn json_is_stable() {
    let mut out = Vec::new();
    run_into(find, decide, b"text", Lang::Other.code(), &mut out);
    assert_eq!(
        std::str::from_utf8(&out).expect("json is UTF-8"),
        r#"{"decision":"abstain","reason":"no lookup defined","metrics":[],"drivers":[]}"#
    );
    find_into(find, b"text", Lang::Other.code(), &mut out);
    assert_eq!(
        std::str::from_utf8(&out).expect("UTF-8"),
        r#"{"metrics":[]}"#
    );
    decide_into(decide, b"[]", &mut out);
    assert_eq!(
        std::str::from_utf8(&out).expect("UTF-8"),
        r#"{"decision":"abstain","reason":"no lookup defined","drivers":[]}"#
    );
}
