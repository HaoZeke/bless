//! Operator notes for one run: literal `KEY=VALUE` text that only the private
//! receipt keeps. Logs, summaries and exported events never carry it.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};

use crate::error::BlessError;
use crate::runner::Redactor;

const MAX_ENTRIES: usize = 32;
const MAX_KEY_BYTES: usize = 64;
const MAX_VALUE_BYTES: usize = 1024;
const MAX_TOTAL_BYTES: usize = 8 * 1024;

#[derive(clap::Args)]
pub(crate) struct Inputs {
    /// Keep a literal KEY=VALUE note in the private receipt (repeatable)
    #[arg(long, value_name = "KEY=VALUE")]
    meta: Vec<String>,

    /// Ask for KEY=VALUE notes on the terminal before the command starts
    #[arg(short, long)]
    interactive: bool,
}

impl fmt::Debug for Inputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Inputs([REDACTED])")
    }
}

impl Inputs {
    pub(crate) fn requested(&self) -> bool {
        self.interactive || !self.meta.is_empty()
    }

    /// Gather every note before the command starts, with the values of the
    /// `redact_env` variables masked.
    pub(crate) fn collect(&self, redact_env: &[String]) -> Result<Annotations, BlessError> {
        let (redactor, _) = Redactor::from_env_vars(redact_env)?;
        let mut notes = Annotations::default();
        for (i, entry) in self.meta.iter().enumerate() {
            notes
                .add(entry, &redactor)
                .map_err(|reason| BlessError::Config(format!("--meta entry {} {reason}", i + 1)))?;
        }
        if self.interactive {
            // Standard input belongs to the command, so ask on the terminal.
            let tty = File::options()
                .read(true)
                .write(true)
                .open("/dev/tty")
                .map_err(|_| {
                    BlessError::Config("--interactive needs a controlling terminal".into())
                })?;
            // Reading single bytes leaves text after the blank line to the command.
            let mut input = BufReader::with_capacity(1, &tty);
            notes.ask(&mut input, &mut &tty, &redactor)?;
        }
        Ok(notes)
    }
}

/// Unique keys and their values, within the limits of one receipt.
#[derive(Default)]
pub(crate) struct Annotations(BTreeMap<String, String>);

impl Annotations {
    pub(crate) fn entries(&self) -> &BTreeMap<String, String> {
        &self.0
    }

    /// Add one entry. The same limits hold for the command line, the terminal
    /// and a receipt read back. The reason for a refusal never repeats the text.
    pub(crate) fn insert(&mut self, key: &str, value: &str) -> Result<(), String> {
        let mut bytes = key.bytes();
        if key.len() > MAX_KEY_BYTES
            || !bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err(format!(
                "needs a key of up to {MAX_KEY_BYTES} letters, digits, '_', '-' or '.' that starts with a letter"
            ));
        }
        if value.is_empty() || value.len() > MAX_VALUE_BYTES || value.chars().any(char::is_control)
        {
            return Err(format!(
                "needs a value of 1 to {MAX_VALUE_BYTES} bytes on one line"
            ));
        }
        if self.0.contains_key(key) {
            return Err("repeats a key".into());
        }
        let total: usize = self.0.iter().map(|(k, v)| k.len() + v.len()).sum();
        if self.0.len() == MAX_ENTRIES || total + key.len() + value.len() > MAX_TOTAL_BYTES {
            return Err(format!(
                "exceeds {MAX_ENTRIES} entries or {MAX_TOTAL_BYTES} bytes in total"
            ));
        }
        self.0.insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    /// Mask the whole entry first, so a masked value cannot survive in a key.
    fn add(&mut self, entry: &str, redactor: &Redactor) -> Result<(), String> {
        let entry = redactor.redact(entry);
        let (key, value) = entry.split_once('=').ok_or("needs KEY=VALUE")?;
        self.insert(key, value)
    }

    /// Ask until a blank line. A refused entry can be typed again.
    fn ask(
        &mut self,
        input: &mut impl BufRead,
        output: &mut impl Write,
        redactor: &Redactor,
    ) -> Result<(), BlessError> {
        loop {
            write!(
                output,
                "KEY=VALUE for the receipt, or a blank line to start: "
            )?;
            output.flush()?;
            let mut line = Vec::new();
            input.read_until(b'\n', &mut line)?;
            // End of input is no consent to start the command.
            if line.pop() != Some(b'\n') {
                return Err(BlessError::Config(
                    "cancelled before the command started".into(),
                ));
            }
            if line.is_empty() {
                return Ok(());
            }
            let added = match std::str::from_utf8(&line) {
                Ok(entry) => self.add(entry, redactor),
                Err(_) => Err("needs UTF-8 text".into()),
            };
            if let Err(reason) = added {
                writeln!(output, "Not kept: the entry {reason}.")?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(mut typed: &[u8]) -> Result<(Annotations, String, Vec<u8>), BlessError> {
        let mut notes = Annotations::default();
        let mut shown = Vec::new();
        notes.ask(&mut typed, &mut shown, &Redactor::default())?;
        Ok((notes, String::from_utf8(shown).unwrap(), typed.to_vec()))
    }

    #[test]
    fn a_blank_line_ends_the_questions() {
        let (notes, shown, rest) = ask(b"case=first\nmode=one=two\n\nnext command\n").unwrap();
        assert_eq!(notes.entries().len(), 2);
        assert_eq!(notes.entries()["case"], "first");
        assert_eq!(notes.entries()["mode"], "one=two");
        assert_eq!(rest, b"next command\n");
        assert!(!shown.contains("first") && !shown.contains("one=two"));
    }

    #[test]
    fn a_refused_entry_is_asked_again_without_repeating_it() {
        let (notes, shown, _) = ask(b"private\ncase=\xff\ncase=kept\ncase=private\n\n").unwrap();
        assert_eq!(notes.entries().len(), 1);
        assert_eq!(notes.entries()["case"], "kept");
        assert_eq!(shown.matches("Not kept").count(), 3);
        assert!(!shown.contains("private"));
    }

    #[test]
    fn end_of_input_never_starts_the_command() {
        for typed in [&b""[..], b"case=first", b"case=first\n"] {
            assert!(ask(typed).is_err());
        }
    }

    #[test]
    fn the_total_size_is_bounded() {
        let mut notes = Annotations::default();
        let value = "x".repeat(MAX_VALUE_BYTES - 1);
        for key in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            notes.insert(key, &value).unwrap();
        }
        assert!(notes.insert("i", "x").is_err());
    }

    #[test]
    fn a_masked_value_cannot_hide_around_the_separator() {
        let redactor = Redactor::from_values(["key=secret", "token"]);
        let mut notes = Annotations::default();
        for entry in ["key=secret", "a.key=secret1", "token=x", "my-token=x"] {
            assert!(notes.add(entry, &redactor).is_err());
        }
        notes.add("auth=Bearer token", &redactor).unwrap();
        assert_eq!(notes.entries()["auth"], "Bearer [REDACTED]");
    }
}
