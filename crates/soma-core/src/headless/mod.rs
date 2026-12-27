//! Headless CLI runner for automated benchmarks and CI evaluation in Harness v3.

mod report;
mod runner;
mod setup;
mod telemetry;
mod types;
mod validation;

#[cfg(test)]
mod tests;

pub use runner::{
    execute_headless_run, execute_headless_run_with_env, execute_headless_run_with_env_and_stdin,
    format_report,
};
pub use types::{
    DEFAULT_TIMEOUT_SECS, EXIT_APPROVAL_BLOCKED, EXIT_CONFIG_ERROR, EXIT_GATEWAY_ERROR,
    EXIT_LIMIT_EXCEEDED, EXIT_OK, HarnessTaxSummary, HeadlessEvent, HeadlessOutputFormat,
    HeadlessRunArgs, HeadlessRunReport, HeadlessWorktreeSummary, MAX_PIPED_STDIN_BYTES,
};
pub use validation::{resolve_prompt, resolve_prompt_with_piped_stdin};
