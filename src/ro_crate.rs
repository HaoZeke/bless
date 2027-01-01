//! A checked run as a [Process Run Crate](https://w3id.org/ro/wfrun/process/0.6),
//! the RO-Crate profile for one run of a program.
//!
//! The crate is made for an archive that others read. It leaves out the host,
//! the scheduler fields and the notes, and so it has the digest of the receipt
//! in place of the receipt itself.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{json, Value};

use crate::cli::DEFAULT_LABEL;
use crate::error::BlessError;
use crate::receipt::{hex_sha256, LogArtifact, RunReceipt, StreamKind};

const RO_CRATE: &str = "https://w3id.org/ro/crate/1.3";
const PROFILE: &str = "https://w3id.org/ro/wfrun/process/0.6";
/// Defines `sha256` and `resourceUsage`.
const TERMS: &str = "https://w3id.org/ro/terms/workflow-run/context";
/// A crate has to say how it may be used.
const NO_LICENSE: &str = "No license is stated for this run.";

/// What a crate says and a receipt does not know.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Claims<'a> {
    /// Home page, documentation or source of the program.
    pub software_url: &'a str,
    pub software_version: &'a str,
    /// The URL of a license, or a sentence on how the run may be used.
    pub license: Option<&'a str>,
}

/// The content of `ro-crate-metadata.json` for the directory of the logs.
/// `digest` is the SHA-256 of the receipt.
pub(crate) fn metadata(
    run: &RunReceipt,
    digest: &str,
    claims: Claims<'_>,
    published: jiff::Timestamp,
) -> Result<Value, BlessError> {
    if !is_url(claims.software_url) {
        return Err(BlessError::Config("--software-url is not a URL".into()));
    }
    let program = Path::new(&run.command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&run.command);
    let title = match run.label.as_str() {
        DEFAULT_LABEL => format!("Run of {program}"),
        label => format!("{label}: run of {program}"),
    };
    let (start, end) = (time(&run.started_at)?, time(&run.finished_at)?);
    let outcome = match run.signal {
        Some(signal) => format!("signal {signal}"),
        None => format!("exit code {}", run.exit_code),
    };
    let failed = run.signal.is_some() || run.exit_code != 0;
    let status = if failed { "Failed" } else { "Completed" };

    let run_id = format!("urn:uuid:{}", run.run_uuid);
    let receipt_id = format!("{run_id}#receipt");
    let logs: Vec<Value> = run.logs.iter().map(|log| id(&uri(&log.path))).collect();

    let mut root = json!({
        "@id": "./",
        "@type": "Dataset",
        "conformsTo": id(PROFILE),
        "name": title,
        "description": format!(
            "One run of {program}, recorded by bless: {start} to {end}, {outcome}."
        ),
        "datePublished": published.strftime("%Y-%m-%d").to_string(),
        "license": claims.license.unwrap_or(NO_LICENSE),
        "hasPart": logs,
        "mentions": id(&run_id),
    });
    let mut action = json!({
        "@id": run_id,
        "@type": "CreateAction",
        "name": title,
        "description": command_line(&run.command, &run.args),
        "startTime": start,
        "endTime": end,
        "instrument": id(claims.software_url),
        "result": logs,
        "actionStatus": format!("http://schema.org/{status}ActionStatus"),
        "identifier": id(&receipt_id),
    });
    if failed {
        action["error"] = json!(outcome);
    }
    let mut notes = vec![json!({
        "@id": receipt_id,
        "@type": "PropertyValue",
        "name": "SHA-256 of the bless receipt",
        "value": digest,
    })];
    if let Some(url) = claims.license.filter(|text| is_url(text)) {
        root["license"] = id(url);
        notes.push(json!({
            "@id": url,
            "@type": "CreativeWork",
            "name": url,
            "description": "The license of this crate.",
        }));
    }
    if let Some(kib) = run.max_rss_kib {
        let usage = format!("{run_id}#peak-memory");
        action["resourceUsage"] = id(&usage);
        notes.push(json!({
            "@id": usage,
            "@type": "PropertyValue",
            "name": "peak memory",
            "unitCode": "https://qudt.org/vocab/unit/KibiBYTE",
            "value": kib.to_string(),
        }));
    }
    let descriptor = json!({
        "@id": "ro-crate-metadata.json",
        "@type": "CreativeWork",
        "about": id("./"),
        "conformsTo": id(RO_CRATE),
    });
    let profile = json!({
        "@id": PROFILE,
        "@type": ["CreativeWork", "Profile"],
        "name": "Process Run Crate",
        "version": "0.6",
    });
    let tool = json!({
        "@id": claims.software_url,
        "@type": "SoftwareApplication",
        "name": program,
        "url": claims.software_url,
        "version": claims.software_version,
    });
    let files = run.logs.iter().map(|log| {
        json!({
            "@id": uri(&log.path),
            "@type": "File",
            "name": log_title(&run.logs, log),
            "description": "Log of the run, with the time of each line.",
            "encodingFormat": "application/gzip",
            "contentSize": log.size_bytes.to_string(),
            "sha256": hex_sha256(&log.sha256),
        })
    });
    let mut graph = vec![descriptor, root, profile, action, tool];
    graph.extend(files);
    graph.extend(notes);
    Ok(json!({
        "@context": [format!("{RO_CRATE}/context"), TERMS],
        "@graph": graph,
    }))
}

