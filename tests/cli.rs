//! Runs the built binary on a throwaway git repository.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(root: &Path, args: &[&str]) {
    let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"];
    assert!(Command::new("git").args(id).args(args).current_dir(root).status().expect("git").success(), "{args:?}");
}

fn ci_verdict(root: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(args)
        .current_dir(root)
        .env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_EVENT_NAME")
        .env_remove("GITHUB_EVENT_PATH")
        .output()
        .expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Two commits: the second moves `a.rs` into `docs/`.
fn repo(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("docs")).expect("mkdir");
    git(&root, &["init", "-q"]);
    let config = "nothing = ['docs/**']\n[check.rust]\npaths = ['*.rs']\n[check.deny]\npaths = ['Cargo.lock']\n";
    std::fs::write(root.join("ci-verdict.toml"), config).expect("write");
    std::fs::write(root.join("a.rs"), "fn a() {}\n").expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "one"]);
    git(&root, &["mv", "a.rs", "docs/a.rs"]);
    git(&root, &["commit", "-qm", "two"]);
    root
}

#[test]
fn a_plan_is_judged_against_what_ran() {
    let root = repo("round_trip");
    let (code, plan) = ci_verdict(&root, &["plan", "--base", "HEAD^"]);
    let want = r#"{"checks":{"deny":{"run":false,"why":"no changed file needs it"},"rust":{"run":true,"why":"a.rs changed"}}}"#;
    assert_eq!((code, plan.trim()), (Some(0), want), "moving a file away counts as changing it");
    std::fs::write(root.join("plan.json"), plan).expect("write");
    for (rust, code) in [("success", 0), ("skipped", 1)] {
        let needs = format!(r#"{{"rust":{{"result":"{rust}"}},"deny":{{"result":"skipped"}}}}"#);
        std::fs::write(root.join("needs.json"), needs).expect("write");
        let (got, summary) = ci_verdict(&root, &["result", "--plan", "plan.json", "--needs", "needs.json"]);
        assert_eq!(got, Some(code), "{summary}");
    }
}

/// #100's rows, for `result`: none of them is green, with a planned check or with one that isn't asked for.
#[test]
fn result_is_never_green_for_a_missing_or_unknown_result() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("result_unknown");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    for (run, plan) in [(true, "run.json"), (false, "not_run.json")] {
        std::fs::write(root.join(plan), format!(r#"{{"checks":{{"rust":{{"run":{run},"why":"x"}}}}}}"#)).expect("write");
        for (needs, code) in [
            (r"{}", 1),
            (r#"{"rust":{}}"#, 2),
            (r#"{"rust":{"result":""}}"#, 1),
            (r#"{"rust":{"result":"timed_out"}}"#, 1),
            (r#"{"rust":{"Result":"failure"}}"#, 2),
        ] {
            std::fs::write(root.join("needs.json"), needs).expect("write");
            let (got, summary) = ci_verdict(&root, &["result", "--plan", plan, "--needs", "needs.json"]);
            assert_eq!(got, Some(code), "{plan} {needs}: {summary}");
        }
    }
}

#[test]
fn what_cannot_be_decided_is_neither_green_nor_red() {
    let root = repo("errors");
    assert_eq!(ci_verdict(&root, &["plan", "--base", "no-such-commit"]), (Some(2), String::new()));
    assert_eq!(ci_verdict(&root, &["plan", "--base", "HEAD^", "--config", "no.toml"]).0, Some(2));
    assert_eq!(ci_verdict(&root, &["result", "--plan", "no.json", "--needs", "no.json"]).0, Some(2));
}

/// A commit on `root` with these files written, or removed where there is no text.
fn commit(root: &Path, files: &[(&str, Option<&str>)]) {
    for (path, text) in files {
        let path = root.join(path);
        match text {
            Some(text) => {
                std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
                std::fs::write(path, text).expect("write");
            }
            None => std::fs::remove_file(path).expect("remove"),
        }
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "next"]);
}

#[test]
fn a_strict_config_refuses_a_file_without_a_rule() {
    let root = repo("strict");
    let loose = std::fs::read_to_string(root.join("ci-verdict.toml")).expect("read");
    let strict = format!("strict = true\nfull = ['ci/**']\n{loose}");
    let plan = |args: &[&str]| ci_verdict_err(&root, &[&["plan", "--base", "HEAD^"], args].concat());

    // Turning it on checks every file, not only the changed ones. The config needs no rule of its own.
    commit(&root, &[("old.bin", Some("x"))]);
    commit(&root, &[("ci-verdict.toml", Some(&strict))]);
    let (code, out, err) = plan(&[]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("1 file has no rule") && err.ends_with(":\n- old.bin\n"), "{err}");

    // A file that is gone needs no rule, and still runs everything.
    commit(&root, &[("old.bin", None)]);
    let (code, out, err) = plan(&[]);
    assert!(code == Some(0) && out.matches("\"run\":true").count() == 2 && out.contains("old.bin"), "{out}{err}");

    // With a rule for every file the plan is the usual one, and can still skip.
    commit(&root, &[("b.rs", Some("x"))]);
    let (code, out, _) = plan(&[]);
    assert!(code == Some(0) && out.contains("\"run\":false") && out.contains("b.rs changed"), "{out}");

    // Neither `--check` nor a path that needs every check hides a new file.
    commit(&root, &[("ci/x", Some("x")), ("new/::error::a", Some("x")), ("new/b", Some("x"))]);
    for args in [&[][..], &["--check", "rust"]] {
        let (code, out, err) = plan(args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
        assert!(err.contains("2 files have no rule") && err.ends_with(":\n- new/::error::a\n- new/b\n"), "{err}");
    }

    // A changed file counts as much as a new one, its name can't start a line of its own, and the list has an end.
    let many: Vec<String> = (0..101).map(|i| format!("z/{i}")).collect();
    let mut files: Vec<(&str, Option<&str>)> = many.iter().map(|p| (p.as_str(), Some("x"))).collect();
    files.extend([("new/b", Some("y")), ("new/c\n::error::d", Some("x"))]);
    commit(&root, &files);
    let (code, _, err) = plan(&[]);
    assert!(code == Some(2) && err.contains("103 files have") && err.contains("\n- new/b\n- new/c\\n::error::d\n- z/0\n"), "{err}");
    assert!(err.lines().count() == 102 && err.ends_with("\nand 3 more\n"), "{err}");

    // Without `strict` the same change runs everything.
    std::fs::write(root.join("loose.toml"), loose).expect("write");
    let (code, out, _) = plan(&["--config", "loose.toml"]);
    assert!(code == Some(0) && !out.contains("\"run\":false"), "{out}");
}

#[test]
fn a_strict_config_cannot_drop_the_rule_of_an_unchanged_file() {
    let root = repo("strict_narrowed");
    let config = |nothing: &str| format!("strict = true\nnothing = [{nothing}]\n[check.rust]\npaths = ['*.rs']\n");
    commit(&root, &[("ci-verdict.toml", Some(&config("'docs/**'")))]);
    assert_eq!(ci_verdict(&root, &["plan", "--base", "HEAD^"]).0, Some(0));
    commit(&root, &[("ci-verdict.toml", Some(&config("")))]);
    // Also from a subdirectory, where git may name paths from there.
    let (code, _, err) = ci_verdict_err(&root.join("docs"), &["plan", "--base", "HEAD^", "--config", "../ci-verdict.toml"]);
    assert!(code == Some(2) && err.ends_with("\n- docs/a.rs\n"), "{err}");
    // It's the files of `--head` that count, not those checked out.
    commit(&root, &[("docs/a.rs", None)]);
    assert_eq!(ci_verdict(&root, &["plan", "--base", "HEAD~2"]).0, Some(0));
    let (code, _, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD~2", "--head", "HEAD^"]);
    assert!(code == Some(2) && err.ends_with("\n- docs/a.rs\n"), "{err}");
}

/// `plan --paths -` with this on stdin.
fn plan_paths(root: &Path, stdin: &str, args: &[&str], output: Option<&Path>) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(["plan", "--paths", "-"]).args(args).current_dir(root).env_remove("GITHUB_OUTPUT");
    if let Some(file) = output {
        command.env("GITHUB_OUTPUT", file);
    }
    let pipe = std::process::Stdio::piped;
    let mut child = command.stdin(pipe()).stdout(pipe()).stderr(pipe()).spawn().expect("run ci-verdict");
    // It may refuse its arguments without reading this.
    let _ = std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stdin.as_bytes());
    let out = child.wait_with_output().expect("wait");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn a_list_of_paths_is_judged_like_a_diff() {
    let root = repo("paths");
    for folder in ["nested", "docs/nested", "docs/new"] {
        std::fs::create_dir_all(root.join(folder)).expect("mkdir");
    }
    git(&root.join("docs/nested"), &["init", "-q"]);
    // How a linked worktree has it.
    std::fs::write(root.join("nested/.git"), "gitdir: elsewhere\n").expect("write");
    for (stdin, rust, deny) in [
        ("docs/a.rs\n", false, false),
        ("docs/a.rs\na.rs\n", true, false),
        ("docs/a.rs\r\na.rs", true, false),
        ("docs/é.rs\0a.rs\0", true, false),
        ("docs/\"a\\.rs\0\"a\".rs\0", true, false),
        // A repository inside this one, as `git ls-files --others` names it.
        ("docs/nested/\n", false, false),
        ("docs/a.rs\nnested/\n", true, true),
        ("docs/a.rs\0", false, false),
        // In doubt, everything.
        ("", true, true),
        ("\n\n", true, true),
        ("docs/a.rs\nnew\n", true, true),
        ("docs/a.rs\nci-verdict.toml\n", true, true),
    ] {
        let (code, out, err) = plan_paths(&root, stdin, &["--check", "rust", "--check", "deny"], None);
        assert_eq!((code, out), (Some(0), format!("rust={rust}\ndeny={deny}\n")), "{stdin:?} {err}");
        assert!(err.lines().count() == 2 && err.starts_with("ci-verdict: rust: ") && err.contains("\nci-verdict: deny: "), "{err}");
    }
    // A list that may not say what git calls the files could hide one of them.
    for odd in [
        // Made by two commands, only one with `-z`.
        "docs/a\0docs/b\na.rs\n",
        "docs/b\na.rs\ndocs/a\0",
        // Cut off.
        "docs/a.rs\0docs/b",
        "docs/a\ra.rs\r",
        "\"docs/\\303\\251.rs\"\n",
        "./ci-verdict.toml\n",
        "docs/../ci-verdict.toml\n",
        "/ci-verdict.toml\n",
        "docs//a.rs\0",
        // A folder, as `git status` names a new one. What is in it?
        "docs/new/\n",
        "docs/new/\0",
        "docs/gone/\n",
        "/\n",
        "docs\\a.rs\n",
        "\u{feff}docs/a.rs\n",
    ] {
        let (code, out, err) = plan_paths(&root, odd, &[], None);
        assert!(code == Some(2) && out.is_empty() && err.starts_with("ci-verdict: --paths: "), "{odd:?} {out}{err}");
    }
    std::fs::write(root.join("docs/list"), b"docs/\xff.rs\n").expect("write");
    assert_eq!(ci_verdict(&root, &["plan", "--paths", "docs/list"]), (Some(2), String::new()));
    #[cfg(unix)]
    {
        // Stdin that can't be read isn't an empty list.
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
        command.args(["plan", "--paths", "-"]).current_dir(&root).stdin(std::fs::File::open(&root).expect("open"));
        assert_eq!(command.output().expect("run ci-verdict").status.code(), Some(2));
    }
    // From a file, with the config's change seen from a subdirectory too.
    std::fs::write(root.join("docs/list"), "ci-verdict.toml\n").expect("write");
    let (code, out) = ci_verdict(&root.join("docs"), &["plan", "--paths", "list", "--config", "../ci-verdict.toml"]);
    assert!(code == Some(0) && out.matches("\"run\":true").count() == 2, "{out}");
    for bad in [&["--paths", "no-such-file"][..], &["--paths", "docs/list", "--base", "HEAD^"], &["--paths", "docs/list", "--all"], &[]] {
        assert_eq!(ci_verdict(&root, &[&["plan"], bad].concat()), (Some(2), String::new()), "{bad:?}");
    }
}

#[test]
fn each_path_gets_the_plan_it_would_get_alone() {
    let root = repo("each");
    let paths = ["a.rs", "docs/a.rs", "Cargo.lock", "new \"x\"", "ci-verdict.toml", "a.rs"];
    let (code, out, err) = plan_paths(&root, &(paths.join("\0") + "\0"), &["--each"], None);
    assert_eq!((code, err.as_str(), out.lines().count()), (Some(0), "", paths.len()), "{out}");
    for (path, line) in paths.iter().zip(out.lines()) {
        let (_, alone, _) = plan_paths(&root, &format!("{path}\0"), &[], None);
        let path = path.replace('"', "\\\"");
        assert_eq!(line, format!("{{\"path\":\"{path}\",{}", alone.trim_start_matches('{').trim_end()));
    }
    assert!(out.lines().nth(1).is_some_and(|l| !l.contains("true")) && out.lines().nth(4).is_some_and(|l| !l.contains("false")), "{out}");
    // Nothing to answer isn't an answer.
    assert_eq!(plan_paths(&root, "", &["--each"], None).0, Some(2));
    assert_eq!(plan_paths(&root, "a.rs", &["--each", "--check", "rust"], None).0, Some(2));
    assert_eq!(ci_verdict(&root, &["plan", "--all", "--each"]), (Some(2), String::new()));
    assert_eq!(ci_verdict(&root, &["plan", "--base", "HEAD", "--each"]), (Some(2), String::new()));
    // The same for a diff.
    let both = plan_paths(&root, "a.rs\ndocs/a.rs\n", &["--each"], None).1;
    assert_eq!(ci_verdict(&root, &["plan", "--base", "HEAD^", "--each"]), (Some(0), both));
}

#[test]
fn several_checks_are_all_answered_or_none() {
    let root = repo("several");
    let file = root.join("output");
    std::fs::write(&file, "open").expect("write");
    assert_eq!(plan_paths(&root, "a.rs\n", &["--check", "rust", "--check", "dney"], Some(&file)).0, Some(2));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "open");
    let (_, out, _) = plan_paths(&root, "a.rs\n", &["--check", "rust", "--check", "deny"], Some(&file));
    assert_eq!(out, "rust=true\ndeny=false\n");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), format!("open\n{out}"));
}

#[test]
fn a_strict_config_judges_a_list_of_paths_too() {
    let root = repo("strict_paths");
    std::fs::write(root.join("ci-verdict.toml"), "strict = true\n[check.rust]\npaths = ['*.rs']\n").expect("write");
    std::fs::write(root.join("new"), "x").expect("write");
    let last = |stdin: &str| {
        let (code, _, err) = plan_paths(&root, stdin, &[], None);
        (code, err.lines().skip(1).map(str::to_owned).collect::<Vec<_>>())
    };
    assert_eq!(last("a.rs\n"), (Some(0), vec![]));
    assert_eq!(last("a.rs\nnew\n"), (Some(2), vec!["- new".into()]), "git doesn't know this file yet");
    let (code, out, err) = plan_paths(&root, "a.rs\nnew\n", &["--each"], None);
    assert!(code == Some(2) && out.is_empty() && err.ends_with("- new\n"), "{out}{err}");
    assert_eq!(last("gone\n"), (Some(0), vec![]));
    assert_eq!(last("ci-verdict.toml\n"), (Some(2), vec!["- docs/a.rs".into()]), "a file that didn't change");
    assert_eq!(last("ci-verdict.toml\nnew\n"), (Some(2), vec!["- docs/a.rs".into(), "- new".into()]));
    std::fs::remove_file(root.join("docs/a.rs")).expect("remove");
    assert_eq!(last("ci-verdict.toml\n"), (Some(0), vec![]));
}

#[test]
fn a_strict_config_asks_git_which_files_are_there() {
    let root = repo("strict_there");
    std::fs::create_dir_all(root.join("src/old")).expect("mkdir");
    std::fs::write(root.join("src/old/x.rs"), "x").expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "three"]);
    let config = "strict = true\n[check.rust]\npaths = ['src/old', '*.rs']\n";
    let at = |dir: &str, stdin: &str, literal: bool| {
        std::fs::write(root.join("ci-verdict.toml"), config).expect("write");
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
        std::fs::write(root.join("list.rs"), stdin).expect("write");
        command.args(["plan", "--paths"]).arg(root.join("list.rs")).arg("--config").arg(root.join("ci-verdict.toml"));
        command.current_dir(root.join(dir)).env_remove("GITHUB_OUTPUT");
        if literal {
            command.env("GIT_LITERAL_PATHSPECS", "1");
        }
        let out = command.output().expect("run ci-verdict");
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), err.lines().skip(1).map(str::to_owned).collect::<Vec<_>>())
    };
    let all = (Some(2), vec!["- docs/a.rs".to_owned(), "- src/old/x.rs".to_owned()]);
    // From anywhere, and as a hook of `git --literal-pathspecs commit` sees it.
    for dir in ["", "docs"] {
        assert_eq!(at(dir, "ci-verdict.toml\n", false), all, "{dir:?}");
        assert_eq!(at(dir, "ci-verdict.toml\n", true), all, "{dir:?}");
        assert_eq!(at(dir, "src/old/x.rs\ngone/y\n", false), (Some(2), vec!["- src/old/x.rs".to_owned()]), "{dir:?}");
    }
    // A name that can't be looked up is no proof that the file is gone.
    let long = "x".repeat(300);
    assert_eq!(at("", &format!("{long}\n"), false), (Some(2), vec![format!("- {long}")]));
    // Without a work tree there is nothing to ask.
    let bare = root.join("bare.git");
    git(&root, &["clone", "-q", "--bare", ".", "bare.git"]);
    let (list, config) = (root.join("list.rs"), root.join("ci-verdict.toml"));
    let args = ["plan", "--paths", list.to_str().expect("path"), "--config", config.to_str().expect("path")];
    assert_eq!(ci_verdict(&bare, &args), (Some(2), String::new()));
    // Not checked out isn't deleted.
    git(&root, &["sparse-checkout", "set", "--no-cone", "/src/"]);
    assert!(!root.join("docs/a.rs").exists());
    assert_eq!(at("src", "ci-verdict.toml\n", false), all);
    assert_eq!(at("src", "docs/a.rs\n", false), (Some(2), vec!["- docs/a.rs".to_owned()]));
    // A directory that became a file took its files with it. A link to nowhere is there.
    std::fs::remove_dir_all(root.join("src/old")).expect("remove");
    std::fs::write(root.join("src/old"), "x").expect("write");
    assert_eq!(at("src", "src/old/x.rs\nsrc/old\n", false), (Some(0), vec![]));
    assert_eq!(at("src", "src/old/new\n", false), (Some(0), vec![]));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("nowhere", root.join("src/link")).expect("link");
        assert_eq!(at("src", "src/link\n", false), (Some(2), vec!["- src/link".to_owned()]));
    }
}

#[test]
fn a_subdirectory_sees_every_change_whatever_git_is_set_to_show() {
    let root = repo("relative");
    commit(&root, &[("docs/b", Some("x")), ("b.rs", Some("x"))]);
    git(&root, &["config", "diff.relative", "true"]);
    let (code, out) = ci_verdict(&root.join("docs"), &["plan", "--base", "HEAD^", "--config", "../ci-verdict.toml", "--check", "rust"]);
    assert_eq!((code, out.as_str()), (Some(0), "rust=true\n"));
    let (_, out) = ci_verdict(&root.join("docs"), &["plan", "--base", "HEAD^", "--config", "../ci-verdict.toml"]);
    assert!(out.contains("b.rs changed"), "{out}");
}

/// Five commits, `c1` to `c5`, each adding a file. Returns their full ids, oldest first.
fn history(name: &str) -> (PathBuf, Vec<String>) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q"]);
    let mut ids = Vec::new();
    for i in 1..=5 {
        std::fs::write(root.join(format!("f{i}")), "x\n").expect("write");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", &format!("c{i}")]);
        let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().expect("git");
        ids.push(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    }
    (root, ids)
}

/// Like `ci_verdict`, with what it printed on stderr.
fn ci_verdict_err(root: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(args)
        .current_dir(root)
        .env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_EVENT_NAME")
        .env_remove("GITHUB_EVENT_PATH")
        .output()
        .expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// A real log: nextest's `ci` profile on a crate with failing, aborting and timing out tests.
const RED_LOG: &str = include_str!("fixtures/nextest-fail.api.txt");

#[test]
fn main_names_the_merges_and_the_command_that_reruns_each_failed_test() {
    let (root, ids) = history("main_round_trip");
    std::fs::write(root.join("rust.log"), RED_LOG).expect("write");
    // c2, c3, c4 and c5 are in the range; the middle one of four is c3.
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    for (i, id) in ids.iter().enumerate().skip(1) {
        assert!(out.contains(&format!("`{}` `c{}`", &id[..7], i + 1)), "{out}");
    }
    assert!(!out.contains(&format!("`{}`", &ids[0][..7])), "the base is not in the range: {out}");
    let sha = &ids[2];
    for name in ["aborts", "fails_plain", "flaky", "fails_second", "m::nested_fail", "slow"] {
        let want = format!("gh workflow run ci.yml -f job=rust -f ref={sha} -f test='binary_id(=fx::cli) & test(={name})'");
        assert!(out.contains(&want), "{want}\n{out}");
    }
    let (base, head) = (&ids[0], &ids[4]);
    assert!(out.contains(&format!("`--base {base} --head {sha}`")) && out.contains(&format!("`--base {sha} --head {head}`")), "{out}");
    // A narrower range, and another workflow.
    let (code, out, _) =
        ci_verdict_err(&root, &["main", "--base", &ids[3], "--head", &ids[4], "--workflow", "other.yml", "--log", "rust=rust.log"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("only merge") && out.contains(&format!("gh workflow run other.yml -f job=rust -f ref={}", ids[4])), "{out}");
}

#[test]
fn main_says_how_old_main_was_when_each_pull_request_passed() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("main_prs");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q"]);
    let ids: Vec<String> = (1..=5)
        .map(|hour| {
            let date = format!("2026-01-01T0{hour}:00:00Z");
            let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"];
            let made = Command::new("git")
                .args(id)
                .args(["commit", "-q", "--allow-empty", "-m", &format!("c{hour}")])
                .env("GIT_COMMITTER_DATE", &date)
                .current_dir(&root)
                .status();
            assert!(made.expect("git").success());
            let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().expect("git");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        })
        .collect();
    let pr = |number: usize, checks: &str| {
        format!(r#"{{"number":{number},"mergeCommit":{{"oid":"{}"}},"statusCheckRollup":[{checks}]}}"#, ids[number - 1])
    };
    let rust = |conclusion: &str, time: &str| format!(r#"{{"name":"rust","conclusion":"{conclusion}","startedAt":"2026-01-01T{time}Z"}}"#);
    let json = [pr(5, &rust("SUCCESS", "02:30:00")), pr(4, &rust("SUCCESS", "03:30:00")), pr(3, &rust("SKIPPED", "02:30:00")), pr(1, "")];
    std::fs::write(root.join("prs.json"), format!("[{}]", json.join(","))).expect("write");
    std::fs::write(root.join("rust.log"), RED_LOG).expect("write");
    let main = |base: &str, prs: &str| ci_verdict_err(&root, &["main", "--base", base, "--log", "rust=rust.log", "--prs", prs]);

    let (code, out, err) = main(&ids[0], "prs.json");
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    let s = |i: usize| &ids[i - 1][..7];
    let want = format!(
        "- `{}` `c5`\n  - on pull request 5, `rust` passed on a main at least 2 merges older, without `{}`, `{}`\n\
         - `{}` `c4`\n  - on pull request 4, `rust` passed on the main just before this merge, or an older one\n\
         - `{}` `c3`\n  - on pull request 3, `rust` didn't pass (skipped)\n\
         - `{}` `c2`\n  - not the merge of a pull request in the list\n",
        s(5),
        s(4),
        s(3),
        s(4),
        s(3),
        s(2)
    );
    assert!(out.contains(&want), "{out}\nwant {want}");
    // One merge.
    let (_, out, _) = main(&ids[3], "prs.json");
    assert!(out.contains("only merge") && out.contains("\n- on pull request 5, `rust` passed on a main"), "{out}");

    // Nothing to say is an error, not a quiet report.
    std::fs::write(root.join("other.json"), format!("[{}]", pr(1, ""))).expect("write");
    std::fs::write(root.join("bad.json"), format!("[{}]", pr(5, &rust("SUCCESS", "x")))).expect("write");
    std::fs::write(root.join("name.json"), format!("[{}]", pr(5, &rust("SUCCESS", "02:30:00").replace("rust", "Rust tests"))))
        .expect("write");
    for file in ["name.json", "other.json", "bad.json", "gone.json", "rust.log"] {
        let (code, out, err) = main(&ids[0], file);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{file}: {err}");
    }
}

#[test]
fn main_names_the_merge_that_added_the_failed_test() {
    let (root, ids) = history("main_new_test");
    // Its full name is `m::nested_fail`.
    let name = "nested_fail";
    let test = format!("#[test]\nfn {name}() {{}}\n");
    let commit = |file: &str, text: &str, subject: &str| {
        std::fs::write(root.join(file), text).expect("write");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", subject]);
        let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().expect("git");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let (c6, c7) = (commit("a.rs", &test, "c6"), commit("a.rs", &format!("// moved\n{test}"), "c7"));
    let pr = |sha: &str, hour: u8| {
        let check = format!(r#"{{"name":"rust","conclusion":"SUCCESS","startedAt":"20{hour}-01-01T00:00:00Z"}}"#);
        format!(r#"{{"number":1,"mergeCommit":{{"oid":"{sha}"}},"statusCheckRollup":[{check}]}}"#)
    };
    // The run of c7's pull request started before c6 landed, that of c6's after c5.
    std::fs::write(root.join("prs.json"), format!("[{},{},{}]", pr(&c7, 20), pr(&c6, 99), pr(&ids[4], 99))).expect("write");
    std::fs::write(root.join("rust.log"), RED_LOG).expect("write");
    // A patch must read the same whatever git is set to show.
    for (key, value) in [("color.ui", "always"), ("diff.orderFile", "gone"), ("diff.external", "false"), ("log.diffMerges", "off")] {
        git(&root, &["config", key, value]);
    }
    let s = |sha: &str| sha[..7].to_owned();
    let (_, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[3], "--log", "rust=rust.log"]);
    assert!(
        out.contains(&format!("- `{}` `c6`\n  - adds `fn {name}`, the name of a failed test\n- `{}` `c5`\n", s(&c6), s(&ids[4]))),
        "{out}{err}"
    );
    assert!(out.contains(&format!("- `{}` `c7`\n- `{}`", s(&c7), s(&c6))), "a test that only moved isn't new: {out}");

    let (_, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[3], "--log", "rust=rust.log", "--prs", "prs.json"]);
    let before = format!(", before `{}` added `fn {name}`\n", s(&c6));
    let notes: Vec<bool> = out.split_inclusive('\n').filter(|l| l.contains("on pull request")).map(|l| l.ends_with(&before)).collect();
    assert_eq!(notes, [true, false, true], "its run was older, it adds the test itself, it came earlier: {out}{err}");

    // Without the patches there is still a report.
    let out = Command::new("git").args(["rev-parse", "HEAD:a.rs"]).current_dir(&root).output().expect("git");
    let blob = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let blob = root.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
    std::fs::rename(&blob, root.join("blob")).expect("a loose object");
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[3], "--log", "rust=rust.log"]);
    assert!(code == Some(0) && out.contains("gh workflow run") && !out.contains("adds `fn"), "{out}");
    assert!(err.contains("can't tell which merge added a failed test"), "{err}");
    std::fs::rename(root.join("blob"), &blob).expect("put it back");

    // It was there at the base, so it isn't new.
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &c6, "--log", "rust=rust.log"]);
    assert!(out.contains("c7") && !out.contains("adds `fn"), "{out}");
}

/// A real `cargo check` log of two merges that each build alone and not together: one adds `Circle` and `Arc` to an enum, the
/// other adds a `match` on it that doesn't have them.
const PAIR_LOG: &str = include_str!("fixtures/rustc-pair.plain.txt");
/// A real log with errors in two crates, in a macro and in generated code.
const ERRORS_LOG: &str = include_str!("fixtures/rustc-errors.plain.txt");

/// The history of `PAIR_LOG`: `base`, `add shapes` (A), `notes`, `area` (B) and `more notes`, oldest first, as full ids.
fn pair_history(name: &str) -> (PathBuf, Vec<String>) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("shapes/src")).expect("mkdir");
    std::fs::create_dir_all(root.join("app/src")).expect("mkdir");
    git(&root, &["init", "-q"]);
    let steps: [(&str, &[(&str, &str)]); 5] = [
        ("base", &[("shapes/src/lib.rs", "pub enum Shape {\n    Square(f64),\n}\n"), ("app/src/lib.rs", "pub fn nothing() {}\n")]),
        ("add shapes", &[("shapes/src/lib.rs", "pub enum Shape {\n    Square(f64),\n    Circle(f64),\n    Arc(f64),\n}\n")]),
        ("notes", &[("NOTES", "notes\n")]),
        (
            "area",
            &[(
                "app/src/lib.rs",
                "use shapes::Shape;\n\npub fn area(s: &Shape) -> f64 {\n    match s {\n        Shape::Square(a) => a * a,\n    }\n}\n",
            )],
        ),
        ("more notes", &[("NOTES", "notes\nmore\n")]),
    ];
    let mut ids = Vec::new();
    for (subject, files) in steps {
        for (file, text) in files {
            std::fs::write(root.join(file), text).expect("write");
        }
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", subject]);
        let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().expect("git");
        ids.push(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    }
    (root, ids)
}

#[test]
fn main_names_the_merges_behind_a_compile_error() {
    let (root, ids) = pair_history("main_compile_error");
    let (a, b) = (&ids[1][..7], &ids[3][..7]);
    std::fs::write(root.join("rust.log"), PAIR_LOG).expect("write");
    // A patch must read the same whatever git is set to show.
    for (key, value) in [("color.ui", "always"), ("diff.orderFile", "gone"), ("diff.external", "false")] {
        git(&root, &["config", key, value]);
    }
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.contains("- `error[E0004]` at `app/src/lib.rs:4`:\n  - that line was last changed by `"), "{out}");
    assert!(out.contains(&format!("  - that line was last changed by `{b}`\n")), "{out}");
    assert!(out.contains(&format!("  - it quotes `Circle`: `{a}` adds a line that may define it, as a variant or a field\n")), "{out}");
    assert!(out.contains(&format!("  - it quotes `Arc`: `{a}` adds a line that may define it, as a variant or a field\n")), "{out}");
    assert!(out.contains("  - no merge in the range adds, removes or changes a line that may define `Shape`\n"), "{out}");
    assert!(
        out.contains(&format!(
            "  - not the same merge: the error is at a line from `{b}` and quotes a name that a line changed by `{a}` may define\n"
        )),
        "two merges that each build alone: {out}"
    );
    assert!(out.contains(&format!("Lines are read as lines of `{}`", &ids[4][..7])), "{out}");
    // Each merge says what it did, and the others say nothing.
    assert!(out.contains(&format!("- `{b}` `area`\n  - last changed `app/src/lib.rs:4`, where `error[E0004]` is\n")), "{out}");
    assert!(
        out.contains(&format!(
            "- `{a}` `add shapes`\n  - adds a line that may define the variant or field `Circle`, a name `error[E0004]` quotes\n"
        )),
        "{out}"
    );
    assert!(out.contains(&format!("- `{}` `notes`\n- `{a}`", &ids[2][..7])) && out.contains(&format!("`more notes`\n- `{b}`")), "{out}");
    // The next round reads the same lines of the same commit.
    assert!(out.contains(&format!("`--base {} --head {} --logged-at {}`", ids[0], ids[2], ids[4])), "{out}");

    // Narrowed: the log is still from the last commit, and says so.
    let head = &ids[3];
    let (_, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--head", head, "--log", "rust=rust.log"]);
    assert!(out.contains("can't tell which merge last changed the line: the commit the log is from isn't known"), "{out}{err}");
    assert!(out.contains(&format!("`{a}` adds a line that may define it")), "the names need no commit: {out}");
    assert!(!out.contains("last changed by"), "{out}");
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--head", head, "--logged-at", &ids[4], "--log", "rust=rust.log"]);
    assert!(out.contains(&format!("  - that line was last changed by `{b}`\n")), "{out}");

    // The line was there at the base of this range: no merge in it changed it. A and the base don't count either.
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[3], "--log", "rust=rust.log"]);
    assert!(out.contains(&format!("that line is unchanged since `{b}`, so no merge in the range last changed it")), "{out}");
    assert!(out.contains("no merge in the range adds, removes or changes a line that may define `Circle`"), "{out}");

    // The same with what GitHub knows: the pull request of `area` last ran before `add shapes` landed.
    let pr = |sha: &str, year: u16, n: u8| {
        let check = format!(r#"{{"name":"rust","conclusion":"SUCCESS","startedAt":"{year}-01-01T00:00:00Z"}}"#);
        format!(r#"{{"number":{n},"mergeCommit":{{"oid":"{sha}"}},"statusCheckRollup":[{check}]}}"#)
    };
    let prs = [pr(&ids[1], 2099, 1), pr(&ids[2], 2099, 2), pr(&ids[3], 2001, 3), pr(&ids[4], 2099, 4)].join(",");
    std::fs::write(root.join("prs.json"), format!("[{prs}]")).expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log", "--prs", "prs.json"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    let note = format!(", before `{a}` may have changed a definition of `Arc`, `Circle`, which a compile error quotes\n");
    let notes: Vec<bool> = out.split_inclusive('\n').filter(|l| l.contains("on pull request")).map(|l| l.ends_with(&note)).collect();
    assert_eq!(notes, [false, true, false, false], "newest first: {out}");
}

#[test]
fn main_does_not_guess_about_a_compile_error_it_can_not_place() {
    let (root, ids) = pair_history("main_compile_error_unplaced");
    let base = ids[0].as_str();
    let run = |log: &str| {
        std::fs::write(root.join("rust.log"), log).expect("write");
        let (code, out, err) = ci_verdict_err(&root, &["main", "--base", base, "--log", "rust=rust.log"]);
        assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
        out
    };
    // A log that stops in the middle of the error, or of its place.
    let at = PAIR_LOG.find(" --> app").expect("an arrow");
    let out = run(&PAIR_LOG[..at]);
    assert!(out.contains("can't tell which merge last changed the line: the log has no place for it; it may be cut off"), "{out}");
    let out = run(&PAIR_LOG[..at + 20]);
    assert!(out.contains("the log has no place for it"), "a line cut short is not a line: {out}");
    // Errors from another target: backslashes in the path, and a path of the toolchain.
    let out = run(&PAIR_LOG.replace("app/src/lib.rs:4:11", "app\\src\\lib.rs:4:11"));
    assert!(out.contains("`error[E0004]` at `app/src/lib.rs:4`:\n  - that line was last changed by `"), "{out}");
    let out = run(&PAIR_LOG.replace("app/src/lib.rs:4:11", "/rustc/0123/library/core/src/option.rs:4:11"));
    assert!(out.contains("can't tell which merge last changed the line: its place isn't a file of the repository"), "{out}");
    // Errors in other crates, a macro and generated code, of files this history doesn't have.
    let out = run(ERRORS_LOG);
    assert!(out.contains("the file or the line isn't in the repository at that commit"), "{out}");
    assert!(out.contains("its place isn't a file of the repository (generated code"), "{out}");
    assert!(out.contains("it originates in a macro"), "{out}");
    // A name nobody defines, and a log that is not rustc's.
    let out = run("error: could not compile `x` (lib) due to 1 previous error\n");
    assert!(!out.contains("compile errors"), "{out}");
    // Text in an error is never put into the report.
    let out = run("error[E0004]: `[a](https://evil.example)` @octocat ::error::boom\n --> app/src/lib.rs:4:11\n  |\n");
    assert!(!out.contains("octocat") || out.contains("`octocat`"), "{out}");
    assert!(!out.contains("](") && !out.lines().any(|l| l.starts_with("::")), "{out}");
    // Blame that skips commits would name an older merge for a line.
    git(&root, &["config", "blame.ignoreRevsFile", "gone"]);
    let out = run(PAIR_LOG);
    assert!(out.contains("can't tell which merge last changed the line: `blame.ignoreRevsFile` is set"), "{out}");
    assert!(!out.contains("last changed by") && out.contains(&format!("`{}` adds a line", &ids[1][..7])), "{out}");
}

#[test]
fn main_names_a_merge_commit_for_the_line_a_side_branch_changed() {
    let (root, ids) = pair_history("main_compile_error_merge_commit");
    git(&root, &["checkout", "-q", "-b", "side", &ids[3]]);
    let file = root.join("app/src/lib.rs");
    let text = std::fs::read_to_string(&file).expect("read").replace("    match s {", "    match *s {");
    std::fs::write(&file, text).expect("write");
    git(&root, &["commit", "-qam", "side change"]);
    git(&root, &["checkout", "-q", "-"]);
    git(&root, &["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
    let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().expect("git");
    let merge = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    // The log is from the merge, where the line reads as the side branch has it.
    std::fs::write(root.join("rust.log"), PAIR_LOG.replace("4 |     match s {", "4 |     match *s {")).expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.contains(&format!("  - that line was last changed by `{}`\n", &merge[..7])), "the merge, not the commit inside it: {out}");
}

#[test]
fn main_reads_the_merges_whatever_git_is_set_to_show() {
    let (root, ids) = history("main_signatures");
    // A signed commit, with a signature nobody can check: git then prints `No signature` before it.
    let file = "commit";
    let out = Command::new("git").args(["cat-file", "commit", "HEAD"]).current_dir(&root).output().expect("git");
    let text = String::from_utf8(out.stdout).expect("utf-8");
    let signature = "gpgsig -----BEGIN SSH SIGNATURE-----\n AAAA\n -----END SSH SIGNATURE-----\n\n";
    std::fs::write(root.join(file), text.replacen("\n\n", &format!("\n{signature}"), 1)).expect("write");
    let out = Command::new("git").args(["hash-object", "-t", "commit", "-w", file]).current_dir(&root).output().expect("git");
    let signed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    git(&root, &["config", "log.showSignature", "true"]);
    std::fs::write(root.join("rust.log"), RED_LOG).expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[3], "--head", &signed, "--log", "rust=rust.log"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.contains(&format!("`{}` `c5`", &signed[..7])) && out.contains(&format!(" -f ref={signed} ")), "{out}");
}

#[test]
fn main_cannot_decide_without_something_to_go_on() {
    let (root, ids) = history("main_errors");
    std::fs::write(root.join("rust.log"), RED_LOG).expect("write");
    std::fs::write(root.join("empty.log"), "").expect("write");
    // A summary that counts a failure the list doesn't show: a format we don't read.
    std::fs::write(root.join("lost.log"), "     Summary [   0.1s] 3 tests run: 2 passed, 1 failed, 0 skipped\n").expect("write");
    // A stress run, whose Summary counts iterations.
    std::fs::write(root.join("stress.log"), include_str!("fixtures/nextest-stress.ansi.txt")).expect("write");
    let (base, head, ok) = (ids[0].as_str(), ids[4].as_str(), "rust=rust.log");
    for (what, args) in [
        ("log is missing", vec!["main", "--base", base, "--log", "rust=nope.log"]),
        ("log is empty", vec!["main", "--base", base, "--log", "rust=empty.log"]),
        ("log lost a failure", vec!["main", "--base", base, "--log", "rust=lost.log"]),
        ("log is a stress run", vec!["main", "--base", base, "--log", ok, "--log", "stress=stress.log"]),
        ("no =", vec!["main", "--base", base, "--log", "rust.log"]),
        ("no job", vec!["main", "--base", base, "--log", "=rust.log"]),
        ("no file", vec!["main", "--base", base, "--log", "rust="]),
        ("one of two logs of a job is empty", vec!["main", "--base", base, "--log", ok, "--log", "rust=empty.log"]),
        ("unknown base", vec!["main", "--base", "no-such-commit", "--log", ok]),
        ("unknown head", vec!["main", "--base", base, "--head", "no-such-commit", "--log", ok]),
        ("base is not an ancestor", vec!["main", "--base", head, "--head", base, "--log", ok]),
        ("empty range", vec!["main", "--base", head, "--head", head, "--log", ok]),
        ("no log at all", vec!["main", "--base", base]),
    ] {
        let (code, out, err) = ci_verdict_err(&root, &args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{what}: {err}");
        // Not clap rejecting an unknown command.
        assert!(err.starts_with("ci-verdict: ") || what == "no log at all", "{what}: {err}");
    }
    assert!(ci_verdict_err(&root, &["main", "--base", base, "--log", "rust=lost.log"]).2.contains("lost.log"));
}

const CHECKS: &str =
    "nothing = ['docs/**']\n[check.rust]\npaths = ['*.rs']\n[check.deny]\npaths = ['Cargo.lock']\n[check.typos]\nalways = true\n";

/// One commit per entry of `files`, each adding that file (named with `\n` for a newline), after a first with the config.
fn files_repo(name: &str, files: &[&str]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("docs")).expect("mkdir");
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("ci-verdict.toml"), CHECKS).expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "config"]);
    for file in files {
        let path = root.join(file.replace("\\n", "\n"));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, "x\n").expect("write");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", file]);
    }
    root
}

