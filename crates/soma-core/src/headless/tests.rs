use std::fs;
use std::path::PathBuf;

use tempfile::tempdir;

use super::*;

fn empty_env(_key: &str) -> Option<String> {
    None
}

fn base_args(tmp: &tempfile::TempDir) -> HeadlessRunArgs {
    HeadlessRunArgs {
        prompt: None,
        prompt_file: None,
        workspace: Some(tmp.path().join("workspace")),
        data_dir: tmp.path().join("data"),
        session: Some("test-session".to_string()),
        permission_mode: None,
        model: None,
        max_rounds: None,
        timeout_secs: Some(30),
        output_format: HeadlessOutputFormat::Json,
        no_engine: true,
        continue_latest: false,
        resume: None,
        worktree: None,
        allowed_tools: Vec::new(),
        disallowed_tools: Vec::new(),
        max_budget_usd: None,
        json_schema: None,
    }
}

#[tokio::test]
async fn missing_and_empty_prompt_exit_config_error() {
    let tmp = tempdir().unwrap();
    let args_missing = base_args(&tmp);
    let report_missing = execute_headless_run_with_env(args_missing, None, empty_env).await;
    assert!(!report_missing.ok);
    assert_eq!(report_missing.exit_code, EXIT_CONFIG_ERROR);
    assert!(report_missing.error.is_some());

    let mut args_empty = base_args(&tmp);
    args_empty.prompt = Some("   \n\t ".to_string());
    let report_empty = execute_headless_run_with_env(args_empty, None, empty_env).await;
    assert!(!report_empty.ok);
    assert_eq!(report_empty.exit_code, EXIT_CONFIG_ERROR);
}

#[tokio::test]
async fn invalid_permission_mode_exits_config_error() {
    let tmp = tempdir().unwrap();
    let mut args = base_args(&tmp);
    args.prompt = Some("inspect workspace".to_string());
    args.permission_mode = Some("yolo_admin".to_string());

    let report = execute_headless_run_with_env(args, None, empty_env).await;
    assert!(!report.ok);
    assert_eq!(report.exit_code, EXIT_CONFIG_ERROR);
    assert!(
        report
            .error
            .as_deref()
            .unwrap_or("")
            .contains("invalid --permission-mode")
    );
}

#[tokio::test]
async fn plan_only_without_gateway_runs_dry_run_and_emits_valid_json_and_jsonl() {
    let tmp = tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();

    let mut args = base_args(&tmp);
    args.prompt = Some("plan the refactor without executing mutations".to_string());
    args.permission_mode = Some("plan_only".to_string());

    let report = execute_headless_run_with_env(args, None, empty_env).await;
    assert!(report.ok, "unexpected error: {:?}", report.error);
    assert_eq!(report.exit_code, EXIT_OK);
    assert!(report.dry_run);
    assert_eq!(report.permission_mode, "plan_only");
    assert!(report.output_text.is_some());

    // Validate JSON formatting
    let json_str = format_report(&report, HeadlessOutputFormat::Json);
    let parsed_json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(parsed_json["ok"], serde_json::json!(true));
    assert_eq!(parsed_json["exit_code"], serde_json::json!(0));
    assert_eq!(parsed_json["dry_run"], serde_json::json!(true));

    // Validate JSONL formatting with turn_start and final
    let jsonl_str = format_report(&report, HeadlessOutputFormat::Jsonl);
    let lines: Vec<serde_json::Value> = jsonl_str
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(lines.len() >= 2);
    assert_eq!(
        lines.first().unwrap()["event"],
        serde_json::json!("turn_start")
    );
    let final_ev = lines.last().unwrap();
    assert_eq!(final_ev["event"], serde_json::json!("final"));
    assert_eq!(final_ev["payload"]["dry_run"], serde_json::json!(true));
    assert!(final_ev["payload"]["plan"]["plan_id"].is_string());
}

#[tokio::test]
async fn non_plan_only_without_gateway_exits_gateway_error() {
    let tmp = tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();

    let mut args = base_args(&tmp);
    args.prompt = Some("edit files".to_string());
    args.permission_mode = Some("safe_auto".to_string());

    let report = execute_headless_run_with_env(args, None, empty_env).await;
    assert!(!report.ok);
    assert_eq!(report.exit_code, EXIT_GATEWAY_ERROR);
    assert!(!report.dry_run);
    assert!(
        report
            .error
            .as_deref()
            .unwrap_or("")
            .contains("no LLM gateway configured")
    );
}

#[test]
fn prompt_file_and_stdin_resolution() {
    let tmp = tempdir().unwrap();
    let prompt_path = tmp.path().join("prompt.txt");
    fs::write(&prompt_path, "Analyze src/main.rs\n").unwrap();

    let mut args_file = base_args(&tmp);
    args_file.prompt_file = Some(prompt_path);
    let resolved = resolve_prompt(&args_file, None).unwrap();
    assert_eq!(resolved, "Analyze src/main.rs\n");

    let mut args_stdin = base_args(&tmp);
    args_stdin.prompt_file = Some(PathBuf::from("-"));
    let resolved_stdin = resolve_prompt(&args_stdin, Some("from stdin")).unwrap();
    assert_eq!(resolved_stdin, "from stdin");

    assert!(resolve_prompt(&args_stdin, Some("   ")).is_err());
}
