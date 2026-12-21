//! The golden test of the kernel input (NEX-365): what the analyst hands a
//! kernel for a fixed release, on every path that runs one, compared with the
//! checked-in `tests/kernel_input/snapshot.json`.
//!
//! The snapshot holds the `input_version` it was taken under. Changing what a
//! kernel gets fails the test until `KERNEL_INPUT_VERSION` is bumped and the
//! snapshot refreshed with `REFRESH_KERNEL_INPUT_SNAPSHOT=1 cargo test -p
//! analyst --test kernel_input`; the refresh itself refuses to write a changed
//! input under an unchanged version.

use std::path::PathBuf;

use analyst::kernel_input::{KernelInput, KERNEL_INPUT_VERSION};
use analyst::{classify, Classified};
use model::generated::SpecialEvent;
use serde_json::{json, Value};

fn snapshot_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/kernel_input/snapshot.json")
}

fn release_event() -> SpecialEvent {
    SpecialEvent {
        ticker: "AAA".into(),
        exchange_mic: "XSTO".into(),
        event_type: "quarterly_report".into(),
        source: "mfn".into(),
        source_id: "6f9619ff-8b86-d011-b42d-00cf4fc964ff".into(),
        lang: "sv".into(),
        fiscal_period: "2026-Q3".into(),
        occurred_at_unix_secs: 1_793_000_000,
        text: "Delårsrapport januari–september 2026\n\nRörelseresultatet ökade till 459 MSEK (15)."
            .into(),
        ..Default::default()
    }
}

fn current() -> Value {
    let release = match classify(&release_event()) {
        Classified::Process(release) => *release,
        Classified::Ignore(why) => panic!("the fixed release is ignored: {why}"),
    };
    let live = KernelInput::new(release.text.clone(), &release.lang);
    let test_run = KernelInput::from_mfn(
        Some("Interim report January–September 2026"),
        Some("Operating profit rose to SEK 459 million (15)."),
        "en",
    );
    json!({
        "release_path": live.snapshot(),
        "test_run": test_run.snapshot(),
    })
}

fn stored() -> Value {
    let text = std::fs::read_to_string(snapshot_path()).expect("the snapshot exists");
    serde_json::from_str(&text).expect("the snapshot is JSON")
}

fn write(input: &Value) {
    let body = json!({"input_version": KERNEL_INPUT_VERSION, "input": input});
    let text = serde_json::to_string_pretty(&body).expect("serializes") + "\n";
    std::fs::write(snapshot_path(), text).expect("writes the snapshot");
}

#[test]
fn the_kernel_input_matches_its_snapshot_and_version() {
    let input = current();
    let snapshot = stored();
    let version = snapshot["input_version"].as_i64();
    let same_input = snapshot["input"] == input;
    let same_version = version == Some(i64::from(KERNEL_INPUT_VERSION));

    if std::env::var_os("REFRESH_KERNEL_INPUT_SNAPSHOT").is_some() {
        assert!(
            same_input || !same_version,
            "the kernel input changed: bump KERNEL_INPUT_VERSION (now {KERNEL_INPUT_VERSION}) \
             in analyst/src/kernel_input.rs before refreshing the snapshot"
        );
        write(&input);
        return;
    }

    assert!(
        same_input,
        "the kernel input changed. Bump KERNEL_INPUT_VERSION (now {KERNEL_INPUT_VERSION}) in \
         analyst/src/kernel_input.rs, then refresh with REFRESH_KERNEL_INPUT_SNAPSHOT=1.\n\
         stored:  {}\ncurrent: {input}",
        snapshot["input"]
    );
    assert!(
        same_version,
        "the snapshot was taken under input_version {version:?}, but KERNEL_INPUT_VERSION is \
         {KERNEL_INPUT_VERSION}: refresh it with REFRESH_KERNEL_INPUT_SNAPSHOT=1"
    );
}

#[test]
fn the_snapshot_covers_every_field_a_kernel_gets() {
    let input = current();
    for path in ["release_path", "test_run"] {
        let fields: Vec<&str> = input[path]
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(fields, ["lang_code", "text"], "{path}");
    }
}
