//! Runs `ci-verdict audit` on made-up audit tools: `sh` scripts that print and exit as the real ones do.
#![cfg(unix)]

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Ran {
    code: Option<i32>,
    out: String,
    /// What was written to the file `$GITHUB_OUTPUT` names.
    output: String,
    report: String,
}

fn folder(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("audit").join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    root
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.arg("audit").args(args).current_dir(root).env("GITHUB_OUTPUT", root.join("output")).env("REPORT", root.join("report"));
    command
}

fn run(root: &Path, command: &mut Command) -> Ran {
    let out = command.output().expect("run ci-verdict");
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
    let out_text = String::from_utf8_lossy(&out.stdout).into_owned();
    Ran { code: out.status.code(), out: out_text, output: read("output"), report: read("report") }
}

/// The rows of rust-build's `audit.test.sh`, and npm's line for findings of one severity.
#[test]
fn each_answer_of_a_tool_has_its_result() {
    let root = folder("answers");
    for (result, code, exit, says) in [
        ("clean", 0, "0", "advisories ok"),
        ("clean", 0, "0", "No vulnerabilities found (checked 521 packages)"),
        ("advisories", 1, "1", "error[vulnerability]: a bug\n\nadvisories FAILED"),
        ("advisories", 1, "1", "advisories \x1b[31mFAILED\x1b[0m"),
        ("advisories", 1, "1", "4 vulnerabilities (1 critical, 2 high, 1 low)"),
        ("advisories", 1, "1", "1 vulnerability (1 low)"),
        ("advisories", 1, "1", "1 critical severity vulnerability"),
        ("broken", 2, "2", "error: unexpected argument '--config' found"),
        ("broken", 2, "1", "error: failed to fetch advisory database"),
        ("broken", 2, "127", "cargo: command not found"),
    ] {
        for file in ["output", "report"] {
            let _ = std::fs::remove_file(root.join(file));
        }
        let script = r#"printf '%s\n' "$1"; exit "$2""#;
        let ran = run(&root, &mut command(&root, &["sh", "-c", script, "tool", says, exit]));
        assert_eq!((ran.code, ran.output.as_str()), (Some(code), format!("result={result}\n").as_str()), "{says}");
        assert!(ran.report.starts_with("+ sh -c ") && ran.report.ends_with(&format!("\n{says}\n")), "{}", ran.report);
        assert!(ran.out.contains(&format!("\n{says}\nresult={result}\n")), "{}", ran.out);
        let error = format!("\n::error title=audit::exit status: {exit} without a verdict: sh -c ");
        assert_eq!(ran.out.contains(&error), result == "broken", "{}", ran.out);
    }
}

#[test]
fn a_tool_that_is_not_there_is_broken() {
    let root = folder("missing");
    let ran = run(&root, &mut command(&root, &["no-such-audit-tool", "check"]));
    assert_eq!((ran.code, ran.output.as_str()), (Some(2), "result=broken\n"), "{}", ran.out);
    assert!(ran.out.contains("\n::error title=audit::can't be started: "), "{}", ran.out);
}

#[test]
fn a_killed_tool_is_broken() {
    let root = folder("killed");
    let ran = run(&root, &mut command(&root, &["sh", "-c", "echo looking; kill -TERM $$"]));
    assert_eq!((ran.code, ran.output.as_str()), (Some(2), "result=broken\n"), "{}", ran.out);
}

/// A report that can't be written would lose what was found, and a later job must still see that nothing was checked.
#[test]
fn a_report_that_cannot_be_opened_is_broken_and_nothing_runs() {
    let root = folder("no_report");
    let ran = run(&root, &mut command(&root, &["--report", "no/such/folder", "sh", "-c", "echo ran > ran"]));
    assert_eq!((ran.code, ran.output.as_str()), (Some(2), "result=broken\n"), "{}", ran.out);
    assert!(!root.join("ran").exists());
}

/// The verdict stands on output that nobody can read, so it isn't clean.
#[test]
fn output_that_cannot_be_written_is_broken() {
    let root = folder("closed");
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let status = command(&root, &["sh", "-c", "echo advisories ok"]).stdout(writer).status().expect("run ci-verdict");
    assert_eq!(status.code(), Some(2));
    assert_eq!(std::fs::read_to_string(root.join("output")).expect("read"), "result=broken\n");
}

/// Flags after the command are the command's, `--report` and `--help` too, and no shell reads them.
#[test]
fn the_command_gets_its_own_flags_as_they_are() {
    let root = folder("flags");
    let args = ["sh", "-c", r#"printf '<%s>' "$@"; exit 0"#, "tool", "--locked", "--report", "other", "--help", "$HOME *"];
    let ran = run(&root, &mut command(&root, &args));
    assert_eq!(ran.code, Some(0), "{}", ran.out);
    // Its last line had no newline, and the result still has a line of its own.
    assert!(ran.out.ends_with("\n<--locked><--report><other><--help><$HOME *>\nresult=clean\n"), "{}", ran.out);
    assert!(!root.join("other").exists());
}

#[test]
fn both_streams_are_kept_in_order_and_reports_add_up() {
    let root = folder("streams");
    let script = "echo one; echo two >&2; echo three; echo four >&2";
    for _ in 0..2 {
        assert_eq!(run(&root, &mut command(&root, &["sh", "-c", script])).code, Some(0));
    }
    let once = format!("+ sh -c {script}\none\ntwo\nthree\nfour\n");
    assert_eq!(std::fs::read_to_string(root.join("report")).expect("read"), format!("{once}{once}"));
}

/// An argument can't start a line of its own, which GitHub could read as a command.
#[test]
fn an_argument_stays_on_the_line_of_the_command() {
    let root = folder("newline");
    let ran = run(&root, &mut command(&root, &["sh", "-c", "exit 3", "a\n::error::50%\nadvisories FAILED"]));
    assert_eq!((ran.code, ran.output.as_str()), (Some(2), "result=broken\n"), "{}", ran.out);
    assert_eq!(ran.out.lines().filter(|line| line.starts_with("::")).count(), 1, "{}", ran.out);
    assert!(ran.out.contains("50%25"), "{}", ran.out);
}

#[test]
fn without_github_output_and_report_stdout_has_the_result() {
    let root = folder("bare");
    let mut command = command(&root, &["sh", "-c", "cat; echo advisories FAILED; exit 1"]);
    let command = command.env("GITHUB_OUTPUT", "").env("REPORT", "").stdin(File::open("/dev/null").expect("open"));
    let ran = run(&root, command);
    assert_eq!(ran.code, Some(1), "{}", ran.out);
    assert!(ran.out.ends_with("\nadvisories FAILED\nresult=advisories\n"), "{}", ran.out);
    assert_eq!(std::fs::read_dir(&root).expect("read").count(), 0, "nothing is written");
    // No command at all is a wrong use, not an answer.
    assert_eq!(run(&root, Command::new(env!("CARGO_BIN_EXE_ci-verdict")).arg("audit")).code, Some(2));
}
