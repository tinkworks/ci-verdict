//! Runs `ci-verdict flaky` on `JUnit` reports: the rows of rust-build's `flaky.test.sh`, and a report nextest wrote.

use std::path::{Path, PathBuf};
use std::process::Command;

const REAL: &str = include_str!("fixtures/nextest-flaky.junit.xml");

fn folder(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("flaky").join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    root
}

/// The exit code, stdout, and what was written to the job summary.
fn run(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.arg("flaky").args(args).current_dir(root).env_remove("FLAKY_FAIL");
    let out = command.env("GITHUB_STEP_SUMMARY", root.join("summary")).envs(envs.iter().copied()).output().expect("run ci-verdict");
    let summary = std::fs::read_to_string(root.join("summary")).unwrap_or_default();
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), summary)
}

#[test]
fn a_test_that_passed_on_retry_is_warned_about_and_listed() {
    let root = folder("real");
    std::fs::create_dir_all(root.join("target/nextest/ci")).expect("mkdir");
    std::fs::write(root.join("target/nextest/ci/junit.xml"), REAL).expect("write");
    let warnings = "::warning title=flaky test::fl tests::sometimes passed only on retry\n\
        ::warning title=flaky test::fl tests::strict passed only on retry\n";
    let list = "## 2 flaky tests: passed only on retry\n\n- `fl` `tests::sometimes`\n- `fl` `tests::strict`\n";
    let (code, out, summary) = run(&root, &[], &[]);
    assert_eq!((code, out.as_str()), (Some(0), warnings));
    assert!(summary.starts_with(list), "{summary}");
    // Without a summary to write to, the list is on stdout.
    let (code, out, _) = run(&root, &["--fail"], &[("GITHUB_STEP_SUMMARY", "")]);
    assert!(code == Some(1) && out.starts_with(list) && out.ends_with(warnings), "{code:?} {out}");
    for (value, want) in [("1", 1), ("0", 0), ("", 0)] {
        assert_eq!(run(&root, &[], &[("FLAKY_FAIL", value)]).0, Some(want), "FLAKY_FAIL={value}");
    }
}

#[test]
fn a_report_without_a_flaky_test_is_quiet() {
    let root = folder("quiet");
    let report = "<testsuites><testsuite name=\"rb::e2e\"><testcase name=\"steady\" classname=\"rb::e2e\"/></testsuite></testsuites>";
    std::fs::write(root.join("junit.xml"), report).expect("write");
    assert_eq!(run(&root, &["--fail", "junit.xml"], &[]), (Some(0), "no flaky tests\n".to_owned(), String::new()));
}

/// The script exits 0 without a report. Here that is no answer, as it isn't for a report that is cut short.
#[test]
fn a_report_that_is_missing_or_cut_short_is_never_a_pass() {
    let root = folder("missing");
    std::fs::write(root.join("cut.xml"), &REAL[..REAL.len() / 2]).expect("write");
    std::fs::write(root.join("empty.xml"), "").expect("write");
    for file in ["none.xml", "cut.xml", "empty.xml"] {
        assert_eq!(run(&root, &[file], &[]), (Some(2), String::new(), String::new()), "{file}");
    }
}
