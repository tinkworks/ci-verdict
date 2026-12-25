//! Runs `ci-verdict stale-base` with a made-up `gh` as the first one on `PATH`, which answers from files and writes down what it was
//! asked to send, and with which token.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const JUNIT: &str = include_str!("fixtures/nextest-flaky.junit.xml");

/// The answer to `repos/o/r/<path>` is in the file named after it, with `_` for what isn't a letter, a digit or `=`.
const GH: &str = r#"#!/bin/sh
case "$*" in
*-X*) printf 'token=%s\n' "$GH_TOKEN" >>sent; printf '%s\n' "$@" >>sent; [ ! -e refuse ] || { echo 'HTTP 403' >&2; exit 1; }; exit 0 ;;
esac
for url in "$@"; do :; done
file=answers/$(printf %s "${url#repos/o/r/}" | tr -c 'a-zA-Z0-9=' _)
[ -e "$file" ] || { echo "HTTP 404: $url" >&2; exit 1; }
cat "$file"
"#;

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

/// Main is green at `a`, was red at `b` and green at `c`; #1 is red by the same test at `b`. Run 7 is that of #1.
fn root(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("stale_base").join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("answers")).expect("mkdir");
    std::fs::create_dir_all(root.join("bin")).expect("mkdir");
    let gh = root.join("bin/gh");
    std::fs::write(&gh, GH).expect("write");
    std::fs::set_permissions(&gh, PermissionsExt::from_mode(0o755)).expect("chmod");
    let (a, b, c) = (sha('a'), sha('b'), sha('c'));
    let red = |ci: u64, test: u64| {
        // Two pages: the job that failed is on the second.
        format!(
            r#"{{"jobs":[{{"id":{ci},"name":"ci","conclusion":"failure"}}]}}{{"jobs":[{{"id":{test},"name":"test","conclusion":"failure"}}]}}"#
        )
    };
    let failed = r#"[{"title":"failed test","message":"fl tests::never"},{"title":null,"message":"exit code 100"}]"#;
    for (path, answer) in [
        ("commits?sha=main&per_page=100", format!(r#"[{{"sha":"{a}"}},{{"sha":"{b}"}},{{"sha":"{c}"}}]"#)),
        (
            "actions/workflows/ci.yml/runs?branch=main&event=push&status=completed&per_page=100",
            format!(
                r#"{{"workflow_runs":[{{"id":1,"head_sha":"{a}","conclusion":"success"}},{{"id":2,"head_sha":"{b}","conclusion":"failure"}},{{"id":3,"head_sha":"{c}","conclusion":"success"}}]}}"#
            ),
        ),
        ("actions/runs/2/jobs?per_page=100", red(20, 21)),
        ("check-runs/21/annotations?per_page=100", failed.to_owned()),
        ("actions/runs/7/jobs?per_page=100", red(70, 71)),
        ("check-runs/70/annotations?per_page=100", format!(r#"[{{"title":"tested base","message":"{b}"}}]"#)),
        ("check-runs/71/annotations?per_page=100", failed.to_owned()),
        ("commits/merge", format!(r#"{{"parents":[{{"sha":"{b}"}},{{"sha":"head"}}]}}"#)),
        ("pulls?state=open&base=main&per_page=100", r#"[{"number":1,"head":{"sha":"head","repo":{"full_name":"o/r"}}}]"#.to_owned()),
        (
            "actions/workflows/ci.yml/runs?event=pull_request&head_sha=head&per_page=20",
            r#"{"workflow_runs":[{"id":7,"status":"completed","conclusion":"failure"}]}"#.to_owned(),
        ),
        ("issues/1/comments?per_page=100", "[]".to_owned()),
    ] {
        let file: String = path.chars().map(|c| if c.is_ascii_alphanumeric() || c == '=' { c } else { '_' }).collect();
        std::fs::write(root.join("answers").join(file), answer).expect("write");
    }
    root
}

/// The exit code, stdout, stderr and what was sent.
fn run(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, String, String) {
    let _ = std::fs::remove_file(root.join("sent"));
    let path = std::env::join_paths([root.join("bin")].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))));
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.arg("stale-base").args(args).current_dir(root).env("PATH", path.expect("PATH")).env("GH_TOKEN", "reads");
    let inherited = ["SHA", "BASE_SHA", "RUN_ID", "WORKFLOW", "BRANCH", "WRITE_TOKEN", "DRY_RUN", "COMMENT_ONLY", "GITHUB_STEP_SUMMARY"];
    for name in inherited.into_iter().chain(["GITHUB_SHA", "GITHUB_RUN_ID", "GITHUB_REPOSITORY"]) {
        command.env_remove(name);
    }
    let out = command.env("REPO", "o/r").envs(envs.iter().copied()).output().expect("run ci-verdict");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (out.status.code(), text(&out.stdout), text(&out.stderr), std::fs::read_to_string(root.join("sent")).unwrap_or_default())
}

#[test]
fn a_run_notes_its_base_and_says_that_main_was_red_there() {
    let root = root("explain");
    let notice = format!("::notice title=tested base::{}\n", sha('b'));
    let line = "- `test` (`fl tests::never`): main was red the same way at the base this run tested, and main is green at `aaaaaaaaa`.";
    let (code, out, err, sent) = run(&root, &["explain"], &[("SHA", "merge"), ("RUN_ID", "7")]);
    assert_eq!((code, sent.as_str()), (Some(0), ""), "{err}");
    assert!(out.starts_with(&notice) && out.contains(line), "{out}");
    // In a workflow, the summary has the text, and the notice stays on stdout.
    let (code, out, _, _) = run(&root, &["explain", "--sha", "merge", "--run", "7"], &[("GITHUB_STEP_SUMMARY", "summary")]);
    assert_eq!((code, out), (Some(0), notice));
    assert!(std::fs::read_to_string(root.join("summary")).expect("a summary").contains(line));
}

#[test]
fn what_explain_cannot_read_is_an_error() {
    let root = root("explain_error");
    for (args, says) in [
        (&["explain", "--run", "7"][..], "missing --sha"),
        (&["explain", "--sha", "merge"], "missing --run"),
        (&["explain", "--sha", "merge", "--run", "x"], "`x` is not a run id"),
        (&["explain", "--sha", "none", "--run", "7"], "gh can't read the parents of none in o/r: HTTP 404"),
        (&["explain", "--sha", "merge", "--run", "8"], "gh can't read the jobs of run 8 in o/r"),
        (&["explain", "--sha", "merge", "--run", "7", "--repo", "o"], "`o` is not OWNER/REPO"),
    ] {
        let (code, _, err, _) = run(&root, args, &[]);
        assert!(code == Some(2) && err.contains(says), "{args:?}: {code:?} {err}");
    }
}

#[test]
fn a_branch_is_updated_with_the_token_for_writes() {
    let root = root("refresh");
    let update = "api\n-X\nPUT\nrepos/o/r/pulls/1/update-branch\n-f\nexpected_head_sha=head\n";
    let said = "update #1: `test` (`fl tests::never`)\n";
    for (envs, token) in [(&[("WRITE_TOKEN", "writes")][..], "writes"), (&[("WRITE_TOKEN", ""), ("RUN_ID", "1")], "reads")] {
        let (code, out, err, sent) = run(&root, &["refresh"], envs);
        assert_eq!((code, out.as_str(), sent), (Some(0), said, format!("token={token}\n{update}")), "{err}");
    }
    for (args, envs) in [(&["refresh", "--dry-run"][..], &[][..]), (&["refresh"], &[("DRY_RUN", "1")])] {
        let (code, out, _, sent) = run(&root, args, envs);
        assert_eq!((code, out, sent.as_str()), (Some(0), format!("would {said}"), ""));
    }
    let (code, out, _, sent) = run(&root, &["refresh"], &[("COMMENT_ONLY", "1"), ("DRY_RUN", "0")]);
    assert_eq!((code, out.as_str()), (Some(0), "comment #1: `test` (`fl tests::never`)\n"));
    let start = format!("token=reads\napi\n-X\nPOST\nrepos/o/r/issues/1/comments\n-f\nbody=<!-- stale-base:{} -->\n", sha('a'));
    assert!(sent.starts_with(&start), "{sent}");
}

#[test]
fn a_write_github_refuses_is_never_a_success() {
    let root = root("refused");
    std::fs::write(root.join("refuse"), "").expect("write");
    let (code, out, err, _) = run(&root, &["refresh"], &[]);
    assert_eq!((code, out.as_str()), (Some(2), "failed #1: gh can't read the answer to the comment on #1 in o/r: HTTP 403\n"));
    assert!(err.contains("#1: gh can't read the answer to the update of #1 in o/r: HTTP 403"), "{err}");
}

#[test]
fn failed_tests_are_named_from_the_report() {
    let root = root("failed_tests");
    std::fs::create_dir_all(root.join("target/nextest/ci")).expect("mkdir");
    std::fs::write(root.join("target/nextest/ci/junit.xml"), JUNIT).expect("write");
    let named = "::error title=failed test::fl tests::never\n::error title=failed test::fl tests::strict\n";
    let (code, out, err, _) = run(&root, &["failed-tests"], &[]);
    assert_eq!((code, out.as_str()), (Some(0), named), "{err}");
    std::fs::write(root.join("green.xml"), "<testsuite><testcase name='a'/></testsuite>").expect("write");
    assert_eq!(run(&root, &["failed-tests", "green.xml"], &[]).1, "no failed tests\n");
    std::fs::write(root.join("cut.xml"), &JUNIT[..JUNIT.len() / 2]).expect("write");
    for file in ["none.xml", "cut.xml"] {
        let (code, out, _, _) = run(&root, &["failed-tests", file], &[]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{file}");
    }
}
