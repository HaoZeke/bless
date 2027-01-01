//! Explicit, bounded capture defaults. This file cannot supply a program,
//! arguments, a remote destination or an instruction to run a shell.

use std::num::NonZeroU64;
use std::path::PathBuf;

use clap::{parser::ValueSource, CommandFactory, FromArgMatches};
use serde::Deserialize;

use crate::cli::{Cli, OutputFormat, QueryCommand};
use crate::error::BlessError;

const MAX_SETTINGS_BYTES: usize = 64 * 1024;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    label: Option<String>,
    dir: Option<PathBuf>,
    cwd: Option<PathBuf>,
    split: bool,
    export_run_uuid: bool,
    no_timestamp: bool,
    format: Option<OutputFormat>,
    rotate_bytes: Option<NonZeroU64>,
    term_grace_secs: Option<u64>,
    redact_env: Vec<String>,
    scrub_env: Vec<String>,
}

pub(crate) fn parse() -> Result<Cli, BlessError> {
    let matches = Cli::command().get_matches();
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    // Global arguments supplied before the subcommand reach its matches
    // after clap has evaluated the subcommand's declared conflicts.
    let fixed_dir = match cli.query {
        Some(QueryCommand::Verify { archive: true, .. }) => Some("--archive"),
        Some(QueryCommand::Verify { ro_crate: true, .. }) => Some("--ro-crate"),
        _ => None,
    };
    if let (Some(option), true) = (fixed_dir, cli.dir.is_some()) {
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                format!("--dir cannot be combined with verify {option}"),
            )
            .exit();
    }
    if cli.config.is_some() || cli.cwd.is_some() {
        if cli.query.is_some() {
            return Err(BlessError::Config(
                "--config and --cwd apply only to a command".into(),
            ));
        }
        #[cfg(feature = "serve")]
        if cli.serve.is_some() {
            return Err(BlessError::Config(
                "--config and --cwd cannot configure a server".into(),
            ));
        }
    }
    let Some(path) = &cli.config else {
        return Ok(cli);
    };
    let data = crate::safe_fs::read_bounded_nofollow(path, MAX_SETTINGS_BYTES)?;
    let settings: Settings = serde_json::from_slice(&data).map_err(|err| {
        BlessError::Config(format!("invalid settings in {}: {err}", path.display()))
    })?;
    let defaulted = |name| matches.value_source(name) == Some(ValueSource::DefaultValue);
    if defaulted("label") {
        cli.label = settings.label.unwrap_or(cli.label);
    }
    if defaulted("format") {
        cli.format = settings.format.unwrap_or(cli.format);
    }
    if defaulted("term_grace_secs") {
        cli.term_grace_secs = settings.term_grace_secs.unwrap_or(cli.term_grace_secs);
    }
    cli.dir = cli.dir.or(settings.dir);
    cli.cwd = cli.cwd.or(settings.cwd);
    cli.rotate_bytes = cli.rotate_bytes.or(settings.rotate_bytes);
    cli.split |= settings.split;
    cli.export_run_uuid |= settings.export_run_uuid;
    cli.no_timestamp |= settings.no_timestamp;
    // Keep protections from both sources. The runner validates and deduplicates
    // the names before the child starts.
    cli.redact_env.extend(settings.redact_env);
    cli.scrub_env.extend(settings.scrub_env);
    Ok(cli)
}
