//! Runs `plan` and `result` on a pull request as GitHub checks it out, for a check that a job's evidence may stand in for.

use std::path::{Path, PathBuf};
use std::process::Command;

const CONFIG: &str = "nothing = ['docs/**']\n[check.rust]\npaths = ['*.rs']\nsatisfied_by = ['attest']\n[check.deny]\npaths = ['*.rs']\n";

fn git(root: &Path, args: &[&str]) -> String {
    let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"];
    let out = Command::new("git").args(id).args(args).current_dir(root).output().expect("git");
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("UTF-8").trim().to_owned()
}

/// A checkout of the merge commit of a pull request, whose branch is two commits.
struct Pr {
    root: PathBuf,
    base: String,
    head: String,
}

impl Pr {
    /// With these files written on the branch, in its first commit.
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("evidence_{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mkdir");
        let commit = |files: &[(&str, &str)]| {
            for (path, text) in files {
                std::fs::write(root.join(path), text).expect("write");
            }
            git(&root, &["add", "-A"]);
            git(&root, &["commit", "-q", "--allow-empty", "-m", "next"]);
            git(&root, &["rev-parse", "HEAD"])
        };
        git(&root, &["init", "-q", "-b", "main"]);
        let base = commit(&[("ci-verdict.toml", CONFIG), ("a.rs", "")]);
        git(&root, &["checkout", "-qb", "topic"]);
        commit(files);
        let head = commit(&[("a.rs", "// new")]);
        git(&root, &["checkout", "-q", "--detach", "main"]);
        git(&root, &["merge", "-q", "--no-ff", "-m", "merge", "topic"]);
        let event = format!(r#"{{"pull_request":{{"base":{{"sha":"{base}"}},"head":{{"sha":"{head}"}}}}}}"#);
        std::fs::write(root.join(".git/event.json"), event).expect("write");
        Self { root, base, head }
    }

    fn run(&self, event: &str, args: &[&str]) -> (Option<i32>, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_ci-verdict"))
            .args(args)
            .current_dir(&self.root)
            .env_remove("GITHUB_OUTPUT")
            .env_remove("GITHUB_JOB")
            .env("GITHUB_EVENT_NAME", event)
            .env("GITHUB_EVENT_PATH", self.root.join(".git/event.json"))
            .output()
            .expect("run ci-verdict");
        let text = [out.stdout, out.stderr].concat();
        (out.status.code(), String::from_utf8(text).expect("UTF-8"))
    }

