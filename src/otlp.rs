//! One OTLP/HTTP JSON log request per checked run. The receiver supplies
//! observation time. The event time belongs to the completed run.

use crate::error::BlessError;
use crate::receipt::RunReceipt;
use serde_json::{json, Value};
use std::io::{self, Write};

fn text(key: &str, value: &str) -> Value {
    json!({"key": key, "value": {"stringValue": value}})
}

fn integer(key: &str, value: i64) -> Value {
    // OTLP JSON uses decimal strings for protobuf int64 fields.
    json!({"key": key, "value": {"intValue": value.to_string()}})
}

fn timestamp(value: &str) -> Result<u64, BlessError> {
    value
        .parse::<jiff::Timestamp>()
        .ok()
        .and_then(|t| u64::try_from(t.as_nanosecond()).ok())
        .filter(|ns| *ns != 0)
        .ok_or_else(|| BlessError::Config("receipt end time is outside the OTLP range".into()))
}

fn number(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit())
}

fn request(run: &RunReceipt, digest: &str) -> Result<Value, BlessError> {
    let time = timestamp(&run.finished_at)?;
    let duration = i64::try_from(run.duration_ms)
        .map_err(|_| BlessError::Config("duration exceeds the OTLP integer range".into()))?;
    let count = i64::try_from(run.logs.len())
        .map_err(|_| BlessError::Config("log count exceeds the OTLP integer range".into()))?;
    let mut attrs = vec![
        text("log.record.uid", &format!("bless.run.finished:{digest}")),
        text("bless.run.id", &run.run_uuid),
        text("bless.receipt.sha256", digest),
        integer("process.exit.code", run.exit_code.into()),
        integer("bless.run.duration_ms", duration),
        integer("bless.log.count", count),
    ];
    if let Some(signal) = run.signal {
        attrs.push(integer("bless.run.signal", signal.into()));
    }
    if let Some(slurm) = &run.slurm {
        // Use the capture environment saved in the receipt. Exclude free text,
        // including job names, partitions, hosts and arbitrary step labels.
        for (key, value) in [
            ("bless.slurm.job.id", &slurm.job_id),
            ("bless.slurm.array.job.id", &slurm.array_job_id),
            ("bless.slurm.array.task.id", &slurm.array_task_id),
        ] {
            if number(value) {
                attrs.push(text(key, value));
            }
        }
        let step = slurm.step_id.as_str();
        if number(step) || matches!(step, "batch" | "extern" | "interactive") {
            attrs.push(text("bless.slurm.step.id", step));
        }
    }
    let (severity, level) = if run.exit_code == 0 && run.signal.is_none() {
        ("INFO", 9)
    } else {
        ("ERROR", 17)
    };
    Ok(json!({
        "resourceLogs": [{
            "resource": {"attributes": [text("service.name", "bless")]},
            "scopeLogs": [{
                "scope": {"name": "bless.verify", "version": env!("CARGO_PKG_VERSION")},
                "logRecords": [{
                    "timeUnixNano": time.to_string(),
                    "severityNumber": level,
                    "severityText": severity,
                    "eventName": "bless.run.finished",
                    "attributes": attrs
                }]
            }]
        }]
    }))
}

pub(crate) fn write(run: &RunReceipt, digest: &str) -> Result<(), BlessError> {
    let record = request(run, digest)?;
    let mut out = io::stdout().lock();
    writeln!(out, "{record}")?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_representable_run_times_map_to_otlp() {
        assert_eq!(timestamp("1970-01-01T00:00:00.000000001Z").unwrap(), 1);
        assert_eq!(
            timestamp("1970-01-01T01:00:01+01:00").unwrap(),
            1_000_000_000
        );
        for end in [
            "invalid",
            "1969-12-31T23:59:59Z",
            "1970-01-01T00:00:00Z",
            "3000-01-01T00:00:00Z",
        ] {
            assert!(timestamp(end).is_err());
        }
    }
}
