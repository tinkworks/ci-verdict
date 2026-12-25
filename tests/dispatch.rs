//! Runs `ci-verdict dispatch` with a made-up `gh` as the only one on `PATH`, which writes down what it was asked to send.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOSTS: &str = "on:
  repository_dispatch:
    types: [hosts]
jobs:
  test:
    strategy: {matrix: {id: [macos, windows]}}
    steps:
      - uses: actions/checkout@v6
        with: {ref: '${{ github.event.client_payload.ref }}'}
      - if: contains(format(',{0},', github.event.client_payload.jobs || 'all'), format(',{0},', matrix.id)) || github.event.client_payload.jobs == 'all'
        run: make
";
const STRESS: &str = "on:
  repository_dispatch: {types: [stress]}
jobs:
  stress:
    steps: [{uses: actions/checkout@v6, with: {ref: '${{ github.event.client_payload.ref }}'}}]
";

fn git(root: &Path, args: &[&str]) -> String {
    let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"];
    let out = Command::new("git").args(id).args(args).current_dir(root).output().expect("git");
    assert!(out.status.success(), "{args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A repository of one commit with the two workflows, whose `origin` is `o/r`, and a `gh` in `bin`.
fn repo(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("dispatch").join(name);
    let _ = std::fs::remove_dir_all(&root);
    let workflows = root.join(".github/workflows");
    std::fs::create_dir_all(&workflows).expect("mkdir");
    std::fs::create_dir_all(root.join("bin")).expect("mkdir");
    std::fs::write(workflows.join("hosts.yml"), HOSTS).expect("write");
    std::fs::write(workflows.join("stress.yaml"), STRESS).expect("write");
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "one"]);
    git(&root, &["remote", "add", "origin", "git@github.com:o/r.git"]);
    let gh = root.join("bin/gh");
    std::fs::write(&gh, "#!/bin/sh\nprintf '%s\\n' \"$@\" >>sent\n[ ! -e refuse ] || { echo 'HTTP 403' >&2; exit 1; }\n").expect("write");
    std::fs::set_permissions(&gh, PermissionsExt::from_mode(0o755)).expect("chmod");
    root
}

struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
    /// Each argument `gh` got, on a line of its own.
    sent: String,
}

fn run(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Ran {
    let _ = std::fs::remove_file(root.join("sent"));
    let path = std::env::join_paths([root.join("bin")].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))));
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.arg("dispatch").args(args).current_dir(root).env("PATH", path.expect("PATH"));
    command.env_remove("GH_REPO").env_remove("GITHUB_SERVER_URL").envs(envs.iter().copied());
    let out = command.output().expect("run ci-verdict");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let sent = std::fs::read_to_string(root.join("sent")).unwrap_or_default();
    Ran { code: out.status.code(), out: text(&out.stdout), err: text(&out.stderr), sent }
}

fn sent(repo: &str, event: &str, jobs: &str, at: &str) -> String {
    format!(
        "api\n-X\nPOST\nrepos/{repo}/dispatches\n-f\nevent_type={event}\n-f\nclient_payload[jobs]={jobs}\n-f\nclient_payload[ref]={at}\n"
    )
}

#[test]
fn an_event_is_sent_with_its_jobs_and_ref() {
    let root = repo("sent");
    let sha = git(&root, &["rev-parse", "HEAD"]);
    let ran = run(&root, &["hosts", "macos,windows", &sha[..9]], &[]);
    assert_eq!((ran.code, ran.sent), (Some(0), sent("o/r", "hosts", "macos,windows", &sha)), "a short name is sent in full: {}", ran.err);
    let says = format!(
        "dispatched hosts jobs=macos,windows ref={sha} on o/r\nruns: https://github.com/o/r/actions?query=event%3Arepository_dispatch\n"
    );
    assert_eq!(ran.out, says);
    for (args, env, want) in [
        (&["stress", "all"][..], "", sent("o/r", "stress", "all", "main")),
        (&["stress", "all"], "a/b", sent("a/b", "stress", "all", "main")),
        (&["stress", "all", "--repo", "c/d.e"], "a/b", sent("c/d.e", "stress", "all", "main")),
        // A name that no commit here has is the remote's to know.
        (&["stress", "all", "0000000"], "", sent("o/r", "stress", "all", "0000000")),
        (&["stress", "all", "@file"], "", sent("o/r", "stress", "all", "@file")),
    ] {
        let ran = run(&root, args, &[("GH_REPO", env)]);
        assert_eq!((ran.code, ran.sent), (Some(0), want), "{args:?}: {}", ran.err);
    }
}