    fn plan(&self, event: &str, args: &[&str]) -> String {
        let (code, plan) = self.run(event, &[&["plan"], args].concat());
        assert_eq!(code, Some(0), "{plan}");
        assert!(plan.contains(r#""rust":{"run":true"#), "{plan}");
        plan
    }

    /// `result` for this plan and `needs`.
    fn result(&self, event: &str, plan: &str, needs: &str) -> (Option<i32>, String) {
        std::fs::write(self.root.join(".git/plan.json"), plan).expect("write");
        std::fs::write(self.root.join(".git/needs.json"), needs).expect("write");
        self.run(event, &["result", "--plan", ".git/plan.json", "--needs", ".git/needs.json"])
    }

    fn evidence(&self) -> String {
        format!(r#"{{"commit":"{}","checks":{{"rust":"signer alice, tree key 3f9a","deny":"signer alice"}}}}"#, self.head)
    }
}

/// `needs` with `rust` skipped, and with this result and evidence of `attest`.
fn needs(result: &str, evidence: &str) -> String {
    let evidence = serde_json::Value::from(evidence);
    format!(
        r#"{{"rust":{{"result":"skipped"}},"deny":{{"result":"success"}},"attest":{{"result":"{result}","outputs":{{"evidence":{evidence}}}}}}}"#
    )
}

#[test]
fn a_skipped_check_is_green_with_evidence_for_the_head_commit() {
    let pr = Pr::new("green", &[]);
    for base in ["HEAD^1", &pr.base] {
        let plan = pr.plan("pull_request", &["--base", base]);
        assert!(plan.contains(r#""satisfied_by":["attest"]"#), "{plan}");
        let (code, summary) = pr.result("pull_request", &plan, &needs("success", &pr.evidence()));
        assert_eq!(code, Some(0), "{summary}");
        let head = &pr.head;
        let says = format!("satisfied by evidence for commit `{head}`:\n\n- `rust`: job `attest` says `signer alice, tree key 3f9a`\n");
        assert!(summary.contains(&says) && summary.contains("| `rust` | yes | skipped |"), "{summary}");
    }
}

#[test]
fn anything_missing_unreadable_or_for_another_commit_is_red() {
    let pr = Pr::new("red", &[]);
    let plan = pr.plan("pull_request", &["--base", "HEAD^1"]);
    let (good, merge) = (pr.evidence(), git(&pr.root, &["rev-parse", "HEAD"]));
    let older = git(&pr.root, &["rev-parse", "topic^"]);
    let of = |commit: &str| good.replace(&pr.head, commit);
    let mut cases = vec![
        (needs("success", ""), "gave no evidence"),
        (needs("success", "{"), "can't be read"),
        (needs("success", "[]"), "can't be read"),
        (needs("success", r#"{"checks":{"rust":"alice"}}"#), "can't be read"),
        (needs("success", &good.replace("checks", "check")), "can't be read"),
        (needs("success", &good.replace(r#""signer alice, tree key 3f9a""#, "true")), "can't be read"),
        (needs("success", &good.replace("signer alice, tree key 3f9a", "")), "can't be read"),
        (needs("success", &good.replace("rust", "Rust")), "doesn't name this check"),
        (needs("success", &of(&merge)), "is for commit"),
        (needs("success", &of(&older)), "is for commit"),
        (needs("success", &of(&pr.head[..12])), "is for commit"),
        (needs("success", &of(&pr.head.to_uppercase())), "is for commit"),
        (needs("success", &good).replace("attest", "other"), "is not in `needs`"),
        (r#"{"rust":{"result":"skipped"},"deny":{"result":"success"},"attest":{"result":"success"}}"#.to_owned(), "gave no evidence"),
        (needs("success", &good).replace(r#""evidence":"#, r#""evidence":1,"was":"#), "can't be read"),
        // `deny` has no `satisfied_by`.
        (
            needs("success", &good).replace(r#""deny":{"result":"success"}"#, r#""deny":{"result":"skipped"}"#),
            "`deny` was planned but skipped\n",
        ),
        // Evidence is for a check that didn't run, not for one that failed.
        (needs("success", &good).replace("skipped", "failure"), "`rust`: failure"),
    ];
    for result in ["failure", "cancelled", "skipped", ""] {
        cases.push((needs(result, &good), "so its evidence doesn't count"));
    }
    for (needs, says) in cases {
        let (code, summary) = pr.result("pull_request", &plan, &needs);
        assert!(code == Some(1) && summary.contains(says), "{says}: {needs}\n{summary}");
    }
    // Without the pull request's head there is no commit to match.
    for event in ["push", "merge_group", "pull_request_target", "workflow_dispatch", ""] {
        let (code, summary) = pr.result(event, &plan, &needs("success", &good));
        assert!(code == Some(1) && summary.contains("commit isn't known"), "{event}: {summary}");
    }
    for event in ["", "{}", r#"{"pull_request":{"head":{"sha":null}}}"#] {
        std::fs::write(pr.root.join(".git/event.json"), event).expect("write");
        let (code, summary) = pr.result("pull_request", &plan, &needs("success", &good));
        assert!(code == Some(1) && summary.contains("commit isn't known"), "{event}: {summary}");
    }
}

/// The plan accepts no evidence, and `result` is red.
fn refused(pr: &Pr, event: &str, args: &[&str]) {
    let plan = pr.plan(event, args);
    assert!(!plan.contains("satisfied_by"), "{event} {args:?}: {plan}");
    let needs = needs("success", &pr.evidence());
    let (code, summary) = pr.result("pull_request", &plan, &needs);
    assert!(code == Some(1) && summary.contains("`rust` was planned but skipped\n"), "{event} {args:?}: {summary}");
}

#[test]
fn a_pull_request_that_changes_the_config_is_not_satisfied() {
    let more = format!("{CONFIG}# more\n");
    let pr = Pr::new("config", &[("ci-verdict.toml", &more)]);
    refused(&pr, "pull_request", &["--base", "HEAD^1"]);
    // The branch checked out, compared with its own last commit: that is no base, though the config is the same there.
    git(&pr.root, &["checkout", "-q", "topic"]);
    refused(&pr, "pull_request", &["--base", "HEAD^1"]);
}

#[test]
fn a_config_that_may_have_changed_is_not_satisfied() {
    let pr = Pr::new("unknown", &[]);
    refused(&pr, "pull_request", &["--all"]);
    refused(&pr, "push", &["--base", "HEAD^1"]);
    let list = pr.root.join(".git/list");
    std::fs::write(&list, "a.rs\n").expect("write");
    refused(&pr, "pull_request", &["--paths", ".git/list"]);
    // Not in the repository.
    let outside = pr.root.with_extension("toml");
    std::fs::write(&outside, CONFIG).expect("write");
    refused(&pr, "pull_request", &["--base", "HEAD^1", "--config", outside.to_str().expect("path")]);
    // Changed after the checkout, by a step before this one.
    std::fs::write(pr.root.join("ci-verdict.toml"), format!("{CONFIG}# more\n")).expect("write");
    refused(&pr, "pull_request", &["--base", "HEAD^1"]);
    std::fs::write(pr.root.join("ci-verdict.toml"), CONFIG).expect("write");
    // GitHub's event can't be read.
    std::fs::remove_file(pr.root.join(".git/event.json")).expect("remove");
    let plan = pr.run("pull_request", &["plan", "--base", "HEAD^1"]).1;
    assert!(plan.contains(r#""rust":{"run":true"#) && !plan.contains("satisfied_by"), "{plan}");
}
