//! Command-line logging helper for repeated runs with gzip, Cap'n Proto
//! receipts, and optional MongoDB or remote serve metadata tracking. This
//! crate is a CLI, not a stable library: call `run` from the binary, use
//! `BlessError` and `runner` from tests, and treat every other module as
//! crate-private.

#![warn(clippy::all)]

use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use log::{error, trace};
use uuid::Uuid;

use crate::cli::Cli;
#[cfg(feature = "mongodb")]
use crate::db::setup_mongodb;
use crate::error::BlessError;
#[cfg(feature = "serve")]
use crate::logger::setup_logger_with_extra;
use crate::logger::{setup_logger, LoggerConfig};
use crate::receipt::{
    collect_slurm_meta, detect_hostname, hash_gzip_artifacts, write_receipt_file, RunReceipt,
    RECEIPT_SCHEMA_VERSION,
};
use crate::runner::{
    exit_code_from_status, normalize_scrub_env, run_in_directory, signal_from_status, Redactor,
    RunOptions,
};
#[cfg(feature = "mongodb")]
use crate::storage_backends::mongodb::{MongoDBStorage, SaveGzipBlobParams};

#[allow(clippy::all, unused_parens, dead_code)]
pub(crate) mod bless_receipt_capnp {
    include!(concat!(env!("OUT_DIR"), "/bless_receipt_capnp.rs"));
}

pub(crate) mod annotations;
pub(crate) mod cli;
#[cfg(feature = "mongodb")]
pub(crate) mod db;
pub mod error;
pub(crate) mod logger;
pub(crate) mod otlp;
pub(crate) mod query;
pub(crate) mod receipt;
pub(crate) mod ro_crate;
pub mod runner;
pub(crate) mod safe_fs;
pub(crate) mod settings;
pub(crate) mod storage_backends;
#[cfg(unix)]
pub(crate) mod terminal;
pub(crate) mod verify;
pub(crate) mod when;

#[cfg(feature = "serve")]
#[allow(clippy::all, unused_parens, dead_code)]
mod bless_log_capnp {
    include!(concat!(env!("OUT_DIR"), "/bless_log_capnp.rs"));
}
#[cfg(feature = "serve")]
pub(crate) mod rpc;
#[cfg(feature = "serve")]
pub(crate) mod serve;

struct CommandOutcome {
    exit_code: u8,
    #[cfg(unix)]
    interrupted: bool,
    receipt: Option<RunReceipt>,
    #[cfg_attr(not(any(feature = "serve", feature = "mongodb")), allow(dead_code))]
    duration: String,
    #[cfg(feature = "mongodb")]
    persist: Option<MongoPersist>,
}

#[cfg(feature = "mongodb")]
struct MongoPersist {
    files: Vec<crate::logger::GzipFile>,
    command: String,
    args: String,
    start_time: SystemTime,
    end_time: SystemTime,
}

/// Log auxiliary non-fatal signals (`SIGHUP`, `SIGUSR1`, `SIGUSR2`, `SIGPIPE`,
/// `SIGQUIT`, `SIGIO`). `SIGINT` and `SIGTERM` are handled directly by
/// `runner::run_command_with_options` so the command gets them too, with
/// graceful drain and receipt finalization.
#[cfg(unix)]
fn watch_auxiliary_signals() {
    use tokio::signal::unix::{signal, SignalKind};

    tokio::spawn(async {
        let mut sighup = match signal(SignalKind::hangup()) {
            Ok(stream) => stream,
            Err(err) => {
                error!("could not watch SIGHUP: {err}");
                return;
            }
        };
        let mut sigusr1 = match signal(SignalKind::user_defined1()) {
            Ok(stream) => stream,
            Err(err) => {
                error!("could not watch SIGUSR1: {err}");
                return;
            }
        };
        let mut sigusr2 = match signal(SignalKind::user_defined2()) {
            Ok(stream) => stream,
            Err(err) => {
                error!("could not watch SIGUSR2: {err}");
                return;
            }
        };
        let mut sigpipe = match signal(SignalKind::pipe()) {
            Ok(stream) => stream,
            Err(err) => {
                error!("could not watch SIGPIPE: {err}");
                return;
            }
        };
        let mut sigquit = match signal(SignalKind::quit()) {
            Ok(stream) => stream,
            Err(err) => {
                error!("could not watch SIGQUIT: {err}");
                return;
            }
        };
        let mut sigio = match signal(SignalKind::io()) {
            Ok(stream) => stream,
            Err(err) => {
                error!("could not watch SIGIO: {err}");
                return;
            }
        };
        loop {
            tokio::select! {
                _ = sighup.recv() => error!("Received SIGHUP"),
                _ = sigusr1.recv() => error!("Received SIGUSR1"),
                _ = sigusr2.recv() => error!("Received SIGUSR2"),
                _ = sigpipe.recv() => error!("Received SIGPIPE"),
                _ = sigquit.recv() => error!("Received SIGQUIT"),
                _ = sigio.recv() => error!("Received SIGIO"),
            }
        }
    });
}