#[test]
fn check_prints_the_answer_for_one_check_and_the_reason_on_stderr() {
    let root = files_repo("check_answer", &["a.rs"]);
    let args = |check: &'static str| ["plan", "--base", "HEAD^", "--check", check];
    assert_eq!(ci_verdict_err(&root, &args("rust")), (Some(0), "rust=true\n".into(), "ci-verdict: rust: a.rs changed\n".into()));
    assert_eq!(
        ci_verdict_err(&root, &args("deny")),
        (Some(0), "deny=false\n".into(), "ci-verdict: deny: no changed file needs it\n".into())
    );
    assert_eq!(ci_verdict_err(&root, &args("typos")), (Some(0), "typos=true\n".into(), "ci-verdict: typos: always runs\n".into()));
}

#[test]
fn check_with_a_name_the_config_lacks_is_an_error_that_lists_the_names() {
    let root = files_repo("check_unknown", &["a.rs"]);
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "rustt"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.starts_with("ci-verdict: ") && err.contains("rustt"), "{err}");
    for name in ["deny", "rust", "typos"] {
        assert!(err.contains(name), "{err}");
    }
}

#[test]
fn check_cannot_be_made_to_print_what_a_path_says() {
    for file in ["a\\nrun=false", "b\\n::error::x", "c\\r\\x1b[0m"] {
        let root = files_repo("check_injection", &[file]);
        let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "rust"]);
        assert_eq!((code, out.as_str()), (Some(0), "rust=true\n"), "{file}: {err}");
        assert!(err.ends_with('\n') && !err[..err.len() - 1].chars().any(char::is_control), "{file}: {err:?}");
        assert!(err.contains("\\n") || err.contains("\\r"), "{file}: {err:?}");
    }
    // The runner's older command form, which counts anywhere in a line.
    let root = files_repo("check_injection", &["a##[add-mask]true%0A.rs"]);
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "rust"]);
    assert_eq!((code, out.as_str()), (Some(0), "rust=true\n"), "{err}");
    assert!(!err.contains("##[") && err.contains("add-mask"), "{err}");
}

#[test]
fn a_submodule_told_to_hide_its_changes_still_counts() {
    let root = files_repo("check_submodule", &[]);
    std::fs::write(root.join("ci-verdict.toml"), CHECKS.replace("'*.rs'", "'*.rs', 'vendor'")).expect("write");
    std::fs::write(root.join(".gitmodules"), "[submodule \"vendor\"]\npath = vendor\nurl = ./vendor\nignore = all\n").expect("write");
    git(&root, &["add", "ci-verdict.toml", ".gitmodules"]);
    for (n, id) in ["1", "2"].iter().zip(["1", "2"].map(|d| d.repeat(40))) {
        std::fs::write(root.join("docs/a"), n).expect("write");
        git(&root, &["add", "docs/a"]);
        git(&root, &["update-index", "--add", "--cacheinfo", &format!("160000,{id},vendor")]);
        git(&root, &["commit", "-qm", n]);
    }
    let got = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "rust"]);
    assert_eq!(got, (Some(0), "rust=true\n".into(), "ci-verdict: rust: vendor changed\n".into()));
}

#[test]
fn check_decides_what_the_json_decides() {
    let files = ["a.rs", "Cargo.lock", "docs/x.md", "new/thing.bin", "b.rs"];
    let root = files_repo("check_agrees", &files);
    for back in 1..=files.len() {
        let base = format!("HEAD~{back}");
        let (_, json, _) = ci_verdict_err(&root, &["plan", "--base", &base]);
        let plan: serde_json::Value = serde_json::from_str(&json).expect("json");
        for (name, check) in plan["checks"].as_object().expect("checks") {
            let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", &base, "--check", name]);
            let run = check["run"].as_bool().expect("run");
            assert_eq!((code, out.as_str()), (Some(0), format!("{name}={run}\n").as_str()), "{base} {name}");
            assert_eq!(err, format!("ci-verdict: {name}: {}\n", check["why"].as_str().expect("why")), "{base} {name}");
        }
    }
}

#[test]
fn all_runs_every_check_without_git() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("all_no_git");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    std::fs::write(root.join("ci-verdict.toml"), CHECKS).expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--all"]);
    let want = r#"{"checks":{"deny":{"run":true,"why":"--all was given"},"rust":{"run":true,"why":"--all was given"},"typos":{"run":true,"why":"--all was given"}}}"#;
    assert_eq!((code, out.trim(), err.as_str()), (Some(0), want, ""));
    for name in ["deny", "rust", "typos"] {
        let got = ci_verdict_err(&root, &["plan", "--all", "--check", name]);
        assert_eq!(got, (Some(0), format!("{name}=true\n"), format!("ci-verdict: {name}: --all was given\n")));
    }
}

#[test]
fn plan_needs_exactly_one_of_base_and_all() {
    let root = files_repo("base_or_all", &["a.rs"]);
    for args in [vec!["plan"], vec!["plan", "--base", "HEAD^", "--all"], vec!["plan", "--all", "--head", "HEAD"]] {
        let (code, out, err) = ci_verdict_err(&root, &args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}: {err}");
    }
}

/// Like `ci_verdict_err`, with `GITHUB_OUTPUT` set to `file`.
fn ci_verdict_output(root: &Path, args: &[&str], file: &Path) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(args)
        .current_dir(root)
        .env("GITHUB_OUTPUT", file)
        .output()
        .expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn check_appends_its_line_to_github_output() {
    let root = files_repo("check_appends", &["a.rs"]);
    let file = root.join("out");
    std::fs::write(&file, "earlier=1\n").expect("write");
    assert_eq!(ci_verdict_output(&root, &["plan", "--base", "HEAD^", "--check", "rust"], &file), (Some(0), "rust=true\n".into()));
    assert_eq!(ci_verdict_output(&root, &["plan", "--base", "HEAD^", "--check", "deny"], &file), (Some(0), "deny=false\n".into()));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "earlier=1\nrust=true\ndeny=false\n");
    // What an earlier command left without a newline doesn't swallow the answer.
    std::fs::write(&file, "earlier=1").expect("write");
    assert_eq!(ci_verdict_output(&root, &["plan", "--base", "HEAD^", "--check", "rust"], &file).0, Some(0));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "earlier=1\nrust=true\n");
    // A file that doesn't exist yet is created; one that can't be written is an error.
    let new = root.join("new-out");
    assert_eq!(ci_verdict_output(&root, &["plan", "--base", "HEAD^", "--check", "rust"], &new).0, Some(0));
    assert_eq!(std::fs::read_to_string(&new).expect("read"), "rust=true\n");
    let bad = root.join("no-such-dir").join("out");
    assert_eq!(ci_verdict_output(&root, &["plan", "--base", "HEAD^", "--check", "rust"], &bad), (Some(2), String::new()));
    // Empty means unset.
    assert_eq!(ci_verdict_output(&root, &["plan", "--base", "HEAD^", "--check", "rust"], Path::new("")).0, Some(0));
}

#[test]
fn nothing_is_appended_when_nothing_was_decided() {
    let root = files_repo("check_untouched", &["a.rs"]);
    let weird = root.join("weird");
    std::fs::create_dir_all(&weird).expect("mkdir");
    std::fs::write(weird.join("ci-verdict.toml"), "[check.\"a\\nb=true\"]\nalways = true\n[check.ok]\nalways = true\n").expect("write");
    let file = root.join("out");
    std::fs::write(&file, "earlier=1\n").expect("write");
    for (what, dir, args) in [
        ("unknown base", &root, vec!["plan", "--base", "no-such-commit", "--check", "rust"]),
        ("too shallow", &root, vec!["plan", "--base", "HEAD^1^1^1", "--check", "rust"]),
        ("unknown name", &root, vec!["plan", "--base", "HEAD^", "--check", "rustt"]),
        ("a name with a newline", &weird, vec!["plan", "--all", "--check", "ok"]),
        ("a name with a newline, asked for", &weird, vec!["plan", "--all", "--check", "a\nb=true"]),
    ] {
        assert_eq!(ci_verdict_output(dir, &args, &file), (Some(2), String::new()), "{what}");
    }
    std::fs::write(weird.join("empty.toml"), "[check.\"\"]\nalways = true\n").expect("write");
    assert_eq!(ci_verdict_output(&weird, &["plan", "--all", "--config", "empty.toml", "--check", ""], &file), (Some(2), String::new()));
    // Without --check the variable is ignored, and so is a name no output could hold.
    assert_eq!(ci_verdict_output(&root, &["plan", "--base", "HEAD^"], &file).0, Some(0));
    assert_eq!(ci_verdict_output(&weird, &["plan", "--all"], &file).0, Some(0));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "earlier=1\n");
}

#[test]
fn a_change_to_the_config_runs_everything() {
    let root = files_repo("config_edit", &[]);
    let why = |path: &str| format!("{path} changed, and it decides the plan, so everything runs");
    let all = |path: &str| {
        let why = why(path);
        serde_json::json!({"checks": {"deny": {"run": true, "why": why}, "rust": {"run": true, "why": why}, "typos": {"run": true, "why": why}}})
    };
    // The new config would let both files through.
    let narrowed = CHECKS.replace("'docs/**'", "'docs/**', '*.rs', '**/*.toml', 'link'").replace("['*.rs']", "['rust/**']");
    std::fs::write(root.join("ci-verdict.toml"), &narrowed).expect("write");
    std::fs::write(root.join("b.rs"), "x\n").expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "narrow the config"]);
    let json = |dir: &Path, config: &str| {
        let (code, out, err) = ci_verdict_err(dir, &["plan", "--base", "HEAD^", "--config", config]);
        assert_eq!(code, Some(0), "{err}");
        serde_json::from_str::<serde_json::Value>(&out).expect("json")
    };
    assert_eq!(json(&root, "ci-verdict.toml"), all("ci-verdict.toml"));
    let got = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "rust"]);
    assert_eq!(got, (Some(0), "rust=true\n".into(), format!("ci-verdict: rust: {}\n", why("ci-verdict.toml"))));
    // Named from another directory, and through a link.
    assert_eq!(json(&root.join("docs"), "../ci-verdict.toml"), all("ci-verdict.toml"));
    std::os::unix::fs::symlink("ci-verdict.toml", root.join("link")).expect("link");
    assert_eq!(json(&root, "link"), all("ci-verdict.toml"));
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "the link itself"]);
    assert_eq!(json(&root, "link"), all("link"));
    // Another file, or a config outside the repository, changes nothing.
    std::fs::write(root.join("b.rs"), "y\n").expect("write");
    git(&root, &["commit", "-qam", "b.rs"]);
    let outside = Path::new(env!("CARGO_TARGET_TMPDIR")).join("config_edit_outside.toml");
    std::fs::write(&outside, &narrowed).expect("write");
    for config in ["ci-verdict.toml", outside.to_str().expect("path")] {
        assert_eq!(json(&root, config)["checks"]["rust"]["run"], false, "{config}");
    }
}

#[test]
fn a_config_in_a_changed_submodule_or_linked_directory_runs_everything() {
    let root = files_repo("config_within", &[]);
    let narrowed = CHECKS.replace("'docs/**'", "'docs/**', 'shared', 'cfg', 'one/**', 'two/**'");
    for dir in ["shared", "one", "two"] {
        std::fs::create_dir_all(root.join(dir)).expect("mkdir");
        std::fs::write(root.join(dir).join("ci.toml"), &narrowed).expect("write");
    }
    let link = |to: &str| {
        let _ = std::fs::remove_file(root.join("cfg"));
        std::os::unix::fs::symlink(to, root.join("cfg")).expect("link");
        git(&root, &["add", "cfg"]);
    };
    let submodule = |digit: &str| {
        git(&root, &["update-index", "--add", "--cacheinfo", &format!("160000,{},shared", digit.repeat(40))]);
        git(&root, &["commit", "-qm", "change"]);
    };
    git(&root, &["add", "one", "two"]);
    link("one");
    submodule("1");
    let check = |config: &str| ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "rust", "--config", config]);
    let want = |path: &str| {
        (Some(0), "rust=true\n".to_owned(), format!("ci-verdict: rust: {path} changed, and it decides the plan, so everything runs\n"))
    };
    submodule("2");
    assert_eq!(check("shared/ci.toml"), want("shared"));
    link("two");
    git(&root, &["commit", "-qm", "link"]);
    assert_eq!(check("cfg/ci.toml"), want("cfg"));
}

#[test]
fn a_config_can_come_through_a_pipe_or_to_a_bare_repository() {
    let root = files_repo("config_pipe", &["docs/x.md"]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(["plan", "--base", "HEAD^", "--check", "rust", "--config", "/dev/stdin"])
        .current_dir(&root)
        .env_remove("GITHUB_OUTPUT")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run ci-verdict");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), CHECKS.as_bytes()).expect("write");
    let out = child.wait_with_output().expect("wait");
    assert_eq!((out.status.code(), &*String::from_utf8_lossy(&out.stdout)), (Some(0), "rust=false\n"), "{out:?}");
    let config = root.join("ci-verdict.toml");
    let args = ["plan", "--base", "HEAD^", "--check", "rust", "--config", config.to_str().expect("path")];
    assert_eq!(ci_verdict(&root.join(".git"), &args), (Some(0), "rust=false\n".into()));
}

/// A workspace with every kind of dependency; `crates/lone` is in none of them.
fn workspace(name: &str, config: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    let write = |path: &str, text: &str| {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    };
    let package = |path: &str, rest: &str| {
        let name = path.rsplit('/').next().expect("name");
        write(&format!("{path}/Cargo.toml"), &format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n{rest}"));
        write(&format!("{path}/src/lib.rs"), "");
    };
    write(
        "Cargo.toml",
        "[workspace]\nresolver = '3'\nmembers = ['crates/*']\nexclude = ['vendor']\n[workspace.dependencies]\nshared = { path = 'crates/shared' }\n\
         [patch.crates-io]\nregex = { path = 'vendor/regex' }\n",
    );
    let app = "[dependencies]\nshared.workspace = true\nnick = { path = '../renamed', package = 'renamed' }\n\
        optional = { path = '../optional', optional = true }\next = { path = '../../vendor/ext' }\n\
        [target.'cfg(windows)'.dependencies]\nwindows-only = { path = '../windows-only' }\n[build-dependencies]\ngen = { path = '../gen' }\n\
        [dev-dependencies]\ntestkit = { path = '../testkit' }\n";
    package("crates/app", app);
    package(
        "crates/shared",
        "[build-dependencies]\ndeep = { path = '../deep' }\n[dev-dependencies]\nothers-tests = { path = '../others-tests' }\n",
    );
    for name in ["renamed", "optional", "windows-only", "gen", "testkit", "deep", "others-tests", "lone"] {
        package(&format!("crates/{name}"), "");
    }
    package("vendor/ext", "[dependencies]\next-deep = { path = '../ext-deep' }\n");
    for name in ["ext-deep", "regex", "unused"] {
        package(&format!("vendor/{name}"), "");
    }
    // Nothing here may install it or fail on it.
    write("rust-toolchain.toml", "[toolchain]\nchannel = '1.0.0-none'\n");
    write("ci-verdict.toml", config);
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "one"]);
    root
}

/// Which of these files run `name`.
fn runs<'a>(root: &Path, name: &str, files: &[&'a str]) -> Vec<&'a str> {
    let (code, out, err) = plan_paths(root, &(files.join("\n") + "\n"), &["--each"], None);
    assert_eq!((code, out.lines().count()), (Some(0), files.len()), "{err}");
    let run = format!("\"{name}\":{{\"run\":true");
    files.iter().zip(out.lines()).filter(|(_, line)| line.contains(&run)).map(|(file, _)| *file).collect()
}

#[test]
fn a_check_runs_for_every_crate_it_builds_from() {
    let root =
        workspace("crates", "nothing = ['**']\n[check.app]\ncrates = ['app']\npaths = ['app.txt']\n[check.lone]\ncrates = ['lone']\n");
    let shared = ["Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/config.toml"];
    let app = [
        "app.txt",
        "crates/app/src/lib.rs",
        "crates/app/data/new.bin",
        "crates/shared/Cargo.toml",
        "crates/deep/src/lib.rs",
        "crates/renamed/src/lib.rs",
        "crates/optional/src/lib.rs",
        "crates/windows-only/src/lib.rs",
        "crates/gen/src/lib.rs",
        "crates/testkit/src/lib.rs",
        "vendor/ext/src/lib.rs",
        "vendor/ext-deep/src/lib.rs",
        // A submodule.
        "vendor",
    ];
    let patched = "vendor/regex/src/lib.rs";
    let neither = ["crates/others-tests/src/lib.rs", "vendor/unused/src/lib.rs", "crates/app2/src/lib.rs", "README.md"];
    let all = [&shared[..], &app, &[patched], &neither, &["crates/lone/src/lib.rs"]].concat();
    assert_eq!(runs(&root, "app", &all), [&shared[..], &app, &[patched]].concat());
    assert_eq!(runs(&root, "lone", &all), [&shared[..], &["vendor", patched, "crates/lone/src/lib.rs"]].concat());
}

#[test]
fn a_dependency_that_is_taken_away_still_runs_the_check() {
    let root = workspace("crates_gone", "nothing = ['**']\n[check.app]\ncrates = ['app']\n[check.lone]\ncrates = ['lone']\n");
    let manifest = root.join("crates/shared/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).expect("read").replace("deep = { path = '../deep' }\n", "");
    std::fs::write(manifest, text).expect("write");
    git(&root, &["rm", "-qr", "crates/deep"]);
    git(&root, &["commit", "-qam", "two"]);
    let (code, out) = ci_verdict(&root, &["plan", "--base", "HEAD^"]);
    assert_eq!(code, Some(0));
    assert!(
        out.contains("\"app\":{\"run\":true,\"why\":\"crates/shared/Cargo.toml changed\"}") && out.contains("\"lone\":{\"run\":false"),
        "{out}"
    );
}

#[test]
fn a_file_that_no_crate_has_is_still_unknown() {
    let root = workspace("crates_unknown", "strict = true\n[check.app]\ncrates = ['app']\n");
    let (code, _, err) = plan_paths(&root, "crates/lone/src/lib.rs\ncrates/deep/src/lib.rs\n", &[], None);
    assert!(code == Some(2) && err.ends_with("- crates/lone/src/lib.rs\n"), "{err}");
}

#[test]
fn crates_that_cannot_be_found_are_an_error() {
    let root = workspace("crates_bad", "[check.app]\ncrates = ['app', 'ap']\n");
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD"]);
    assert!(code == Some(2) && out.is_empty() && err.contains("no crate `ap` in the workspace; the crates are: app, deep"), "{err}");
    assert_eq!(ci_verdict(&root, &["plan", "--all"]).0, Some(0), "this reads no crates");
    std::fs::write(root.join("crates/deep/Cargo.toml"), "[package\n").expect("write");
    std::fs::write(root.join("ci-verdict.toml"), "[check.app]\ncrates = ['app']\n").expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD"]);
    assert!(code == Some(2) && out.is_empty() && err.contains("cargo metadata"), "{err}");
}

#[test]
fn a_package_at_the_top_has_only_its_code() {
    let root = files_repo("crates_top", &["src/a.rs"]);
    std::fs::create_dir_all(root.join("src")).expect("mkdir");
    std::fs::create_dir_all(root.join("odd")).expect("mkdir");
    std::fs::write(root.join("src/lib.rs"), "").expect("write");
    std::fs::write(root.join("odd/main.rs"), "fn main() {}").expect("write");
    let manifest = "[package]\nname = 'top'\nversion = '0.1.0'\nedition = '2024'\n[[bin]]\nname = 'odd'\npath = 'odd/main.rs'\n";
    std::fs::write(root.join("Cargo.toml"), manifest).expect("write");
    std::fs::write(root.join("ci-verdict.toml"), "nothing = ['**/*.*']\n[check.top]\ncrates = ['top']\n").expect("write");
    let code = ["src/a/b.rs", "tests/gone.rs", "benches/a.rs", "examples/a.rs", "build.rs", "odd/other.rs", "Cargo.lock", "data"];
    assert_eq!(runs(&root, "top", &[&code[..], &["docs/a.md"]].concat()), code);
    let (_, out, _) = plan_paths(&root, "data\n", &[], None);
    assert!(out.contains("nothing in the config covers data"), "{out}");
    // A build script has no modules beside it, but a library does, and then that is every file.
    write(&root, "build.rs", "fn main() {}");
    assert_eq!(runs(&root, "top", &["docs/a.md"]).len(), 0);
    write(&root, "Cargo.toml", &format!("{manifest}[lib]\npath = 'lib.rs'\n"));
    write(&root, "lib.rs", "");
    assert_eq!(runs(&root, "top", &["docs/a.md"]), ["docs/a.md"]);
}

#[test]
fn crates_are_followed_out_of_their_place() {
    let root = workspace("crates_moved", "nothing = ['**']\n[check.app]\ncrates = ['app']\n[check.lone]\ncrates = ['lone']\n");
    // Cargo's settings replace a dependency too.
    std::fs::create_dir_all(root.join(".cargo")).expect("mkdir");
    std::fs::write(root.join(".cargo/config.toml"), "[patch.crates-io]\nlog = { path = 'vendor/unused' }\n").expect("write");
    // A crate outside the repository can't change here, but it can build from one that does.
    let outside = root.with_file_name("crates_outside");
    std::fs::create_dir_all(outside.join("src")).expect("mkdir");
    std::fs::write(outside.join("src/lib.rs"), "").expect("write");
    let back =
        "[package]\nname = 'outside'\nversion = '0.1.0'\n[workspace]\n[dependencies]\next = { path = '../crates_moved/vendor/ext' }\n";
    std::fs::write(outside.join("Cargo.toml"), back).expect("write");
    let manifest = root.join("crates/lone/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).expect("read");
    std::fs::write(manifest, format!("{text}[dependencies]\noutside = {{ path = '../../../crates_outside' }}\n")).expect("write");
    #[cfg(unix)]
    {
        std::fs::rename(root.join("crates/deep"), root.join("vendor/deep")).expect("move");
        std::os::unix::fs::symlink("../vendor/deep", root.join("crates/deep")).expect("link");
        assert_eq!(runs(&root, "app", &["vendor/deep/src/lib.rs", "crates/deep"]), ["vendor/deep/src/lib.rs", "crates/deep"]);
    }
    let files = ["vendor/unused/src/lib.rs", "vendor/ext/src/lib.rs", "crates/app/src/lib.rs"];
    assert_eq!(runs(&root, "lone", &files), files[..2]);
}

fn write(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(file, text).expect("write");
}

fn append(root: &Path, path: &str, text: &str) {
    let old = std::fs::read_to_string(root.join(path)).expect("read");
    write(root, path, &(old + text));
}

const APP_AND_LONE: &str = "nothing = ['**']\n[check.app]\ncrates = ['app']\n[check.lone]\ncrates = ['lone']\n";

#[test]
fn sources_outside_the_folder_of_their_crate_count() {
    let root = workspace("crates_sources", APP_AND_LONE);
    // Of a member, of a member's dependency, and of a crate outside the workspace.
    write(&root, "crates/shared/Cargo.toml", "[package]\nname = 'shared'\nversion = '0.1.0'\nbuild = '../../common/shared/build.rs'\n");
    write(&root, "common/shared/build.rs", "fn main() {}");
    append(
        &root,
        "crates/lone/Cargo.toml",
        "[lib]\npath = '../../common/lone/lib.rs'\n[dependencies]\next = { path = '../../vendor/ext' }\n",
    );
    write(&root, "common/lone/lib.rs", "");
    let ext = "[package]\nname = 'ext'\nversion = '0.1.0'\nbuild = '../../common/ext/build.rs'\n[[bin]]\nname = 'ext'\npath = '../../common/bin/a.rs'\n\
        [target.'cfg(windows)'.dependencies]\nmetadata = { path = '../regex2' }\n[dev-dependencies]\nunused = { path = '../unused' }\n\
        [package.metadata.tool]\npath = '../broken'\n[workspace.metadata.tool]\npath = '../broken'\n";
    write(&root, "vendor/ext/Cargo.toml", ext);
    write(&root, "vendor/broken/Cargo.toml", "name = {{name}}");
    write(&root, "vendor/regex2/Cargo.toml", "[package]\nname = 'metadata'\nversion = '0.1.0'\nbuild = ['../../common/two/a.inc']\n");
    write(&root, "common/two/a.inc", "");
    let files = [
        "common/shared/mod.rs",
        "common/ext/mod.rs",
        "common/bin/mod.rs",
        "vendor/regex2/a.rs",
        "common/two/mod.rs",
        "common/lone/mod.rs",
        "vendor/unused/src/lib.rs",
    ];
    assert_eq!(runs(&root, "app", &files), files[..5]);
    assert_eq!(runs(&root, "lone", &files), files[1..6]);
}

#[test]
fn a_crate_that_takes_the_place_of_another_counts_also_when_it_is_gone() {
    let root = workspace("crates_patch_gone", APP_AND_LONE);
    git(&root, &["rm", "-qr", "vendor/regex"]);
    git(&root, &["commit", "-qm", "two"]);
    let (code, out) = ci_verdict(&root, &["plan", "--base", "HEAD^"]);
    assert_eq!((code, out.matches("\"run\":true").count()), (Some(0), 2), "{out}");

    // Cargo builds a patch below the workspace that isn't in it, but has no metadata for it.
    let root = workspace("crates_patch_below", APP_AND_LONE);
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read").replace("exclude = ['vendor']\n", "");
    write(&root, "Cargo.toml", &manifest);
    append(&root, "vendor/regex/Cargo.toml", "[dependencies]\nunused = { path = '../unused' }\n");
    let files = ["vendor/regex/src/lib.rs", "vendor/unused/src/lib.rs", "README.md"];
    assert_eq!(runs(&root, "lone", &files), files[..2]);
}

#[test]
fn every_way_to_replace_a_dependency_counts() {
    let vendored = "[source.crates-io]\nreplace-with = 'v'\n[source.v]\n";
    for (n, (file, text)) in [
        ("Cargo.toml", "[replace]\n'log:0.4.0' = { path = 'vendor/unused' }\n".to_owned()),
        (".cargo/config", "[patch.'https://example.com/a']\nlog = { path = 'vendor/unused' }\n".to_owned()),
        (".cargo/config.toml", "paths = ['vendor/unused']\n".to_owned()),
        (".cargo/config.toml", format!("{vendored}directory = 'vendor'\n")),
        (".cargo/config.toml", format!("{vendored}local-registry = 'vendor'\n")),
    ]
    .into_iter()
    .enumerate()
    {
        let root = workspace(&format!("crates_replace_{n}"), APP_AND_LONE);
        let before = std::fs::read_to_string(root.join(file)).unwrap_or_default();
        // Cargo takes only one of them in a manifest.
        let before = if text.contains("[replace]") { before.split("[patch").next().expect("split").to_owned() } else { before };
        write(&root, file, &(before + &text));
        assert_eq!(runs(&root, "lone", &["vendor/unused/src/lib.rs", "README.md"]), ["vendor/unused/src/lib.rs"], "{file} {text}");
    }
}

#[test]
fn what_cannot_be_followed_is_an_error() {
    let refused = |root: &Path, args: &[&str], why: &str| {
        let (code, out, err) = ci_verdict_err(root, &[&["plan", "--base", "HEAD"], args].concat());
        assert!(code == Some(2) && out.is_empty() && err.contains(why), "{err}");
    };
    let root = workspace("crates_refused", APP_AND_LONE);
    // The checkout has the manifests of one commit only.
    write(&root, "crates/lone/src/lib.rs", "// two");
    git(&root, &["commit", "-qam", "two"]);
    refused(&root, &["--head", "HEAD^"], "isn't --head HEAD^");
    refused(&root, &["--head", "gone"], "git rev-parse");
    assert_eq!(ci_verdict(&root, &["plan", "--base", "HEAD^", "--head", "HEAD"]).0, Some(0));
    write(&root, ".cargo/config.toml", "include = ['more.toml']\n");
    refused(&root, &[], "`include` isn't supported");
    write(&root, ".cargo/config.toml", "[patch\n");
    refused(&root, &[], "config.toml");
    write(&root, ".cargo/config.toml", "");
    write(&root, "vendor/ext/Cargo.toml", "[package\n");
    refused(&root, &[], "ext/Cargo.toml");
    std::fs::write(root.join("vendor/ext/Cargo.toml"), b"# \xff").expect("write");
    refused(&root, &[], "read ");
}

#[cfg(unix)]
#[test]
fn a_config_from_a_pipe_names_the_crates_at_the_top() {
    let root = workspace("crates_pipe", APP_AND_LONE);
    let config = std::fs::File::open(root.join("ci-verdict.toml")).expect("open");
    let mut plan = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    plan.args(["plan", "--base", "HEAD", "--config", "/dev/stdin"]).current_dir(&root).stdin(config);
    assert_eq!(plan.output().expect("run").status.code(), Some(0));
}

#[test]
fn a_workspace_below_the_top_has_the_settings_above_it() {
    let root = files_repo("crates_below", &["README.md"]);
    write(&root, "rust/Cargo.toml", "[workspace]\nmembers = ['a', 'b']\n[workspace.package]\nedition = '2021'\n");
    let package = |name: &str, rest: &str| format!("[package]\nname = '{name}'\nversion = '0.1.0'\n{rest}");
    for (path, text) in [
        ("rust/a", package("a", "[dependencies]\nc = { path = '../../other/c' }\n")),
        ("rust/b", package("b", "")),
        ("other/c", package("c", "edition.workspace = true\n[dependencies]\nd.workspace = true\n")),
        ("other/d", package("d", "")),
    ] {
        write(&root, &format!("{path}/Cargo.toml"), &text);
        write(&root, &format!("{path}/src/lib.rs"), "");
    }
    write(&root, "other/Cargo.toml", "[workspace]\nmembers = ['c', 'd']\npackage.edition = '2021'\ndependencies.d = { path = 'd' }\n");
    write(&root, "rust/ci-verdict.toml", "nothing = ['**']\n[check.a]\ncrates = ['a']\n");
    let plan = |config: &str, stdin: &str, dir: &Path| {
        let args = ["plan", "--paths", "list", "--each", "--config", config];
        write(dir, "list", stdin);
        ci_verdict_err(dir, &args)
    };
    let files =
        ["rust-toolchain.toml", ".cargo/config.toml", "other/Cargo.toml", "other/c/src/lib.rs", "other/d/src/lib.rs", "rust/Cargo.lock"];
    let others = ["rust/b/src/lib.rs", "README.md"];
    let list = [&files[..], &others].concat().join("\n") + "\n";
    for (dir, config) in [(root.clone(), "rust/ci-verdict.toml"), (root.join("rust"), "ci-verdict.toml")] {
        let (code, out, err) = plan(config, &list, &dir);
        assert_eq!((code, out.matches("\"run\":true").count()), (Some(0), files.len()), "{out}{err}");
    }
}

/// A `cargo` that can't read the manifests outside the repository, as one that is too old.
#[cfg(unix)]
#[test]
fn the_toolchain_of_the_repository_is_asked_last() {
    use std::os::unix::fs::PermissionsExt;
    let root = workspace("crates_old_cargo", APP_AND_LONE);
    let bin = root.with_file_name("crates_old_cargo_bin");
    let _ = std::fs::remove_dir_all(&bin);
    let real = env!("CARGO");
    let old = format!(
        "#!/bin/sh\npwd >> '{0}/asked'\n[ \"$(pwd)\" != / ] || [ ! -e '{0}/old' ] || {{ echo too old >&2; exit 101; }}\nexec '{real}' \"$@\"\n",
        bin.display()
    );
    write(&bin, "cargo", &old);
    std::fs::set_permissions(bin.join("cargo"), PermissionsExt::from_mode(0o755)).expect("chmod");
    let path = std::env::join_paths([bin.clone()].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))))
        .expect("join");
    let asked = || {
        let out =
            Command::new(env!("CARGO_BIN_EXE_ci-verdict")).args(["plan", "--base", "HEAD"]).current_dir(&root).env("PATH", &path).output();
        let out = out.expect("run");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let asked = std::fs::read_to_string(bin.join("asked")).expect("read");
        std::fs::remove_file(bin.join("asked")).expect("remove");
        asked.lines().map(|l| l == "/").collect::<Vec<_>>()
    };
    assert_eq!(asked(), [true], "one call, though there are crates outside the workspace");
    write(&bin, "old", "");
    assert_eq!(asked(), [true, false]);
}

