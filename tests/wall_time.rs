//! Runs `ci-verdict wall-time` on saved answers, and with a made-up `gh` as the first one on `PATH`.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Run 7 waits 60 s for `ci`; run 8 has none.
const JOBS: &str = r#"{"jobs":[{"name":"a","conclusion":"success","created_at":"2026-12-01T10:00:00Z","started_at":"2026-12-01T10:00:10Z","completed_at":"2026-12-01T10:00:50Z"}]}
{"jobs":[{"name":"ci","conclusion":"success","created_at":"2026-12-01T10:00:50Z","started_at":"2026-12-01T10:00:55Z","completed_at":"2026-12-01T10:01:00Z"}]}"#;
const RUNS: &str = r#"{"workflow_runs":[{"id":7,"created_at":"2026-12-01T10:00:00Z"},{"id":8}]}"#;

/// Writes down each URL. A full page of a hundred runs has a second one.
const GH: &str = r#"#!/bin/sh
for url in "$@"; do :; done
printf '%s\n' "$url" >>asked
case "$url" in
*/pulls/5) echo '{"number":5,"head":{"sha":"abc"}}' ;;
*per_page=100\&page=1) echo '['; i=1; while [ $i -lt 100 ]; do echo '{"id":7},'; i=$((i + 1)); done; echo '{"id":7}]' ;;
*/runs\?*) cat runs.json ;;
*/runs/*/jobs*) id=${url#*/runs/}; cat "jobs-${id%%/*}.json" ;;
*) echo 'HTTP 404' >&2; exit 1 ;;
esac
"#;

fn root(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("wall_time").join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("bin")).expect("mkdir");
    let none = r#"[{"name":"a","created_at":"2026-12-01T10:00:00Z"}]"#;
    for (file, text) in [("runs.json", RUNS), ("jobs-7.json", JOBS), ("jobs-8.json", none), ("bin/gh", GH)] {
        std::fs::write(root.join(file), text).expect("write");
    }
    std::fs::set_permissions(root.join("bin/gh"), PermissionsExt::from_mode(0o755)).expect("chmod");
    root
}

/// The exit code, stdout, stderr and the URLs asked for, sorted.
fn run(root: &Path, args: &[&str]) -> (Option<i32>, String, String, Vec<String>) {
    let _ = std::fs::remove_file(root.join("asked"));
    let path = std::env::join_paths([root.join("bin")].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))));
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.arg("wall-time").args(args).current_dir(root).env("PATH", path.expect("PATH")).env("GH_REPO", "o/r");
    let out = command.output().expect("run ci-verdict");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let mut asked: Vec<String> =
        std::fs::read_to_string(root.join("asked")).unwrap_or_default().lines().map(|url| url.replace("repos/o/r/", "")).collect();
    asked.sort();
    (out.status.code(), text(&out.stdout), text(&out.stderr), asked)
}

#[test]
fn saved_answers_are_reported_without_asking_github() {
    let root = root("saved");
    let (code, out, err, asked) = run(&root, &["--from", "."]);
    assert_eq!((code, asked), (Some(0), Vec::new()), "{err}");
    assert!(out.contains("7               1m00s      1m00s  a                    a\n") && out.contains("over 1 runs"), "{out}");
    assert_eq!(err, "ci-verdict wall-time: run 8 is left out: it has no finished job ci\n");
    let json: serde_json::Value = serde_json::from_str(&run(&root, &["--from", ".", "--json"]).1).expect("JSON");
    assert_eq!((&json["runs"][0]["wall"], &json["summary"]["runs"]), (&60.into(), &1.into()));
}

#[test]
fn the_runs_are_asked_for_by_number_day_or_pull_request() {
    let root = root("live");
    let runs = "actions/workflows/ci.yml/runs?event=pull_request&status=success";
    let jobs = |id: u64| format!("actions/runs/{id}/jobs?filter=latest&per_page=100");
    let newest = format!("{runs}&per_page=20&page=1");
    let of_pull = format!("{runs}&head_sha=abc&per_page=100&page=2");
    for (args, asked) in [(&[][..], newest), (&["5"], of_pull)] {
        let (code, _, err, got) = run(&root, args);
        assert_eq!(code, Some(0), "{err}");
        assert!(got.contains(&asked) && got.contains(&jobs(7)) && got.contains(&jobs(8)), "{got:?}");
    }
    // More than a page: the second one is asked for too, and only as many as asked for count.
    let (code, out, err, got) = run(&root, &["--runs", "101"]);
    assert!(code == Some(0) && out.contains("over 101 runs"), "{out}{err}");
    assert!(got.contains(&format!("{runs}&per_page=100&page=2")), "{got:?}");
    let (code, _, err, got) = run(&root, &["--since", "2026-12-01"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(got.contains(&format!("{runs}&created=%3E%3D2026-12-01&per_page=100&page=2")), "{got:?}");
}

#[test]
fn no_report_is_an_error() {
    let root = root("none");
    for (args, says) in [
        (&["--from", ".", "--job", "done"][..], "no run with a finished job done"),
        (&["--from", "bin"], "runs.json"),
        (&["--since", "yesterday"], "--since yesterday: not a day like 2026-12-01"),
        (&["--runs", "0"], "0 is not in 1..=1000"),
        (&["--repo", "o"], "`o` is not OWNER/REPO"),
        (&["--from", ".", "5"], "cannot be used with"),
    ] {
        let (code, out, err, _) = run(&root, args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}: {err}");
        assert!(err.contains(says), "{args:?}: {err}");
    }
    std::fs::write(root.join("jobs-7.json"), "{\"message\":\"Not Found\"}").expect("write");
    let (code, _, err, _) = run(&root, &[]);
    assert!(code == Some(2) && err.contains("the jobs of run 7 in o/r"), "{err}");
}