fn id(id: &str) -> Value {
    json!({ "@id": id })
}

fn log_title(logs: &[LogArtifact], log: &LogArtifact) -> String {
    let stream = match log.stream {
        StreamKind::Combined => "Standard output and error",
        StreamKind::Stdout => "Standard output",
        StreamKind::Stderr => "Standard error",
    };
    let mut parts = logs.iter().filter(|other| other.stream == log.stream);
    let count = parts.clone().count();
    match parts.position(|other| other.path == log.path) {
        Some(at) if count > 1 => format!("{stream}, part {} of {count}", at + 1),
        _ => stream.to_string(),
    }
}

/// The profile takes an offset in digits and no more than milliseconds.
fn time(value: &str) -> Result<String, BlessError> {
    let at: jiff::Timestamp = value
        .parse()
        .map_err(|_| BlessError::Config("a time in the receipt is not RFC 3339".into()))?;
    Ok(at.strftime("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string())
}

fn is_url(text: &str) -> bool {
    (text.starts_with("https://") || text.starts_with("http://"))
        && !text.contains(|c: char| c.is_whitespace() || c.is_control())
}

/// A file name as the one segment of a relative URI.
fn uri(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The command as a POSIX shell would read it.
fn command_line(command: &str, args: &[String]) -> String {
    let mut line = quote(command);
    for arg in args {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    line
}

fn quote(word: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"%+,-./:=@_".contains(&byte);
    if !word.is_empty() && word.bytes().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_name_is_one_segment_of_a_uri() {
        assert_eq!(uri("run_1-a.log.gz"), "run_1-a.log.gz");
        assert_eq!(uri("50% \u{e9}:#?/"), "50%25%20%C3%A9%3A%23%3F%2F");
    }

    #[test]
    fn the_command_line_survives_a_shell() {
        let args = ["-c", "echo 'it is' $HOME", "", "a=b", "x/y.z"].map(String::from);
        assert_eq!(
            command_line("/bin/sh", &args),
            r"/bin/sh -c 'echo '\''it is'\'' $HOME' '' a=b x/y.z"
        );
    }

    #[test]
    fn times_have_an_offset_and_milliseconds() {
        for given in [
            "2027-01-01T10:00:00.123456789Z",
            "2027-01-01T11:00:00.1234+01:00",
        ] {
            assert_eq!(time(given).unwrap(), "2027-01-01T10:00:00.123+00:00");
        }
        assert!(time("yesterday").is_err());
    }

    #[test]
    fn only_a_web_address_is_a_url() {
        assert!(is_url("https://spdx.org/licenses/CC-BY-4.0"));
        for text in [
            "CC-BY-4.0",
            "see https://example.org",
            "https://example.org and more",
        ] {
            assert!(!is_url(text), "{text}");
        }
    }
}