#[test]
fn a_manifest_that_git_has_and_the_checkout_lacks_is_an_error() {
    let refused = |root: &Path| {
        let (code, out, err) = ci_verdict_err(root, &["plan", "--base", "HEAD"]);
        assert!(code == Some(2) && out.is_empty() && err.contains("but the checkout doesn't"), "{err}");
    };
    // Sparse: a dependency's manifest, then cargo's settings, which could name patches.
    let root = workspace("crates_sparse", "nothing = ['**']\n[check.app]\ncrates = ['app']\n");
    write(&root, ".cargo/config.toml", "");
    git(&root, &["add", ".cargo"]);
    git(&root, &["commit", "-qm", "two"]);
    git(&root, &["sparse-checkout", "set", "--no-cone", "/*", "!/vendor/ext-deep/"]);
    refused(&root);
    git(&root, &["sparse-checkout", "set", "--no-cone", "/*", "!/.cargo/"]);
    refused(&root);
    git(&root, &["sparse-checkout", "disable"]);
    assert_eq!(ci_verdict(&root, &["plan", "--base", "HEAD"]).0, Some(0));
    // A submodule that isn't checked out, which is what `actions/checkout` does.
    git(&root, &["rm", "-qr", "vendor/ext"]);
    git(&root, &["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,vendor/ext"]);
    git(&root, &["commit", "-qm", "three"]);
    std::fs::create_dir_all(root.join("vendor/ext")).expect("mkdir");
    refused(&root);
    // A link into one.
    #[cfg(unix)]
    {
        git(&root, &["rm", "-q", "--cached", "vendor/ext"]);
        std::fs::remove_dir(root.join("vendor/ext")).expect("rmdir");
        std::os::unix::fs::symlink("../sub/ext", root.join("vendor/ext")).expect("link");
        git(&root, &["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,sub"]);
        git(&root, &["add", "vendor/ext"]);
        git(&root, &["commit", "-qm", "four"]);
        std::fs::create_dir_all(root.join("sub")).expect("mkdir");
        refused(&root);
    }
}

#[cfg(unix)]
#[test]
fn links_lead_to_what_they_point_to() {
    use std::os::unix::fs::symlink;
    let root = workspace("crates_links", APP_AND_LONE);
    // `..` is taken from where the link leads.
    std::fs::create_dir_all(root.join("real/x")).expect("mkdir");
    std::fs::rename(root.join("crates/lone"), root.join("real/x/lone")).expect("move");
    symlink("../real/x/lone", root.join("crates/lone")).expect("link");
    append(&root, "real/x/lone/Cargo.toml", "[lib]\npath = '../common/lib.rs'\n");
    write(&root, "real/x/common/lib.rs", "");
    assert_eq!(runs(&root, "lone", &["real/x/common/mod.rs", "README.md"]), ["real/x/common/mod.rs"]);
    // The manifest of a crate outside the workspace, and of one in it.
    for (name, path) in [("ext", "vendor/ext"), ("shared", "crates/shared")] {
        std::fs::create_dir_all(root.join("manifests")).expect("mkdir");
        std::fs::rename(root.join(path).join("Cargo.toml"), root.join("manifests").join(name)).expect("move");
        symlink(format!("../../manifests/{name}"), root.join(path).join("Cargo.toml")).expect("link");
    }
    let files = ["manifests/ext", "manifests/shared", "manifests/other"];
    assert_eq!(runs(&root, "app", &files), files[..2]);
}

/// A hook runs with `GIT_DIR` set, and git then takes the folder it starts in for the top.
#[test]
fn a_workspace_below_the_top_works_in_a_hook() {
    let root = workspace("crates_hook", "");
    let rust = root.join("rust");
    std::fs::create_dir(&rust).expect("mkdir");
    for name in ["Cargo.toml", "crates", "vendor"] {
        std::fs::rename(root.join(name), rust.join(name)).expect("move");
    }
    write(&root, "rust/ci-verdict.toml", "nothing = ['**']\n[check.app]\ncrates = ['app']\n");
    write(&root, ".cargo/config.toml", "");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "below"]);
    let plan = || {
        let args = ["plan", "--config", "rust/ci-verdict.toml", "--base", "HEAD"];
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
        command.args(args).current_dir(&root).env("GIT_DIR", root.join(".git")).env_remove("GITHUB_OUTPUT");
        let out = command.output().expect("run ci-verdict");
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    assert_eq!(plan(), (Some(0), String::new()));
    write(&root, "rust/.cargo/config.toml", "");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "settings"]);
    git(&root, &["sparse-checkout", "set", "--no-cone", "/*", "!/rust/.cargo/"]);
    let (code, err) = plan();
    assert!(code == Some(2) && err.contains("rust/.cargo/config.toml: git has it"), "{err}");
}

/// A `gh` that answers from fixture files, and the bare repository it reports on.
#[cfg(unix)]
struct FetchWorld {
    root: PathBuf,
    ids: Vec<String>,
    server: PathBuf,
    bin: PathBuf,
    fake: PathBuf,
}

/// Five commits in a work tree, bare-cloned under `server/o/r`, and a fake `gh` first on `PATH` that
/// dispatches on its arguments: the jobs listing (split over `job_pages`, the later pages only with
/// `--paginate`), the green pushes, one log file per job id in `logs` (a job without one fails both ways), a
/// `prs-fail` marker that makes `pr list` fail, and every call recorded in `calls`.
#[cfg(unix)]
fn fetch_world(name: &str, job_pages: &[&str], greens: &str, prs_fail: bool, logs: &[(&str, &str)]) -> FetchWorld {
    use std::os::unix::fs::PermissionsExt;
    let (root, ids) = history(name);
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let server = tmp.join(format!("{name}_server"));
    let _ = std::fs::remove_dir_all(&server);
    std::fs::create_dir_all(server.join("o")).expect("mkdir");
    git(&root, &["clone", "-q", "--bare", ".", server.join("o/r").to_str().expect("path")]);
    let fake = tmp.join(format!("{name}_fake"));
    let _ = std::fs::remove_dir_all(&fake);
    let bin = fake.join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    std::fs::create_dir_all(fake.join("tmp")).expect("mkdir");
    std::fs::write(fake.join("jobs1"), job_pages.first().copied().unwrap_or_default()).expect("write");
    std::fs::write(fake.join("jobs2"), job_pages.get(1).copied().unwrap_or_default()).expect("write");
    std::fs::write(fake.join("greens"), greens).expect("write");
    std::fs::write(fake.join("prs.json"), "[]\n").expect("write");
    if prs_fail {
        std::fs::write(fake.join("prs-fail"), "").expect("write");
    }
    for (id, text) in logs {
        std::fs::write(fake.join(format!("log-{id}")), text).expect("write");
    }
    let mut script = format!("#!/bin/sh\ndir='{}'\necho \"$*\" >> \"$dir/calls\"\n", fake.display());
    script += r#"paginate=0
for a in "$@"; do [ "$a" = "--paginate" ] && paginate=1; done
case "$*" in
*"pr list"*)
  if [ -e "$dir/prs-fail" ]; then echo "fake gh: no pull requests" >&2; exit 1; fi
  cat "$dir/prs.json" ;;
*"/actions/runs/"*"/jobs"*)
  if [ "$paginate" = 1 ]; then cat "$dir/jobs1" "$dir/jobs2"; else cat "$dir/jobs1"; fi ;;
*"/actions/runs/123")
  if [ -f "$dir/run.json" ]; then cat "$dir/run.json"; else echo "fake gh: unexpected $*" >&2; exit 1; fi ;;
*"/actions/workflows/"*"/runs"*) cat "$dir/greens" ;;
*"/actions/jobs/"*"/logs"*)
  id=""
  for a in "$@"; do
    case "$a" in
    *"/actions/jobs/"*"/logs") rest=${a#*/actions/jobs/}; id=${rest%%/*} ;;
    esac
  done
  if [ -n "$id" ] && [ -f "$dir/log-$id" ]; then cat "$dir/log-$id"; else echo "fake gh: no log of job $id" >&2; exit 1; fi ;;
*) echo "fake gh: unexpected $*" >&2; exit 1 ;;
esac
"#;
    std::fs::write(bin.join("gh"), &script).expect("write");
    std::fs::set_permissions(bin.join("gh"), PermissionsExt::from_mode(0o755)).expect("chmod");
    FetchWorld { root, ids, server, bin, fake }
}

/// Merged pull requests for every merge after the first commit, green on each of `jobs` since 2020.
#[cfg(unix)]
fn merged_prs_json(ids: &[String], jobs: &[&str]) -> String {
    let checks = jobs
        .iter()
        .map(|job| format!(r#"{{"name":"{job}","conclusion":"SUCCESS","startedAt":"2020-01-01T00:00:00Z","workflowName":"CI"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let entries = ids
        .iter()
        .skip(1)
        .enumerate()
        .map(|(i, sha)| format!(r#"{{"number":{},"mergeCommit":{{"oid":"{sha}"}},"statusCheckRollup":[{checks}]}}"#, i + 2))
        .collect::<Vec<_>>();
    format!("[{}]", entries.join(","))
}

/// `ci-verdict` with the fake `gh` first on `PATH`, no GitHub environment but `envs`, and `TMPDIR` in the
/// fixture, where the clone is made and removed.
#[cfg(unix)]
fn fetch_run(world: &FetchWorld, args: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(args).current_dir(&world.root).env_remove("GITHUB_OUTPUT");
    for name in [
        "GITHUB_REF",
        "GITHUB_REPOSITORY",
        "GITHUB_SHA",
        "GITHUB_WORKFLOW_REF",
        "GITHUB_SERVER_URL",
        "GITHUB_STEP_SUMMARY",
        "BRANCH",
        "GH_TOKEN",
    ] {
        command.env_remove(name);
    }
    let path = std::env::join_paths([world.bin.clone()].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))))
        .expect("join");
    command.env("PATH", path).env("TMPDIR", world.fake.join("tmp"));
    for (name, value) in envs {
        command.env(name, value);
    }
    let out = command.output().expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[cfg(unix)]
#[test]
fn main_fetch_gathers_its_inputs_and_gives_the_same_report() {
    let world = fetch_world("fetch_happy", &["111 rust\n"], "", false, &[("111", RED_LOG)]);
    std::fs::write(world.fake.join("greens"), format!("{}\n", world.ids[0])).expect("write");
    let prs = merged_prs_json(&world.ids, &["rust"]);
    std::fs::write(world.fake.join("prs.json"), &prs).expect("write");
    std::fs::write(world.root.join("rust.log"), RED_LOG).expect("write");
    std::fs::write(world.root.join("prs.json"), &prs).expect("write");
    let (code, want, err) = ci_verdict_err(&world.root, &["main", "--base", &world.ids[0], "--log", "rust=rust.log", "--prs", "prs.json"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{want}");
    let url = format!("file://{}", world.server.display());
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123", "--repo", "o/r", "--branch", "main", "--sha", &world.ids[4], "--github-url", &url],
        &[],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, want);
    assert!(out.contains(&format!("gh workflow run ci.yml -f job=rust -f ref={}", world.ids[2])), "{out}");
    assert!(std::fs::read_dir(world.fake.join("tmp")).expect("read").next().is_none(), "the clone is removed");
}

#[cfg(unix)]
#[test]
fn main_fetch_reads_every_page_of_the_jobs() {
    let world = fetch_world("fetch_pages", &["111 rust\n", "222 policy\n"], "", false, &[("111", RED_LOG), ("222", "error: boom\n")]);
    std::fs::write(world.fake.join("greens"), format!("{}\n", world.ids[0])).expect("write");
    std::fs::write(world.fake.join("prs.json"), merged_prs_json(&world.ids, &["rust", "policy"])).expect("write");
    let url = format!("file://{}", world.server.display());
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123", "--repo", "o/r", "--branch", "main", "--sha", &world.ids[4], "--github-url", &url],
        &[],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(
        out.contains("### rust") && out.contains("-f job=rust") && out.contains("### policy") && out.contains("-f job=policy"),
        "{out}"
    );
    let calls = std::fs::read_to_string(world.fake.join("calls")).expect("read");
    assert!(calls.contains("--paginate") && calls.contains("actions/runs/123/jobs"), "{calls}");
    assert_eq!(calls.matches("actions/jobs/111/logs").count(), 1, "{calls}");
    assert_eq!(calls.matches("actions/jobs/222/logs").count(), 1, "{calls}");
}

#[cfg(unix)]
#[test]
fn main_fetch_joins_the_logs_of_jobs_with_one_name() {
    // The halves of a matrix, when the tests of one failed and the other didn't compile.
    let world = fetch_world("fetch_same_name", &["111 rust\n222 rust\n"], "", false, &[("111", RED_LOG), ("222", PAIR_LOG)]);
    std::fs::write(world.fake.join("greens"), format!("{}\n", world.ids[0])).expect("write");
    std::fs::write(world.fake.join("prs.json"), merged_prs_json(&world.ids, &["rust"])).expect("write");
    let url = format!("file://{}", world.server.display());
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123", "--repo", "o/r", "--branch", "main", "--sha", &world.ids[4], "--github-url", &url],
        &[],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.matches("### rust\n").count() == 1 && out.contains("2 failed jobs have this name"), "{out}");
    let job = format!("gh workflow run ci.yml -f job=rust -f ref={}", world.ids[2]);
    assert!(out.contains(&format!("{job} -f test='binary_id(=fx::cli) & test(=aborts)'")), "{out}");
    assert!(out.contains(&format!("```bash\n{job}\n```")), "the half that didn't compile: {out}");
    assert!(out.contains("\n- `error[E0004]` at `app/src/lib.rs:4`:"), "{out}");
    // Each merge says once how the job passed.
    assert_eq!(out.matches("  - on pull request ").count(), 4, "{out}");
}

#[cfg(unix)]
#[test]
fn main_fetch_still_reports_when_a_log_is_missing() {
    let world = fetch_world("fetch_missing_log", &["111 rust\n222 policy\n"], "", false, &[("111", RED_LOG)]);
    std::fs::write(world.fake.join("greens"), format!("{}\n", world.ids[0])).expect("write");
    std::fs::write(world.fake.join("prs.json"), merged_prs_json(&world.ids, &["rust"])).expect("write");
    let url = format!("file://{}", world.server.display());
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123", "--repo", "o/r", "--branch", "main", "--sha", &world.ids[4], "--github-url", &url],
        &[],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.contains("::warning::no log of policy"), "{out}");
    assert!(out.contains("### rust") && out.contains("-f job=rust"), "{out}");
    assert!(!out.contains("-f job=policy"), "{out}");
}

#[cfg(unix)]
#[test]
fn main_fetch_warns_and_stops_without_a_green_push() {
    let world = fetch_world("fetch_no_green", &["111 rust\n"], "", false, &[("111", RED_LOG)]);
    // The run's own commit, and one the clone does not have: neither can be compared with.
    std::fs::write(world.fake.join("greens"), format!("{}\n{}\n", world.ids[4], "f".repeat(40))).expect("write");
    let url = format!("file://{}", world.server.display());
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123", "--repo", "o/r", "--branch", "main", "--sha", &world.ids[4], "--github-url", &url],
        &[],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "::warning::no green push to main to compare with\n");
}

#[cfg(unix)]
#[test]
fn main_fetch_appends_its_report_to_the_step_summary() {
    let world = fetch_world("fetch_summary", &["111 rust\n"], "", false, &[("111", RED_LOG)]);
    std::fs::write(world.fake.join("greens"), format!("{}\n", world.ids[0])).expect("write");
    std::fs::write(world.fake.join("prs.json"), merged_prs_json(&world.ids, &["rust"])).expect("write");
    let summary = world.root.join("summary.md");
    std::fs::write(&summary, "earlier\n").expect("write");
    let url = format!("file://{}", world.server.display());
    let sha = world.ids[4].clone();
    let summary = summary.to_str().expect("path").to_owned();
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123"],
        &[
            ("GITHUB_REPOSITORY", "o/r"),
            ("BRANCH", "main"),
            ("GITHUB_SHA", &sha),
            ("GITHUB_SERVER_URL", &url),
            ("GITHUB_WORKFLOW_REF", "o/r/.github/workflows/custom.yml@refs/heads/main"),
            ("GITHUB_STEP_SUMMARY", &summary),
        ],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.contains("gh workflow run custom.yml -f job=rust"), "{out}");
    assert_eq!(std::fs::read_to_string(&summary).expect("read"), format!("earlier\n{out}"));
}

#[cfg(unix)]
#[test]
fn main_fetch_warns_on_another_branch() {
    let world = fetch_world("fetch_other_branch", &["111 rust\n"], "", false, &[("111", RED_LOG)]);
    let url = format!("file://{}", world.server.display());
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123", "--repo", "o/r", "--branch", "main", "--sha", &world.ids[4], "--github-url", &url],
        &[("GITHUB_REF", "refs/pull/1/merge")],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "::warning title=red-main::this is refs/pull/1/merge and not main, so there is no report\n");
    assert!(!world.fake.join("calls").exists(), "gh is not asked on another branch");
}

#[cfg(unix)]
#[test]
fn main_fetch_defaults_the_workflow_to_the_runs_path() {
    let world = fetch_world("fetch_run_workflow", &["111 rust\n"], "", false, &[("111", RED_LOG)]);
    std::fs::write(world.fake.join("greens"), format!("{}\n", world.ids[0])).expect("write");
    std::fs::write(world.fake.join("prs.json"), merged_prs_json(&world.ids, &["rust"])).expect("write");
    std::fs::write(world.fake.join("run.json"), "{\"path\":\".github/workflows/bazel.yml\"}\n").expect("write");
    let url = format!("file://{}", world.server.display());
    let (code, out, err) = fetch_run(
        &world,
        &["main", "--fetch", "123", "--repo", "o/r", "--branch", "main", "--sha", &world.ids[4], "--github-url", &url],
        &[],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.contains("gh workflow run bazel.yml -f job=rust"), "{out}");
    let calls = std::fs::read_to_string(world.fake.join("calls")).expect("read");
    assert!(calls.contains("actions/workflows/bazel.yml/runs"), "{calls}");
    assert!(!calls.contains("actions/workflows/ci.yml/runs"), "{calls}");
}

#[cfg(unix)]
#[test]
fn main_fetch_refuses_what_it_cannot_name() {
    let world = fetch_world("fetch_missing", &["111 rust\n"], "", false, &[("111", RED_LOG)]);
    let sha = world.ids[4].clone();
    for (args, want) in [
        (vec!["main", "--fetch", "123"], "--repo ($GITHUB_REPOSITORY), --branch ($BRANCH), --sha ($GITHUB_SHA)"),
        (vec!["main", "--fetch", "123", "--branch", "main", "--sha", &sha], "--repo ($GITHUB_REPOSITORY)"),
        (vec!["main", "--fetch", "123", "--repo", "o/r", "--sha", &sha], "--branch ($BRANCH)"),
        (vec!["main", "--fetch", "123", "--repo", "o/r", "--branch", "main"], "--sha ($GITHUB_SHA)"),
        (vec!["main", "--fetch", "abc", "--repo", "o/r", "--branch", "main", "--sha", &sha], "not a run id"),
        (vec!["main", "--fetch", "12x", "--repo", "o/r", "--branch", "main", "--sha", &sha], "not a run id"),
    ] {
        let (code, out, err) = fetch_run(&world, &args, &[]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}");
        assert!(err.contains(want), "{args:?}: {err}");
    }
    for args in [
        vec!["main", "--fetch", "123", "--base", &sha],
        vec!["main", "--fetch", "123", "--head", &sha],
        vec!["main", "--fetch", "123", "--log", "rust=x"],
        vec!["main", "--fetch", "123", "--prs", "prs.json"],
    ] {
        let (code, out, _) = fetch_run(&world, &args, &[]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn cargo_settings_can_be_behind_a_link() {
    use std::os::unix::fs::symlink;
    let root = workspace("crates_settings_link", "nothing = ['**']\n[check.app]\ncrates = ['app']\n");
    write(&root, "conf/cargo/config.toml", "");
    symlink("conf/cargo", root.join(".cargo")).expect("link");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "link"]);
    assert_eq!(ci_verdict_err(&root, &["plan", "--base", "HEAD"]).2, "");
    // What it leads to can be left out.
    write(&root, "conf/other", "");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "other"]);
    for left_out in ["!/conf/cargo/config.toml", "!/conf/"] {
        git(&root, &["sparse-checkout", "set", "--no-cone", "/*", left_out]);
        std::fs::create_dir_all(root.join("conf")).expect("mkdir");
        let (code, _, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD"]);
        assert!(code == Some(2) && err.contains("but the checkout doesn't"), "{left_out}: {err}");
    }
}

/// A workflows directory under `CARGO_TARGET_TMPDIR` holding `files`.
fn workflows_dir(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    for (file, text) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }
    root
}

/// This repository's own `ci` shape, in short.
const CI_SHAPE: &str = "\
on:
  push:
    branches: [main]
  pull_request:
  merge_group:
jobs:
  scope:
    runs-on: x
  rust:
    needs: scope
    runs-on: x
  policy:
    needs: scope
    runs-on: x
  ci:
    if: always()
    needs: [scope, rust, policy]
    runs-on: x
";

