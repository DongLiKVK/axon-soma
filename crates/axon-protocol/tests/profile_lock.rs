use serde_json::Value;

#[test]
fn job_v2_matches_api_profile() {
    let bytes = include_bytes!("../src/job-v2.json");
    let normalized = std::str::from_utf8(bytes)
        .expect("job-v2.json must be UTF-8")
        .replace("\r\n", "\n");
    let actual: Value = serde_json::from_str(&normalized).expect("invalid job-v2.json");
    let expected: Value = serde_json::from_str(r#"{"v":2,"cap":"synoe.job/2","max_bytes":6144,"roles":{"submit":["soma","axon"],"cancel":["soma","axon"],"progress":["axon","soma"],"finish":["axon","soma"],"review":["axon","lydi"],"receipt":["lydi","soma"],"verdict":["lydi","axon"]},"ids":["project","parent","task","job","base","model","policy"],"deadline_skew_ms":30000,"repairs":2}"#)
        .expect("invalid expected API profile");
    assert_eq!(actual, expected);
}
