#![forbid(unsafe_code)]

use std::path::PathBuf;

use clap::Parser;
use soma_core::{DEFAULT_AXON_ENGINE_URL, DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT};
use soma_tui::{TuiLaunchOptions, run_tui};

#[derive(Debug, Parser)]
#[command(name = "soma-tui", about = "Axon Soma native pure-Rust terminal UI")]
struct Cli {
    #[arg(long, default_value_t = format!("http://{DEFAULT_BRIDGE_HOST}:{DEFAULT_BRIDGE_PORT}"))]
    bridge_url: String,
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    engine_url: String,
    #[arg(long, default_value = ".soma")]
    data_dir: PathBuf,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long, default_value = "default")]
    session: String,
    /// Automatically attach to the most recently active persisted session.
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    continue_last: bool,
    /// Resume a specific session ID, or open the interactive session picker when omitted.
    #[arg(short = 'r', long = "resume", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    #[arg(long)]
    embedded: bool,
    #[arg(long)]
    check: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    run_tui(TuiLaunchOptions {
        bridge_url: cli.bridge_url,
        engine_url: cli.engine_url,
        no_engine: false,
        data_dir: cli.data_dir,
        workspace: cli.workspace,
        session: cli.session,
        continue_last: cli.continue_last,
        resume: cli.resume,
        embedded: cli.embedded,
        check: cli.check,
    })
    .await
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use soma_tui::{StartupSessionMode, resolve_startup_mode};

    #[test]
    fn cli_parses_continue_and_resume_flags() {
        let def = Cli::try_parse_from(["soma-tui"]).expect("default");
        assert!(!def.continue_last);
        assert_eq!(def.resume, None);
        assert_eq!(
            resolve_startup_mode(&def.session, def.continue_last, def.resume.as_deref()),
            StartupSessionMode::Named("default".to_string())
        );

        let cont = Cli::try_parse_from(["soma-tui", "--continue"]).expect("continue");
        assert!(cont.continue_last);
        assert_eq!(
            resolve_startup_mode(&cont.session, cont.continue_last, cont.resume.as_deref()),
            StartupSessionMode::ContinueMostRecent
        );

        let cont_short = Cli::try_parse_from(["soma-tui", "-c"]).expect("short continue");
        assert!(cont_short.continue_last);

        let pick = Cli::try_parse_from(["soma-tui", "--resume"]).expect("resume picker");
        assert_eq!(pick.resume.as_deref(), Some(""));
        assert_eq!(
            resolve_startup_mode(&pick.session, pick.continue_last, pick.resume.as_deref()),
            StartupSessionMode::InteractivePicker
        );

        let pick_short = Cli::try_parse_from(["soma-tui", "-r", "--embedded"]).expect("-r flag");
        assert_eq!(pick_short.resume.as_deref(), Some(""));
        assert!(pick_short.embedded);

        let exact = Cli::try_parse_from(["soma-tui", "--resume", "sess-42"]).expect("resume id");
        assert_eq!(
            resolve_startup_mode(&exact.session, exact.continue_last, exact.resume.as_deref()),
            StartupSessionMode::ResumeExact("sess-42".to_string())
        );

        let exact_eq = Cli::try_parse_from(["soma-tui", "--resume=sess-99"]).expect("resume=id");
        assert_eq!(exact_eq.resume.as_deref(), Some("sess-99"));

        let exact_short = Cli::try_parse_from(["soma-tui", "-r", "sess-7"]).expect("-r id");
        assert_eq!(exact_short.resume.as_deref(), Some("sess-7"));

        assert!(Cli::try_parse_from(["soma-tui", "-c", "-r"]).is_err());
    }
}
