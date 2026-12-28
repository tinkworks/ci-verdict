//! Runs `ci-verdict pin` with a made-up `gh` as the first one on `PATH`, which answers from files and writes down what it was
//! asked to make.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGETS: [&str; 3] = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin"];

/// Answers `gh api <url>` with the file `answers/<url>`, whose `/` and `?` are `_`; a POST also adds its body to `posted`.
const GH: &str = r#"#!/bin/sh
[ "$1" = api ] || exit 9
for arg; do
  case "$last" in --input) cat "$arg" >>posted; echo >>posted ;; esac
  case "$arg" in repos/*) url=$arg ;; esac
  last=$arg
done
file=answers/$(printf %s "$url" | tr '/?' '__')
[ -e "$file" ] || { echo "HTTP 404: $url" >&2; exit 1; }
cat "$file"
"#;

fn id(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn pin_json(version: &str, sums: [&str; 3]) -> String {
    let sums: Vec<String> = TARGETS.iter().zip(sums).map(|(target, sum)| format!("    \"{target}\": \"{sum}\"")).collect();
    let sums = sums.join(",\n");
    format!("{{\n  \"releases\": \"https://example.invalid\",\n  \"version\": \"{version}\",\n  \"sha256\": {{\n{sums}\n  }}\n}}\n")
}

fn new_pin() -> String {
    pin_json("1.2.3", [&"0".repeat(64), &"1".repeat(64), &"2".repeat(64)])
}

fn answer(root: &Path, url: &str, text: &str) {
    std::fs::write(root.join("answers").join(format!("repos/o/r/{url}").replace(['/', '?'], "_")), text).expect("write");
}

fn tree(pin: char) -> String {
    let (pin, src) = (id(pin), id('5'));
    format!(
        r#"{{"sha": "x", "truncated": false, "tree": [{{"path": "binary.json", "mode": "100644", "type": "blob", "sha": "{pin}", "size": 3}},
        {{"path": "src", "mode": "040000", "type": "tree", "sha": "{src}"}}]}}"#
    )
}

/// The release commit is `c…`, on the tree `7…`, and v1.2.30 is out already; the archives of 1.2.3 are in `dist`.
fn release(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("pin").join(name);
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["answers", "bin", "dist"] {
        std::fs::create_dir_all(root.join(dir)).expect("mkdir");
    }
    for (n, target) in TARGETS.iter().enumerate() {
        let archive = format!("ci-verdict-{target}-v1.2.3.tar.gz");
        std::fs::write(root.join(format!("dist/{archive}.sha256")), format!("{}  {archive}\n", n.to_string().repeat(64))).expect("write");
    }
    let gh = root.join("bin/gh");
    std::fs::write(&gh, GH).expect("write");
    std::fs::set_permissions(&gh, PermissionsExt::from_mode(0o755)).expect("chmod");
    let (c, seven, a) = (id('c'), id('7'), id('a'));
    answer(
        &root,
        "git/matching-refs/tags/v1.2.3",
        &format!(r#"[{{"ref": "refs/tags/v1.2.30", "object": {{"type": "commit", "sha": "{a}"}}}}]"#),
    );
    answer(
        &root,
        &format!("git/commits/{c}"),
        &format!(r#"{{"sha": "{c}", "tree": {{"sha": "{seven}"}}, "parents": [{{"sha": "{a}"}}]}}"#),
    );
    answer(&root, &format!("git/trees/{seven}"), &tree('1'));
    answer(&root, &format!("contents/binary.json?ref={c}"), &pin_json("1.2.2", ["", "", ""]));
    answer(&root, "git/trees", &format!(r#"{{"sha": "{}"}}"#, id('8')));
    answer(&root, "git/commits", &format!(r#"{{"sha": "{}"}}"#, id('d')));
    root
}

/// v1.2.3 is an annotated tag on `d…`, whose parent is `parent` and whose binary.json says `pin`.
fn tag(root: &Path, parent: char, pin: &str) {
    let (d, e, eight, parent) = (id('d'), id('e'), id('8'), id(parent));
    answer(
        root,
        "git/matching-refs/tags/v1.2.3",
        &format!(r#"[{{"ref": "refs/tags/v1.2.3", "object": {{"type": "tag", "sha": "{e}"}}}}]"#),
    );
    answer(root, &format!("git/tags/{e}"), &format!(r#"{{"tag": "v1.2.3", "object": {{"type": "commit", "sha": "{d}"}}}}"#));
    answer(
        root,
        &format!("git/commits/{d}"),
        &format!(r#"{{"sha": "{d}", "tree": {{"sha": "{eight}"}}, "parents": [{{"sha": "{parent}"}}]}}"#),
    );
    answer(root, &format!("git/trees/{eight}"), &tree('2'));
    answer(root, &format!("contents/binary.json?ref={d}"), pin);
}

struct Ran {
    code: Option<i32>,
    err: String,
    output: String,
    /// The body of each POST, on a line of its own.
    posted: Vec<serde_json::Value>,
}

fn run(root: &Path, args: &[&str]) -> Ran {
    let path = std::env::join_paths([root.join("bin")].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))));
    let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
        .arg("pin")
        .args(args)
        .current_dir(root)
        .env("PATH", path.expect("PATH"))
        .env("GITHUB_REPOSITORY", "o/r")
        .env("GITHUB_OUTPUT", root.join("output"))
        .output()
        .expect("run ci-verdict");
    let read = |file: &str| std::fs::read_to_string(root.join(file)).unwrap_or_default();
    let posted = read("posted").lines().map(|line| serde_json::from_str(line).expect("JSON")).collect();
    Ran { code: out.status.code(), err: String::from_utf8_lossy(&out.stderr).into_owned(), output: read("output"), posted }
}

#[test]
fn the_pinning_commit_is_the_release_commits_child_with_its_own_binary_json() {
    let ran = run(&release("made"), &["1.2.3", &id('c'), "dist"]);
    assert_eq!((ran.code, ran.output), (Some(0), format!("sha={}\n", id('d'))), "{}", ran.err);
    let tree = serde_json::json!({"base_tree": id('7'), "tree": [{"path": "binary.json", "mode": "100644", "type": "blob", "content": new_pin()}]});
    let commit = serde_json::json!({"message": "Pin ci-verdict 1.2.3 in binary.json", "tree": id('8'), "parents": [id('c')]});
    assert_eq!(ran.posted, [tree, commit]);
}

#[test]
fn a_tag_that_is_there_is_reused_or_refused_and_nothing_is_made() {
    let root = release("reused");
    tag(&root, 'c', &new_pin());
    let ran = run(&root, &["1.2.3", &id('c'), "dist"]);
    assert_eq!((ran.code, ran.output, ran.posted), (Some(0), format!("sha={}\n", id('d')), vec![]), "{}", ran.err);

    let other = pin_json("1.2.3", [&"3".repeat(64), &"1".repeat(64), &"2".repeat(64)]);
    for (name, parent, pin, why) in
        [("other-archives", 'c', other, "doesn't pin these archives"), ("other-parent", 'a', new_pin(), "not the release commit")]
    {
        let root = release(name);
        tag(&root, parent, &pin);
        let ran = run(&root, &["1.2.3", &id('c'), "dist"]);
        assert_eq!((ran.code, ran.output.as_str(), ran.posted), (Some(2), "", vec![]), "{name}");
        assert!(ran.err.starts_with("::error::ci-verdict pin: ") && ran.err.contains(why), "{name}: {}", ran.err);
    }
}

#[test]
fn what_cant_be_read_or_is_no_checksum_makes_nothing() {
    let archive = "ci-verdict-aarch64-apple-darwin-v1.2.3.tar.gz";
    let zeros = "0".repeat(64);
    for (name, sum) in [
        ("gone", None),
        ("empty", Some(String::new())),
        ("short", Some(format!("00  {archive}\n"))),
        ("other-file", Some(format!("{zeros}  other.tar.gz\n"))),
        ("two", Some(format!("{zeros}  {archive}\n{zeros}  {archive}\n"))),
    ] {
        let root = release(name);
        let file = root.join(format!("dist/{archive}.sha256"));
        match sum {
            None => std::fs::remove_file(file).expect("remove"),
            Some(text) => std::fs::write(file, text).expect("write"),
        }
        let ran = run(&root, &["1.2.3", &id('c'), "dist"]);
        assert_eq!((ran.code, ran.output.as_str(), ran.posted), (Some(2), "", vec![]), "{name}");
        assert!(ran.err.contains(archive), "{name}: {}", ran.err);
    }
    // GitHub doesn't answer, and a release commit that isn't a full id.
    let root = release("no-refs");
    std::fs::remove_file(root.join("answers/repos_o_r_git_matching-refs_tags_v1.2.3")).expect("remove");
    assert_eq!(run(&root, &["1.2.3", &id('c'), "dist"]).code, Some(2));
    assert_eq!(run(&release("short-id"), &["1.2.3", "cccc", "dist"]).code, Some(2));
}