#[test]
fn the_repository_is_read_from_the_remote() {
    let root = repo("remote");
    for (url, repo) in [
        ("https://github.com/o/r", Some("o/r")),
        ("https://github.com/o/r.git/", Some("o/r")),
        ("https://x:secret@github.com/o/r.github.io.git", Some("o/r.github.io")),
        ("ssh://git@github.com:22/o/r.git", Some("o/r")),
        ("https://x:secret@r", None),
    ] {
        git(&root, &["remote", "set-url", "origin", url]);
        let ran = run(&root, &["stress", "all"], &[]);
        let want = repo.map_or_default(|repo| sent(repo, "stress", "all", "main"));
        assert_eq!((ran.code, ran.sent), (Some(if repo.is_some() { 0 } else { 2 }), want), "{url}: {}", ran.err);
        assert!(!format!("{}{}", ran.out, ran.err).contains("secret"), "{url}: {}", ran.err);
    }
}

#[test]
fn what_no_workflow_would_run_is_not_sent() {
    let root = repo("refused");
    for (args, says) in [
        (&["hosts", "linux"][..], "hosts can't be asked for linux: use macos,windows or all"),
        (&["stress", "stress"], "stress runs whole: jobs must be all"),
        (&["host", "all"], "no workflow takes the event host: use hosts, stress"),
        (&["stress", "all", ""], "the ref is empty"),
        (&["stress", "all", "--repo", "https://github.com/o/r"], "is not OWNER/REPO"),
        (&["stress", "all", "--dir", "bin"], "bin: no workflows (.yml or .yaml) in it"),
        (&["hosts"], "required"),
    ] {
        let ran = run(&root, args, &[]);
        assert_eq!((ran.code, ran.sent.as_str(), ran.out.as_str()), (Some(2), "", ""), "{args:?}");
        assert!(ran.err.contains(says), "{args:?}: {}", ran.err);
    }
}

#[test]
fn a_doubt_is_said_when_the_event_is_sent() {
    let root = repo("doubt");
    let ci = STRESS.replace("stress", "ci").replace("steps:", "if: github.event.client_payload.jobs == 'lint'\n    steps:");
    std::fs::write(root.join(".github/workflows/ci.yml"), ci).expect("write");
    for (jobs, says) in [("all", "can't tell whether ci runs every job for all: "), ("test", "can't tell whether ci has test: ")] {
        let ran = run(&root, &["ci", jobs], &[]);
        assert_eq!((ran.code, ran.sent), (Some(0), sent("o/r", "ci", jobs, "main")), "{}", ran.err);
        assert!(ran.err.starts_with(&format!("ci-verdict dispatch: {says}ci.yml job ci ")), "{}", ran.err);
    }
}

#[test]
fn an_event_github_refuses_is_an_error() {
    let root = repo("github_refuses");
    std::fs::write(root.join("refuse"), "").expect("write");
    let ran = run(&root, &["stress", "all"], &[]);
    assert_eq!((ran.code, ran.out.as_str()), (Some(2), ""));
    assert_eq!(ran.err, "ci-verdict: gh can't read the answer to the event stress sent to o/r: HTTP 403\n");
}

#[test]
fn the_list_is_read_from_the_workflows_and_sends_nothing() {
    let root = repo("list");
    let ran = run(&root, &["--list"], &[]);
    assert_eq!((ran.code, ran.out.as_str(), ran.sent.as_str()), (Some(0), "hosts macos,windows,all\nstress all\n", ""), "{}", ran.err);
}