/// Parse CLI arguments and run the selected bless command.
pub fn run() -> Result<ExitCode, BlessError> {
    let cli = settings::parse()?;
    run_parsed(cli)
}

#[tokio::main]
async fn run_parsed(cli: Cli) -> Result<ExitCode, BlessError> {
    tokio::task::LocalSet::new().run_until(run_async(cli)).await
}

async fn run_async(cli: Cli) -> Result<ExitCode, BlessError> {
    if cli.annotations.requested() && (cli.receipt.is_none() || cli.query.is_some()) {
        return Err(BlessError::Config(
            "--meta and --interactive need a command and --receipt".into(),
        ));
    }
    if cli.export_run_uuid {
        if cli.query.is_some()
            || cli
                .scrub_env
                .iter()
                .chain(&cli.redact_env)
                .any(|v| v == "BLESS_RUN_UUID")
        {
            return Err(BlessError::Config(
                "--export-run-uuid needs a child and conflicts with masking or removing BLESS_RUN_UUID".into(),
            ));
        }
        #[cfg(feature = "serve")]
        if cli.serve.is_some() {
            return Err(BlessError::Config("--export-run-uuid needs a child".into()));
        }
    }
    if cli.rotate_bytes.is_some() {
        if cli.query.is_some() || cli.gzip_output() == Some("-") {
            return Err(BlessError::Config(
                "--rotate-bytes requires a local capture".into(),
            ));
        }
        #[cfg(feature = "mongodb")]
        if cli.use_mongodb {
            return Err(BlessError::Config(
                "MongoDB stores one log per stream and cannot rotate".into(),
            ));
        }
        #[cfg(feature = "serve")]
        if cli.serve.is_some() {
            return Err(BlessError::Config(
                "--rotate-bytes requires a local capture".into(),
            ));
        }
    }
    if let Some(ref query) = cli.query {
        #[cfg(feature = "serve")]
        if cli.serve.is_some() || cli.remote.is_some() {
            return Err(BlessError::Config(
                "--serve and --remote cannot be combined with ls, show, fetch, or receipt".into(),
            ));
        }
        if cli.receipt.is_some() {
            return Err(BlessError::Config(
                "--receipt cannot be combined with query subcommands".into(),
            ));
        }
        crate::query::run(query, &cli).await?;
        return Ok(ExitCode::SUCCESS);
    }

    #[cfg(feature = "serve")]
    if let Some(addr) = cli.serve.as_deref() {
        if cli.receipt.is_some() {
            return Err(BlessError::Config(
                "--receipt cannot be combined with --serve".into(),
            ));
        }
        crate::serve::run_server(addr).await?;
        return Ok(ExitCode::SUCCESS);
    }

    // Ask while signals still have their default effect, so closing the
    // terminal at a question ends bless.
    let notes = cli.annotations.collect(&cli.redact_env)?;

    #[cfg(unix)]
    watch_auxiliary_signals();

    let run_uuid = Uuid::new_v4().to_string();

    #[cfg(feature = "serve")]
    let mut remote = open_remote(&cli, &run_uuid).await?;

    let result = run_local(
        &cli,
        &run_uuid,
        #[cfg(feature = "serve")]
        remote.as_ref(),
    )
    .await;

    // Logger, persist, or run may fail after openSession. Close first so the
    // server finalizes the gzip and index on every path.
    #[cfg(feature = "serve")]
    {
        let (exit_code, duration) = match &result {
            Ok(outcome) => (i32::from(outcome.exit_code), outcome.duration.as_str()),
            Err(_) => (1, "unknown"),
        };
        if let Some(remote) = remote.take() {
            if let Err(error) = remote.finish(exit_code, duration).await {
                if result.is_ok() {
                    return Err(error);
                }
                eprintln!("bless: remote session close failed: {error}");
            }
        }
    }

    let outcome = result?;

    #[cfg(feature = "mongodb")]
    persist_if_needed(&cli, &run_uuid, &outcome).await?;

    if let (Some(path), Some(receipt)) = (&cli.receipt, outcome.receipt) {
        write_receipt_file(path, &receipt, &notes)?;
    }
    #[cfg(unix)]
    if outcome.interrupted {
        terminal::end_by_interrupt();
    }
    Ok(ExitCode::from(outcome.exit_code))
}