#[test]
fn workflows_passes_on_a_required_check_that_always_reports() {
    let dir = workflows_dir("workflows_good", &[("ci.yml", CI_SHAPE)]);
    let (code, out, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path")]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""), "{err}");
    // The default directory is `.github/workflows`.
    let root = workflows_dir("workflows_default", &[(".github/workflows/ci.yml", CI_SHAPE)]);
    assert_eq!(ci_verdict_err(&root, &["workflows"]), (Some(0), String::new(), String::new()));
}

#[test]
fn workflows_names_each_problem_and_a_dropped_need_turns_it_red() {
    // One `needs:` entry dropped from a workflow like this repository's own: red, naming it.
    let dropped = CI_SHAPE.replace(", policy]", "]");
    assert_ne!(dropped, CI_SHAPE);
    let dir = workflows_dir("workflows_dropped", &[("ci.yml", &dropped)]);
    let (code, out, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path")]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("ci-verdict workflows: ci.yml: job ci posts the required check ci but doesn't need policy"), "{err}");
    // A `.yaml` is judged alongside a `.yml`; another file in the directory is not a workflow.
    let bad = "on:\n  pull_request:\njobs:\n  ci:\n    runs-on: x\n";
    let dir = workflows_dir(
        "workflows_files",
        &[("a.yaml", bad), ("b.txt", bad), ("c.yml", "on: [pull_request, merge_group]\njobs:\n  ci:\n    runs-on: x\n")],
    );
    let (code, _, err) = ci_verdict_err(&dir, &["workflows", "--merge-queue", "--dir", dir.to_str().expect("path")]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("a.yaml posts") && !err.contains("b.txt"), "{err}");
    assert!(err.lines().all(|line| line.starts_with("ci-verdict workflows: ")), "{err}");
}

/// #95: without a merge queue no false finding, and with one the option finds it; the exit code and one line say which.
#[test]
fn workflows_asks_for_merge_group_only_with_a_merge_queue() {
    let plain = "on:\n  pull_request:\njobs:\n  ci:\n    runs-on: x\n";
    let other = "on:\n  pull_request:\njobs:\n  lint:\n    runs-on: x\n";
    let dir = workflows_dir("workflows_no_queue", &[("a.yml", plain), ("b.yaml", plain), ("c.yml", CI_SHAPE), ("d.yml", other)]);
    let at = |args: &[&str]| ci_verdict_err(&dir, &[&["workflows", "--dir", dir.to_str().expect("path")], args].concat());
    let note = "ci-verdict workflows: not checked: merge_group, which these workflows with a required check don't run on: a.yml, b.yaml. In a merge queue the check would never come: if this repository has one, give --merge-queue\n";
    assert_eq!(at(&[]), (Some(0), String::new(), note.to_owned()));
    let (code, out, err) = at(&["--merge-queue"]);
    assert_eq!((code, out.as_str(), err.lines().count()), (Some(1), "", 2), "{err}");
    for file in ["a.yml", "b.yaml"] {
        assert!(err.contains(&format!("{file} posts the required check ci but doesn't run on merge_group: in a merge queue")), "{err}");
    }
    assert!(!err.contains("not checked"), "{err}");
    // The line comes beside a problem and beside a check nobody posts, and changes neither code.
    let (code, _, err) = at(&["--outside", "a.yml:ghost"]);
    assert!(code == Some(1) && err.ends_with(note), "{err}");
    let (code, _, err) = at(&["--required", "ci", "--required", "tset"]);
    assert!(code == Some(2) && err.ends_with(note), "{err}");
    // Nothing was left out where every workflow with a required check runs on merge_group.
    let dir = workflows_dir("workflows_queue_ready", &[("c.yml", CI_SHAPE), ("d.yml", other)]);
    for args in [&["workflows"][..], &["workflows", "--merge-queue"]] {
        assert_eq!(
            ci_verdict_err(&dir, &[args, &["--dir", dir.to_str().expect("path")]].concat()),
            (Some(0), String::new(), String::new())
        );
    }
}

/// rust-build's `dispatch.test.sh`, for its two workflows: one takes the dispatch and calls the other, so no run of some jobs
/// posts `ci`. The exit code says when one does.
#[test]
fn workflows_finds_a_dispatch_that_posts_the_required_check_only_when_asked() {
    let caller =
        "on:\n  workflow_dispatch:\n  repository_dispatch:\n    types: [ci]\njobs:\n  dispatch:\n    uses: ./.github/workflows/ci.yml\n";
    let itself = CI_SHAPE.replace("  merge_group:\n", "  merge_group:\n  workflow_dispatch:\n");
    assert_ne!(itself, CI_SHAPE);
    let open = "on: workflow_dispatch\njobs:\n  t:\n    name: ${{ inputs.name }}\n    runs-on: x\n";
    for (name, files, code, says) in [
        ("called", [("ci.yml", CI_SHAPE), ("ci-dispatch.yml", caller)], 0, ""),
        ("itself", [("ci.yml", &itself), ("ci-dispatch.yml", caller)], 1, "ci.yml runs on workflow_dispatch, and its job ci posts"),
        (
            "open",
            [("ci.yml", CI_SHAPE), ("open.yml", open)],
            2,
            "open.yml runs on workflow_dispatch, and it can't be told whether its job t",
        ),
    ] {
        let dir = workflows_dir(&format!("workflows_dispatch_{name}"), &files);
        let base = ["workflows", "--merge-queue", "--dir", dir.to_str().expect("path")];
        assert_eq!(ci_verdict_err(&dir, &base), (Some(0), String::new(), String::new()), "{name}");
        let (got, out, err) = ci_verdict_err(&dir, &[&base[..], &["--no-dispatch"]].concat());
        assert_eq!((got, out.as_str(), err.lines().count()), (Some(code), "", usize::from(code != 0)), "{name}: {err}");
        assert!(err.contains(says), "{name}: {err}");
    }
}

/// #104: exit 0, 1 or 2 by the value that the matrix gives the job with the required check.
#[test]
fn workflows_judges_continue_on_error_by_the_matrix_value() {
    let text = "on: [pull_request, merge_group]\njobs:\n  test:\n    name: test ${{ matrix.v }}\n    continue-on-error: ${{ matrix.may_fail }}\n    strategy:\n      matrix:\n        include:\n          - {v: a, may_fail: false}\n          - {v: b, may_fail: true}\n          - {v: c}\n    runs-on: x\n";
    let dir = workflows_dir("workflows_lenient", &[("w.yml", text)]);
    for (required, code, says) in [
        (&["test a"][..], 0, ""),
        (&["test b"], 1, "its failure wouldn't fail the run"),
        (&["test c"], 2, "can't tell whether a failure of job test, which posts the required check test c, would fail the run"),
        (&["test a", "test b", "test c"], 2, "wouldn't fail the run"),
    ] {
        let mut args = vec!["workflows", "--dir", dir.to_str().expect("path")];
        args.extend(required.iter().flat_map(|name| ["--required", name]));
        let (got, out, err) = ci_verdict_err(&dir, &args);
        assert_eq!((got, out.as_str(), err.is_empty()), (Some(code), "", code == 0), "{required:?}: {err}");
        assert!(err.contains(says), "{required:?}: {err}");
    }
}

/// #106: a needed job that may fail is a problem until `--outside` names it, and a step that may fail is a line.
#[test]
fn workflows_names_a_needed_job_and_a_step_that_may_fail() {
    let text = CI_SHAPE.replace("  rust:\n", "  rust:\n    continue-on-error: true\n");
    assert_ne!(text, CI_SHAPE);
    let text = format!("{text}    steps:\n      - {{name: report, run: x, continue-on-error: true}}\n");
    let dir = workflows_dir("workflows_may_fail", &[("ci.yml", &text)]);
    let at = |args: &[&str]| ci_verdict_err(&dir, &[&["workflows", "--dir", dir.to_str().expect("path")], args].concat());
    let note = "ci-verdict workflows: not checked: ci.yml: step 1 of job ci (report) has continue-on-error: true, so its failure doesn't fail the job, which posts the required check ci. Fine for a step that is only advice, or whose outcome a later step reads\n";
    let (code, out, err) = at(&[]);
    assert_eq!((code, out.as_str(), err.lines().count()), (Some(1), "", 2), "{err}");
    assert!(err.starts_with("ci-verdict workflows: ci.yml: job ci posts the required check ci and needs rust, which has"), "{err}");
    assert!(err.ends_with(note), "{err}");
    assert_eq!(at(&["--outside", "ci.yml:rust"]), (Some(0), String::new(), note.to_owned()));
}

#[test]
fn workflows_cannot_decide_without_workflows_to_read() {
    let dir = workflows_dir("workflows_unreadable", &[("w.yml", "on: [pull_request\n")]);
    let at = dir.to_str().expect("path").to_owned();
    let gone = dir.join("gone").to_str().expect("path").to_owned();
    for args in [
        vec!["workflows", "--dir", gone.as_str()],
        vec!["workflows", "--dir", at.as_str(), "--outside", "w.yml"],
        vec!["workflows", "--dir", at.as_str(), "--outside", ":lint"],
        vec!["workflows", "--dir", at.as_str(), "--outside", "w.yml:"],
        vec!["workflows", "--dir", at.as_str(), "--required", ""],
    ] {
        let (code, out, _) = ci_verdict_err(&dir, &args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}");
    }
    // The unparsable file itself, an empty directory, and a workflow that is a directory.
    let (code, _, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path")]);
    assert!(code == Some(2) && err.contains("w.yml") && err.contains("can't be read"), "{err}");
    let empty = workflows_dir("workflows_empty", &[]);
    assert_eq!(ci_verdict_err(&empty, &["workflows", "--dir", empty.to_str().expect("path")]).0, Some(2));
    let dir = workflows_dir("workflows_is_a_dir", &[]);
    std::fs::create_dir_all(dir.join("w.yml")).expect("mkdir");
    assert_eq!(ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path")]).0, Some(2));
}

#[test]
fn workflows_required_and_outside_come_from_the_command_line() {
    // A check that is not the default `ci`.
    let gate = "on:\n  push:\njobs:\n  gate:\n    runs-on: x\n";
    let dir = workflows_dir("workflows_gate", &[("w.yml", gate)]);
    let at = |args: &[&str]| ci_verdict_err(&dir, &[&["workflows", "--dir", dir.to_str().expect("path")], args].concat());
    let (code, _, err) = at(&[]);
    assert!(code == Some(2) && err.contains("posts the required check ci (the default"), "no job posts ci: {err}");
    let (code, _, err) = at(&["--required", "gate"]);
    assert!(code == Some(1) && err.contains("the required check gate"), "{err}");
    // A required check no job posts outweighs one that might not report: exit 2, with both named.
    let (code, _, err) = at(&["--required", "ci", "--required", "gate"]);
    assert!(code == Some(2) && err.contains("the required check gate") && err.contains("the required check ci,"), "{err}");
    assert_eq!(at(&["--required", "gate", "--required", "gate"]).2.matches("doesn't run on").count(), 1);

    // A job left out with `--outside`, and one named that isn't there.
    let text = "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  lint:\n    runs-on: x\n  ci:\n    if: always()\n    needs: [test]\n    runs-on: x\n";
    let dir = workflows_dir("workflows_outside", &[("w.yml", text)]);
    let at = |args: &[&str]| ci_verdict_err(&dir, &[&["workflows", "--dir", dir.to_str().expect("path")], args].concat());
    let (code, _, err) = at(&[]);
    assert!(code == Some(1) && err.contains("doesn't need lint"), "{err}");
    assert_eq!(at(&["--outside", "w.yml:lint"]), (Some(0), String::new(), String::new()));
    for outside in ["w.yml:ghost", "absent.yml:ghost"] {
        let (code, _, err) = at(&["--outside", outside]);
        assert!(code == Some(1) && err.contains("--outside") && err.contains("doesn't have"), "{outside}: {err}");
    }

    // The help says what each `--outside` is.
    let (code, out, _) = ci_verdict_err(&dir, &["workflows", "--help"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("--outside") && out.contains("deliberately left out") && out.contains("with its reason"), "{out}");
}

#[test]
fn workflows_a_required_check_no_job_posts_is_never_a_pass() {
    let dir = workflows_dir("workflows_misspelled", &[("ci.yml", CI_SHAPE)]);
    let at = |args: &[&str]| ci_verdict_err(&dir, &[&["workflows", "--dir", dir.to_str().expect("path")], args].concat());
    // A misspelled name: exit 2, naming it, and saying nothing was judged for it.
    let (code, out, err) = at(&["--required", "tset"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("ci-verdict workflows: ") && err.contains("no job of these workflows posts the required check tset,"), "{err}");
    assert!(err.contains("nothing was judged for it") && err.contains("GitHub App"), "{err}");
    // The right name passes, and so does the default `ci` when a job posts it.
    assert_eq!(at(&["--required", "ci"]), (Some(0), String::new(), String::new()));
    assert_eq!(at(&[]), (Some(0), String::new(), String::new()));
    // A name only one of several is: the other is still named.
    let (code, _, err) = at(&["--required", "ci", "--required", "tset"]);
    assert!(code == Some(2) && err.contains("check tset,") && !err.contains("check ci"), "{err}");

    // The default `ci`, where no job posts it: exit 2, saying it is the default.
    let gate = "on: [pull_request, merge_group]\njobs:\n  gate:\n    runs-on: x\n";
    let dir = workflows_dir("workflows_no_default", &[("w.yml", gate)]);
    let (code, _, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path")]);
    assert!(code == Some(2) && err.contains("required check ci (the default: name yours with --required)"), "{err}");

    // A repository with no workflows: the default directory isn't there, or is empty.
    let root = workflows_dir("workflows_no_repo_workflows", &[("README.md", "")]);
    let (code, out, err) = ci_verdict_err(&root, &["workflows"]);
    assert!(code == Some(2) && out.is_empty() && err.contains(".github/workflows"), "{err}");
    std::fs::create_dir_all(root.join(".github/workflows")).expect("mkdir");
    let (code, _, err) = ci_verdict_err(&root, &["workflows", "--required", "tset"]);
    assert!(code == Some(2) && err.contains("no workflows"), "{err}");
}

#[test]
fn workflows_judges_each_check_a_matrix_job_posts() {
    // The matrix of #94: `Linux / test` is posted by `test`, whose `if:` can skip it.
    let matrix = "on: [pull_request, merge_group]\njobs:\n  test:\n    name: ${{ matrix.os }} / test\n    if: github.event_name == 'pull_request'\n    strategy:\n      matrix:\n        os: [Linux]\n    runs-on: x\n";
    let dir = workflows_dir("workflows_matrix_94", &[("m.yml", matrix)]);
    let at = |required: &str| ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path"), "--required", required]);
    let (code, out, err) = at("Linux / test");
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(
        err.contains(
            "m.yml: job test posts the required check Linux / test, but its if: (github.event_name == 'pull_request') can skip it"
        ),
        "{err}"
    );
    // The name as written is the check GitHub posts when it skips the job.
    let (code, _, err) = at("${{ matrix.os }} / test");
    assert!(code == Some(1) && err.contains("can skip it, and a skipped check counts as passing"), "{err}");
    // Without the `if:` it always reports.
    let fixed = matrix.replace("    if: github.event_name == 'pull_request'\n", "");
    let dir = workflows_dir("workflows_matrix_94_fixed", &[("m.yml", &fixed)]);
    let (code, _, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path"), "--required", "Linux / test"]);
    assert_eq!(code, Some(0), "{err}");
    // It is never skipped now, so nothing posts the name as written, and nothing is unknown.
    let (code, _, err) =
        ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path"), "--required", "${{ matrix.os }} / test"]);
    assert!(code == Some(2) && err.contains("no job of these workflows posts the required check ${{ matrix.os }} / test"), "{err}");
}

#[test]
fn workflows_cannot_tell_when_a_job_names_its_check_only_when_it_runs() {
    // A matrix only GitHub expands, and a reusable workflow: no job is named `Linux / test` as
    // written, but one could post it.
    let matrix = "on: [pull_request, merge_group]\njobs:\n  test:\n    name: ${{ matrix.os }} / test\n    if: github.event_name == 'pull_request'\n    strategy:\n      matrix: ${{ fromJSON(inputs.matrix) }}\n    runs-on: x\n";
    let called = "on: [pull_request, merge_group]\njobs:\n  call:\n    uses: other/repo/.github/workflows/w.yml@v1\n";
    for (file, text, why) in [
        ("m.yml", matrix, "m.yml job test (its matrix can't be expanded here: the matrix is an expression)"),
        ("c.yml", called, "c.yml job call (it calls a reusable workflow"),
    ] {
        let dir = workflows_dir("workflows_cannot_tell", &[(file, text)]);
        let (code, out, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path"), "--required", "Linux / test"]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
        assert!(
            err.contains("can't tell whether a job of these workflows posts the required check Linux / test") && err.contains(why),
            "{err}"
        );
        assert!(!err.contains("no job of these workflows posts"), "{err}");
    }
}

#[test]
fn workflows_a_matrix_or_a_reusable_workflow_called_ci_does_not_post_ci() {
    // GitHub names these `ci (a)` and `ci / <called job>`, so nobody posts `ci`.
    for job in ["  ci:\n    uses: ./.github/workflows/called.yml\n", "  t:\n    name: ci\n    uses: o/r/.github/workflows/w.yml@v1\n"] {
        let text = format!("on: [pull_request, merge_group]\njobs:\n{job}");
        let dir = workflows_dir("workflows_called_ci", &[("w.yml", &text)]);
        let (code, _, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path")]);
        assert!(code == Some(2) && err.contains("can't tell whether") && err.contains("required check ci "), "{text}{err}");
    }
    // A matrix's names are known: `ci (a)` and `ci (b)` are posted, `ci` is not.
    for job in [
        "  ci:\n    strategy:\n      matrix:\n        os: [a, b]\n    runs-on: x\n",
        "  t:\n    name: ci\n    strategy:\n      matrix:\n        os: [a, b]\n    runs-on: x\n",
    ] {
        let text = format!("on: [pull_request, merge_group]\njobs:\n{job}");
        let dir = workflows_dir("workflows_matrix_ci", &[("w.yml", &text)]);
        let (code, _, err) = ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path")]);
        assert!(code == Some(2) && err.contains("no job of these workflows posts the required check ci "), "{text}{err}");
        let (code, _, err) =
            ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path"), "--required", "ci (a)", "--required", "ci (b)"]);
        assert_eq!(code, Some(0), "{text}{err}");
    }
}

/// #118: two required checks that stand alone were told to need each other, which would make a cycle.
#[test]
fn workflows_does_not_ask_two_required_checks_to_need_each_other() {
    let text = "on: [pull_request, merge_group]\njobs:\n  fmt:\n    runs-on: x\n  clippy:\n    runs-on: x\n";
    let dir = workflows_dir("workflows_alone", &[("ci.yml", text)]);
    let at = |args: &[&str]| ci_verdict_err(&dir, &[&["workflows", "--dir", dir.to_str().expect("path")], args].concat());
    assert_eq!(at(&["--required", "fmt", "--required", "clippy"]), (Some(0), String::new(), String::new()));
    let (code, _, err) = at(&["--required", "fmt"]);
    assert!(code == Some(1) && err.contains("job fmt posts the required check fmt but doesn't need clippy"), "{err}");
}

/// #118: a job counts as turning its check red only if no job of any workflow posts, or may post, that check too.
#[test]
fn workflows_names_a_job_whose_check_another_workflow_posts_too() {
    let a = "on: [pull_request, merge_group]\njobs:\n  fmt:\n    runs-on: x\n  ci:\n    runs-on: x\n";
    let other = |job: &str| format!("on: [pull_request, merge_group]\njobs:\n{job}");
    let run = |a: &str, b: &str| {
        let dir = workflows_dir("workflows_shared", &[("a.yml", a), ("b.yml", b)]);
        ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path"), "--required", "ci", "--required", "fmt"])
    };
    let line = "a.yml: job ci posts the required check ci but doesn't need fmt";
    let (code, _, err) = run(a, &other("  fmt:\n    runs-on: x\n"));
    assert!(code == Some(1) && err.contains(line), "{err}");
    assert_eq!(run(a, &other("  lint:\n    runs-on: x\n")).0, Some(0));
    // Nor does it see for another job that it needs.
    let needing = "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  fmt:\n    if: always()\n    needs: test\n    runs-on: x\n  ci:\n    runs-on: x\n";
    assert_eq!(run(needing, &other("  lint:\n    runs-on: x\n")).0, Some(0));
    let (code, _, err) = run(needing, &other("  fmt:\n    runs-on: x\n"));
    assert!(code == Some(1) && err.contains("job ci posts the required check ci but doesn't need test"), "{err}");
    // One that may post it, in another workflow or in this one: can't tell.
    let maybe = |name: &str| format!("  x:\n    name: {name}\n    strategy:\n      matrix: ${{{{ fromJSON(vars.M) }}}}\n    runs-on: x\n");
    let same = format!(
        "{}  ci:\n    if: always()\n    needs: x\n    runs-on: x\n",
        a.replace("  ci:\n    runs-on: x\n", &maybe("${{ matrix.n }}"))
    );
    for (a, b) in [(a, other(&maybe("${{ matrix.n }}"))), (same.as_str(), other("  lint:\n    runs-on: x\n"))] {
        let (code, _, err) = run(a, &b);
        assert!(code == Some(2) && err.contains("a.yml: can't tell whether a failure of job fmt turns a required check red"), "{err}");
    }
    // A name that can't be `fmt` leaves nothing open.
    assert_eq!(run(a, &other(&maybe("test ${{ matrix.n }}"))).0, Some(0));
}

/// Another job may post a required check when an expression in its name is empty, when it calls a workflow for each job of
/// a matrix, when it is skipped, or when its name differs only in case or outer spaces: can't tell, never a pass.
#[test]
fn workflows_cannot_tell_when_another_job_may_post_a_required_check() {
    let run = |check: &str, other: &str| {
        let head = "on: [pull_request, merge_group]\njobs:\n";
        let a = format!("{head}  own:\n    name: {check}\n    runs-on: x\n  ci:\n    runs-on: x\n");
        let dir = workflows_dir("workflows_may_post", &[("a.yml", &a), ("b.yml", &format!("{head}{other}"))]);
        ci_verdict_err(&dir, &["workflows", "--dir", dir.to_str().expect("path"), "--required", "ci", "--required", check])
    };
    let named = |name: &str| {
        format!("  x:\n    name: {name}\n    strategy:\n      matrix:\n        n: ['', nightly]\n        v: [1, 2]\n    runs-on: x\n")
    };
    let called = "  build:\n    strategy:\n      matrix:\n        v: [1, 2]\n    uses: ./.github/workflows/w.yml\n";
    let skipped = "  fmt:\n    if: github.actor == 'x'\n    strategy:\n      matrix:\n        v: [1, 2]\n    runs-on: x\n";
    for (check, other) in [
        ("fmt", named("fmt ${{ matrix.n }}")),
        ("fmt", named("${{ matrix.n }} fmt")),
        ("build (1) / fmt", called.to_owned()),
        ("build (1) / inner (2) / fmt", called.to_owned()),
        ("fmt", skipped.to_owned()),
        ("fmt", "  Fmt:\n    runs-on: x\n".to_owned()),
        ("fmt", "  x:\n    name: 'fmt '\n    runs-on: x\n".to_owned()),
    ] {
        let (code, out, err) = run(check, &other);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{check}\n{other}{err}");
        assert!(err.contains("a.yml: can't tell whether a failure of job own turns a required check red"), "{check}\n{other}{err}");
    }
    // A name that differs otherwise is a clean pass.
    for (check, other) in [
        ("fmt", "  lint:\n    runs-on: x\n".to_owned()),
        ("fmt", named("test ${{ matrix.n }}")),
        ("fmt", called.to_owned()),
        ("test (1) / fmt", called.to_owned()),
    ] {
        assert_eq!(run(check, &other), (Some(0), String::new(), String::new()), "{check}\n{other}");
    }
}

/// #123: the check GitHub posts for a skipped matrix job has spaces in its expression, also where the file has none.
#[test]
fn workflows_knows_a_skipped_matrix_job_by_the_name_github_posts() {
    let text = "on: [pull_request, merge_group]\njobs:\n  test:\n    name: t (${{matrix.shard}})\n    if: github.event_name == 'pull_request'\n    strategy:\n      matrix:\n        shard: [1, 2]\n    runs-on: x\n";
    let dir = workflows_dir("workflows_skipped_name", &[("ci.yml", text)]);
    let args = ["workflows", "--dir", dir.to_str().expect("path"), "--required", "t (${{ matrix.shard }})"];
    let (code, _, err) = ci_verdict_err(&dir, &args);
    assert!(code == Some(1) && err.contains("can skip it, and a skipped check counts as passing"), "{err}");
}

/// #119: a required check that only GitHub knows the poster of gets one answer, that this can't be told.
#[test]
fn workflows_gives_one_answer_for_a_job_whose_checks_are_not_known() {
    let text = "on: [pull_request, merge_group]\njobs:\n  build:\n    name: Build\n    strategy:\n      matrix: ${{ fromJSON(vars.MATRIX) }}\n    runs-on: x\n  fmt:\n    runs-on: x\n";
    let dir = workflows_dir("workflows_one_answer", &[("w.yml", text)]);
    let args = ["workflows", "--dir", dir.to_str().expect("path"), "--required", "Build"];
    let (code, out, err) = ci_verdict_err(&dir, &args);
    assert_eq!((code, out.as_str(), err.lines().count()), (Some(2), "", 1), "{err}");
    assert!(err.contains("can't tell whether a job of these workflows posts the required check Build"), "{err}");
    // Where another workflow surely posts it, what is wrong if this job does too is still exit 2.
    std::fs::write(dir.join("a.yml"), "on: [pull_request, merge_group]\njobs:\n  Build:\n    runs-on: x\n").expect("write");
    let (code, out, err) = ci_verdict_err(&dir, &args);
    assert_eq!((code, out.as_str(), err.lines().count()), (Some(2), "", 1), "{err}");
    assert!(err.contains("w.yml: can't tell whether job build posts the required check Build"), "{err}");
}

#[test]
fn workflows_help_gives_the_exit_codes() {
    let (code, out, _) = ci_verdict_err(Path::new(env!("CARGO_TARGET_TMPDIR")), &["workflows", "--help"]);
    assert_eq!(code, Some(0), "{out}");
    let codes = out.split_once("Exit codes:").map_or_default(|(_, codes)| codes.split_whitespace().collect::<Vec<_>>().join(" "));
    for part in [
        "0 every required check is posted",
        "1 one might not report",
        "2 a directory or workflow can't be read",
        "misspelled name",
        "can't be told",
        "`not checked:` changes no exit code",
    ] {
        assert!(codes.contains(part), "no {part:?} in: {out}");
    }
}

/// `plan` with `GITHUB_JOB` and `GITHUB_WORKFLOW_REF` set, and the rest of the GitHub environment cleared.
fn ci_verdict_job(root: &Path, args: &[&str], job: &str, workflow_ref: &str) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(args)
        .current_dir(root)
        .env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_EVENT_NAME")
        .env_remove("GITHUB_EVENT_PATH")
        .env("GITHUB_JOB", job)
        .env("GITHUB_WORKFLOW_REF", workflow_ref)
        .output()
        .expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

const WORKFLOW_REF: &str = "o/r/.github/workflows/ci.yml@refs/pull/1/merge";

/// A repository whose `ci.yml` has jobs `a` and `b`, and a second commit editing only `b`'s block.
fn workflow_repo(name: &str, config: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".github/workflows")).expect("mkdir");
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("ci-verdict.toml"), config).expect("write");
    let workflow = "on:\n  pull_request:\njobs:\n  a:\n    runs-on: x\n  b:\n    runs-on: x\n";
    std::fs::write(root.join(".github/workflows/ci.yml"), workflow).expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "one"]);
    std::fs::write(root.join(".github/workflows/ci.yml"), workflow.replace("  b:\n    runs-on: x", "  b:\n    runs-on: y")).expect("write");
    git(&root, &["commit", "-qam", "two"]);
    root
}

#[test]
fn a_workflow_edit_outside_a_jobs_block_is_not_its_input() {
    let config =
        "[check.a]\npaths = ['.github/workflows/ci.yml']\n[check.b]\npaths = ['.github/workflows/ci.yml']\n[check.typos]\nalways = true\n";
    let root = workflow_repo("workflow_scoped", config);
    // The edit is in `b`'s block: not an input of `a`, and the reason says so on stderr.
    let (code, out, err) = ci_verdict_job(&root, &["plan", "--base", "HEAD^", "--check", "a"], "a", WORKFLOW_REF);
    assert_eq!((code, out.as_str()), (Some(0), "a=false\n"), "{err}");
    assert!(
        err.contains("ci-verdict: .github/workflows/ci.yml changed outside job a's block and the blocks it needs: not its input\n"),
        "{err}"
    );
    assert!(err.contains("ci-verdict: a: only .github/workflows/ci.yml changed, outside job a's block"), "{err}");
    // The same edit is an input of `b`.
    let (code, out, err) = ci_verdict_job(&root, &["plan", "--base", "HEAD^", "--check", "b"], "b", WORKFLOW_REF);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "b=true\n", "ci-verdict: b: .github/workflows/ci.yml changed\n"));
    // As the only change, the plan is only the always checks.
    let (code, out, _) = ci_verdict_job(&root, &["plan", "--base", "HEAD^"], "a", WORKFLOW_REF);
    assert_eq!(code, Some(0));
    let plan: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(plan["checks"]["a"]["run"], false, "{out}");
    assert_eq!(plan["checks"]["b"]["run"], false, "{out}");
    assert_eq!(plan["checks"]["typos"]["run"], true, "{out}");
    // `--each` gives the scoped-out file that plan too.
    let (code, out, _) = ci_verdict_job(&root, &["plan", "--base", "HEAD^", "--each"], "a", WORKFLOW_REF);
    assert_eq!(code, Some(0));
    let line: serde_json::Value = serde_json::from_str(out.lines().next().expect("one line")).expect("json");
    assert_eq!(line["path"], ".github/workflows/ci.yml", "{out}");
    assert_eq!(line["checks"]["a"]["run"], false, "{out}");
    assert_eq!(line["checks"]["typos"]["run"], true, "{out}");
    assert!(line["checks"]["typos"]["why"].as_str().expect("why").contains("outside job a's block"), "{out}");
    // Without the job, or of another workflow, nothing is scoped.
    for (job, reference) in [("", WORKFLOW_REF), ("a", ""), ("a", "o/r/.github/workflows/other.yml@refs/pull/1/merge")] {
        let (code, out, _) = ci_verdict_job(&root, &["plan", "--base", "HEAD^", "--check", "a"], job, reference);
        assert_eq!((code, out.as_str()), (Some(0), "a=true\n"), "job {job:?} ref {reference:?}");
    }
}

#[test]
fn a_workflow_reader_is_never_scoped() {
    let config =
        "workflow_readers = ['a']\n[check.a]\npaths = ['.github/workflows/ci.yml']\n[check.b]\npaths = ['.github/workflows/ci.yml']\n";
    let root = workflow_repo("workflow_reader", config);
    let (code, out, err) = ci_verdict_job(&root, &["plan", "--base", "HEAD^", "--check", "a"], "a", WORKFLOW_REF);
    assert_eq!((code, out.as_str()), (Some(0), "a=true\n"), "{err}");
    assert!(!err.contains("changed outside job"), "{err}");
}

#[test]
fn strict_refuses_a_file_without_a_rule_before_any_scoping() {
    let config = "strict = true\n[check.typos]\nalways = true\n";
    let root = workflow_repo("workflow_strict", config);
    let (code, out, err) = ci_verdict_job(&root, &["plan", "--base", "HEAD^", "--check", "typos"], "a", WORKFLOW_REF);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains(".github/workflows/ci.yml"), "{err}");
}

#[test]
fn contains_reads_the_changed_files_in_a_repository() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("contains_e2e");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).expect("mkdir");
    git(&root, &["init", "-q"]);
    let config = "[check.rust]\npaths = ['**/*.rs']\n[check.loom]\npaths = ['Cargo.lock']\ncontains = ['cfg(loom)']\n";
    std::fs::write(root.join("ci-verdict.toml"), config).expect("write");
    std::fs::write(root.join("src/a.rs"), "fn a() {}\n").expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "one"]);
    std::fs::write(root.join("src/a.rs"), "#[cfg(loom)]\nfn a() {}\n").expect("write");
    git(&root, &["commit", "-qam", "loom"]);
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "loom", "--check", "rust"]);
    assert_eq!((code, out.as_str()), (Some(0), "loom=true\nrust=true\n"), "{err}");
    assert!(err.contains("ci-verdict: loom: src/a.rs contains `cfg(loom)`\n"), "{err}");
    // Without the needle the check does not run, though the file still changed.
    std::fs::write(root.join("src/a.rs"), "// no loom here\nfn a() {}\n").expect("write");
    git(&root, &["commit", "-qam", "plain"]);
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "loom", "--check", "rust"]);
    assert_eq!((code, out.as_str()), (Some(0), "loom=false\nrust=true\n"), "{err}");
    // `--paths` reads the work tree too, committed or not.
    assert_eq!(plan_paths(&root, "src/a.rs\n", &["--check", "loom"], None).1, "loom=false\n");
    std::fs::write(root.join("src/a.rs"), "#[cfg(loom)]\nfn a() {}\n").expect("write");
    assert_eq!(plan_paths(&root, "src/a.rs\n", &["--check", "loom"], None).1, "loom=true\n");
    // A deleted file holds nothing.
    std::fs::remove_file(root.join("src/a.rs")).expect("remove");
    assert_eq!(plan_paths(&root, "src/a.rs\n", &["--check", "loom"], None).1, "loom=false\n");
    // A file a sparse checkout leaves out is absent but not deleted: it runs the check.
    git(&root, &["restore", "src/a.rs"]);
    git(&root, &["sparse-checkout", "set", "--no-cone", "/*", "!/src/"]);
    assert!(!root.join("src/a.rs").exists());
    assert_eq!(plan_paths(&root, "src/a.rs\n", &["--check", "loom"], None).1, "loom=true\n");
    git(&root, &["sparse-checkout", "disable"]);
}

#[cfg(unix)]
struct ExplainWorld {
    root: PathBuf,
    ids: Vec<String>,
    side: String,
    bin: PathBuf,
    fake: PathBuf,
}

#[cfg(unix)]
fn explain_world(name: &str) -> ExplainWorld {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let root = tmp.join(name);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(tmp.join(format!("{name}_server")));
    let _ = std::fs::remove_dir_all(tmp.join(format!("{name}_fake")));
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q", "-b", "main"]);
    let commit_at = |root: &Path, subject: &str, date: &str| -> String {
        git(root, &["add", "-A"]);
        let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"];
        let out = Command::new("git")
            .args(id)
            .args(["commit", "-qm", subject])
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .current_dir(root)
            .output()
            .expect("git commit");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(root).output().expect("git");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let workflow = "on: push\nenv:\n  CARGO_TERM_COLOR: always\njobs:\n  test:\n    runs-on: ubuntu-latest\n    env:\n      PBT_SEED: \"42\"\n      RELEASE: ${{ steps.changes.outputs.release }}\n      EVENT: push\n    steps:\n      - run: cargo nextest run --locked\n  static:\n    runs-on: ubuntu-latest\n    env:\n      EVENT: push\n    steps:\n      - run: scripts/lint.sh\n  integration:\n    runs-on: ubuntu-latest\n    services:\n      postgres:\n        image: postgres\n";
    let config = "[check.rust]\npaths = ['**/*.rs']\n\n[[replay]]\njob = 'ci/test'\ncopy = ['PBT_SEED']\nignore = ['EVENT', 'RELEASE']\n\n[[replay]]\njob = 'ci/static'\nignore = ['EVENT']\n";
    write(&root, ".github/workflows/ci.yml", workflow);
    write(&root, "ci-verdict.toml", config);
    write(&root, "state", "ok\n");
    write(&root, "src/lib.rs", "fn a() {}\n\n");
    let mut ids = vec![commit_at(&root, "base", "2026-12-01T00:00:00Z")];
    write(&root, "one", "one\n");
    ids.push(commit_at(&root, "one (#1)", "2026-12-02T00:00:00Z"));
    write(&root, "src/lib.rs", "fn a() {}\nlet x = env!(\"X\");\n");
    ids.push(commit_at(&root, "two (#2)", "2026-12-03T00:00:00Z"));
    write(&root, "state", "bad\n");
    write(&root, "src/test.rs", "#[test]\nfn wanted_test() {}\n");
    write(&root, "crates/demo/Cargo.toml", "\n");
    ids.push(commit_at(&root, "three (#3)", "2026-12-04T00:00:00Z"));
    write(&root, "one", "four\n");
    ids.push(commit_at(&root, "four (#4)", "2026-12-05T00:00:00Z"));
    git(&root, &["checkout", "-q", "-b", "side"]);
    write(&root, "one", "side\n");
    git(&root, &["commit", "-qam", "side"]);
    let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().expect("git");
    let side = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    git(&root, &["checkout", "-q", "main"]);
    let server = tmp.join(format!("{name}_server"));
    std::fs::create_dir_all(server.join("o")).expect("mkdir");
    git(&root, &["clone", "-q", "--bare", ".", server.join("o/r").to_str().expect("path")]);
    let fake = tmp.join(format!("{name}_fake"));
    let _ = std::fs::remove_dir_all(&fake);
    let bin = fake.join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    std::fs::create_dir_all(fake.join("tmp")).expect("mkdir");
    let mut gh = format!("#!/bin/sh\ndir='{}'\necho \"$*\" >> \"$dir/calls\"\n", fake.display());
    gh += r#"jobid=""; runid=""
for a in "$@"; do
  case "$a" in
  *"/actions/jobs/"*"/logs"*) rest=${a##*/actions/jobs/}; jobid=${rest%%/*} ;;
  *"/actions/runs/"*"/jobs"*) rest=${a##*/actions/runs/}; runid=${rest%%/*} ;;
  esac
done
case "$*" in
*"/commits/"*"/pulls"*) cat "$dir/pulls.json" ;;
*"/actions/jobs/"*"/logs"*) if [ -f "$dir/log-$jobid" ]; then cat "$dir/log-$jobid"; else echo "fake gh: no log $jobid" >&2; exit 1; fi ;;
*"/actions/workflows/"*"/runs"*) cat "$dir/greens.json" ;;
*"actions/runs?head_sha="*) cat "$dir/pr-runs.json" ;;
*"/actions/runs/"*"/jobs"*) cat "$dir/jobs-$runid.json" ;;
*"/actions/runs/"*) cat "$dir/run.json" ;;
*) echo "fake gh: unexpected $*" >&2; exit 1 ;;
esac
"#;
    std::fs::write(bin.join("gh"), &gh).expect("write gh");
    let cargo = "#!/bin/sh\necho \"seed=${PBT_SEED:-unset}\" >> \"$FAKE/cargo.log\"\nif [ -e \"$FAKE/cargo-broken\" ]; then echo \"error[E0425]: cannot find value 'x' in this scope\" >&2; exit 101; fi\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-p\" ] && [ ! -e \"crates/$a\" ]; then echo \"error: package ID specification '$a' did not match any packages\" >&2; exit 101; fi\n  prev=$a\ndone\nif grep -q bad state; then echo \"        FAIL [   0.010s] (1/1) demo::e2e wanted_test\"; exit 100; fi\n";
    std::fs::write(bin.join("cargo"), cargo).expect("write cargo");
    for file in ["gh", "cargo"] {
        std::fs::set_permissions(bin.join(file), PermissionsExt::from_mode(0o755)).expect("chmod");
    }
    let world = ExplainWorld { root, ids, side, bin, fake };
    explain_reset(&world);
    world
}

#[cfg(unix)]
fn explain_reset(world: &ExplainWorld) {
    let [c0, _, _, m3, m4] = [&world.ids[0], &world.ids[1], &world.ids[2], &world.ids[3], &world.ids[4]];
    let _ = std::fs::remove_file(world.fake.join("cargo-broken"));
    let run = format!(
        r#"{{"name":"CI","workflow_id":7,"head_sha":"{m4}","created_at":"2026-12-05T01:00:00Z","event":"push","head_branch":"main","head_repository":{{"full_name":"o/r"}},"path":".github/workflows/ci.yml"}}"#
    );
    std::fs::write(world.fake.join("run.json"), &run).expect("write");
    let jobs = r#"{"jobs":[{"id":11,"name":"test","conclusion":"failure","labels":["ubuntu-latest"],"steps":[{"name":"Set up","conclusion":"success"},{"name":"Run cargo nextest run","conclusion":"failure"}]},{"id":12,"name":"ci","conclusion":"failure","labels":[],"steps":[{"name":"Run scripts/ci/result.sh","conclusion":"failure"}]},{"id":13,"name":"lint","conclusion":"success","labels":[],"steps":[]}]}"#;
    std::fs::write(world.fake.join("jobs-1.json"), jobs).expect("write");
    std::fs::write(world.fake.join("jobs-300.json"), r#"{"jobs":[{"id":31,"name":"test","conclusion":"success","labels":[],"steps":[]}]}"#)
        .expect("write");
    let greens = format!(
        r#"{{"workflow_runs":[{{"id":102,"head_sha":"{m4}","created_at":"2026-12-06T00:00:00Z"}},{{"id":101,"head_sha":"{}","created_at":"2026-12-04T12:00:00Z"}},{{"id":100,"head_sha":"{c0}","created_at":"2026-12-01T01:00:00Z"}}]}}"#,
        "f".repeat(40)
    );
    std::fs::write(world.fake.join("greens.json"), greens).expect("write");
    std::fs::write(world.fake.join("pulls.json"), r#"[{"number":3,"head":{"sha":"aaaa"}}]"#).expect("write");
    std::fs::write(
        world.fake.join("pr-runs.json"),
        r#"{"workflow_runs":[{"id":299,"name":"CI","event":"pull_request","created_at":"2026-12-02T06:00:00Z"},{"id":300,"name":"CI","event":"pull_request","created_at":"2026-12-02T12:00:00Z"}]}"#,
    )
    .expect("write");
    let log = "2026-12-05T01:02:00.0000000Z   TRY 1 FAIL [   0.010s] (1/9) demo::e2e wanted_test\n2026-12-05T01:02:00.0000000Z     thread 'wanted_test' (12) panicked at src/test.rs:2:1:\n2026-12-05T01:02:00.0000000Z     banned: [\"/home/runner/work/r/r/demo/../src/lib.rs:2\"]\n";
    std::fs::write(world.fake.join("log-11"), log).expect("write");
    let _ = (m3, c0);
}

#[cfg(unix)]
fn explain_counts(world: &ExplainWorld) {
    std::fs::write(world.fake.join("cargo.log"), "").expect("truncate cargo");
    let _ = std::fs::remove_file(world.fake.join("ran"));
}

#[cfg(unix)]
fn explain_run_env(world: &ExplainWorld, args: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(args).current_dir(&world.root).env_remove("GITHUB_OUTPUT");
    for name in [
        "GITHUB_REF",
        "GITHUB_REPOSITORY",
        "GITHUB_SHA",
        "GITHUB_WORKFLOW_REF",
        "GITHUB_SERVER_URL",
        "GITHUB_STEP_SUMMARY",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "BRANCH",
        "EXPLAIN_RED_HOST",
        "EXPLAIN_RED_DIR",
        "EXPLAIN_RED_CHECK",
    ] {
        command.env_remove(name);
    }
    let path = std::env::join_paths([world.bin.clone()].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))))
        .expect("join");
    command.env("PATH", path).env("TMPDIR", world.fake.join("tmp")).env("FAKE", &world.fake);
    for (name, value) in envs {
        command.env(name, value);
    }
    let out = command.output().expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[cfg(unix)]
fn explain_one(world: &ExplainWorld, extra: &[&str]) -> (Option<i32>, String, String) {
    explain_one_env(world, extra, &[])
}

