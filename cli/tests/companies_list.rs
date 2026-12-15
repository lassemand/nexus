use std::process::Command;

#[test]
fn an_unreachable_broker_prints_one_error_line_and_exits_1() {
    let out = Command::new(env!("CARGO_BIN_EXE_nexus"))
        .args(["companies", "list", "--brokers", "127.0.0.1:1"])
        .env_remove("KAFKA_BROKERS")
        .output()
        .expect("nexus runs");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let errors: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("error: "))
        .collect();
    assert_eq!(errors.len(), 1, "{stderr}");
    assert!(errors[0].contains("127.0.0.1:1"), "{stderr}");
    assert!(!stderr.contains("Caused by"), "{stderr}");
}
