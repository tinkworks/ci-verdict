//! Runs one advisory check (`cargo deny check advisories`, `bun audit`, `npm audit`) and says which of three things
//! happened. An audit tool fails both when it found a vulnerable dependency and when it couldn't look, and the two need
//! different fixes: only what it printed tells them apart. `main.rs` drives it.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::process::Command;

/// As much of a line as is looked at: the words that decide are at its start. The rest is only copied.
const LINE: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// It exited 0.
    Clean,
    /// It failed, and said that it found some.
    Advisories,
    /// It failed without saying so, or couldn't be run or read: nothing is known about the dependencies.
    Broken,
}

impl Outcome {
    /// The word in `result=`.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Advisories => "advisories",
            Self::Broken => "broken",
        }
    }

    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Clean => 0,
            Self::Advisories => 1,
            Self::Broken => 2,
        }
    }
}

/// What the command did, and for [`Outcome::Broken`] why nothing is known.
#[derive(Debug)]
pub(crate) struct Audit {
    pub(crate) outcome: Outcome,
    pub(crate) why: String,
}

impl Audit {
    fn broken(why: String) -> Self {
        Self { outcome: Outcome::Broken, why }
    }
}

/// Runs `command`, and copies its stdout and stderr, in the order it wrote them, to each of `copies` as they come. What
/// can't be copied makes the audit broken, as nobody could read what was found; the command still runs to its end.
pub(crate) fn run(command: &[OsString], copies: &mut [&mut dyn Write]) -> Audit {
    let Some((program, args)) = command.split_first() else {
        return Audit::broken("no command".to_owned());
    };
    // One pipe for both, so that the order holds.
    let started = io::pipe().and_then(|(reader, writer)| {
        let mut command = Command::new(program);
        command.args(args).stdout(writer.try_clone()?).stderr(writer);
        // `command` holds the write ends, and is dropped here: the pipe then ends when the child is done with it.
        Ok((reader, command.spawn()?))
    });
    let (mut reader, mut child) = match started {
        Ok(started) => started,
        Err(e) => return Audit::broken(format!("can't be started: {e}")),
    };
    let (mut scan, mut lost) = (Scan::default(), None);
    let mut buffer = [0; 8192];
    let read = loop {
        match reader.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                scan.push(&buffer[..n]);
                write_all(copies, &buffer[..n], &mut lost);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    // Closed before the wait, so that a child still writing after a failed read isn't stuck.
    drop(reader);
    let status = child.wait();
    let (open_line, found) = scan.finish();
    if open_line {
        write_all(copies, b"\n", &mut lost);
    }
    for copy in copies {
        if let Err(e) = copy.flush() {
            lost.get_or_insert(e);
        }
    }
    let status = match (read, status) {
        (Ok(()), Ok(status)) => status,
        (Err(e), _) | (_, Err(e)) => return Audit::broken(format!("can't be read to its end: {e}")),
    };
    if let Some(e) = lost {
        return Audit::broken(format!("its output can't be written: {e}"));
    }
    if status.success() {
        Audit { outcome: Outcome::Clean, why: String::new() }
    } else if found {
        Audit { outcome: Outcome::Advisories, why: String::new() }
    } else {
        Audit::broken(format!("{status} without a verdict"))
    }
}

/// Writes to every copy, also when one of them fails, and keeps the first error.
fn write_all(copies: &mut [&mut dyn Write], bytes: &[u8], lost: &mut Option<io::Error>) {
    for copy in copies {
        if let Err(e) = copy.write_all(bytes) {
            lost.get_or_insert(e);
        }
    }
}

/// Looks for a line that says advisories were found, in output that comes in pieces.
#[derive(Default)]
struct Scan {
    /// The start of the line that isn't over yet.
    line: Vec<u8>,
    found: bool,
}

impl Scan {
    fn push(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            let room = LINE.saturating_sub(self.line.len());
            self.line.extend(part.iter().take(room));
            if part.ends_with(b"\n") {
                self.found |= says_found(&self.line);
                self.line.clear();
            }
        }
    }

    /// Whether the last line has no newline, and whether a line said that advisories were found.
    fn finish(self) -> (bool, bool) {
        (!self.line.is_empty(), self.found || says_found(&self.line))
    }
}