#[cfg(feature = "serve")]
async fn open_remote(
    cli: &Cli,
    run_uuid: &str,
) -> Result<Option<crate::rpc::client::RemoteSession>, BlessError> {
    match cli.remote.as_deref() {
        Some(addr) => {
            let (redactor, _) = Redactor::from_env_vars(&cli.redact_env)?;
            let command = cli.command.first().map(String::as_str).unwrap_or("");
            let args = cli
                .command
                .get(1..)
                .map(|a| redactor.redact(&a.join(" ")))
                .unwrap_or_default();
            Ok(Some(
                crate::rpc::client::RemoteSession::connect(
                    addr,
                    &cli.label,
                    run_uuid,
                    &redactor.redact(command),
                    &args,
                )
                .await?,
            ))
        }
        None => Ok(None),
    }
}

async fn run_local(
    cli: &Cli,
    run_uuid: &str,
    #[cfg(feature = "serve")] remote: Option<&crate::rpc::client::RemoteSession>,
) -> Result<CommandOutcome, BlessError> {
    let scrubbed_env = normalize_scrub_env(&cli.scrub_env)?;
    let (redactor, redacted_env) = Redactor::from_env_vars(&cli.redact_env)?;

    let (command, args) = cli
        .command
        .split_first()
        .ok_or_else(|| BlessError::Config("a command is required unless --serve is set".into()))?;

    let logger_config = LoggerConfig {
        label: &cli.label,
        uuid: run_uuid,
        no_timestamp: cli.no_timestamp,
        format: &cli.format,
        output: cli.gzip_output(),
        split: cli.split,
        dir: cli.dir.as_deref(),
    };

    if let Some(path) = cli.receipt.as_deref() {
        logger::check_receipt_target(&logger_config, path, cli.rotate_bytes.is_some())?;
    }

    #[cfg(feature = "serve")]
    let extra = remote.map(|session| Box::new(session.logger()) as Box<dyn log::Log>);
    #[cfg(feature = "serve")]
    let handles = match extra {
        Some(extra) => setup_logger_with_extra(&logger_config, Some(extra))?,
        None => setup_logger(&logger_config)?,
    };
    #[cfg(not(feature = "serve"))]
    let handles = setup_logger(&logger_config)?;

    if let Some(limit) = cli.rotate_bytes {
        handles.rotate_at(limit);
    }

    #[cfg(feature = "mongodb")]
    let persist_files = if cli.use_mongodb {
        Some(handles.require_gzip_files()?)
    } else {
        None
    };

    let run_opts = RunOptions {
        scrub_env: cli.scrub_env.clone(),
        redactor: redactor.clone(),
        term_grace: Duration::from_secs(cli.term_grace_secs),
    };

    let redacted_cmd = redactor.redact(command);
    let redacted_args: Vec<String> = args.iter().map(|a| redactor.redact(a)).collect();
    #[cfg(feature = "mongodb")]
    let redacted_args_joined = redacted_args.join(" ");

    let start_time = SystemTime::now();
    let start_instant = Instant::now();
    let exported = cli.export_run_uuid.then_some(run_uuid);
    let run_result =
        match run_in_directory(command, args, &run_opts, cli.cwd.as_deref(), exported).await {
            Ok(res) => {
                if !res.status.success() {
                    error!(
                        "Command exited with status: {}",
                        exit_code_from_status(res.status)
                    );
                }
                res
            }
            Err(BlessError::Io(e)) => {
                error!("Failed to run command: {redacted_cmd}");
                error!("Error: {}", e);
                handles.finish_all()?;
                return Err(BlessError::Io(e));
            }
            Err(e) => {
                handles.finish_all()?;
                return Err(e);
            }
        };
    let elapsed = start_instant.elapsed();
    let end_time = SystemTime::now();

    let duration = {
        let skip_duration_trace = {
            #[cfg(feature = "mongodb")]
            {
                cli.use_mongodb
            }
            #[cfg(not(feature = "mongodb"))]
            {
                false
            }
        };
        let formatted = when::duration(elapsed);
        if !skip_duration_trace {
            // A shell script or an input value can span many lines. Keep
            // arguments in the requested metadata, away from the log stream.
            trace!("{redacted_cmd} took {formatted} to complete.");
        }
        formatted
    };

    handles.finish_all()?;
    if !run_result.capture_complete {
        return Err(BlessError::Config(
            "capture incomplete, check the log for omitted lines or open pipes".into(),
        ));
    }

    let exit_code = exit_code_from_status(run_result.status);
    let signal = signal_from_status(run_result.status);

    let receipt = if cli.receipt.is_some() {
        let logs = hash_gzip_artifacts(&handles.gzip_files())?;
        if !handles
            .digests()
            .eq(logs.iter().map(|log| (log.size_bytes, log.sha256)))
        {
            return Err(BlessError::Config(
                "log contents changed during capture, refusing to write a receipt".into(),
            ));
        }
        let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        Some(RunReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            run_uuid: run_uuid.to_string(),
            label: cli.label.clone(),
            command: redacted_cmd,
            args: redacted_args,
            hostname: detect_hostname(),
            started_at: when::rfc3339(start_time),
            finished_at: when::rfc3339(end_time),
            duration_ms,
            exit_code,
            signal,
            max_rss_kib: run_result.max_rss_kib,
            signaled_by_bless: run_result.signaled_by_bless,
            slurm: collect_slurm_meta(),
            logs,
            scrubbed_env,
            redacted_env,
        })
    } else {
        None
    };

    #[cfg(feature = "mongodb")]
    let persist = persist_files.map(|files| MongoPersist {
        files,
        command: redactor.redact(command),
        args: redacted_args_joined,
        start_time,
        end_time,
    });

    Ok(CommandOutcome {
        exit_code,
        #[cfg(unix)]
        interrupted: signal == Some(libc::SIGINT as u32),
        receipt,
        duration,
        #[cfg(feature = "mongodb")]
        persist,
    })
}

#[cfg(feature = "mongodb")]
async fn persist_if_needed(
    cli: &Cli,
    run_uuid: &str,
    outcome: &CommandOutcome,
) -> Result<(), BlessError> {
    let Some(persist) = outcome.persist.as_ref() else {
        return Ok(());
    };
    let client = setup_mongodb().await?;
    let mongodb_storage = MongoDBStorage::new(&client, &cli.db, &cli.collection).await?;

    // One document per opened gzip. Combined runs insert once with
    // stream=""; --split inserts stdout then stderr.
    for file in &persist.files {
        let params = SaveGzipBlobParams {
            cmd: &persist.command,
            args: &persist.args,
            label: &cli.label,
            duration: &outcome.duration,
            uuid: run_uuid,
            file_path: &file.path,
            stream: file.stream.or(Some("")),
            start_time: persist.start_time.into(),
            end_time: persist.end_time.into(),
        };
        mongodb_storage
            .save_gzip_blob(params, cli.force_gridfs)
            .await?;
    }
    Ok(())
}