#[cfg(unix)]
fn explain_one_env(world: &ExplainWorld, extra: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let server =
        world.fake.parent().expect("tmp").join(format!("{}_server", world.root.file_name().expect("name").to_str().expect("name")));
    let url = format!("file://{}", server.display());
    let mut args = vec!["explain", "1", "--repo", "o/r", "--github-url", url.as_str(), "--host", "linux"];
    args.extend(extra);
    explain_run_env(world, &args, envs)
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture walks every verdict in sequence, rewriting the fake gh answers between runs, as the script's test did"
)]
fn explain_names_the_merge_and_every_verdict() {
    let world = explain_world("explain_happy");
    let s = |i: usize| world.ids[i][..7].to_owned();
    let (c0, m3, m4) = (world.ids[0].clone(), world.ids[3].clone(), world.ids[4].clone());

    // Happy bisect through the derived nextest command: the crate came in with m3,
    // so it can't run at the green commit, which counts as passing there.
    explain_counts(&world);
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(err.contains(&format!("ci-verdict explain: checking {}", s(0))), "{err}");
    assert!(out.contains(&format!("Last green: {} base ([run 100]", s(0))), "{out}");
    assert!(out.contains("Merges since: 4."), "{out}");
    assert!(out.contains("job `test`, step `Run cargo nextest run`, tests: wanted_test"), "{out}");
    assert!(!out.contains("job `ci`"), "the summing job is dropped: {out}");
    assert!(out.contains(&format!("It can't run at {}", s(0))), "{out}");
    assert!(out.contains(&format!("The first failing merge: **{} three (#3)**", s(3))), "{out}");
    assert!(out.contains("export PBT_SEED=42; cargo nextest run"), "{out}");
    assert!(out.contains("The failed test `wanted_test` is new in this merge."), "{out}");
    assert!(out.contains("#3's last CI run ([300]"), "{out}");
    assert!(out.contains(&format!("tested it on main at {}", s(1))), "{out}");
    assert!(out.contains(&format!("**{} two (#2)**: wrote src/lib.rs:2, where the failure points", s(2))), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI culprit {m3} -->")), "{out}");
    let cargo = std::fs::read_to_string(world.fake.join("cargo.log")).expect("cargo log");
    assert_eq!(cargo.lines().count(), 4, "green, red and two bisect runs: {cargo}");
    assert!(cargo.lines().all(|l| l == "seed=42"), "{cargo}");
    assert!(std::fs::read_dir(world.fake.join("tmp")).expect("tmp").next().is_none(), "the clone is removed");

    // The checks run without the token, which `gh` still gets.
    let token_check = "[[ -z \"${GH_TOKEN:-}${GITHUB_TOKEN:-}\" ]] || exit 3; ! grep -q bad state";
    let (code, out, err) = explain_one_env(&world, &["--check-cmd", token_check], &[("GH_TOKEN", "secret")]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains(&format!("The first failing merge: **{} three (#3)**", s(3))), "{out}");

    // Outside: the same check fails at the green commit.
    explain_counts(&world);
    let (code, out, err) = explain_one(&world, &["--check-cmd", "echo \"error[vulnerability]: new advisory\"; exit 1"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("**something outside the repository changed**") && out.contains("error[vulnerability]: new advisory"), "{out}");
    assert!(!out.contains("### 2."), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI outside {c0} -->")), "{out}");

    // Flaky: it passes at the red commit.
    let (code, out, err) = explain_one(&world, &["--check-cmd", "true"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("**the failure doesn't reproduce**") && out.contains("banned:"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI flaky {m4} -->")), "{out}");

    // Other tests fail at the green commit: it can't run there usefully.
    let other = r"printf '        FAIL [   0.010s] (1/1) demo::e2e other_test\n'; exit 1";
    let (code, out, err) = explain_one(&world, &["--check-cmd", other]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("not in the tests that failed on main"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI other-tests {c0} -->")), "{out}");

    // Can't run at the red commit either: no culprit.
    let (code, out, err) = explain_one(&world, &["--check-cmd", "exit 127"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("can't run at the red commit"), "{out}");
    assert!(!out.contains("The first failing merge: **"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI cant-run {m4} -->")), "{out}");

    // A Windows job is inferred, never run here: the merge that added the test.
    explain_reset(&world);
    let windows = r#"{"jobs":[{"id":11,"name":"test (windows)","conclusion":"failure","labels":["windows-latest"],"steps":[{"name":"Run cargo nextest run","conclusion":"failure"}]}]}"#;
    std::fs::write(world.fake.join("jobs-1.json"), windows).expect("write");
    explain_counts(&world);
    let (code, out, err) = explain_one(&world, &["--check-cmd", "echo x >>\"$FAKE/ran\"; false"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("Inferred, not rerun: `test (windows)`: it needs windows."), "{out}");
    assert!(out.contains(&format!("Inferred from the history: {} three (#3) (added the failed test `wanted_test`)", s(3))), "{out}");
    assert!(out.contains("`gh workflow run .github/workflows/ci.yml -f job=<job> -f ref=<sha>`"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI culprit {m3} -->")), "{out}");
    assert!(!world.fake.join("ran").exists(), "nothing ran: {out}");
    explain_reset(&world);

    // The static-job `== <name>: failed` mapping is dropped: no command known, inferred.
    std::fs::write(
        world.fake.join("jobs-1.json"),
        r#"{"jobs":[{"id":14,"name":"static","conclusion":"failure","labels":["ubuntu-latest"],"steps":[{"name":"Checks","conclusion":"failure"}]}]}"#,
    )
    .expect("write");
    std::fs::write(world.fake.join("log-14"), "== fmt: failed, exit 1 (1 s)\n== deny: failed, exit 1 (3 s)\n").expect("write");
    explain_counts(&world);
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("Inferred, not rerun: `static`: no command known for step 'Checks'."), "{out}");
    assert!(out.contains("Can't tell which of the 4 merges without running the job at them:"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI unknown {c0}..{m4} -->")), "{out}");
    assert!(std::fs::read_to_string(world.fake.join("cargo.log")).expect("cargo").is_empty(), "{out}");
    explain_reset(&world);

    // A scheduled run at the same commit as its last green, all inferred: outside or flaky.
    let schedule = format!(
        r#"{{"name":"CI","workflow_id":7,"head_sha":"{m4}","created_at":"2026-12-05T01:00:00Z","event":"schedule","head_branch":"main","head_repository":{{"full_name":"o/r"}},"path":".github/workflows/ci.yml"}}"#
    );
    std::fs::write(world.fake.join("run.json"), schedule).expect("write");
    std::fs::write(
        world.fake.join("greens.json"),
        format!(r#"{{"workflow_runs":[{{"id":104,"head_sha":"{m4}","created_at":"2026-12-04T23:00:00Z"}}]}}"#),
    )
    .expect("write");
    std::fs::write(world.fake.join("jobs-1.json"), windows).expect("write");
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("Merges since: 0.") && out.contains("Nothing merged since the last green scheduled run"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI outside-or-flaky {m4} -->")), "{out}");
    explain_reset(&world);

    // No green run at an ancestor, and nothing failed.
    std::fs::write(
        world.fake.join("greens.json"),
        format!(r#"{{"workflow_runs":[{{"id":102,"head_sha":"{m4}","created_at":"2026-12-06T00:00:00Z"}}]}}"#),
    )
    .expect("write");
    explain_counts(&world);
    let (code, out, err) = explain_one(&world, &["--check-cmd", "echo x >>\"$FAKE/ran\"; true"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("No earlier green run of CI on main"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI no-green {m4} -->")), "{out}");
    assert!(!world.fake.join("ran").exists(), "{out}");
    explain_reset(&world);

    std::fs::write(world.fake.join("jobs-1.json"), r#"{"jobs":[{"id":11,"name":"test","conclusion":"success","labels":[],"steps":[]}]}"#)
        .expect("write");
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("No job of this run failed"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI nothing-failed {m4} -->")), "{out}");
    explain_reset(&world);
}

/// Commits `merges`, each a subject with its files, on the world's main, and makes `run` 1 red at the last of them, with the
/// first as the last green commit and `job` as the one that failed. Gives their ids.
#[cfg(unix)]
fn explain_history(world: &ExplainWorld, merges: &[(&str, &[(&str, &str)])], job: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for (subject, files) in merges {
        for (path, text) in *files {
            write(&world.root, path, text);
        }
        git(&world.root, &["add", "-A"]);
        git(&world.root, &["commit", "-q", "--allow-empty", "-m", subject]);
        ids.push(git_line(&world.root, &["rev-parse", "HEAD"]));
    }
    let server =
        world.fake.parent().expect("tmp").join(format!("{}_server", world.root.file_name().expect("name").to_str().expect("name")));
    git(&world.root, &["push", "-q", "--force", server.join("o/r").to_str().expect("path"), "main"]);
    let (green, red) = (&ids[0], ids.last().expect("a merge"));
    let run = format!(
        r#"{{"name":"CI","workflow_id":7,"head_sha":"{red}","created_at":"2026-12-06T02:00:00Z","event":"push","head_branch":"main","head_repository":{{"full_name":"o/r"}},"path":".github/workflows/ci.yml"}}"#
    );
    std::fs::write(world.fake.join("run.json"), run).expect("write");
    let greens = format!(r#"{{"workflow_runs":[{{"id":100,"head_sha":"{green}","created_at":"2026-12-06T01:00:00Z"}}]}}"#);
    std::fs::write(world.fake.join("greens.json"), greens).expect("write");
    std::fs::write(world.fake.join("jobs-1.json"), format!(r#"{{"jobs":[{job}]}}"#)).expect("write");
    ids
}

/// #121: the merge that added `adds_twice` was blamed for `adds`, which a later one added.
#[cfg(unix)]
#[test]
fn explain_blames_the_merge_that_added_the_test_and_not_one_whose_name_only_starts_so() {
    let world = explain_world("explain_prefix");
    let job = r#"{"id":11,"name":"test (windows)","conclusion":"failure","labels":["windows-latest"],"steps":[]}"#;
    std::fs::write(world.fake.join("log-11"), "        FAIL [   0.010s] (1/1) demo adds\n").expect("write");
    let twice = "#[test]\nfn adds_twice() {}\n";
    let both = "#[test]\nfn adds_twice() {}\n#[test]\nfn adds() {}\n";
    let one = "#[test]\nfn adds() {}\n";
    let green = ("green", &[("tests/t.rs", "")][..]);
    let ids = explain_history(
        &world,
        &[green, ("Add adds_twice (#1)", &[("tests/t.rs", twice)]), ("Add adds (#2)", &[("tests/t.rs", both)])],
        job,
    );
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains(&format!("{} Add adds (#2) (added the failed test `adds`)", &ids[2][..7])), "{out}");
    assert!(out.contains("The failed test `adds` is new in this merge."), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI culprit {} -->", ids[2])), "{out}");

    // A merge that moves the test, or takes it out, didn't add it.
    let moved = ("Move adds (#3)", &[("tests/t.rs", twice), ("tests/u.rs", one)][..]);
    let ids = explain_history(&world, &[green, ("Add both (#2)", &[("tests/t.rs", both), ("tests/u.rs", "")]), moved], job);
    let (_, out, _) = explain_one(&world, &[]);
    assert!(out.contains(&format!("<!-- explain-red verdict: CI culprit {} -->", ids[1])), "{out}");

    // Which one failed can't be told when two merges added one, or there was one before.
    let empty = ("green", &[("tests/t.rs", ""), ("tests/u.rs", "")][..]);
    let before = ("green", &[("tests/t.rs", one), ("tests/u.rs", "")][..]);
    let (first, second) = (("A (#1)", &[("tests/t.rs", one)][..]), ("B (#2)", &[("tests/u.rs", one)][..]));
    for merges in [[empty, first, second], [before, ("C (#1)", &[][..]), second]] {
        let ids = explain_history(&world, &merges, job);
        let (code, out, err) = explain_one(&world, &[]);
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(out.contains("Can't tell which of the 2 merges without running the job at them"), "{out}");
        assert!(out.contains(&format!("<!-- explain-red verdict: CI unknown {}..{} -->", ids[0], ids[2])), "{out}");
    }
}

/// #122: a step was rerun without its own `env:`, so it passed, and the failure was called flaky.
#[cfg(unix)]
#[test]
fn explain_reruns_a_step_with_its_own_env_or_not_at_all() {
    let world = explain_world("explain_step_env");
    write(&world.root, "ci-verdict.toml", "[check.rust]\npaths = ['**/*.rs']\n[[replay]]\njob = 'ci/test'\n");
    let workflow = |mode: &str| {
        format!(
            "on: push\nenv:\n  COLOR: always\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: scripts/check.sh\n        env:\n          MODE: {mode}\n"
        )
    };
    let script = "#!/bin/sh\nif [ \"$MODE\" = strict ] && grep -q bad state; then echo 'error: bad'; exit 1; fi\n";
    write(&world.root, "scripts/check.sh", script);
    let path = world.root.join("scripts/check.sh");
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("chmod");
    let job = r#"{"id":11,"name":"test","conclusion":"failure","labels":["ubuntu-latest"],"steps":[{"name":"Run scripts/check.sh","conclusion":"failure"}]}"#;
    std::fs::write(world.fake.join("log-11"), "error: bad\n").expect("write");
    let history = |mode: &str| {
        let text = workflow(mode);
        let green = [(".github/workflows/ci.yml", text.as_str()), ("state", "ok\n")];
        explain_history(&world, &[("green", &green), ("Fine (#1)", &[("one", mode)]), ("Break it (#2)", &[("state", "bad\n")])], job)
    };
    let ids = history("strict");
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("`export MODE=strict; scripts/check.sh`"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI culprit {} -->", ids[2])), "{out}");
    // An expression: the step isn't rerun, and nothing is called flaky.
    let ids = history("${{ vars.MODE }}");
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    let reason = "Inferred, not rerun: `test`: its step 'Run scripts/check.sh' sets MODE to an expression, so its environment isn't known.";
    assert!(out.contains(reason) && !out.to_lowercase().contains("flaky"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI unknown {}..{} -->", ids[0], ids[2])), "{out}");
    // One that passes with all the step sets is still flaky, and what the workflow sets is named.
    history("lax");
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("**the failure doesn't reproduce**") && out.contains("It ran without what the workflow sets for every job: COLOR."),
        "{out}"
    );
}

/// #128: a merge that changed what the failed step runs with was cleared, as the check then fails at the green commit too.
#[cfg(unix)]
#[test]
fn explain_blames_nothing_outside_when_a_merge_changed_how_the_step_runs() {
    let world = explain_world("explain_step_changed");
    write(&world.root, "ci-verdict.toml", "[check.rust]\npaths = ['**/*.rs']\n[[replay]]\njob = 'ci/test'\ncopy = ['LEVEL']\n");
    let script = "#!/bin/sh\nif [ \"$MODE$LEVEL$1\" != laxlow ]; then echo 'error: strict'; exit 1; fi\n";
    write(&world.root, "scripts/check.sh", script);
    let path = world.root.join("scripts/check.sh");
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("chmod");
    std::fs::write(world.fake.join("log-11"), "error: strict\n").expect("write");
    let lax = "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    env:\n      LEVEL: low\n    steps:\n      - uses: actions/checkout@v1\n      - run: scripts/check.sh\n        env:\n          MODE: lax\n";
    let job = |step: &str| {
        format!(
            r#"{{"id":11,"name":"test","conclusion":"failure","labels":["ubuntu-latest"],"steps":[{{"name":"{step}","conclusion":"failure"}}]}}"#
        )
    };
    let file = ".github/workflows/ci.yml";
    let checkout = lax.replace("checkout@v1", "checkout@v2");
    // The step's own variable, its job's, and its command.
    for (from, to, step) in [
        ("MODE: lax", "MODE: strict", "Run scripts/check.sh"),
        ("LEVEL: low", "LEVEL: high", "Run scripts/check.sh"),
        ("check.sh\n", "check.sh all\n", "Run scripts/check.sh all"),
    ] {
        let strict = checkout.replace(from, to);
        let ids = explain_history(
            &world,
            &[
                ("green", &[(file, lax)]),
                ("Bump checkout (#1)", &[(file, &checkout)]),
                ("Be strict (#2)", &[(file, &strict)]),
                ("Fine (#3)", &[("one", to)]),
            ],
            &job(step),
        );
        let (code, out, err) = explain_one(&world, &[]);
        assert_eq!(code, Some(0), "{to}: {out}{err}");
        assert!(out.contains("**This can't tell**") && !out.contains("No merge is to blame"), "{to}: {out}");
        assert!(out.contains(&format!("- **{} Be strict (#2)**: in `test`", &ids[2][..7])), "{to}: {out}");
        assert!(!out.contains("Bump checkout (#1)**") && !out.contains("Fine (#3)**"), "{to}: {out}");
        assert!(out.contains(&format!("<!-- explain-red verdict: CI unknown {}..{} -->", ids[0], ids[3])), "{to}: {out}");
    }
    // The step runs as it did, so what changed is outside: the merge touched only another step.
    let strict = lax.replace("MODE: lax", "MODE: strict");
    let bumped = strict.replace("checkout@v1", "checkout@v2");
    let ids =
        explain_history(&world, &[("green", &[(file, &strict)]), ("Bump checkout (#1)", &[(file, &bumped)])], &job("Run scripts/check.sh"));
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("**something outside the repository changed**"), "{out}");
    assert!(out.contains(&format!("<!-- explain-red verdict: CI outside {} -->", ids[0])), "{out}");
}

/// A job the pull request's run skipped, left out or gave no conclusion didn't run there; one that
/// ended any other way than green ran, and was merged anyway.
#[cfg(unix)]
#[test]
fn explain_says_whether_the_pull_request_ran_the_failed_job() {
    let world = explain_world("explain_pr_job");
    let skipped = |why: &str| format!("/o/r/actions/runs/300)) didn't run `test` ({why}): the change skipped it.");
    let merged = "#3's own run of `test` ended failure, and it merged anyway";
    for (jobs, want) in [
        (r#"{"name":"test","conclusion":"skipped"}"#, Some(skipped("skipped"))),
        (r#"{"name":"test","conclusion":null}"#, Some(skipped("null"))),
        (r#"{"name":"lint","conclusion":"success"}"#, Some(skipped("absent"))),
        (r#"{"name":"test","conclusion":"failure"}"#, Some(merged.to_owned())),
        (r#"{"name":"test","conclusion":"success"}"#, None),
    ] {
        std::fs::write(world.fake.join("jobs-300.json"), format!(r#"{{"jobs":[{jobs}]}}"#)).expect("write");
        let (code, out, err) = explain_one(&world, &["--check-cmd", "! grep -q bad state"]);
        assert_eq!(code, Some(0), "{jobs}: {out}{err}");
        assert!(out.contains(&format!("<!-- explain-red verdict: CI culprit {} -->", world.ids[3])), "{jobs}: {out}");
        if let Some(want) = &want {
            assert!(out.contains(want.as_str()), "{jobs}: {out}");
        }
        assert_eq!(out.contains("the change skipped it"), want.as_ref().is_some_and(|want| want != merged), "{jobs}: {out}");
        assert_eq!(out.contains("it merged anyway"), want.as_deref() == Some(merged), "{jobs}: {out}");
    }
}

#[cfg(unix)]
#[test]
fn explain_refuses_bad_runs_and_bad_inputs() {
    let world = explain_world("explain_refused");
    let m4 = world.ids[4].clone();
    let pr = format!(
        r#"{{"name":"CI","workflow_id":7,"head_sha":"{m4}","created_at":"2026-12-05T01:00:00Z","event":"pull_request","head_branch":"main","head_repository":{{"full_name":"fork/r"}},"path":".github/workflows/ci.yml"}}"#
    );
    std::fs::write(world.fake.join("run.json"), &pr).expect("write");
    explain_counts(&world);
    let (code, out, err) = explain_one(&world, &["--check-cmd", "echo x >>\"$FAKE/ran\"; true"]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(out.contains("**explain-red failed**: refused: run 1 is a pull_request of fork/r:main"), "{out}");
    assert!(!out.contains("explain-red verdict:"), "{out}");
    assert!(!world.fake.join("ran").exists(), "{out}");
    explain_reset(&world);

    let side = format!(
        r#"{{"name":"CI","workflow_id":7,"head_sha":"{}","created_at":"2026-12-05T01:00:00Z","event":"push","head_branch":"main","head_repository":{{"full_name":"o/r"}},"path":".github/workflows/ci.yml"}}"#,
        world.side
    );
    std::fs::write(world.fake.join("run.json"), &side).expect("write");
    let (code, out, err) = explain_one(&world, &[]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(out.contains("**explain-red failed**: refused:") && out.contains(&world.side) && out.contains("not on main"), "{out}");
    assert!(!out.contains("explain-red verdict:"), "{out}");
    explain_reset(&world);

    // Before any report: a non-numeric id, a missing repository and a malformed config.
    let server = world.fake.parent().expect("tmp").join("explain_refused_server");
    let url = format!("file://{}", server.display());
    for (args, want) in [
        (vec!["explain", "abc", "--repo", "o/r", "--github-url", url.as_str()], "not a run id"),
        (vec!["explain", "1", "--github-url", url.as_str()], "--repo ($GITHUB_REPOSITORY)"),
    ] {
        let (code, out, err) = explain_run_env(&world, &args, &[]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}");
        assert!(err.contains(want), "{args:?}: {err}");
    }
    for bad in ["[[replay]]\njob = ''\n", "[[replay]]\njob = 'ci/test'\n[[replay]]\njob = 'ci/test'\n", "[check.x\n"] {
        std::fs::write(world.root.join("bad.toml"), bad).expect("write");
        let (code, out, err) =
            explain_run_env(&world, &["explain", "1", "--repo", "o/r", "--github-url", &url, "--config", "bad.toml"], &[]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{bad:?}: {err}");
        assert!(err.starts_with("ci-verdict: "), "{bad:?}: {err}");
    }
}

/// A fake `gh` keeping issues in `fake/issues/<n>/{state,body,comments}` and answering `gh api`
/// paths from the route table in `fake/routes` (`<glob> <file>` a line, first match wins). Every
/// call is logged in `fake/calls`.
#[cfg(unix)]
struct IssueWorld {
    root: PathBuf,
    bin: PathBuf,
    fake: PathBuf,
}

#[cfg(unix)]
fn issue_world(name: &str) -> IssueWorld {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let root = tmp.join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    let fake = tmp.join(format!("{name}_fake"));
    let _ = std::fs::remove_dir_all(&fake);
    let bin = fake.join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    std::fs::create_dir_all(fake.join("issues")).expect("mkdir");
    std::fs::create_dir_all(fake.join("tmp")).expect("mkdir");
    let mut script = format!("#!/bin/sh\ndir='{}'\necho \"$*\" >> \"$dir/calls\"\n", fake.display());
    script += r#"flag() {
  f=$1; shift
  while [ $# -gt 0 ]; do
    if [ "$1" = "$f" ]; then printf '%s' "$2"; return 0; fi
    shift
  done
  return 1
}
new_issue() {
  n=$(( $(ls "$dir/issues" | wc -l | tr -d ' ') + 10 ))
  mkdir "$dir/issues/$n"
  printf 'open\n' > "$dir/issues/$n/state"
  cat "$1" > "$dir/issues/$n/body"
  : > "$dir/issues/$n/comments"
  printf '%s' "$n"
}
case "$1" in
api)
  path=""
  for a in "$@"; do case "$a" in repos/*) path=$a ;; esac; done
  while read -r glob file; do
    case "$path" in
      $glob) cat "$dir/$file"; exit 0 ;;
    esac
  done < "$dir/routes"
  echo "fake gh: no route for $path" >&2; exit 1 ;;
label)
  if [ -e "$dir/label-fail" ]; then echo "fake gh: label" >&2; exit 1; fi
  exit 0 ;;
issue)
  case "$2" in
  list)
    for d in "$dir"/issues/*/; do
      if [ -e "$d/state" ] && [ "$(cat "$d/state")" = open ]; then basename "$d"; fi
    done | sort -n ;;
  create)
    if [ -e "$dir/race" ]; then
      rm "$dir/race"
      printf 'other\n' > "$dir/other-body"
      new_issue "$dir/other-body" >/dev/null
    fi
    n=$(new_issue "$(flag --body-file "$@")")
    echo "https://github.com/o/r/issues/$n" ;;
  view) cat "$dir/issues/$3/body" ;;
  edit) cat "$(flag --body-file "$@")" > "$dir/issues/$3/body" ;;
  comment)
    f=$(flag --body-file "$@")
    if [ -n "$f" ]; then cat "$f" >> "$dir/issues/$3/comments"; else flag --body "$@" >> "$dir/issues/$3/comments"; fi
    printf '\n---\n' >> "$dir/issues/$3/comments" ;;
  close)
    printf 'closed\n' > "$dir/issues/$3/state"
    flag --comment "$@" >> "$dir/issues/$3/comments"
    printf '\n---\n' >> "$dir/issues/$3/comments" ;;
  *) echo "fake gh: unexpected $*" >&2; exit 1 ;;
  esac ;;
*) echo "fake gh: unexpected $*" >&2; exit 1 ;;
esac
"#;
    std::fs::write(bin.join("gh"), &script).expect("write");
    std::fs::set_permissions(bin.join("gh"), PermissionsExt::from_mode(0o755)).expect("chmod");
    IssueWorld { root, bin, fake }
}

/// `ci-verdict` with the fake `gh` first on `PATH`, no GitHub environment but `envs`, and `TMPDIR`
/// in the fixture.
#[cfg(unix)]
fn issue_run(world: &IssueWorld, args: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(args).current_dir(&world.root);
    for name in ["GITHUB_OUTPUT", "GITHUB_REPOSITORY", "BRANCH", "GH_TOKEN", "GITHUB_TOKEN"] {
        command.env_remove(name);
    }
    let path = std::env::join_paths([world.bin.clone()].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))))
        .expect("join");
    command.env("PATH", path).env("TMPDIR", world.fake.join("tmp"));
    for (name, value) in envs {
        command.env(name, value);
    }
    let out = command.output().expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[cfg(unix)]
fn issue_write(world: &IssueWorld, name: &str, text: &str) {
    std::fs::write(world.fake.join(name), text).expect("write");
}

#[cfg(unix)]
fn issue_calls(world: &IssueWorld) -> String {
    std::fs::read_to_string(world.fake.join("calls")).unwrap_or_default()
}

#[cfg(unix)]
fn issue_clear_calls(world: &IssueWorld) {
    let _ = std::fs::remove_file(world.fake.join("calls"));
}

#[cfg(unix)]
fn issue_file(world: &IssueWorld, number: &str, name: &str) -> String {
    std::fs::read_to_string(world.fake.join("issues").join(number).join(name)).unwrap_or_default()
}

#[cfg(unix)]
fn issue_open(world: &IssueWorld) -> Vec<String> {
    let mut open: Vec<String> = std::fs::read_dir(world.fake.join("issues"))
        .expect("issues")
        .filter_map(|entry| {
            let dir = entry.expect("entry").path();
            let state = std::fs::read_to_string(dir.join("state")).unwrap_or_default();
            (state.trim() == "open").then(|| dir.file_name().expect("name").to_string_lossy().into_owned())
        })
        .collect();
    open.sort_by_key(|n| n.parse::<u64>().unwrap_or_default());
    open
}

#[cfg(unix)]
fn no_issue_writes(calls: &str) {
    for write in ["issue create", "issue edit", "issue comment", "issue close", "label create"] {
        assert!(!calls.contains(write), "write `{write}` in calls:\n{calls}");
    }
}

/// The API routes and JSON answers of the `explain-issue` fixture: CI (7) red through a cancelled
/// newest push run, Hosts (8) and Nightly (x) (10) green, no bot comments yet.
#[cfg(unix)]
fn issue_setup(world: &IssueWorld) {
    issue_write(
        world,
        "routes",
        "repos/o/r/actions/workflows?per_page=100 workflows.json\n\
         repos/o/r/actions/runs/1 run-ci.json\n\
         repos/o/r/actions/runs/3 run-nightly.json\n\
         repos/o/r/actions/runs/4 run-nightly.json\n\
         repos/o/r/actions/workflows/7/runs*event=push* ci-push.json\n\
         repos/o/r/actions/workflows/7/runs*event=schedule* ci-schedule.json\n\
         repos/o/r/actions/workflows/8/runs*event=push* hosts-push.json\n\
         repos/o/r/actions/workflows/8/runs*event=schedule* hosts-schedule.json\n\
         repos/o/r/actions/workflows/10/runs*event=push* nightly-push.json\n\
         repos/o/r/actions/workflows/10/runs*event=schedule* nightly-schedule.json\n\
         repos/o/r/issues/*/comments* comments.json\n",
    );
    issue_write(world, "workflows.json", r#"{"workflows":[{"name":"CI","id":7},{"name":"Hosts","id":8},{"name":"Nightly (x)","id":10}]}"#);
    issue_write(
        world,
        "run-ci.json",
        r#"{"name":"CI","workflow_id":7,"created_at":"2026-12-05T00:00:00Z","html_url":"https://github.com/o/r/actions/runs/1"}"#,
    );
    issue_write(
        world,
        "run-nightly.json",
        r#"{"name":"Nightly (x)","workflow_id":10,"created_at":"2026-12-08T00:00:00Z","html_url":"https://github.com/o/r/actions/runs/3"}"#,
    );
    issue_write(world, "comments.json", "[]\n");
    issue_write(world, "ci-schedule.json", r#"{"workflow_runs":[]}"#);
    issue_write(world, "hosts-schedule.json", r#"{"workflow_runs":[]}"#);
    issue_write(world, "hosts-push.json", r#"{"workflow_runs":[{"id":2,"conclusion":"success","created_at":"2026-12-06T00:00:00Z"}]}"#);
    issue_write(world, "nightly-push.json", r#"{"workflow_runs":[]}"#);
    issue_write(world, "nightly-schedule.json", r#"{"workflow_runs":[]}"#);
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture walks the issue through its life in sequence, rewriting the fake gh answers between runs, as the script's test did"
)]
fn explain_issue_keeps_one_issue_up_to_date() {
    const RED: &str = r#"{"workflow_runs":[{"id":9,"conclusion":"cancelled","created_at":"2026-12-06T00:00:00Z"},{"id":1,"conclusion":"failure","created_at":"2026-12-05T00:00:00Z"},{"id":0,"conclusion":"success","created_at":"2026-12-04T00:00:00Z"}]}"#;
    const GREEN: &str = r#"{"workflow_runs":[{"id":2,"conclusion":"success","created_at":"2026-12-06T00:00:00Z"}]}"#;
    const NEWER: &str = r#"{"workflow_runs":[{"id":5,"conclusion":"failure","created_at":"2026-12-07T00:00:00Z"},{"id":1,"conclusion":"failure","created_at":"2026-12-05T00:00:00Z"}]}"#;
    const STARTUP: &str = r#"{"workflow_runs":[{"id":6,"conclusion":"startup_failure","created_at":"2026-12-07T00:00:00Z"},{"id":1,"conclusion":"failure","created_at":"2026-12-05T00:00:00Z"}]}"#;
    let world = issue_world("explain_issue_lifecycle");
    issue_setup(&world);
    issue_write(&world, "ci-push.json", RED);
    let reports = [
        ("r1.md", "## CI is red\nby @someone\n\n<!-- explain-red verdict: CI culprit abc -->\n"),
        ("r2.md", "## CI is red again\n\n<!-- explain-red verdict: CI culprit abc -->\n"),
        ("r3.md", "## CI: new\n\n<!-- explain-red verdict: CI outside def -->\n"),
        ("r4.md", "## CI: fed\n\n<!-- explain-red verdict: CI culprit fed -->\n"),
        ("r5.md", "## CI: stale\n\n<!-- explain-red verdict: CI culprit old -->\n"),
        ("r8.md", "## CI: ghi by @someone\n\n<!-- explain-red verdict: CI culprit ghi -->\n"),
        ("r9.md", "## CI: after a startup failure\n\n<!-- explain-red verdict: CI culprit startup -->\n"),
        ("r7.md", "## Nightly (x) is red on main: [scheduled run 3]\n\n<!-- explain-red verdict: Nightly (x) culprit abc -->\n"),
    ];
    for (name, text) in reports {
        std::fs::write(world.root.join(name), text).expect("write");
    }
    std::fs::write(world.root.join("refused.md"), "\n**explain-red failed**: refused: run 1 is a pull_request\n").expect("write");
    let path = |name: &str| world.root.join(name).to_str().expect("path").to_owned();
    let report = |run: &str, name: &str, result: &str, watch: &[&str]| {
        let file = path(name);
        let mut args = vec!["explain-issue", "report", run, "--report", &file, "--result", result, "--repo", "o/r"];
        for name in watch {
            args.push("--watch");
            args.push(name);
        }
        issue_run(&world, &args, &[])
    };

    // Greenfield: label creation is attempted (and its failure ignored), the issue opens with the
    // sanitized report as its body and the red line, and no comment.
    issue_write(&world, "label-fail", "");
    let (code, out, err) = report("1", "r1.md", "success", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Opened #10.\n");
    let body = issue_file(&world, "10", "body");
    assert!(body.contains("## CI is red\n"), "{body}");
    assert!(body.contains("@\u{200b}someone") && !body.contains("@someone"), "{body}");
    assert!(body.contains("Red on main now: CI. The issue closes when they pass.\n"), "{body}");
    assert_eq!(issue_file(&world, "10", "comments"), "");
    let calls = issue_calls(&world);
    assert!(calls.contains("label create") && calls.contains("issue create"), "{calls}");
    assert!(std::fs::read_dir(world.fake.join("tmp")).expect("tmp").next().is_none(), "the body file is removed");
    let _ = std::fs::remove_file(world.fake.join("label-fail"));

    // The same verdict again: the body is edited, no comment.
    issue_clear_calls(&world);
    let (code, out, err) = report("1", "r2.md", "success", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Updated #10; its verdict is already there.\n");
    assert!(issue_file(&world, "10", "body").contains("CI is red again"));
    assert!(!issue_calls(&world).contains("issue comment"), "{}", issue_calls(&world));

    // A new verdict: a comment with the report.
    let (code, out, err) = report("1", "r3.md", "success", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Updated #10 and commented.\n");
    assert!(issue_file(&world, "10", "comments").contains("CI: new"));

    // A verdict marker pasted by someone else than the bot does not count as said.
    issue_write(&world, "comments.json", r#"[{"body":"see <!-- explain-red verdict: CI culprit fed -->","user":{"login":"someone"}}]"#);
    let (code, out, err) = report("1", "r4.md", "success", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Updated #10 and commented.\n");
    assert!(issue_file(&world, "10", "comments").contains("CI: fed"));
    issue_write(&world, "comments.json", "[]\n");

    // A failed explain job: the ended line joins the body and the comment.
    let file = path("r8.md");
    let (code, out, err) = issue_run(
        &world,
        &[
            "explain-issue",
            "report",
            "1",
            "--report",
            &file,
            "--result",
            "failure",
            "--url",
            "https://github.com/o/r/actions/runs/99",
            "--repo",
            "o/r",
            "--watch",
            "CI",
        ],
        &[],
    );
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Updated #10 and commented.\n");
    let ended = "The explain-red job ended failure: https://github.com/o/r/actions/runs/99.";
    assert!(issue_file(&world, "10", "body").contains(ended), "{}", issue_file(&world, "10", "body"));
    assert!(issue_file(&world, "10", "comments").contains(ended));

    // A newer run that ended another way than failure does not make this report stale.
    issue_write(&world, "ci-push.json", STARTUP);
    let (code, out, err) = report("1", "r9.md", "success", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(!out.contains("stale"), "{out}");
    assert!(issue_file(&world, "10", "body").contains("after a startup failure"));

    // A newer failed run finished since: stale, no writes.
    issue_write(&world, "ci-push.json", NEWER);
    issue_clear_calls(&world);
    let (code, out, err) = report("1", "r5.md", "success", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "A newer run of CI on main finished (5): run 1's report is stale, no issue.\n");
    no_issue_writes(&issue_calls(&world));
    assert!(!issue_file(&world, "10", "body").contains("CI: stale"));

    // A refused report: not even a read.
    issue_write(&world, "ci-push.json", RED);
    issue_clear_calls(&world);
    let (code, out, err) = report("1", "refused.md", "failure", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "explain-red refused run 1: no issue.\n");
    assert!(issue_calls(&world).is_empty(), "{}", issue_calls(&world));

    // CI green again while Hosts is red: nothing posted.
    issue_write(&world, "ci-push.json", GREEN);
    issue_write(&world, "hosts-push.json", RED);
    issue_clear_calls(&world);
    let (code, out, err) = report("1", "r1.md", "success", &["CI", "Hosts"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "CI is not red on main now (red: Hosts): no issue.\n");
    no_issue_writes(&issue_calls(&world));

    // Close while both are red: the red line is replaced once, then it already says it.
    issue_write(&world, "ci-push.json", RED);
    let close = |run: &str, watch: &[&str]| {
        let mut args = vec!["explain-issue", "close", run, "--repo", "o/r"];
        for name in watch {
            args.push("--watch");
            args.push(name);
        }
        issue_run(&world, &args, &[])
    };
    let (code, out, err) = close("1", &["CI", "Hosts"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Updated #10: still red: CI,Hosts.\n");
    let body = issue_file(&world, "10", "body");
    assert!(body.contains("Red on main now: CI,Hosts. The issue closes when they pass.\n"), "{body}");
    assert!(!body.contains("Red on main now: CI. The issue closes when they pass.\n"), "{body}");
    let still = "CI passed on main (https://github.com/o/r/actions/runs/1). Still red: CI,Hosts.";
    assert!(issue_file(&world, "10", "comments").contains(still));
    issue_clear_calls(&world);
    let (code, out, err) = close("1", &["CI", "Hosts"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "#10 already says: CI,Hosts.\n");
    no_issue_writes(&issue_calls(&world));

    // Close when green: every open issue closes, and then there is none.
    issue_write(&world, "ci-push.json", GREEN);
    issue_write(&world, "hosts-push.json", GREEN);
    let (code, out, err) = close("1", &["CI", "Hosts"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Closed #10.\n");
    assert_eq!(issue_file(&world, "10", "state").trim(), "closed");
    assert!(issue_file(&world, "10", "comments").contains("CI passed on main (https://github.com/o/r/actions/runs/1): main is green."));
    let (code, out, err) = close("1", &["CI", "Hosts"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "No open issue.\n");

    // Two jobs open an issue at once: the older goes on with this report, the newer is closed.
    issue_write(&world, "ci-push.json", RED);
    issue_write(&world, "race", "");
    let (code, out, err) = report("1", "r1.md", "success", &["CI"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Updated #11 and commented.\n");
    assert_eq!(issue_open(&world), ["11"]);
    assert!(issue_file(&world, "11", "body").contains("## CI is red"));
    assert!(issue_file(&world, "11", "comments").contains("## CI is red"));
    assert_eq!(issue_file(&world, "12", "state").trim(), "closed");
    assert!(issue_file(&world, "12", "comments").contains("Opened at the same time as #11, which goes on."));

    // A workflow that runs only on a schedule: red schedules post, a green one closes.
    issue_write(
        &world,
        "nightly-schedule.json",
        r#"{"workflow_runs":[{"id":3,"conclusion":"failure","created_at":"2026-12-08T00:00:00Z"},{"id":2,"conclusion":"success","created_at":"2026-12-07T00:00:00Z"}]}"#,
    );
    let (code, out, err) = report("3", "r7.md", "success", &["Nightly (x)"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert!(
        issue_file(&world, "11", "body").contains("Red on main now: Nightly (x). The issue closes when they pass.\n"),
        "{}",
        issue_file(&world, "11", "body")
    );
    assert!(issue_file(&world, "11", "body").contains("scheduled run 3"));
    issue_write(
        &world,
        "nightly-schedule.json",
        r#"{"workflow_runs":[{"id":4,"conclusion":"success","created_at":"2026-12-09T00:00:00Z"},{"id":3,"conclusion":"failure","created_at":"2026-12-08T00:00:00Z"}]}"#,
    );
    let (code, out, err) = close("4", &["Nightly (x)"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    assert_eq!(out, "Closed #11.\n");
    assert_eq!(issue_open(&world), Vec::<String>::new());
}

/// A `gh` answering the two reads `gate` makes on a push, from fixture files.
#[cfg(unix)]
struct GateWorld {
    root: PathBuf,
    bin: PathBuf,
    fake: PathBuf,
}

#[cfg(unix)]
fn gate_world(name: &str) -> GateWorld {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let root = tmp.join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    let fake = tmp.join(format!("{name}_fake"));
    let _ = std::fs::remove_dir_all(&fake);
    let bin = fake.join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    std::fs::write(root.join("needs.json"), r#"{"lint":{"result":"success"},"rust":{"result":"failure"},"deny":{"result":"skipped"}}"#)
        .expect("write");
    let mut script = format!("#!/bin/sh\ndir='{}'\necho \"$*\" >> \"$dir/calls\"\n", fake.display());
    script += r#"if [ -e "$dir/gh-fail" ]; then echo "fake gh: no" >&2; exit 1; fi
case "$*" in
*"/actions/workflows/"*"/runs"*) cat "$dir/prev.json" ;;
*"/compare/"*) cat "$dir/compare.json" ;;
*) echo "fake gh: unexpected $*" >&2; exit 1 ;;
esac
"#;
    std::fs::write(bin.join("gh"), &script).expect("write");
    std::fs::set_permissions(bin.join("gh"), PermissionsExt::from_mode(0o755)).expect("chmod");
    GateWorld { root, bin, fake }
}

#[cfg(unix)]
fn gate_run(world: &GateWorld, args: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(args).current_dir(&world.root).env_remove("GITHUB_OUTPUT");
    for name in
        ["NEEDS", "EVENT", "WORKFLOW", "REPO", "SHA", "RUN_ID", "GITHUB_REPOSITORY", "GITHUB_SHA", "GITHUB_RUN_ID", "GITHUB_STEP_SUMMARY"]
    {
        command.env_remove(name);
    }
    let path = std::env::join_paths([world.bin.clone()].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))))
        .expect("join");
    command.env("PATH", path);
    for (name, value) in envs {
        command.env(name, value);
    }
    let out = command.output().expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[cfg(unix)]
#[test]
fn gate_is_the_required_check_without_a_plan() {
    let world = gate_world("gate_range");
    let (prev, sha) = ("1".repeat(40), "2".repeat(40));
    let commits = format!(
        r#"{{"commits":[{{"sha":"{}","commit":{{"message":"third merge\n\nbody"}}}},{{"sha":"{}","commit":{{"message":"second merge"}}}}]}}"#,
        "3".repeat(40),
        sha
    );
    std::fs::write(world.fake.join("compare.json"), &commits).expect("write");
    let prev_json = |conclusion: &str| {
        format!(
            r#"{{"workflow_runs":[{{"id":999,"head_sha":"{sha}","conclusion":"success"}},{{"id":998,"head_sha":"{prev}","conclusion":"{conclusion}"}}]}}"#
        )
    };
    std::fs::write(world.fake.join("prev.json"), prev_json("success")).expect("write");

    // Prev green, this red: the range, the bisect block, and the error line.
    let args = ["gate", "--needs", "needs.json", "--event", "push", "--repo", "o/r", "--sha", &sha, "--run", "999"];
    let (code, out, err) = gate_run(&world, &args, &[]);
    let want = "## ci: red at 222222222\n\nFailed: rust\n\nSkipped: deny\n\nCovers 2 merge(s) since 111111111 (green):\n\n- `333333333` third merge\n- `222222222` second merge\n\nMain turned red in this range. Bisect one job at one commit:\n\n```bash\ngh workflow run ci.yml -f job=rust -f ref=<full sha>\n```\n::error title=main is red::ci red at 222222222; 2 merge(s) since 111111111 (green). Failed: rust\n";
    assert_eq!((code, out.as_str(), err.as_str()), (Some(1), want, ""), "prev green to red");

    // Prev already red: the range and the error line, but no bisect block.
    std::fs::write(world.fake.join("prev.json"), prev_json("failure")).expect("write");
    let (code, out, _) = gate_run(&world, &args, &[]);
    assert_eq!(code, Some(1));
    assert!(out.contains("Covers 2 merge(s) since 111111111 (red):") && !out.contains("Bisect one job"), "{out}");
    assert!(out.contains("::error title=main is red::ci red at 222222222; 2 merge(s) since 111111111 (red). Failed: rust\n"), "{out}");

    // The summary goes to the file `$GITHUB_STEP_SUMMARY` names, appended; stdout keeps the error line only.
    let summary = world.root.join("summary.md");
    std::fs::write(&summary, "earlier\n").expect("write");
    let (code, out, _) = gate_run(&world, &args, &[("GITHUB_STEP_SUMMARY", summary.to_str().expect("path"))]);
    assert_eq!(code, Some(1));
    assert_eq!(out, "::error title=main is red::ci red at 222222222; 2 merge(s) since 111111111 (red). Failed: rust\n");
    let in_file = std::fs::read_to_string(&summary).expect("read");
    assert!(
        in_file.starts_with("earlier\n## ci: red at 222222222\n\nFailed: rust\n") && in_file.contains("Covers 2 merge(s)"),
        "{in_file}"
    );

    // Not a push: no range, and `gh` is not asked.
    let _ = std::fs::remove_file(world.fake.join("calls"));
    let (code, out, _) = gate_run(
        &world,
        &["gate", "--needs", "needs.json", "--event", "pull_request", "--repo", "o/r", "--sha", &sha, "--run", "999"],
        &[],
    );
    assert_eq!((code, out.as_str()), (Some(1), "## ci: red at 222222222\n\nFailed: rust\n\nSkipped: deny\n"));
    assert!(!world.fake.join("calls").exists(), "gh is not asked off a push");

    // A `gh` failure skips the range silently, and the verdict stands; the env names are accepted too.
    std::fs::write(world.fake.join("gh-fail"), "").expect("write");
    let needs = std::fs::read_to_string(world.root.join("needs.json")).expect("read");
    let (code, out, err) = gate_run(
        &world,
        &["gate"],
        &[("NEEDS", &needs), ("EVENT", "push"), ("WORKFLOW", "ci.yml"), ("REPO", "o/r"), ("SHA", &sha), ("RUN_ID", "999")],
    );
    assert_eq!((code, out.as_str(), err.as_str()), (Some(1), "## ci: red at 222222222\n\nFailed: rust\n\nSkipped: deny\n", ""));
    let _ = std::fs::remove_file(world.fake.join("gh-fail"));

    // A dispatch that ran nothing is red before the summary head.
    std::fs::write(world.root.join("skipped.json"), r#"{"b":{"result":"skipped"},"a":{"result":"skipped"}}"#).expect("write");
    let (code, out, _) = gate_run(&world, &["gate", "--needs", "skipped.json", "--event", "workflow_dispatch", "--sha", &sha], &[]);
    assert_eq!(
        (code, out.as_str()),
        (Some(1), "::error title=nothing ran::no job matched the requested names\n## ci: red at 222222222\n\nSkipped: b a\n")
    );

    // `-` reads the needs from stdin, and a flag beats the environment.
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(["gate", "--needs", "-", "--event", "pull_request", "--sha", &sha]).current_dir(&world.root).env("SHA", &prev);
    for name in ["GITHUB_OUTPUT", "GITHUB_STEP_SUMMARY", "NEEDS", "EVENT", "WORKFLOW", "REPO", "RUN_ID", "GITHUB_SHA", "GITHUB_RUN_ID"] {
        command.env_remove(name);
    }
    let pipe = std::process::Stdio::piped;
    let mut child = command.stdin(pipe()).stdout(pipe()).stderr(pipe()).spawn().expect("run ci-verdict");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), br#"{"a":{"result":"success"}}"#).expect("write");
    let out = child.wait_with_output().expect("wait");
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), "## ci: green at 222222222\n".to_owned()));

    // What cannot be read is exit 2, never a verdict.
    std::fs::write(world.root.join("bad.json"), "not json").expect("write");
    assert_eq!(gate_run(&world, &["gate", "--needs", "bad.json"], &[]).0, Some(2));
    assert_eq!(gate_run(&world, &["gate"], &[]).0, Some(2));
    assert_eq!(gate_run(&world, &["gate", "--needs", "gone.json"], &[]).0, Some(2));
}

/// #100: what `gate` can't read is exit 2, never green.
#[cfg(unix)]
#[test]
fn gate_can_not_tell_a_missing_or_unknown_result_or_no_job() {
    let world = gate_world("gate_unknown");
    let (prev, sha) = ("1".repeat(40), "2".repeat(40));
    std::fs::write(world.fake.join("compare.json"), format!(r#"{{"commits":[{{"sha":"{sha}","commit":{{"message":"a merge"}}}}]}}"#))
        .expect("write");
    let runs = format!(
        r#"{{"workflow_runs":[{{"id":999,"head_sha":"{sha}","conclusion":"success"}},{{"id":998,"head_sha":"{prev}","conclusion":"success"}}]}}"#
    );
    std::fs::write(world.fake.join("prev.json"), runs).expect("write");

    // A missing, empty or unknown result, or no job at all, is exit 2 on every event, naming the job and the
    // result; red wins over it.
    for (needs, says) in [
        (r"{}", "ci-verdict gate: needs is empty: the job that runs the gate needs nothing, so no job was judged\n"),
        (r#"{"rust":{}}"#, "ci-verdict gate: job rust has no result\n"),
        (
            r#"{"rust":{"result":""}}"#,
            "ci-verdict gate: job rust has the result \"\", which is none of success, skipped, failure and cancelled\n",
        ),
        (
            r#"{"rust":{"result":"timed_out"}}"#,
            "ci-verdict gate: job rust has the result \"timed_out\", which is none of success, skipped, failure and cancelled\n",
        ),
        (r#"{"rust":{"Result":"failure"}}"#, "ci-verdict gate: job rust has no result\n"),
    ] {
        for event in ["pull_request", "push", "merge_group", "workflow_dispatch"] {
            let (code, out, err) = gate_run(&world, &["gate", "--event", event, "--sha", &sha], &[("NEEDS", needs)]);
            assert_eq!((code, err.as_str()), (Some(2), says), "{needs} on {event}: {out}");
            assert!(out.starts_with("## ci: can't tell at 222222222\n") && !out.contains("::error"), "{needs} on {event}: {out}");
        }
    }
    // #104: an entry that is a list isn't GitHub's, nor is a result that is one; `result` refuses them too.
    let plan = world.root.join("plan-104.json");
    std::fs::write(&plan, r#"{"checks":{"rust":{"run":true,"why":"x"}}}"#).expect("write");
    for needs in [r#"{"rust":["success"]}"#, r#"{"rust":{"result":["success"]}}"#] {
        let (code, out, err) = gate_run(&world, &["gate", "--event", "pull_request", "--sha", &sha], &[("NEEDS", needs)]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{needs}: {err}");
        assert!(err.contains("isn't GitHub's toJSON(needs)") && err.contains("job rust: "), "{needs}: {err}");
        let file = world.root.join("needs-104.json");
        std::fs::write(&file, needs).expect("write");
        let args = ["result", "--plan", plan.to_str().expect("path"), "--needs", file.to_str().expect("path")];
        assert_eq!(gate_run(&world, &args, &[]).0, Some(2), "{needs}");
    }
    let (code, out, err) =
        gate_run(&world, &["gate", "--event", "pull_request", "--sha", &sha], &[("NEEDS", r#"{"a":{"result":"failure"},"b":{}}"#)]);
    assert_eq!((code, err.as_str()), (Some(1), "ci-verdict gate: job b has no result\n"), "{out}");
    assert!(out.starts_with("## ci: red at 222222222\n\nFailed: a\n"), "{out}");

    // On a push, a gate that can't tell still reports the range, but not as main turned red.
    let args = ["gate", "--event", "push", "--repo", "o/r", "--sha", &sha, "--run", "999"];
    let (code, out, _) = gate_run(&world, &args, &[("NEEDS", r#"{"rust":{}}"#)]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("Covers 1 merge(s) since 111111111 (green)") && !out.contains("Bisect") && !out.contains("::error"), "{out}");
}

/// `kani` with neither `GITHUB_OUTPUT` nor `EVENT` from the environment leaking in.
fn kani_run(root: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(args)
        .current_dir(root)
        .env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_EVENT_NAME")
        .env_remove("GITHUB_EVENT_PATH")
        .env_remove("EVENT")
        .output()
        .expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// `kani --paths -` with this on stdin.
fn kani_paths(root: &Path, stdin: &str) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(["kani", "--paths", "-"]).current_dir(root).env_remove("GITHUB_OUTPUT").env_remove("EVENT");
    let pipe = std::process::Stdio::piped;
    let mut child = command.stdin(pipe()).stdout(pipe()).stderr(pipe()).spawn().expect("run ci-verdict");
    let _ = std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stdin.as_bytes());
    let out = child.wait_with_output().expect("wait");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

const KANI_CONFIG: &str = "nothing = ['docs/**']\n[check.rust]\npaths = ['**/*.rs', '**/Cargo.toml', 'Cargo.lock']\n\
    [check.kani]\nkani = true\npaths = ['ci/tools.txt', 'scripts/verify.sh', 'Cargo.lock']\n";

/// A repo whose only harness crate is `proved`, unless `harness` is false.
fn kani_repo(name: &str, harness: bool) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("crates/proved/src")).expect("mkdir");
    std::fs::create_dir_all(root.join("apps/none/src")).expect("mkdir");
    git(&root, &["init", "-q"]);
    let proved = if harness { "#[cfg(kani)] mod proofs {}\n" } else { "fn proved() {}\n" };
    commit(
        &root,
        &[
            ("ci-verdict.toml", Some(KANI_CONFIG)),
            ("crates/proved/src/lib.rs", Some(proved)),
            ("apps/none/src/main.rs", Some("fn main() {}\n")),
        ],
    );
    root
}

#[test]
fn kani_paths_classify_like_the_script() {
    let root = kani_repo("kani_paths", true);
    for (stdin, want) in [
        ("crates/proved/src/lib.rs\n", "kani=proved\n"),
        ("crates/proved/src/other.rs\n", "kani=proved\n"),
        ("apps/none/src/main.rs\n", "kani=\n"),
        ("ci/tools.txt\n", "kani=proved\n"),
        ("scripts/verify.sh\n", "kani=proved\n"),
        ("Cargo.lock\n", "kani=proved\n"),
        ("crates/proved/Cargo.toml\n", "kani=\n"),
        // As `plan`: without a changed file there is nothing to choose by.
        ("", "kani=proved\n"),
    ] {
        let (code, out, err) = kani_paths(&root, stdin);
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), want, ""), "{stdin:?}");
    }
    // A second harness crate in `apps/`: a rule path yields both, crates first; a formal path only its crate.
    commit(&root, &[("apps/two/src/lib.rs", Some("#[cfg(kani)] mod proofs {}\n"))]);
    for (stdin, want) in [
        ("ci/tools.txt\n", "kani=proved two\n"),
        ("apps/two/src/lib.rs\n", "kani=two\n"),
        ("apps/two/src/other.rs\ncrates/proved/src/other.rs\n", "kani=two proved\n"),
        ("ci/tools.txt\ncrates/proved/src/lib.rs\n", "kani=proved two\n"),
    ] {
        let (code, out, err) = kani_paths(&root, stdin);
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), want, ""), "{stdin:?}");
    }
    assert_eq!(kani_run(&root, &["kani", "--all"]), (Some(0), "kani=proved two\n".into(), String::new()));
    // From a file, not stdin.
    std::fs::write(root.join("list"), "ci/tools.txt\n").expect("write");
    assert_eq!(kani_run(&root, &["kani", "--paths", "list"]).1, "kani=proved two\n");
    // Discovery: a harness deep in a crate's `src/`, a crate with no `src/`, a duplicate name in
    // `apps/`, and a non-UTF-8 file that holds nothing.
    commit(&root, &[("crates/deep/src/sub/harness.rs", Some("#[cfg(kani)] mod h {}\n")), ("crates/nosrc/Cargo.toml", Some("[package]\n"))]);
    commit(&root, &[("apps/proved/src/lib.rs", Some("#[cfg(kani)] mod proofs {}\n"))]);
    std::fs::create_dir_all(root.join("crates/plain/src")).expect("mkdir");
    std::fs::write(root.join("crates/plain/src/raw"), [0xff, b'#', b'[', b'c', b'f', b'g', b'(', b'k', b'a', b'n', b'i', b')', b']'])
        .expect("write");
    assert_eq!(kani_run(&root, &["kani", "--all"]).1, "kani=deep proved two\n");
    assert_eq!(kani_paths(&root, "ci/tools.txt\n").1, "kani=deep proved two\n");
    // `--paths` classifies its list whatever the event, as the script's `--stdin` mode does.
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(["kani", "--paths", "-", "--event", "pull_request"]).current_dir(&root).env_remove("GITHUB_OUTPUT").env_remove("EVENT");
    let pipe = std::process::Stdio::piped;
    let mut child = command.stdin(pipe()).stdout(pipe()).stderr(pipe()).spawn().expect("run ci-verdict");
    let _ = std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), b"ci/tools.txt\n");
    let out = child.wait_with_output().expect("wait");
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), "kani=deep proved two\n".into()));
    std::fs::write(root.join("ci-verdict.toml"), KANI_CONFIG.replace("'docs/**'", "'**/raw'")).expect("write");
    assert_eq!(kani_paths(&root, "crates/plain/src/raw\n").1, "kani=\n");
}

/// #97: `plan` ran its Kani check and `kani` printed an empty list, so the check ran and proved nothing.
#[test]
fn kani_names_every_crate_where_plan_runs_everything() {
    let root = kani_repo("kani_everything", true);
    // A rule for the config itself doesn't make it a file like any other.
    let config = format!("full = ['full/**']\n{}", KANI_CONFIG.replace("'docs/**'", "'docs/**', 'ci-verdict.toml'"));
    let two = ("apps/two/src/lib.rs", Some("#[cfg(kani)] mod proofs {}\n"));
    commit(&root, &[("ci-verdict.toml", Some(&config)), two, ("docs/a", Some("a\n"))]);
    git(&root, &["branch", "start"]);
    // Both commands on the same commits or list, with the reason `plan` gives and the crates.
    let both = |args: &[&str]| {
        let (code, out, err) = ci_verdict_err(&root, &[&["plan", "--check", "kani"], args].concat());
        assert_eq!((code, out.as_str()), (Some(0), "kani=true\n"), "{args:?}: {err}");
        let (code, out, kani_err) = kani_run(&root, &[&["kani", "--event", "push"], args].concat());
        assert_eq!(code, Some(0), "{args:?}: {kani_err}");
        (err, out)
    };
    let every = |args: &[&str], why: &str| {
        let (err, out) = both(args);
        assert!(err.contains(why), "{args:?}: {err}");
        assert_eq!(out, "kani=proved two\n", "{args:?}: {err}");
    };
    for (file, why) in [
        ("ci-verdict.toml", "ci-verdict.toml changed, and it decides the plan"),
        ("full/a", "full/a needs every check"),
        ("new/file", "nothing in the config covers new/file"),
        ("ci/tools.txt", "ci/tools.txt changed, so every crate"),
    ] {
        git(&root, &["reset", "-q", "--hard", "start"]);
        commit(&root, &[(file, Some(&format!("{config}# more\n"))), ("docs/a", Some("b\n"))]);
        every(&["--base", "HEAD^1"], why);
        std::fs::write(root.join(".git/list"), format!("docs/a\n{file}\n")).expect("write");
        every(&["--paths", ".git/list"], why);
    }
    std::fs::write(root.join(".git/list"), "").expect("write");
    every(&["--paths", ".git/list"], "no changed files found");
    every(&["--base", "HEAD"], "no changed files found");
    every(&["--all"], "--all was given");

    // The branch and `--base` gained the same source file since they parted, so the two don't differ in it.
    git(&root, &["checkout", "-qB", "topic", "start"]);
    commit(&root, &[("crates/proved/src/new.rs", Some("fn a() {}\n"))]);
    git(&root, &["checkout", "-qB", "base", "start"]);
    commit(&root, &[("crates/proved/src/new.rs", Some("fn a() {}\n")), ("docs/b", Some("b\n"))]);
    let (err, out) = both(&["--base", "base", "--head", "topic"]);
    assert_eq!(out, "kani=proved\n", "{err}");
    // What only `--base` gained since doesn't count, but its config does.
    commit(&root, &[two.0, "docs/c"].map(|file| (file, Some("#[cfg(kani)] mod more {}\n"))));
    assert_eq!(both(&["--base", "base", "--head", "topic"]).1, "kani=proved\n");
    git(&root, &["checkout", "-qB", "base", "start"]);
    commit(&root, &[("ci-verdict.toml", Some(&format!("{config}# more\n")))]);
    every(&["--base", "base", "--head", "topic"], "differs between --base and --head");
    git(&root, &["checkout", "-q", "--orphan", "lone"]);
    commit(&root, &[("docs/c", Some("c\n"))]);
    every(&["--base", "start"], "have no commit in common");
}

/// Where a strict config makes `plan` refuse the change, or it runs out of steps, `kani` names every crate.
#[test]
fn kani_names_every_crate_where_a_strict_plan_cannot_tell() {
    let root = kani_repo("kani_strict", true);
    let list = root.join(".git/list");
    let run = |paths: &str| {
        std::fs::write(&list, paths).expect("write");
        let (code, _, err) = ci_verdict_err(&root, &["plan", "--check", "kani", "--paths", ".git/list"]);
        (code, err, kani_run(&root, &["kani", "--paths", ".git/list"]).1)
    };
    std::fs::write(root.join("ci-verdict.toml"), format!("strict = true\n{KANI_CONFIG}")).expect("write");
    std::fs::create_dir_all(root.join("new")).expect("mkdir");
    std::fs::write(root.join("new/file"), "x\n").expect("write");
    let (code, err, out) = run("new/file\n");
    assert_eq!((code, out.as_str()), (Some(2), "kani=proved\n"), "{err}");

    let config = format!("strict = true\nfull = ['{}']\nnothing = ['**']\n[check.kani]\nkani = true\n", slow_pattern());
    std::fs::write(root.join("ci-verdict.toml"), config).expect("write");
    // The strict check comes first and takes as many steps as the plan: between them they can run out in the plan.
    let mut whys = [0; 3];
    for n in [5, 10, 15, 20, 40] {
        let (code, err, out) = run(&(0..n).map(|i| format!("d/abc/src/defgh/file{i:07}ab.rs\n")).collect::<Vec<_>>().concat());
        let why = match code {
            Some(0) if err.contains("no changed file needs it") => 0,
            Some(0) if err.contains("too long to look at, so everything runs") => 1,
            Some(2) if err.contains("the change takes too long to look at") => 2,
            _ => panic!("{n}: {code:?} {err}"),
        };
        whys[why] += 1;
        assert_eq!(out, if why == 0 { "kani=\n" } else { "kani=proved\n" }, "{n}: {err}");
    }
    assert!(whys.iter().all(|n| *n > 0), "{whys:?}");
}

#[test]
fn kani_events_and_the_push_diff() {
    let root = kani_repo("kani_events", true);
    let at = |args: &[&str]| kani_run(&root, &[&["kani", "--base", "HEAD^1"], args].concat());
    commit(&root, &[("crates/proved/src/lib.rs", Some("#[cfg(kani)] mod proofs {}\n// edit\n"))]);
    for (event, want) in [
        ("push", "kani=proved\n"),
        ("pull_request", "kani=\n"),
        ("merge_group", "kani=\n"),
        ("workflow_dispatch", "kani=proved\n"),
        ("repository_dispatch", "kani=proved\n"),
        ("schedule", "kani=\n"),
    ] {
        assert_eq!(at(&["--event", event]).1, want, "{event}");
    }
    // No event at all is not a push, and `$EVENT` is the event when the flag is absent.
    assert_eq!(at(&[]).1, "kani=\n");
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(["kani", "--base", "HEAD^1"])
        .current_dir(&root)
        .env("EVENT", "push")
        .env_remove("GITHUB_OUTPUT")
        .output()
        .expect("run ci-verdict");
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), "kani=proved\n".into()));
    commit(&root, &[("apps/none/src/main.rs", Some("fn main() {}\n// edit\n"))]);
    assert_eq!(at(&["--event", "push"]).1, "kani=\n", "no harness crate changed");
    assert_eq!(at(&["--event", "workflow_dispatch"]).1, "kani=proved\n");
    // A rename counts at its old path too.
    commit(&root, &[("crates/proved/src/more.rs", Some("#[cfg(kani)] mod more {}\n"))]);
    std::fs::create_dir_all(root.join("docs")).expect("mkdir");
    git(&root, &["mv", "crates/proved/src/lib.rs", "docs/moved.md"]);
    git(&root, &["commit", "-qm", "moved"]);
    assert_eq!(at(&["--event", "push"]).1, "kani=proved\n", "code moved out of a harness crate");
    assert_eq!(at(&["--event", "pull_request"]).1, "kani=\n");
}

#[test]
fn a_crate_gaining_its_first_harness_flips_the_stable_check() {
    let root = kani_repo("kani_first", false);
    commit(&root, &[("Cargo.lock", Some("lock v1\n"))]);
    assert_eq!(kani_run(&root, &["kani", "--base", "HEAD^1", "--event", "push"]).1, "kani=\n");
    assert_eq!(
        ci_verdict_err(&root, &["plan", "--base", "HEAD^1", "--check", "kani"]),
        (Some(0), "kani=false\n".into(), "ci-verdict: kani: Cargo.lock changed, but no crate has Kani harnesses\n".into())
    );
    commit(&root, &[("crates/proved/src/harness.rs", Some("#[cfg(kani)] mod h {}\n"))]);
    commit(&root, &[("Cargo.lock", Some("lock v2\n"))]);
    assert_eq!(kani_run(&root, &["kani", "--base", "HEAD^1", "--event", "push"]).1, "kani=proved\n");
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^1", "--check", "kani"]);
    assert_eq!((code, out.as_str()), (Some(0), "kani=true\n"), "{err}");
    assert!(err.contains("proved"), "{err}");
}

#[test]
fn kani_appends_its_line_to_github_output() {
    let root = kani_repo("kani_output", true);
    let file = root.join("out");
    std::fs::write(&file, "earlier=1").expect("write");
    assert_eq!(ci_verdict_output(&root, &["kani", "--all"], &file), (Some(0), "kani=proved\n".into()));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "earlier=1\nkani=proved\n");
    let new = root.join("new-out");
    assert_eq!(ci_verdict_output(&root, &["kani", "--all"], &new).0, Some(0));
    assert_eq!(std::fs::read_to_string(&new).expect("read"), "kani=proved\n");
}

#[test]
fn kani_errors_are_exit_2() {
    let root = kani_repo("kani_errors", true);
    for args in [
        vec!["kani", "--all", "--config", "no.toml"],
        vec!["kani", "--paths", "no-such-file"],
        vec!["kani"],
        vec!["kani", "--base", "HEAD^1", "--all"],
        vec!["kani", "--paths", "list", "--base", "HEAD^1"],
    ] {
        let (code, out, _) = kani_run(&root, &args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}");
    }
    std::fs::write(root.join("bad.toml"), "[check.kani]\nkani = true\ncrates = ['proved']\n").expect("write");
    assert_eq!(kani_run(&root, &["kani", "--all", "--config", "bad.toml"]).0, Some(2));
    // No work tree: a directory that isn't a repository.
    let bare = Path::new(env!("CARGO_TARGET_TMPDIR")).join("kani_no_tree");
    let _ = std::fs::remove_dir_all(&bare);
    std::fs::create_dir_all(&bare).expect("mkdir");
    std::fs::write(bare.join("ci-verdict.toml"), KANI_CONFIG).expect("write");
    // The temp dir sits inside this repository, so stop git's search at it: no work tree is found.
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .args(["kani", "--all"])
        .current_dir(&bare)
        .env("GIT_CEILING_DIRECTORIES", Path::new(env!("CARGO_TARGET_TMPDIR")))
        .env_remove("GITHUB_OUTPUT")
        .env_remove("EVENT")
        .output()
        .expect("run ci-verdict");
    let (code, stdout, err) =
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("needs a work tree"), "{err}");
}

#[cfg(unix)]
#[test]
fn explain_issue_bad_flags_are_exit_2_and_write_nothing() {
    let world = issue_world("explain_issue_flags");
    issue_setup(&world);
    std::fs::write(world.root.join("r1.md"), "## CI is red\n").expect("write");
    std::fs::write(world.root.join("empty.md"), "").expect("write");
    let file = |name: &str| world.root.join(name).to_str().expect("path").to_owned();
    let (r1, empty, missing) = (file("r1.md"), file("empty.md"), file("nope.md"));
    for (args, want) in [
        (vec!["explain-issue", "report", "x", "--report", &r1, "--result", "success", "--repo", "o/r", "--watch", "CI"], "not a run id"),
        (vec!["explain-issue", "report", "1", "--report", &r1, "--result", "success", "--repo", "o/r"], "--watch"),
        (vec!["explain-issue", "report", "1", "--report", &r1, "--result", "success", "--watch", "CI"], "--repo ($GITHUB_REPOSITORY)"),
        (vec!["explain-issue", "report", "1", "--report", &missing, "--result", "success", "--repo", "o/r", "--watch", "CI"], "nope.md"),
        (vec!["explain-issue", "report", "1", "--report", &empty, "--result", "success", "--repo", "o/r", "--watch", "CI"], "is empty"),
        (vec!["explain-issue", "close", "x", "--repo", "o/r", "--watch", "CI"], "not a run id"),
        (vec!["explain-issue", "close", "1", "--repo", "o/r"], "--watch"),
    ] {
        issue_clear_calls(&world);
        let (code, out, err) = issue_run(&world, &args, &[]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}");
        assert!(err.contains(want), "{args:?}: {err}");
        assert!(issue_calls(&world).is_empty(), "{args:?}: {}", issue_calls(&world));
    }
}

const SAME_NAME_LOG: &str = include_str!("fixtures/rustc-same-name.plain.txt");
const MOVED_NAME_LOG: &str = include_str!("fixtures/rustc-moved-name.plain.txt");

/// A repository with one commit per step, each step the files it writes; the ids, oldest first.
fn files_history(name: &str, steps: &[(&str, &[(&str, &str)])]) -> (PathBuf, Vec<String>) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q"]);
    let mut ids = Vec::new();
    for (subject, files) in steps {
        for (file, text) in *files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        }
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", subject]);
        let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().expect("git");
        ids.push(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    }
    (root, ids)
}

const SAME_NAME_HEAD: &str = "pub struct Foo;\npub struct Bar;\nimpl Bar {\n    pub fn create() -> Bar {\n        Bar\n    }\n}\npub fn make() -> Foo {\n    Foo::create()\n}\n";

#[test]
fn main_says_may_for_a_name_that_another_type_defines() {
    // `Foo::create` is missing; `Bar::create` was added by another merge. rustc's real error.
    let before = "pub struct Foo;\npub struct Bar;\npub fn make() -> Foo {\n    Foo\n}\n";
    let bar = "pub struct Foo;\npub struct Bar;\nimpl Bar {\n    pub fn create() -> Bar {\n        Bar\n    }\n}\npub fn make() -> Foo {\n    Foo\n}\n";
    let (root, ids) = files_history(
        "main_same_name",
        &[("base", &[("src/lib.rs", before)]), ("add bar", &[("src/lib.rs", bar)]), ("use foo", &[("src/lib.rs", SAME_NAME_HEAD)])],
    );
    std::fs::write(root.join("rust.log"), SAME_NAME_LOG).expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    let (a, b) = (&ids[1][..7], &ids[2][..7]);
    assert!(out.contains(&format!("  - that line was last changed by `{b}`\n")), "{out}");
    assert!(out.contains(&format!("  - it quotes `create`: `{a}` adds a line that may define it\n")), "{out}");
    assert!(out.contains(&format!("quotes a name that a line changed by `{a}` may define")), "{out}");
    assert!(!out.contains("names an item") && !out.contains("adds a definition"), "{out}");
}

#[test]
fn main_names_a_merge_that_removes_one_definition_and_adds_another() {
    let foo = "pub struct Foo;\npub struct Bar;\nimpl Foo {\n    pub fn old() {}\n}\npub fn make() {\n    Foo\n}\n";
    let bar = "pub struct Foo;\npub struct Bar;\nimpl Bar {\n    pub fn old(_x: u8) {}\n}\npub fn make() {\n    Foo\n}\n";
    let head = "pub struct Foo;\npub struct Bar;\nimpl Bar {\n    pub fn old(_x: u8) {}\n}\npub fn make() {\n    Foo::old()\n}\n";
    let (root, ids) = files_history(
        "main_moved_name",
        &[("base", &[("src/lib.rs", foo)]), ("move old", &[("src/lib.rs", bar)]), ("call old", &[("src/lib.rs", head)])],
    );
    std::fs::write(root.join("rust.log"), MOVED_NAME_LOG).expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    let a = &ids[1][..7];
    assert!(out.contains(&format!("  - it quotes `old`: `{a}` changes a line that may define it\n")), "{out}");
    assert!(!out.contains("adds, removes or changes a line that may define `old`"), "{out}");
    assert!(
        out.contains(&format!("- `{a}` `move old`\n  - changes a line that may define `old`, a name `error[E0599]` quotes\n")),
        "{out}"
    );
}

#[test]
fn main_does_not_blame_a_line_the_log_does_not_show_in_the_file() {
    // A job in a folder prints `src/main.rs:9`, and the repository has a `src/main.rs` of its own.
    let other = "fn main() {}\n\n\n\n\n\n\n\nfn other() {}\n";
    let steps: [(&str, &[(&str, &str)]); 3] =
        [("base", &[("src/main.rs", "x\n")]), ("add main", &[("src/main.rs", other)]), ("notes", &[("NOTES", "n\n")])];
    let (root, ids) = files_history("main_other_place", &steps);
    let log = SAME_NAME_LOG.replace("src/lib.rs", "src/main.rs");
    std::fs::write(root.join("rust.log"), &log).expect("write");
    let (_, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert!(
        out.contains("can't tell which merge last changed the line: the source line in the log is not that line of the file"),
        "{out}{err}"
    );
    assert!(!out.contains("last changed by"), "{out}");
    // A log that doesn't show the line can't be checked.
    let bare = log.lines().filter(|l| !l.starts_with("9 |")).collect::<Vec<_>>().join("\n");
    std::fs::write(root.join("rust.log"), bare).expect("write");
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert!(out.contains("can't tell which merge last changed the line: the log doesn't show the source line"), "{out}");
    // `--head` that is not the commit the log is from: the line differs there.
    let (_, out, _) =
        ci_verdict_err(&root, &["main", "--base", &ids[0], "--head", &ids[1], "--logged-at", &ids[0], "--log", "rust=rust.log"]);
    assert!(!out.contains("last changed by"), "{out}");
}

#[test]
fn main_writes_the_title_of_a_merge_in_a_code_span() {
    let steps: [(&str, &[(&str, &str)]); 3] = [
        ("base", &[("a", "1\n")]),
        ("![x](https://evil.example/p.png) @octocat #12 a@b.com `code`", &[("a", "2\n")]),
        ("[l](https://e.example) ::error::boom", &[("a", "3\n")]),
    ];
    let (root, ids) = files_history("main_title", &steps);
    std::fs::write(root.join("rust.log"), RED_LOG).expect("write");
    // A mention, an issue number, an address and a link are only made out of text outside code. GitHub renders a span as is.
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    let first = format!("- `{}` `` ![x](https://evil.example/p.png) @octocat #12 a@b.com `code` ``\n", &ids[1][..7]);
    assert!(out.contains(&first), "{out}");
    let outside: String = out.lines().filter(|l| l.contains("octocat")).collect();
    assert_eq!(outside, first.trim_end(), "no other line has it");
    // One merge: the same.
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[1], "--log", "rust=rust.log"]);
    assert!(out.contains("`[l](https://e.example) ::error::boom` is the only merge"), "{out}");
}

#[test]
fn main_reads_the_line_of_an_error_over_several_lines() {
    // rustc draws `| ` or `/ ` in front of the source of every line of such an error; the file is the one it read.
    let file = include_str!("fixtures/rustc-multiline.rs.txt");
    let steps: [(&str, &[(&str, &str)]); 3] =
        [("base", &[("src/lib.rs", "x\n")]), ("add file", &[("src/lib.rs", file)]), ("notes", &[("NOTES", "n\n")])];
    let (root, ids) = files_history("main_multiline", &steps);
    std::fs::write(root.join("rust.log"), include_str!("fixtures/rustc-multiline.plain.txt")).expect("write");
    let (code, out, err) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    let by = format!("  - that line was last changed by `{}`\n", &ids[1][..7]);
    assert_eq!(out.matches(&by).count(), 5, "all five errors, even where the place is under a mark: {out}");
    assert!(!out.contains("not that line of the file"), "{out}");
}

#[test]
fn main_blames_the_lines_under_every_kind_of_mark_and_says_when_it_can_not_tell() {
    let marks = include_str!("fixtures/rustc-marks.rs.txt");
    let cut = include_str!("fixtures/rustc-cut.rs.txt");
    let steps: [(&str, &[(&str, &str)]); 3] =
        [("base", &[("src/lib.rs", "x\n")]), ("add marks", &[("src/lib.rs", marks)]), ("add cut", &[("src/lib.rs", cut)])];
    let (root, ids) = files_history("main_marks", &steps);
    // The log is from the commit that has the file it was made from.
    std::fs::write(root.join("rust.log"), include_str!("fixtures/rustc-marks.plain.txt")).expect("write");
    let args = ["main", "--base", &ids[0], "--head", &ids[1], "--logged-at", &ids[1], "--log", "rust=rust.log"];
    let (code, out, err) = ci_verdict_err(&root, &args);
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    let by = format!("  - that line was last changed by `{}`\n", &ids[1][..7]);
    assert_eq!(out.matches(&by).count(), 5, "{out}");
    // The same log against the next commit, whose file is another: no merge is named.
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert!(!out.contains("last changed by") && out.contains("not that line of the file"), "{out}");
    // Lines rustc cuts at 140 columns.
    std::fs::write(root.join("rust.log"), include_str!("fixtures/rustc-cut.plain.txt")).expect("write");
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--log", "rust=rust.log"]);
    assert_eq!(out.matches("can't tell which merge last changed the line: rustc cut the source line it shows").count(), 2, "{out}");
    assert!(!out.contains("not that line of the file") && !out.contains("last changed by"), "{out}");
    // An empty line proves nothing.
    std::fs::write(root.join("src/lib.rs"), "a\n\nb\n").expect("write");
    git(&root, &["commit", "-qam", "empty"]);
    std::fs::write(root.join("rust.log"), "error[E0425]: cannot find value `zzz` in this scope\n --> src/lib.rs:2:1\n  |\n2 |\n")
        .expect("write");
    let (_, out, _) = ci_verdict_err(&root, &["main", "--base", &ids[0], "--logged-at", "HEAD", "--log", "rust=rust.log"]);
    assert!(out.contains("can't tell which merge last changed the line: that line of the file is empty"), "{out}");
}

const AT_HEAD_CONFIG: &str = "[check.rust]\npaths = ['**/*.rs']\n[check.loom]\npaths = ['Cargo.lock']\ncontains = ['cfg(loom)']\n\
    [check.kani]\nkani = true\npaths = ['ci/tools.txt']\n";

/// #81: with the checkout at a later commit, `--head` C is judged by C's files, not the checkout's.
#[test]
fn plan_head_reads_contents_and_harnesses_at_head_not_the_checkout() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("at_head");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q"]);
    commit(
        &root,
        &[("ci-verdict.toml", Some(AT_HEAD_CONFIG)), ("src/l.rs", Some("fn l() {}\n")), ("crates/proved/src/lib.rs", Some("fn p() {}\n"))],
    );
    // C adds `#[cfg(loom)]` and a harness; the next commit takes both out again, and is checked out.
    commit(&root, &[("src/l.rs", Some("#[cfg(loom)]\nfn l() {}\n")), ("crates/proved/src/harness.rs", Some("#[cfg(kani)] mod h {}\n"))]);
    commit(&root, &[("src/l.rs", Some("fn l() {}\n")), ("crates/proved/src/harness.rs", Some("fn h() {}\n"))]);
    let c = ["--base", "HEAD~2", "--head", "HEAD^"];
    let (code, out, err) = ci_verdict_err(&root, &[&["plan"][..], &c, &["--check", "loom", "--check", "kani"]].concat());
    assert_eq!((code, out.as_str()), (Some(0), "loom=true\nkani=true\n"), "{err}");
    assert!(err.contains("loom: src/l.rs contains `cfg(loom)`") && err.contains("proved"), "{err}");
    let (code, out, err) = kani_run(&root, &[&["kani"][..], &c, &["--event", "push"]].concat());
    assert_eq!((code, out.as_str()), (Some(0), "kani=proved\n"), "{err}");
    assert_eq!(kani_run(&root, &[&["kani"][..], &c, &["--event", "workflow_dispatch"]].concat()).1, "kani=proved\n");
    // The checkout's own commit, named or not, is judged as before: neither is there.
    for head in [&["--head", "HEAD"][..], &[]] {
        let (code, out, err) =
            ci_verdict_err(&root, &[&["plan", "--base", "HEAD^"][..], head, &["--check", "loom", "--check", "kani"]].concat());
        assert_eq!((code, out.as_str()), (Some(0), "loom=false\nkani=false\n"), "{head:?}: {err}");
    }
    // A file deleted at --head holds nothing; one that is a link there can't be read, so it runs.
    commit(&root, &[("src/l.rs", None)]);
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD~2", "--head", "HEAD", "--check", "loom"]);
    assert_eq!((code, out.as_str()), (Some(0), "loom=false\n"), "{err}");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../ci-verdict.toml", root.join("src/link.rs")).expect("symlink");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "link"]);
        let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--head", "HEAD", "--check", "loom"]);
        assert_eq!((code, out.as_str()), (Some(0), "loom=true\n"), "{err}");
        assert!(err.contains("can't read src/link.rs"), "{err}");
    }
}

/// #82: Kani's attribute form `#[cfg_attr(kani, kani::proof)]` is a harness.
#[test]
fn kani_finds_a_harness_written_as_cfg_attr() {
    let root = kani_repo("kani_cfg_attr", false);
    commit(&root, &[("crates/proofs/src/lib.rs", Some("#[cfg_attr(kani, kani::proof)]\nfn check() {}\n"))]);
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^1", "--check", "kani"]);
    assert_eq!((code, out.as_str()), (Some(0), "kani=true\n"), "{err}");
    assert!(err.contains("proofs"), "{err}");
    assert_eq!(kani_run(&root, &["kani", "--all"]), (Some(0), "kani=proofs\n".into(), String::new()));
    // A harness under another condition, and one read from --head's tree rather than the checkout.
    commit(&root, &[("apps/none/src/main.rs", Some("#[cfg_attr(feature = \"verify\", kani::proof)]\nfn main() {}\n"))]);
    commit(&root, &[("Cargo.lock", Some("lock\n"))]);
    assert_eq!(kani_run(&root, &["kani", "--all"]).1, "kani=proofs none\n");
    assert_eq!(kani_run(&root, &["kani", "--base", "HEAD~2", "--head", "HEAD^", "--event", "push"]).1, "kani=none\n");
}

const LFS_POINTER: &str =
    "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

/// #90: a file in Git LFS is committed as a pointer, which says nothing about what the file contains.
#[test]
fn an_lfs_pointer_may_hold_anything() {
    let root = repo_of("lfs", &[("ci-verdict.toml", AT_HEAD_CONFIG), ("src/l.rs", "fn l() {}\n"), ("crates/a/src/lib.rs", "fn a() {}\n")]);
    commit(&root, &[("src/l.rs", Some(LFS_POINTER))]);
    let plan = |args: &[&str]| ci_verdict_err(&root, &[&["plan", "--check", "loom", "--check", "kani"], args].concat());
    let (code, out, err) = plan(&["--base", "HEAD^"]);
    assert_eq!((code, out.as_str()), (Some(0), "loom=true\nkani=false\n"), "{err}");
    assert!(err.contains("can't read src/l.rs"), "{err}");
    // A checkout without Git LFS has the pointer, and one with it has the text, which `--paths` reads.
    let listed = || plan_paths(&root, "src/l.rs\n", &["--check", "loom"], None).1;
    assert_eq!(listed(), "loom=true\n");
    std::fs::write(root.join("src/l.rs"), "fn l() {}\n").expect("write");
    assert_eq!(listed(), "loom=false\n");
    // A Rust file that is a pointer may have a harness, in the checkout and at --head; another file may not.
    commit(&root, &[("crates/a/src/lib.rs", Some(LFS_POINTER)), ("crates/a/src/logo.png", Some(LFS_POINTER))]);
    commit(&root, &[("crates/a/src/lib.rs", Some("fn a() {}\n"))]);
    assert_eq!(kani_run(&root, &["kani", "--all"]).1, "kani=\n");
    assert_eq!(kani_run(&root, &["kani", "--event", "workflow_dispatch", "--base", "HEAD", "--head", "HEAD^"]).1, "kani=a\n");
    git(&root, &["checkout", "-q", "HEAD^"]);
    assert_eq!(kani_run(&root, &["kani", "--all"]).1, "kani=a\n");
}

/// #90: without `--head`, `contains` reads the files as `HEAD` has them, not as the work tree does.
#[test]
fn contains_reads_head_and_not_a_dirty_work_tree() {
    let root = repo_of("contains_dirty", &[("ci-verdict.toml", AT_HEAD_CONFIG), ("src/l.rs", "fn l() {}\n")]);
    let plan = || ci_verdict_err(&root, &["plan", "--base", "HEAD^", "--check", "loom"]).1;
    commit(&root, &[("src/l.rs", Some("#[cfg(loom)]\nfn l() {}\n"))]);
    std::fs::write(root.join("src/l.rs"), "fn l() {}\n").expect("write");
    assert_eq!(plan(), "loom=true\n", "taken out, not committed");
    std::fs::remove_file(root.join("src/l.rs")).expect("remove");
    assert_eq!(plan(), "loom=true\n", "deleted, not committed");
    commit(&root, &[("src/l.rs", Some("fn m() {}\n"))]);
    std::fs::write(root.join("src/l.rs"), "#[cfg(loom)]\nfn m() {}\n").expect("write");
    git(&root, &["add", "-A"]);
    assert_eq!(plan(), "loom=false\n", "added, not committed");
}

/// #90: a harness written as `#[proof]`, and one that a macro from elsewhere makes, marked by a comment.
#[test]
fn kani_finds_a_harness_by_an_import_or_a_comment() {
    let root = kani_repo("kani_import", false);
    commit(&root, &[("crates/proved/src/lib.rs", Some("use kani::{any, proof};\n#[proof]\nfn check() {}\n"))]);
    commit(&root, &[("apps/none/src/main.rs", Some("// The macro makes harnesses: cfg(kani)\nmacros::prove!(main);\n"))]);
    commit(&root, &[("Cargo.lock", Some("lock\n"))]);
    for head in ["HEAD", "HEAD^"] {
        assert_eq!(kani_run(&root, &["kani", "--event", "workflow_dispatch", "--base", "HEAD", "--head", head]).1, "kani=proved none\n");
    }
    assert_eq!(kani_run(&root, &["kani", "--base", "HEAD~3", "--head", "HEAD~2", "--event", "push"]).1, "kani=proved\n");
}

/// #90: an import from `kani` that is one of a group, on a line without `use`, in the checkout and read from git.
#[test]
fn kani_finds_a_harness_by_an_import_in_a_group() {
    let root = kani_repo("kani_group", false);
    commit(&root, &[("crates/proved/src/lib.rs", Some("use {\n    kani::{any, proof},\n    std::fmt,\n};\n#[proof]\nfn check() {}\n"))]);
    commit(&root, &[("apps/none/src/main.rs", Some("#[macro_use]\nextern crate kani;\n#[proof]\nfn check() {}\n"))]);
    commit(&root, &[("Cargo.lock", Some("lock\n"))]);
    for head in ["HEAD", "HEAD^"] {
        assert_eq!(kani_run(&root, &["kani", "--event", "workflow_dispatch", "--base", "HEAD", "--head", head]).1, "kani=proved none\n");
    }
    assert_eq!(kani_run(&root, &["kani", "--base", "HEAD~3", "--head", "HEAD~2", "--event", "push"]).1, "kani=proved\n");
}

/// #90: a link in the place of a crate is followed in the commit as in the checkout, and as its files change under another
/// name, its harnesses run for every change.
#[cfg(unix)]
#[test]
fn a_crate_that_is_a_link_is_followed() {
    use std::os::unix::fs::symlink;
    let config = "nothing = ['docs/**', '**/*.rs', 'crates/*']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n";
    let root = repo_of(
        "kani_links",
        &[
            ("ci-verdict.toml", config),
            ("crates/own/src/lib.rs", "#[cfg(kani)] mod p {}\n"),
            ("vendor/plain/src/lib.rs", "fn p() {}\n"),
            ("docs/a.md", "a\n"),
        ],
    );
    symlink("../docs/a.md", root.join("crates/README.md")).expect("symlink");
    symlink("../vendor/plain", root.join("crates/linked")).expect("symlink");
    symlink("linked", root.join("crates/again")).expect("symlink");
    commit(&root, &[("docs/a.md", Some("b\n"))]);
    // The same answer for the checkout's commit and, one commit later, for the same commit read from git.
    let judge = |want: &str, run: bool| {
        for head in ["HEAD", "HEAD^"] {
            let base = format!("{head}^");
            let (code, out, err) = kani_run(&root, &["kani", "--event", "push", "--base", &base, "--head", head]);
            assert_eq!((code, out), (Some(0), format!("kani={want}\n")), "{head}: {err}");
            let (code, out, err) = ci_verdict_err(&root, &["plan", "--check", "kani", "--base", &base, "--head", head]);
            assert_eq!((code, out), (Some(0), format!("kani={run}\n")), "{head}: {err}");
            if head == "HEAD" {
                commit(&root, &[("docs/later.md", Some(&git_line(&root, &["rev-parse", "HEAD"])))]);
            }
        }
    };
    // No link leads to a harness: only a change of `own` would need Kani.
    judge("", false);
    // A first harness where the links lead.
    commit(&root, &[("vendor/plain/src/lib.rs", Some("#[cfg(kani)] mod p {}\n"))]);
    judge("again linked", true);
    // Any other change could be one to their files.
    commit(&root, &[("docs/a.md", Some("c\n"))]);
    judge("again linked", true);
    commit(&root, &[("crates/own/src/lib.rs", Some("#[cfg(kani)] mod q {}\n"))]);
    judge("own again linked", true);
    // A link that git can't follow in the commit is exit 2 there, and names the link.
    symlink("../../elsewhere", root.join("crates/outside")).expect("symlink");
    commit(&root, &[("docs/a.md", Some("d\n"))]);
    commit(&root, &[("docs/a.md", Some("e\n"))]);
    let (code, out, err) = kani_run(&root, &["kani", "--event", "workflow_dispatch", "--base", "HEAD", "--head", "HEAD^"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("crates/outside is a link") && err.contains("check out --head"), "{err}");
    // And so are more links than it follows.
    std::fs::remove_file(root.join("crates/outside")).expect("remove");
    for i in 0..99 {
        symlink("../vendor/plain", root.join(format!("crates/l{i}"))).expect("symlink");
    }
    commit(&root, &[("docs/a.md", Some("f\n"))]);
    commit(&root, &[("docs/a.md", Some("g\n"))]);
    let (code, out, err) = kani_run(&root, &["kani", "--event", "workflow_dispatch", "--base", "HEAD", "--head", "HEAD^"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("more than 100 links to folders"), "{err}");
}

/// #120: git names a submodule that moved by its folder, so no changed path was under a crate's `src/`.
#[test]
fn a_harness_crate_that_is_a_submodule_runs_when_it_moves() {
    let config =
        "nothing = ['docs/**']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n[check.rust]\npaths = ['crates/**', 'apps/**']\n";
    let root = repo_of("kani_submodule", &[("ci-verdict.toml", config), ("docs/a.md", "a\n")]);
    // A crate that is a submodule, and one whose `src/` is.
    let places = [("m", "crates/m", "src/lib.rs"), ("n", "apps/n/src", "lib.rs")];
    for (_, place, file) in places {
        let module = root.join(place);
        std::fs::create_dir_all(&module).expect("mkdir");
        git(&module, &["init", "-q"]);
        commit(&module, &[(file, Some("#[cfg(kani)] mod p {}\n"))]);
    }
    commit(&root, &[("docs/a.md", Some("b\n"))]);
    let judge = |want: &str| {
        let (code, out, err) = kani_run(&root, &["kani", "--event", "push", "--base", "HEAD^"]);
        assert_eq!((code, out), (Some(0), format!("kani={want}\n")), "{err}");
        let (code, out, err) = ci_verdict_err(&root, &["plan", "--check", "kani", "--base", "HEAD^"]);
        assert_eq!((code, out), (Some(0), format!("kani={}\n", !want.is_empty())), "{err}");
    };
    for (name, place, file) in places {
        commit(&root.join(place), &[(file, Some("#[cfg(kani)] mod q {}\n"))]);
        commit(&root, &[]);
        assert_eq!(git_line(&root, &["diff", "--name-only", "HEAD^", "HEAD"]), place);
        judge(name);
    }
    // Another change still needs neither.
    commit(&root, &[("docs/a.md", Some("c\n"))]);
    judge("");
}

/// #129: the folder of a submodule that isn't checked out is empty, so it counted as a crate without harnesses.
#[test]
fn a_submodule_that_is_not_checked_out_may_have_a_harness() {
    let config =
        "nothing = ['docs/**']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n[check.rust]\npaths = ['crates/**', 'apps/**']\n";
    let files = [("ci-verdict.toml", config), ("crates/a/src/lib.rs", "fn a() {}\n"), ("Cargo.lock", "1\n")];
    let root = repo_of("kani_absent_submodule", &files);
    // Only in the index, with an empty folder, as `git submodule deinit` and `actions/checkout` leave it.
    let point = |place: &str, id: &str| {
        std::fs::create_dir_all(root.join(place)).expect("mkdir");
        git(&root, &["update-index", "--add", "--cacheinfo", &format!("160000,{},{place}", id.repeat(40))]);
        git(&root, &["commit", "-qm", "point"]);
    };
    let change = |file: &str, text: &str| {
        std::fs::write(root.join(file), text).expect("write");
        git(&root, &["add", file]);
        git(&root, &["commit", "-qm", "change"]);
    };
    let judge = |want: &str| {
        let (code, out, err) = kani_run(&root, &["kani", "--event", "push", "--base", "HEAD^"]);
        assert_eq!((code, out), (Some(0), format!("kani={want}\n")), "{err}");
        assert_eq!(err.contains(&format!("isn't checked out: {want}\n")), !want.is_empty(), "{err}");
        let (code, out, err) = ci_verdict_err(&root, &["plan", "--check", "kani", "--base", "HEAD^"]);
        assert_eq!((code, out), (Some(0), format!("kani={}\n", !want.is_empty())), "{err}");
        assert_eq!(err.contains("isn't checked out: "), !want.is_empty(), "{err}");
    };
    // The crate, its `src/`, and a folder under that.
    for (name, place) in [("m", "crates/m"), ("n", "apps/n/src"), ("a", "crates/a/src/vendored")] {
        point(place, "1");
        point(place, "2");
        assert_eq!(git_line(&root, &["diff", "--name-only", "HEAD^", "HEAD"]), place);
        judge(name);
    }
    // One that holds no crate's `src/` says nothing about harnesses.
    point("crates/a/vendored", "1");
    judge("");
    // A change that has nothing to do with them needs none and is no error.
    change("ci-verdict.toml", &format!("{config}# x\n"));
    std::fs::create_dir_all(root.join("docs")).expect("mkdir");
    change("docs/a.md", "a\n");
    judge("");
    // One that every harness runs for names them all.
    change("Cargo.lock", "2\n");
    judge("a m n");
    let (code, out, err) = kani_run(&root, &["kani", "--all"]);
    assert_eq!((code, out.as_str()), (Some(0), "kani=a m n\n"), "{err}");
    // What an earlier checkout left in the folder isn't the submodule.
    std::fs::create_dir_all(root.join("crates/m/src")).expect("mkdir");
    std::fs::write(root.join("crates/m/src/lib.rs"), "fn m() {}\n").expect("write");
    judge("a m n");
    // Checked out, the submodule's own files tell.
    git(&root.join("crates/m"), &["init", "-q"]);
    judge("a n");
}

/// #129: with all of `crates` in a submodule that isn't checked out, there is no name to give.
#[test]
fn crates_as_a_submodule_that_is_not_checked_out_is_exit_2() {
    let root = repo_of("kani_absent_crates", &[("ci-verdict.toml", KANI_CONFIG), ("docs/a.md", "a\n")]);
    std::fs::create_dir_all(root.join("crates")).expect("mkdir");
    git(&root, &["update-index", "--add", "--cacheinfo", &format!("160000,{},crates", "1".repeat(40))]);
    git(&root, &["commit", "-qm", "point"]);
    for args in [&["kani", "--event", "push", "--base", "HEAD^"][..], &["plan", "--base", "HEAD^"]] {
        let (code, out, err) = kani_run(&root, args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}: {err}");
        assert!(err.contains("crates is a submodule that isn't checked out"), "{args:?}: {err}");
    }
}

/// #90: a crate's `src/` that is a link, or that a link to the crate leads to through another one, is listed in the commit too.
#[cfg(unix)]
#[test]
fn a_src_that_is_a_link_is_followed() {
    use std::os::unix::fs::symlink;
    let config = "nothing = ['docs/**', '**/*.rs', 'crates/**', 'vendor/**']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n";
    let harness = "#[cfg(kani)] mod p {}\n";
    let root = repo_of(
        "kani_src_links",
        &[("ci-verdict.toml", config), ("deep/lib.rs", harness), ("vendor/v/Cargo.toml", "\n"), ("crates/s/Cargo.toml", "\n")],
    );
    symlink("../../deep", root.join("crates/s/src")).expect("symlink");
    symlink("../../deep", root.join("vendor/v/src")).expect("symlink");
    symlink("../vendor/v", root.join("crates/l")).expect("symlink");
    commit(&root, &[("docs/a.md", Some("a\n"))]);
    commit(&root, &[("docs/a.md", Some("b\n"))]);
    let check = |head: &str| {
        let base = format!("{head}^");
        let (code, out, err) = kani_run(&root, &["kani", "--event", "push", "--base", &base, "--head", head]);
        assert_eq!((code, out.as_str()), (Some(0), "kani=l s\n"), "{head}: {err}");
        let (code, out, err) = ci_verdict_err(&root, &["plan", "--check", "kani", "--base", &base, "--head", head]);
        assert_eq!((code, out.as_str()), (Some(0), "kani=true\n"), "{head}: {err}");
    };
    check("HEAD");
    commit(&root, &[("docs/a.md", Some("c\n"))]);
    check("HEAD^");
}

/// #90: git takes a carriage return off the end of a question, so a link with one in its name would be taken for another.
#[cfg(unix)]
#[test]
fn a_link_with_a_carriage_return_in_its_name_is_refused() {
    let root = repo_of(
        "kani_cr_link",
        &[("ci-verdict.toml", KANI_CONFIG), ("vendor/v/src/lib.rs", "#[cfg(kani)] mod p {}\n"), ("crates/l", "x\n")],
    );
    std::os::unix::fs::symlink("../vendor/v", root.join("crates/l\r")).expect("symlink");
    commit(&root, &[("docs/a.md", Some("a\n"))]);
    commit(&root, &[("docs/a.md", Some("b\n"))]);
    let (code, out, err) = kani_run(&root, &["kani", "--event", "workflow_dispatch", "--base", "HEAD", "--head", "HEAD^"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
}

/// #90: git answers with the whole target of a link that leads outside. One longer than a pipe holds must not keep it, and so
/// this command, from ending.
#[test]
fn a_link_with_a_long_target_ends() {
    let root = repo_of("kani_long_link", &[("ci-verdict.toml", KANI_CONFIG), ("target", &format!("/{}", "a".repeat(80_000)))]);
    let oid = git_line(&root, &["rev-parse", "HEAD:target"]);
    // Only in the index: no file system has to take such a link.
    git(&root, &["update-index", "--add", "--cacheinfo", &format!("120000,{oid},crates/x")]);
    git(&root, &["commit", "-qm", "link"]);
    git(&root, &["rm", "-q", "--cached", "crates/x"]);
    git(&root, &["commit", "-qm", "gone"]);
    for args in [&["kani", "--event", "push"][..], &["plan"]] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
        command.args(args).args(["--base", "HEAD~2", "--head", "HEAD^"]).current_dir(&root);
        for name in ["GITHUB_OUTPUT", "GITHUB_EVENT_NAME", "GITHUB_EVENT_PATH"] {
            command.env_remove(name);
        }
        let null = std::process::Stdio::null;
        let mut child = command.stdin(null()).stdout(std::process::Stdio::piped()).stderr(null()).spawn().expect("run ci-verdict");
        // Its output ends when it does.
        let mut stdout = child.stdout.take().expect("stdout");
        let (ended, end) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || ended.send(std::io::copy(&mut stdout, &mut std::io::sink())));
        let in_time = end.recv_timeout(std::time::Duration::from_secs(30)).is_ok();
        if !in_time {
            // Its git then ends too: nobody has the other ends of its pipes.
            child.kill().expect("kill");
        }
        let status = child.wait().expect("wait");
        let _ = reader.join();
        assert!(in_time, "{args:?} didn't end");
        assert_eq!(status.code(), Some(2), "{args:?}");
    }
}

/// #83: a pattern starting with `!`, written as in GitHub's `paths:`, is a config error, not a name that matches nothing.
#[test]
fn a_pattern_starting_with_a_bang_is_a_config_error() {
    let root = repo("bang");
    let config =
        "nothing = [\"docs/**\", \"!docs/api/**\", \"*.md\"]\n[check.api]\npaths = [\"docs/api/**\"]\n[check.spelling]\nalways = true\n";
    std::fs::write(root.join("bang.toml"), config).expect("write");
    let (code, out, err) = plan_paths(&root, "docs/api/spec.yml\n", &["--config", "bang.toml"], None);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("`!docs/api/**`") && err.contains("never takes one away") && err.contains("`\\!`"), "{err}");
    // Escaped, it is a name that starts with `!`.
    std::fs::write(root.join("bang.toml"), "nothing = ['\\!odd/**']\n[check.a]\npaths = ['a/**']\n").expect("write");
    let (code, out, err) = plan_paths(&root, "!odd/x\n", &["--config", "bang.toml", "--check", "a"], None);
    assert_eq!((code, out.as_str()), (Some(0), "a=false\n"), "{err}");
}

/// #84: a changed file whose name isn't UTF-8 is read, not taken for an empty one. Git holds such a name on any system,
/// so the commit is made in the index without the file system having to spell it.
#[cfg(unix)]
#[test]
fn contains_reads_a_file_whose_name_isnt_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("contains_not_utf8");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q"]);
    commit(&root, &[("ci-verdict.toml", Some(AT_HEAD_CONFIG)), ("src/ok.rs", Some("fn ok() {}\n"))]);
    let mut blob = Command::new("git");
    blob.args(["hash-object", "-w", "--stdin"]).current_dir(&root).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
    let mut child = blob.spawn().expect("git");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), b"#[cfg(loom)]\nfn x() {}\n").expect("write");
    let oid = String::from_utf8(child.wait_with_output().expect("git").stdout).expect("oid");
    let mut info = b"100644,".to_vec();
    info.extend(oid.trim().as_bytes());
    info.extend(b",src/\xff.rs");
    let status = Command::new("git")
        .args(["update-index", "--add", "--cacheinfo"])
        .arg(std::ffi::OsStr::from_bytes(&info))
        .current_dir(&root)
        .status()
        .expect("git");
    assert!(status.success());
    git(&root, &["commit", "-qm", "not utf-8"]);
    let (code, out, err) = ci_verdict_err(&root, &["plan", "--base", "HEAD^1", "--check", "loom"]);
    assert_eq!((code, out.as_str()), (Some(0), "loom=true\n"), "{err}");
    assert!(err.contains("src/\u{fffd}.rs contains `cfg(loom)`"), "{err}");
}

/// A pattern that costs more steps a byte than a byte brings.
fn slow_pattern() -> String {
    format!("{{{}}}", (0..6000).map(|i| format!("**/a{i}")).collect::<Vec<_>>().join(","))
}

/// #86: strict and `--each` spend one budget for the whole command, not one for each path.
#[test]
fn strict_and_each_share_one_budget() {
    let root = repo("one_budget");
    let paths = (0..100).map(|i| format!("d{}x{}/abc/src/defgh/file{i:07}ab.rs", i % 9, i % 99)).collect::<Vec<_>>().join("\n");
    let config = |strict: &str| format!("{strict}full = ['{}']\nnothing = ['**']\n[check.rust]\npaths = ['*.rs']\n", slow_pattern());
    std::fs::write(root.join("ci-verdict.toml"), config("strict = true\n")).expect("write");
    let (code, out, err) = plan_paths(&root, &paths, &[], None);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("the config is strict, and the change takes too long to look at"), "{err}");
    // One path alone is looked at.
    let (code, out, err) = plan_paths(&root, paths.lines().next().expect("a path"), &["--check", "rust"], None);
    assert_eq!((code, out.as_str()), (Some(0), "rust=false\n"), "{err}");
    std::fs::write(root.join("ci-verdict.toml"), config("")).expect("write");
    let (code, out, err) = plan_paths(&root, &paths, &["--each"], None);
    assert_eq!((code, out.lines().count()), (Some(0), 100), "{err}");
    assert!(!out.lines().next().expect("first").contains("too long"), "{out}");
    assert!(out.lines().last().expect("last").contains("the change takes too long to look at, so everything runs"), "{out}");
}

/// #87: whether a file that isn't on disk was deleted is asked of git once, not twice for each file.
#[test]
fn contains_asks_git_once_about_many_deleted_files() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("contains_deleted");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q"]);
    let config = "nothing = ['docs/**', 'src/**']\n[check.loom]\npaths = ['Cargo.lock']\ncontains = ['cfg(loom)']\n";
    let mut files: Vec<(String, Option<&str>)> = (0..50).map(|i| (format!("docs/f{i}.md"), Some("x\n"))).collect();
    files.push(("ci-verdict.toml".into(), Some(config)));
    files.push(("src/a.rs".into(), Some("#[cfg(loom)]\n")));
    commit(&root, &files.iter().map(|(p, t)| (p.as_str(), *t)).collect::<Vec<_>>());
    git(&root, &["rm", "-rq", "docs"]);
    git(&root, &["commit", "-qm", "gone"]);
    let deleted = (0..50).map(|i| format!("docs/f{i}.md\n")).collect::<Vec<_>>().concat();
    let trace = root.join("trace");
    let run = |stdin: &str| {
        let _ = std::fs::remove_file(&trace);
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
        command.args(["plan", "--paths", "-", "--check", "loom"]).current_dir(&root).env_remove("GITHUB_OUTPUT").env("GIT_TRACE", &trace);
        let pipe = std::process::Stdio::piped;
        let mut child = command.stdin(pipe()).stdout(pipe()).stderr(pipe()).spawn().expect("run ci-verdict");
        std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stdin.as_bytes()).expect("write");
        let out = child.wait_with_output().expect("wait");
        let traced = std::fs::read_to_string(&trace).unwrap_or_default();
        (String::from_utf8_lossy(&out.stdout).into_owned(), traced.matches("built-in: git ls-files").count())
    };
    assert_eq!(run(&deleted), ("loom=false\n".to_owned(), 2));
    // Still: a file git tracks that isn't on disk proves nothing, and a file on disk is read.
    git(&root, &["sparse-checkout", "set", "--no-cone", "/*", "!/src/"]);
    assert_eq!(run(&format!("{deleted}src/a.rs\n")), ("loom=true\n".to_owned(), 2));
    git(&root, &["sparse-checkout", "disable"]);
    assert_eq!(run("src/a.rs\n"), ("loom=true\n".to_owned(), 0));
}

/// #88: a branch behind `--base` is judged by what it changed since it left, not by what `--base` gained since.
#[test]
fn a_branch_behind_its_base_is_judged_from_where_it_left() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("behind");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q", "-b", "main"]);
    let config = "nothing = ['docs/**']\n[check.rust]\npaths = ['src/**']\n";
    commit(&root, &[("ci-verdict.toml", Some(config)), ("docs/a.md", Some("a\n")), ("src/a.rs", Some("fn a() {}\n"))]);
    git(&root, &["checkout", "-qb", "topic"]);
    commit(&root, &[("docs/b.md", Some("b\n"))]);
    git(&root, &["checkout", "-q", "main"]);
    commit(&root, &[("src/m.rs", Some("fn m() {}\n"))]);
    git(&root, &["checkout", "-q", "topic"]);
    let plan = |args: &[&str]| {
        let (code, out, err) = ci_verdict_err(&root, &[&["plan", "--check", "rust"], args].concat());
        (code, out, err.trim_end().to_owned())
    };
    let docs = (Some(0), "rust=false\n".to_owned(), "ci-verdict: rust: no changed file needs it".to_owned());
    assert_eq!(plan(&["--base", "main"]), docs);
    // As from the merge base, and a branch that is up to date is judged as before.
    let fork =
        String::from_utf8(Command::new("git").args(["merge-base", "main", "topic"]).current_dir(&root).output().expect("git").stdout)
            .expect("utf-8");
    assert_eq!(plan(&["--base", fork.trim()]), docs);
    assert_eq!(plan(&["--base", "topic", "--head", "main"]).2, "ci-verdict: rust: src/m.rs changed");
    // A change to the config on the base since the fork runs everything.
    git(&root, &["checkout", "-q", "main"]);
    commit(&root, &[("ci-verdict.toml", Some("nothing = ['docs/**', 'src/**']\n[check.rust]\npaths = ['src/**']\n"))]);
    git(&root, &["checkout", "-q", "topic"]);
    let (code, out, err) = plan(&["--base", "main"]);
    assert!(code == Some(0) && out == "rust=true\n" && err.contains("differs between --base and --head"), "{err}");
    // No commit in common: everything runs.
    git(&root, &["checkout", "-q", "--orphan", "lone"]);
    commit(&root, &[("docs/c.md", Some("c\n"))]);
    let (code, out, err) = plan(&["--base", "main"]);
    assert!(code == Some(0) && out == "rust=true\n" && err.contains("have no commit in common, so everything runs"), "{err}");
    assert_eq!(plan(&["--base", "no-such-commit"]).0, Some(2));
    // A shallow clone may not see the merge base, so it compares the two commits, as before.
    let shallow = root.join("shallow");
    let url = format!("file://{}", root.display());
    git(&root, &["clone", "-q", "--depth", "1", "--no-single-branch", "--branch", "topic", &url, shallow.to_str().expect("path")]);
    let (code, out, err) = ci_verdict_err(&shallow, &["plan", "--check", "rust", "--base", "origin/main"]);
    assert_eq!((code, out.as_str()), (Some(0), "rust=true\n"), "{err}");
}

/// A repository on `main` with one commit of these files.
fn repo_of(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, &files.iter().map(|(path, text)| (*path, Some(*text))).collect::<Vec<_>>());
    root
}

fn git_line(root: &Path, args: &[impl AsRef<std::ffi::OsStr>]) -> String {
    let out = Command::new("git").args(args).current_dir(root).output().expect("git");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("utf-8").trim_end().to_owned()
}

/// The command as a GitHub run for this event has it, with `text` as the event's file.
fn in_event(root: &Path, args: &[&str], name: &str, text: Option<&str>) -> (Option<i32>, String, String) {
    let file = root.join(".git/event.json");
    let _ = std::fs::remove_file(&file);
    if let Some(text) = text {
        std::fs::write(&file, text).expect("write");
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
    command.args(args).current_dir(root).env_remove("GITHUB_OUTPUT").env("GITHUB_EVENT_NAME", name).env("GITHUB_EVENT_PATH", &file);
    let out = command.env_remove("GITHUB_JOB").output().expect("run ci-verdict");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// #92: a commit that was pushed over may have passed, and where the two parted may never have run.
#[test]
fn a_forced_push_is_compared_with_the_commit_it_replaced() {
    let config = "nothing = ['docs/**']\n[check.rust]\npaths = ['src/**']\n[check.kani]\nkani = true\npaths = ['src/**']\n";
    let root = repo_of("forced", &[("ci-verdict.toml", config), ("src/a.rs", "broken\n"), ("crates/k/src/lib.rs", "#[cfg(kani)]\n")]);
    commit(&root, &[("src/a.rs", Some("fixed\n"))]);
    let before = git_line(&root, &["rev-parse", "HEAD"]);
    git(&root, &["reset", "-q", "--hard", "HEAD^"]);
    commit(&root, &[("docs/a.md", Some("a\n"))]);
    let plan = |name: &str, text: Option<&str>| in_event(&root, &["plan", "--check", "rust", "--base", &before], name, text).1;
    let kani = |name: &str, text: Option<&str>| in_event(&root, &["kani", "--event", "push", "--base", &before], name, text).1;
    // The new commit has the broken file again. A pull request's branch can be pushed over, too.
    let pushed = format!(r#"{{"before":"{before}","forced":true}}"#);
    for name in ["push", "pull_request"] {
        assert_eq!((plan(name, Some(&pushed)), kani(name, Some(&pushed))), ("rust=true\n".into(), "kani=k\n".into()), "{name}");
    }
    // Not knowing what was pushed over, it may be this one.
    for unknown in [None, Some(""), Some("{}"), Some("{\"before\":null}")] {
        assert_eq!((plan("push", unknown), kani("push", unknown)), ("rust=true\n".into(), "kani=k\n".into()), "{unknown:?}");
    }
    assert_eq!(plan("pull_request", None), "rust=true\n");
    // Another commit, such as main, is not what was pushed over, and a new pull request pushes over nothing.
    let other = r#"{"before":"8b7fa4a131ff60d76128e595ed7437d342389562"}"#;
    assert_eq!((plan("push", Some(other)), kani("push", Some(other))), ("rust=false\n".into(), "kani=\n".into()));
    assert_eq!(plan("pull_request", Some("{}")), "rust=false\n");
}

/// #92: `kani` is judged as `plan` is, from where the branch left `--base`, not by what `--base` gained since.
#[test]
fn kani_judges_a_branch_behind_its_base_from_where_it_left() {
    let config = "nothing = ['docs/**', 'crates/**']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n";
    let harness = "#[cfg(kani)]\n";
    let root = repo_of("kani_behind", &[("ci-verdict.toml", config), ("crates/a/src/lib.rs", harness), ("crates/b/src/lib.rs", harness)]);
    let on = |branch: &str, path: &str, text: &str| {
        git(&root, &["checkout", "-q", branch]);
        commit(&root, &[(path, Some(text))]);
    };
    let both = |base: &str| {
        git(&root, &["checkout", "-q", "topic"]);
        let (_, plan, why) = ci_verdict_err(&root, &["plan", "--check", "kani", "--base", base]);
        (plan, kani_run(&root, &["kani", "--event", "push", "--base", base]).1, why)
    };
    git(&root, &["branch", "topic"]);
    on("topic", "docs/a.md", "a\n");
    on("main", "crates/a/src/lib.rs", "#[cfg(kani)]\n// main's\n");
    let (plan, kani, why) = both("main");
    assert_eq!((plan.as_str(), kani.as_str()), ("kani=false\n", "kani=\n"), "main changed a harness crate: {why}");
    on("main", "Cargo.lock", "main's\n");
    let (plan, kani, why) = both("main");
    assert_eq!((plan.as_str(), kani.as_str()), ("kani=false\n", "kani=\n"), "main changed what runs every harness: {why}");
    // The branch's own change counts, also where main has made the same one.
    on("topic", "crates/b/src/lib.rs", "#[cfg(kani)]\n// both\n");
    on("main", "crates/b/src/lib.rs", "#[cfg(kani)]\n// both\n");
    let (plan, kani, why) = both("main");
    assert_eq!((plan.as_str(), kani.as_str()), ("kani=true\n", "kani=b\n"), "{why}");
    // Where the merge base can't be told, the two commits are compared, and main's changes count.
    let shallow = root.join("shallow");
    let url = format!("file://{}", root.display());
    git(&root, &["clone", "-q", "--depth", "1", "--no-single-branch", "--branch", "topic", &url, shallow.to_str().expect("path")]);
    assert_eq!(kani_run(&shallow, &["kani", "--event", "push", "--base", "origin/main"]).1, "kani=a b\n");
    // Another config on main runs everything.
    on("main", "ci-verdict.toml", &format!("{config}# main's\n"));
    let (plan, kani, why) = both("main");
    assert_eq!((plan.as_str(), kani.as_str()), ("kani=true\n", "kani=a b\n"), "{why}");
}

/// The checks of the commit that was pushed over failed, or the new push cancelled them. What they left undone is still to do.
#[test]
fn a_forced_push_over_a_red_commit_runs_what_that_left_undone() {
    let config = "nothing = ['docs/**', 'crates/**']\n[check.rust]\npaths = ['src/**']\n[check.loom]\npaths = ['Cargo.lock']\n\
        contains = ['cfg(loom)']\n[check.kani]\nkani = true\n";
    let (ok, red) = ("#[cfg(kani)]\n", "#[cfg(kani)]\nmod red {}\n");
    let files = [("ci-verdict.toml", config), ("src/a.rs", "ok\n"), ("crates/k/src/lib.rs", ok), ("crates/l/src/lib.rs", ok)];
    let root = repo_of("forced_red", &files);
    // Each run is for a push from `before` to what is checked out.
    let answers = |root: &Path, before: &str| {
        let pushed = format!(r#"{{"before":"{before}","forced":true}}"#);
        let plan = |name: &str| {
            let args = ["plan", "--check", "rust", "--check", "loom", "--check", "kani", "--base", before];
            in_event(root, &args, name, Some(&pushed)).1
        };
        assert_eq!(plan("push"), plan("pull_request"));
        (plan("push"), in_event(root, &["kani", "--event", "push", "--base", before], "push", Some(&pushed)).1)
    };
    let all = ("rust=true\nloom=true\nkani=true\n".to_owned(), "kani=k l\n".to_owned());
    let here = |root: &Path| git_line(root, &["rev-parse", "HEAD"]);
    let main = here(&root);

    // Only files in `docs` differ from what was pushed over, and `src/a.rs` and `crates/k` were red there. What only it had is
    // read for `contains` too, so `loom` isn't in doubt.
    let red_files = [("src/a.rs", Some("red\n")), ("crates/k/src/lib.rs", Some(red)), ("docs/gone", Some("x\n"))];
    commit(&root, &red_files);
    let before = here(&root);
    git(&root, &["reset", "-q", "--soft", "HEAD^"]);
    commit(&root, &[("docs/a", Some("a\n")), ("docs/gone", None)]);
    assert_eq!(answers(&root, &before), ("rust=true\nloom=false\nkani=true\n".into(), "kani=k\n".into()));
    let (_, out, err) = in_event(&root, &["plan", "--each", "--base", &before], "push", Some(&format!(r#"{{"before":"{before}"}}"#)));
    let paths: Vec<&str> = out.lines().map(|line| line.split('"').nth(3).expect("a path")).collect();
    assert_eq!(paths, ["crates/k/src/lib.rs", "docs/a", "src/a.rs", "docs/gone"], "each once: {err}");

    // The same files again, as when only the message changed: what the merge base needs still runs.
    let before = here(&root);
    git(&root, &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--no-gpg-sign", "--amend", "-m", "again"]);
    assert_eq!(answers(&root, &before), ("rust=true\nloom=false\nkani=true\n".into(), "kani=k\n".into()));

    // The needle is in a file that differs from both.
    git(&root, &["reset", "-q", "--hard", &main]);
    commit(&root, &[("src/a.rs", Some("cfg(loom)\n"))]);
    let loom = here(&root);
    commit(&root, &[("src/a.rs", Some("red\n"))]);
    let before = here(&root);
    git(&root, &["reset", "-q", "--hard", &loom]);
    commit(&root, &[("docs/a", Some("a\n"))]);
    assert_eq!(answers(&root, &before), ("rust=true\nloom=true\nkani=false\n".into(), "kani=\n".into()));

    // Back to an older commit of the branch: nothing to choose by.
    git(&root, &["reset", "-q", "--hard", &loom]);
    assert_eq!(answers(&root, &before), all);

    // No commit in common, and two merge bases.
    git(&root, &["checkout", "-q", "--orphan", "lone"]);
    commit(&root, &[("docs/c", Some("c\n"))]);
    assert_eq!(answers(&root, &before), all);
    git(&root, &["checkout", "-qB", "x", &main]);
    commit(&root, &[("docs/x", Some("x\n"))]);
    git(&root, &["checkout", "-qB", "y", &main]);
    commit(&root, &[("src/a.rs", Some("red\n"))]);
    let merge = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-gpg-sign", "-m", "m"];
    git(&root, &[&merge[..], &["x"]].concat());
    git(&root, &["checkout", "-q", "x"]);
    git(&root, &[&merge[..], &["y^1"]].concat());
    let before = here(&root);
    git(&root, &["checkout", "-q", "y"]);
    commit(&root, &[("docs/y", Some("y\n"))]);
    assert_eq!(answers(&root, &before), all);

    // In a shallow clone the merge base can't be told, so everything runs. A push on top of `before` is seen there too.
    let shallow = root.with_file_name("forced_red_shallow");
    let _ = std::fs::remove_dir_all(&shallow);
    let from = format!("file://{}", root.display());
    git(&root, &["clone", "-q", "--depth", "2", "--no-single-branch", &from, shallow.to_str().expect("utf-8")]);
    assert_eq!(answers(&shallow, &before), all);
    // That hides no file without a rule from a strict config, and `--each` still has a line for each file.
    let strict = |args: &[&str], rules: &str| {
        std::fs::write(shallow.join(".git/strict.toml"), format!("strict = true\n[check.rust]\npaths = [{rules}]\n")).expect("write");
        let pushed = format!(r#"{{"before":"{before}"}}"#);
        in_event(&shallow, &[&["plan", "--config", ".git/strict.toml", "--base", &before], args].concat(), "push", Some(&pushed))
    };
    let (code, _, err) = strict(&[], "'src/**'");
    assert!(code == Some(2) && err.contains("docs/y"), "{err}");
    let (code, out, err) = strict(&["--each"], "'src/**', 'docs/*'");
    assert!(code == Some(0) && out.lines().all(|line| line.starts_with("{\"path\":")) && out.contains("docs/y"), "{out}{err}");
    git(&shallow, &["checkout", "-q", "origin/lone"]);
    commit(&shallow, &[("docs/d", Some("d\n"))]);
    let on_top = git_line(&shallow, &["rev-parse", "HEAD^"]);
    assert_eq!(answers(&shallow, &on_top), ("rust=false\nloom=false\nkani=false\n".into(), "kani=\n".into()));
}

/// GitHub says of each push whether it was forced. A shallow clone may not show that an ordinary one is on top of `before`.
#[test]
fn an_ordinary_push_is_one_in_a_shallow_clone_too() {
    let config = "nothing = ['docs/**']\n[check.rust]\npaths = ['src/**']\n[check.kani]\nkani = true\n";
    let root = repo_of("ordinary_push", &[("ci-verdict.toml", config), ("crates/k/src/lib.rs", "#[cfg(kani)]\n")]);
    let before = git_line(&root, &["rev-parse", "HEAD"]);
    for text in ["a\n", "b\n", "c\n"] {
        commit(&root, &[("docs/a", Some(text))]);
    }
    let after = git_line(&root, &["rev-parse", "HEAD"]);
    let shallow = root.with_file_name("ordinary_push_shallow");
    let _ = std::fs::remove_dir_all(&shallow);
    let from = format!("file://{}", root.display());
    git(&root, &["clone", "-q", "--depth", "2", &from, shallow.to_str().expect("utf-8")]);
    git(&shallow, &["fetch", "-q", "--depth", "1", "origin", &before]);
    let answers = |root: &Path, name: &str, more: &str| {
        let text = format!(r#"{{"before":"{before}"{more}}}"#);
        let plan = in_event(root, &["plan", "--check", "rust", "--base", &before], name, Some(&text)).1;
        (plan, in_event(root, &["kani", "--event", "push", "--base", &before], name, Some(&text)).1)
    };
    let (nothing, all) = (("rust=false\n".to_owned(), "kani=\n".to_owned()), ("rust=true\n".to_owned(), "kani=k\n".to_owned()));
    let ordinary = format!(r#","forced":false,"after":"{after}""#);
    for (name, more, want) in [
        ("push", ordinary.as_str(), &nothing),
        ("push", r#","forced":false"#, &nothing),
        ("push", r#","forced":true"#, &all),
        ("push", "", &all),
        ("push", r#","forced":"false""#, &all),
        // It says nothing about another commit than the one checked out.
        ("push", &format!(r#","forced":false,"after":"{before}""#), &all),
        // A pull request's event doesn't say.
        ("pull_request", &format!(r#","after":"{after}""#), &all),
    ] {
        assert_eq!(answers(&shallow, name, more), *want, "{name} {more}");
        assert_eq!(answers(&root, name, more), nothing, "a full clone shows it: {name} {more}");
    }
    // Where git can tell, it is git that is believed.
    git(&root, &["checkout", "-q", "--orphan", "lone"]);
    commit(&root, &[("docs/b", Some("b\n"))]);
    git(&root, &["reset", "-q", "--hard", &before]);
    commit(&root, &[("src/a", Some("a\n"))]);
    let red = git_line(&root, &["rev-parse", "HEAD"]);
    git(&root, &["reset", "-q", "--hard", &before]);
    commit(&root, &[("docs/b", Some("b\n"))]);
    let text = format!(r#"{{"before":"{red}","forced":false}}"#);
    assert_eq!(in_event(&root, &["plan", "--check", "rust", "--base", &red], "push", Some(&text)).1, "rust=true\n");
}

/// In neither case is a workflow scoped to the job's blocks, and a strict config sees the files of both comparisons.
#[test]
fn a_forced_push_scopes_no_workflow_and_stays_strict() {
    let root = workflow_repo("forced_workflow", "nothing = ['docs/**', 'ci-verdict.toml']\n[check.a]\npaths = ['.github/**']\n");
    let ci = ".github/workflows/ci.yml";
    let text = std::fs::read_to_string(root.join(ci)).expect("read");
    git(&root, &["branch", "-f", "old"]);
    git(&root, &["reset", "-q", "--hard", "HEAD^"]);
    // Both only edit the block of `b`.
    commit(&root, &[(ci, Some(&text.replace("runs-on: y", "runs-on: z")))]);
    let shallow = root.with_file_name("forced_workflow_shallow");
    let _ = std::fs::remove_dir_all(&shallow);
    let from = format!("file://{}", root.display());
    git(&root, &["clone", "-q", "--depth", "1", "--no-single-branch", &from, shallow.to_str().expect("utf-8")]);
    let old = git_line(&root, &["rev-parse", "old"]);
    for root in [&root, &shallow] {
        std::fs::write(root.join(".git/event.json"), format!(r#"{{"before":"{old}"}}"#)).expect("write");
        for more in [&["--check", "a"][..], &["--each"]] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ci-verdict"));
            command.args(["plan", "--base", &old]).args(more).current_dir(root).env_remove("GITHUB_OUTPUT");
            command.env("GITHUB_EVENT_NAME", "push").env("GITHUB_EVENT_PATH", root.join(".git/event.json"));
            let out = command.env("GITHUB_JOB", "a").env("GITHUB_WORKFLOW_REF", WORKFLOW_REF).output().expect("run ci-verdict");
            let out = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(out.contains("a=true") || out.contains(r#""a":{"run":true"#), "{more:?}: {out}");
        }
    }

    // The commit that was pushed over had taken a file without a rule away, and now it is back.
    let config = "strict = true\nnothing = ['docs/**']\n[check.a]\npaths = ['src/**']\n";
    let root = repo_of("forced_strict", &[("ci-verdict.toml", config), ("odd", "x\n")]);
    commit(&root, &[("odd", None)]);
    let before = git_line(&root, &["rev-parse", "HEAD"]);
    git(&root, &["reset", "-q", "--hard", "HEAD^"]);
    commit(&root, &[("docs/a", Some("a\n"))]);
    let (code, _, err) = in_event(&root, &["plan", "--base", &before], "push", Some(&format!(r#"{{"before":"{before}"}}"#)));
    assert!(code == Some(2) && err.ends_with("\n- odd\n"), "{err}");
}

/// For an annotated tag, GitHub's `before` is the tag's own id, not that of the commit.
#[test]
fn a_tag_that_was_moved_by_force_is_compared_with_its_old_commit() {
    let root =
        repo_of("moved_tag", &[("ci-verdict.toml", "nothing = ['docs/**']\n[check.rust]\npaths = ['src/**']\n"), ("src/a.rs", "a\n")]);
    commit(&root, &[("src/a.rs", Some("b\n"))]);
    git(&root, &["tag", "-a", "-m", "t", "--no-sign", "t"]);
    let tag = git_line(&root, &["rev-parse", "t"]);
    let old = git_line(&root, &["rev-parse", "t^{commit}"]);
    git(&root, &["reset", "-q", "--hard", "HEAD^"]);
    commit(&root, &[("docs/a", Some("a\n"))]);
    assert_ne!(tag, old);
    for base in [&tag, &old] {
        let pushed = format!(r#"{{"before":"{tag}","forced":true}}"#);
        assert_eq!(in_event(&root, &["plan", "--check", "rust", "--base", base], "push", Some(&pushed)).1, "rust=true\n");
    }
}

type Files = std::collections::BTreeMap<&'static str, &'static str>;

/// A generated history: each commit's files, its parents, and itself with every commit before it. The first is commit 0.
#[derive(Default)]
struct History {
    files: Vec<Files>,
    before: Vec<std::collections::BTreeSet<usize>>,
    /// For `git fast-import`, which makes them all at once.
    stream: String,
}

impl History {
    fn commit(&mut self, files: Files, parents: &[usize]) {
        let n = self.files.len();
        // A mark can't be 0.
        self.stream += &format!("commit refs/heads/c{n}\nmark :{}\ncommitter t <t@example.invalid> {n} +0000\ndata 0\n", n + 1);
        for (i, parent) in parents.iter().enumerate() {
            self.stream += &format!("{} :{}\n", if i == 0 { "from" } else { "merge" }, parent + 1);
        }
        self.stream += "deleteall\n";
        for (path, text) in &files {
            self.stream += &format!("M 100644 inline {path}\ndata {}\n{text}\n", text.len());
        }
        self.stream += "\n";
        self.before.push(parents.iter().flat_map(|p| self.before[*p].clone()).chain([n]).collect());
        self.files.push(files);
    }

    /// The commits that both have, without those that come before another of them.
    fn forks(&self, a: usize, b: usize) -> Vec<usize> {
        let both: Vec<usize> = self.before[a].intersection(&self.before[b]).copied().collect();
        both.iter().copied().filter(|c| !both.iter().any(|d| d != c && self.before[*d].contains(c))).collect()
    }
}

const PLACES: [&str; 10] = [
    "Cargo.lock",
    "apps/c/src/l.rs",
    "ci-verdict.toml",
    "crates/a/src/deep/m.rs",
    "crates/a/src/l.rs",
    "crates/b/n.md",
    "crates/b/src/l.rs",
    "docs/a.md",
    "docs/b.md",
    "new/file",
];
const TEXTS: [&str; 4] = ["fn x() {}\n", "#[cfg(kani)]\nmod p {}\n", "#[cfg(loom)]\n", "#[cfg(kani)]\n"];
const RULES: &str = "nothing = ['docs/**', 'crates/*/n.md']\n[check.a]\npaths = ['crates/a/**']\n[check.rs]\npaths = ['**/*.rs']\n\
    [check.loom]\npaths = ['Cargo.lock']\ncontains = ['cfg(loom)']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n";

/// Adds, changes, deletes or moves one or two files.
fn edit(files: &mut Files, random: &mut dyn FnMut(usize) -> usize) {
    for _ in 0..=random(2) {
        // The config and a file without a rule run everything, which hides the rest: seldom.
        let mut place = PLACES[random(PLACES.len())];
        if ["ci-verdict.toml", "new/file"].contains(&place) && random(10) > 0 {
            place = "docs/a.md";
        }
        let old = files.keys().nth(random(files.len().max(1))).copied();
        match (random(5), old) {
            (0, Some(old)) => _ = files.remove(old),
            (1 | 2, Some(old)) => {
                let text = files.remove(old).expect("there");
                files.insert(place, text);
            }
            _ => _ = files.insert(place, TEXTS[random(TEXTS.len())]),
        }
    }
}

/// Checks, and crates with a harness.
type Needed = (Vec<&'static str>, Vec<&'static str>);

/// The checks that a comparison needs in which these files differ, with `head` the files as they are now: every one where
/// none differs. And the crates with a harness that it needs.
fn needed(touched: &[&str], head: &Files) -> Needed {
    let lock = touched.contains(&"Cargo.lock");
    let crates = harnesses(head).into_iter().filter(|(_, src)| lock || touched.iter().any(|path| path.starts_with(src)));
    let crates: Vec<&str> = crates.map(|(name, _)| name).collect();
    if touched.is_empty() || touched.contains(&"ci-verdict.toml") || touched.contains(&"new/file") {
        return (JUDGED.to_vec(), harnesses(head).into_iter().map(|(name, _)| name).collect());
    }
    let mut checks = Vec::new();
    for path in touched {
        match *path {
            "crates/a/src/l.rs" | "crates/a/src/deep/m.rs" => checks.extend(["a", "rs"]),
            "crates/b/src/l.rs" | "apps/c/src/l.rs" => checks.push("rs"),
            "Cargo.lock" => checks.push("loom"),
            _ => {}
        }
        if head.get(path).is_some_and(|text| text.contains("loom")) {
            checks.push("loom");
        }
    }
    if !crates.is_empty() {
        checks.push("kani");
    }
    (checks, crates)
}

const JUDGED: [&str; 4] = ["a", "kani", "loom", "rs"];

/// The crates with a harness, each with its folder.
fn harnesses(head: &Files) -> Vec<(&'static str, &'static str)> {
    let crates = [("a", "crates/a/src/"), ("b", "crates/b/src/"), ("c", "apps/c/src/")];
    crates.into_iter().filter(|(_, src)| head.iter().any(|(path, text)| path.starts_with(src) && text.contains("kani"))).collect()
}

/// The checks that these two commits need, and then those that a forced push over `base` adds; and the crates with a harness.
fn expected(history: &History, base: usize, head: usize, pushed: bool) -> (Vec<&'static str>, Vec<&'static str>, Vec<&'static str>) {
    let (at_base, at_head) = (&history.files[base], &history.files[head]);
    let forks = history.forks(base, head);
    let differ =
        |from: usize| -> Vec<&str> { PLACES.into_iter().filter(|path| history.files[from].get(path) != at_head.get(path)).collect() };
    let (direct, direct_crates) = needed(&differ(base), at_head);
    let every = || (JUDGED.to_vec(), harnesses(at_head).into_iter().map(|(name, _)| name).collect::<Vec<_>>());
    let own_config = at_base.get("ci-verdict.toml") != at_head.get("ci-verdict.toml");
    // Both commands compare with the merge base if there is one.
    let (checks, mut crates) = match forks[..] {
        [] => every(),
        [_] if own_config => every(),
        [fork] => needed(&differ(fork), at_head),
        _ => (direct.clone(), direct_crates.clone()),
    };
    match forks[..] {
        _ if !pushed => (checks, Vec::new(), crates),
        [fork] if fork == base => (checks, Vec::new(), crates),
        [_] if differ(base).is_empty() => (checks, Vec::new(), crates),
        [_] => {
            crates.extend(direct_crates);
            (checks, direct, crates)
        }
        _ => (checks, every().0, every().1),
    }
}

/// The harness crates that a comparison of these two commits names at least, whatever else changed.
fn crates_between(history: &History, from: usize, head: usize) -> Vec<&'static str> {
    let at_head = &history.files[head];
    let touched = |place: &str| PLACES.iter().any(|path| path.starts_with(place) && history.files[from].get(path) != at_head.get(path));
    harnesses(at_head).into_iter().filter(|(_, src)| touched("Cargo.lock") || touched(src)).map(|(name, _)| name).collect()
}

const COMMITS: usize = 60;

/// A repository with random commits and their ids. Its work tree has the config [`RULES`].
fn generated_history(name: &str, random: &mut dyn FnMut(usize) -> usize) -> (PathBuf, History, Vec<String>) {
    let root = repo_of(name, &[("ci-verdict.toml", RULES)]);
    let mut history = History::default();
    let start = Files::from([("crates/a/src/l.rs", TEXTS[0]), ("crates/b/src/l.rs", TEXTS[3]), ("docs/a.md", TEXTS[0])]);
    history.commit(start.clone(), &[]);
    let mut crossed = None;
    for n in 1..COMMITS {
        // Mostly a recent one, so that branches get long.
        let crossing = crossed.is_some();
        let (parent, other) = crossed.take().unwrap_or_else(|| (n - 1 - random(n.min(6)), n - 1 - random(n.min(6))));
        let mut files = history.files[parent].clone();
        let mut parents = vec![parent];
        if n % 25 == 0 {
            (files, parents) = (start.clone(), Vec::new());
        } else if other != parent && (crossing || random(3) == 0) {
            // A merge has each file from either side.
            for path in PLACES {
                if random(2) == 0 {
                    match history.files[other].get(path) {
                        Some(text) => _ = files.insert(path, *text),
                        None => _ = files.remove(path),
                    }
                }
            }
            parents.push(other);
            // Now and then each side merges the other, and then the two have two merge bases.
            crossed = (!crossing && random(2) == 0).then_some((other, parent));
        }
        if parents.len() < 2 || random(4) == 0 {
            edit(&mut files, random);
        }
        history.commit(files, &parents);
    }
    let pipe = std::process::Stdio::piped;
    let mut child = Command::new("git").args(["fast-import", "--quiet"]).current_dir(&root).stdin(pipe()).spawn().expect("git");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), history.stream.as_bytes()).expect("write");
    assert!(child.wait().expect("git").success());

    let shas = git_line(&root, &[vec!["rev-parse".to_owned()], (0..COMMITS).map(|n| format!("c{n}")).collect()].concat());
    (root, history, shas.lines().map(str::to_owned).collect())
}

/// Random histories with merges, renames, deletions and commits without a common one, and any two of their commits as
/// `--base` and `--head`. Each time the checks are exactly those that the version before #92 ran, and for a forced push
/// over `--base` also those that the other comparison needs: nothing says whether `--base` passed, nor the merge base, so
/// a check is skipped only if it needs neither. Where there is no single merge base to compare with, that is every check.
fn judge_a_generated_history(seed: u32) {
    let mut state = u64::from(seed);
    let mut random = |n: usize| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).expect("31 bits") % n
    };
    let (root, history, shas) = generated_history(&format!("generated{seed}"), &mut random);
    // Every two commits, by how many merge bases they have: itself, another one, several and none. Those that differ in much
    // need nearly every check, so they say little.
    let mut kinds: [Vec<(usize, usize)>; 4] = Default::default();
    for (base, head) in (0..COMMITS).flat_map(|base| (0..COMMITS).map(move |head| (base, head))) {
        let differ = PLACES.iter().filter(|p| history.files[base].get(*p) != history.files[head].get(*p)).count();
        let kind = match history.forks(base, head)[..] {
            [] => 3,
            [fork] => usize::from(fork != base),
            _ => 2,
        };
        if base != head && (differ < 4 || kind == 3) {
            kinds[kind].push((base, head));
        }
    }
    let (mut ran, mut skipped) = (0, 0);
    for case in 0..16 {
        let kind = &kinds[[1, 0, 2, 1, 1, 2, 0, 3][case % 8]];
        assert!(!kind.is_empty(), "the history has every kind");
        let (base, head) = kind[random(kind.len())];
        let (at_base, at_head) = (&history.files[base], &history.files[head]);
        let forks = history.forks(base, head);
        // Each kind both ways.
        let pushed = (case + case / 8) % 2 == 0;
        let (plan_before, plan_added, crates) = expected(&history, base, head, pushed);

        let sha = &shas[base];
        let (event, text) = if pushed { ("push", format!(r#"{{"before":"{sha}"}}"#)) } else { ("pull_request", "{}".to_owned()) };
        let names = ["--base", sha, "--head", &shas[head]];
        let (code, out, err) = in_event(&root, &[&["plan"][..], &names].concat(), event, Some(&text));
        let what = format!("c{base}..c{head} forks {forks:?} pushed {pushed}\nbase {at_base:?}\nhead {at_head:?}\n{out}{err}");
        assert_eq!(code, Some(0), "{what}");
        let plan: serde_json::Value = serde_json::from_str(&out).expect("a plan");
        let runs = |check: &str| plan["checks"][check]["run"] == true;
        let (_, out, err) = in_event(&root, &[&["kani", "--event", "push"][..], &names].concat(), event, Some(&text));
        let listed: Vec<&str> = out.trim_end().strip_prefix("kani=").expect("a list").split(' ').filter(|name| !name.is_empty()).collect();

        for check in JUDGED {
            assert!(runs(check) || !plan_before.contains(&check), "{check} ran before: {what}");
            assert!(runs(check) || !plan_added.contains(&check), "{check} may be left undone: {what}");
            assert!(!runs(check) || plan_before.contains(&check) || plan_added.contains(&check), "nothing needs {check}: {what}");
        }
        for name in ["a", "b", "c"] {
            assert_eq!(listed.contains(&name), crates.contains(&name), "the harnesses of {name}: {out}{err}{what}");
        }
        for check in JUDGED {
            *(if runs(check) { &mut ran } else { &mut skipped }) += 1;
        }
    }
    println!("{ran} checks ran, {skipped} were skipped");
    assert!(ran >= 8 && skipped >= 8, "{ran} checks ran, {skipped} were skipped");
}

// A test for each history, so that they run side by side.
#[test]
fn no_generated_history_skips_a_check_that_it_needs_1() {
    judge_a_generated_history(1);
}

#[test]
fn no_generated_history_skips_a_check_that_it_needs_2() {
    judge_a_generated_history(2);
}

#[test]
fn no_generated_history_skips_a_check_that_it_needs_3() {
    judge_a_generated_history(3);
}

#[test]
fn no_generated_history_skips_a_check_that_it_needs_4() {
    judge_a_generated_history(4);
}

#[test]
fn no_generated_history_skips_a_check_that_it_needs_5() {
    judge_a_generated_history(5);
}

#[test]
fn no_generated_history_skips_a_check_that_it_needs_6() {
    judge_a_generated_history(6);
}

/// On random configs, histories, clones and events: whenever `plan` runs the Kani check, `kani` names a crate if there is
/// one, and it names each one that the change since the merge base touches; in a shallow clone, or without a single merge
/// base, each one that the two commits differ in.
fn judge_generated_configs(number: u32) {
    let mut state = u64::from(number);
    let mut random = |n: usize| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).expect("31 bits") % n
    };
    let (root, history, shas) = generated_history(&format!("configs{number}"), &mut random);
    let shallow = root.with_file_name(format!("configs{number}_shallow"));
    let _ = std::fs::remove_dir_all(&shallow);
    let from = format!("file://{}", root.display());
    git(&root, &["clone", "-q", "--depth", "2", "--no-single-branch", &from, shallow.to_str().expect("utf-8")]);
    let patterns = ["'docs/**',", "'**/*.rs',", "'crates/**',", "'apps/**',", "'new/**',", "'crates/b/*',", "'**/l.rs',"];
    // Two commits for which it is the config's rules that decide, and there is a harness.
    let ruled_by_paths = |base: usize, head: usize| {
        let (old, new) = (&history.files[base], &history.files[head]);
        let same_config = old.get("ci-verdict.toml") == new.get("ci-verdict.toml");
        old != new && same_config && !history.forks(base, head).is_empty() && !harnesses(new).is_empty()
    };
    let pairs = (0..COMMITS).flat_map(|base| (0..COMMITS).map(move |head| (base, head)));
    let pairs: Vec<(usize, usize)> = pairs.filter(|(base, head)| ruled_by_paths(*base, *head)).collect();
    // Named, none to name, not run, refused.
    let mut seen = [0; 4];
    for case in 0..24 {
        // Half of them have a rule for every file, or everything would run nearly always.
        let ruled = if case % 2 == 0 { "'**'," } else { "" };
        let strict = random(2) == 0;
        let mut some = |most: usize| (0..random(most + 1)).map(|_| patterns[random(patterns.len())]).collect::<String>();
        let (full, nothing, paths) = (some(1), some(4), some(1));
        let full = if case % 4 == 0 { "" } else { &full };
        let config = format!(
            "strict = {strict}\nfull = [{full}]\nnothing = [{ruled}{nothing}]\n[check.kani]\nkani = true\npaths = ['Cargo.lock', {paths}]\n"
        );
        let here = if random(3) == 0 { &shallow } else { &root };
        std::fs::write(here.join("ci-verdict.toml"), &config).expect("write");
        let (base, head) = if random(6) == 0 { (random(COMMITS), random(COMMITS)) } else { pairs[random(pairs.len())] };
        let (old, new) = (&shas[base], &shas[head]);
        let (name, text) = match random(6) {
            0 => ("push", format!(r#"{{"before":"{old}","after":"{new}","forced":true}}"#)),
            1 => ("push", format!(r#"{{"before":"{old}","after":"{new}","forced":false}}"#)),
            2 => ("pull_request", format!(r#"{{"before":"{old}","after":"{new}"}}"#)),
            3 => ("push", "not an event".to_owned()),
            4 => ("push", format!(r#"{{"before":"{new}","forced":false}}"#)),
            _ => ("pull_request", "{}".to_owned()),
        };
        let commits = ["--base", old, "--head", new];
        let (code, plan, why) = in_event(here, &[&["plan", "--check", "kani"][..], &commits].concat(), name, Some(&text));
        let (kani_code, kani, err) = in_event(here, &[&["kani", "--event", "push"][..], &commits].concat(), name, Some(&text));
        let what = format!("c{base}..c{head} in {}\n{config}{name} {text}\n{plan}{why}{kani}{err}", here.display());
        assert_eq!(kani_code, Some(0), "{what}");
        let named: Vec<&str> = kani.trim_end().strip_prefix("kani=").expect("a list").split(' ').filter(|name| !name.is_empty()).collect();
        let every: Vec<&str> = harnesses(&history.files[head]).into_iter().map(|(name, _)| name).collect();
        assert!(code == Some(0) || (strict && code == Some(2) && why.contains("the config is strict")), "{what}");
        let refused = code == Some(2);
        assert!(!refused || named.len() == every.len(), "a refused change needs every crate: {what}");
        let runs = plan == "kani=true\n";
        assert!(!runs || every.is_empty() || !named.is_empty(), "the check runs and proves nothing: {what}");
        let from = match history.forks(base, head)[..] {
            [fork] if here == &root => fork,
            _ => base,
        };
        for name in crates_between(&history, from, head) {
            assert!(named.contains(&name), "{name} changed: {what}");
        }
        let kind = match (refused, runs) {
            (true, _) => 3,
            (_, false) => 2,
            _ => usize::from(every.is_empty()),
        };
        seen[kind] += 1;
    }
    println!("{seen:?}");
    assert!(seen[0] >= 6 && seen[3] >= 1, "{seen:?}");
}

#[test]
fn on_generated_configs_kani_names_a_crate_where_plan_runs_it_1() {
    judge_generated_configs(1);
}

#[test]
fn on_generated_configs_kani_names_a_crate_where_plan_runs_it_2() {
    judge_generated_configs(2);
}

#[test]
fn on_generated_configs_kani_names_a_crate_where_plan_runs_it_3() {
    judge_generated_configs(3);
}