/// Whether a line is an audit tool's verdict that it found some. cargo-deny ends with `advisories FAILED`, `bun audit` with
/// `4 vulnerabilities (1 critical, 3 high)`, and `npm audit` with that, or with `2 high severity vulnerabilities` if all are
/// as severe.
fn says_found(line: &[u8]) -> bool {
    let line = without_colors(line);
    if line.starts_with(b"advisories FAILED") {
        return true;
    }
    let digits = line.iter().take_while(|b| b.is_ascii_digit()).count();
    let Some(rest) = line[digits..].strip_prefix(b" ").filter(|_| digits > 0) else {
        return false;
    };
    let one_severity = [&b"info"[..], b"low", b"moderate", b"high", b"critical"]
        .iter()
        .find_map(|severity| rest.strip_prefix(*severity)?.strip_prefix(b" severity "));
    match one_severity {
        Some(rest) => matches!(rest.trim_ascii_end(), b"vulnerability" | b"vulnerabilities"),
        None => rest.starts_with(b"vulnerability (") || rest.starts_with(b"vulnerabilities ("),
    }
}

/// The line without its color codes (`ESC [ 1 ; 31 m`).
fn without_colors(line: &[u8]) -> Vec<u8> {
    let (mut out, mut rest) = (Vec::with_capacity(line.len()), line);
    while let Some((first, after)) = rest.split_first() {
        if let Some(code) = rest.strip_prefix(b"\x1b[") {
            let end = code.iter().take_while(|b| b.is_ascii_digit() || **b == b';').count();
            if code.get(end) == Some(&b'm') {
                rest = &code[end + 1..];
                continue;
            }
        }
        out.push(*first);
        rest = after;
    }
    out
}

/// Text for the message of a workflow command (`::error::`), in which GitHub reads `%0A` as a new line.
pub(crate) fn message(text: &str) -> String {
    text.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(output: &[u8], piece: usize) -> bool {
        let mut scan = Scan::default();
        output.chunks(piece).for_each(|bytes| scan.push(bytes));
        scan.finish().1
    }

    /// The first five are what the script's test had; the others are from cargo-deny 0.22.1, bun 1.5.0 and npm.
    #[test]
    fn a_verdict_is_found_however_the_output_is_cut() {
        for output in [
            "error[vulnerability]: a bug\n\nadvisories FAILED\n",
            "advisories \x1b[31mFAILED\x1b[0m\n",
            "4 vulnerabilities (1 critical, 2 high, 1 low)\n",
            "1 vulnerability (1 low)\n",
            "advisories FAILED",
            "    \u{2514}\u{2500}\u{2500} x v0.1.0\n\nadvisories FAILED\n",
            "9 vulnerabilities (1 critical, 4 high, 4 moderate)\n\n  bun audit fix   upgrade\n",
            "node_modules/lodash\n\n1 critical severity vulnerability\n\nTo address all issues, run:\n",
            "\x1b[1;31m2\x1b[0m high severity vulnerabilities\r\n",
        ] {
            for piece in [1, 2, 3, 7, output.len()] {
                assert!(found(output.as_bytes(), piece), "{output:?} in pieces of {piece}");
            }
        }
    }

    #[test]
    fn what_only_mentions_a_verdict_is_none() {
        for output in [
            "",
            "\n",
            "advisories ok\n",
            "error: unexpected argument '--config' found\n",
            "error: failed to fetch advisory database\n",
            "note: advisories FAILED\n",
            " 4 vulnerabilities (1 low)\n",
            "vulnerabilities (1 low)\n",
            " vulnerabilities (1 low)\n",
            "4 vulnerabilities\n",
            "4  vulnerabilities (1 low)\n",
            "high severity vulnerabilities\n",
            "2 odd severity vulnerabilities\n",
            "2 high severity vulnerabilities were looked for\n",
            "advisories \x1b[31FAILED\n",
            "advisories\nFAILED\n",
        ] {
            assert!(!found(output.as_bytes(), 3), "{output:?}");
        }
    }

    #[test]
    fn a_long_line_is_kept_only_to_its_limit_and_the_next_one_is_read() {
        let mut scan = Scan::default();
        for _ in 0..100 {
            scan.push(&[b'x'; 1000]);
        }
        assert_eq!(scan.line.len(), LINE);
        scan.push(b"\nadvisories FAILED\n");
        assert_eq!(scan.finish(), (false, true));
    }

    #[test]
    fn a_message_stays_on_its_line() {
        assert_eq!(message("a%0Ab\r\n::error::c"), "a%250Ab%0D%0A::error::c");
    }
}
