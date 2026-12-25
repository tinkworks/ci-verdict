use std::cell::RefCell;

use super::*;

const EXPORT: &str = "rb::e2e export_works";
const CLOCK: &str = "rb-core clock::bound";

/// Main's commit `i` behind its head.
fn m(i: usize) -> String {
    format!("{i:09x}{}", "a".repeat(31))
}

type Failed<'a> = &'a [(&'a str, &'a [&'a str])];

/// What GitHub says, built up by each test, and what it was asked to write.
#[derive(Default)]
struct Saved {
    main_runs: Vec<MainRun>,
    jobs: HashMap<u64, Vec<Job>>,
    notes: HashMap<u64, Vec<Annotation>>,
    pulls: Vec<Pull>,
    pull_runs: HashMap<String, Vec<PullRun>>,
    parents: Vec<Commit>,
    comments: HashMap<u64, Vec<String>>,
    /// The pull requests whose branch GitHub won't update, or that it takes no comment on.
    conflicts: Vec<u64>,
    locked: Vec<u64>,
    writes: RefCell<Vec<(u64, String)>>,
}

impl Saved {
    fn main_run(mut self, id: u64, at: usize, conclusion: &str, failed: Failed<'_>) -> Self {
        self.main_runs.push(MainRun { id, head_sha: m(at), conclusion: Some(conclusion.to_owned()) });
        self.run(id, failed, None);
        self
    }

    /// The jobs of a run: those that `failed` with the tests they name, a `ci` that notes the `base`, and one that passed.
    fn run(&mut self, id: u64, failed: Failed<'_>, base: Option<&str>) {
        let mut jobs = Vec::new();
        let mut job = |name: &str, conclusion: &str, title: &str, messages: &[&str]| {
            let job = id * 100 + jobs.len() as u64;
            jobs.push(Job { id: job, name: name.to_owned(), conclusion: Some(conclusion.to_owned()) });
            let note = |text: &&str| Annotation { title: Some(title.to_owned()), message: Some((*text).to_owned()) };
            self.notes.insert(job, messages.iter().map(note).collect());
        };
        job("ci", if failed.is_empty() { "success" } else { "failure" }, "tested base", base.as_slice());
        for (name, tests) in failed {
            job(name, "failure", "failed test", tests);
        }
        job("static", "success", "failed test", &["not of a failed job"]);
        self.jobs.insert(id, jobs);
    }

    /// An open pull request whose last run tested main's commit `base`.
    fn pr(mut self, n: u64, base: usize, conclusion: &str, failed: Failed<'_>) -> Self {
        let head = format!("h{n}");
        self.pulls.push(Pull { number: n, head: Head { sha: head.clone(), repo: Some(Repo { full_name: "o/r".to_owned() }) } });
        self.run(5000 + n, failed, Some(&m(base)));
        let pull_requests = vec![RunPull { number: n, base: Commit { sha: m(base) } }];
        let run = PullRun { id: 5000 + n, status: "completed".to_owned(), conclusion: Some(conclusion.to_owned()), pull_requests };
        self.pull_runs.insert(head, vec![run]);
        self
    }

    fn fork(mut self) -> Self {
        self.pulls.last_mut().expect("a pull request").head.repo = Some(Repo { full_name: "someone/r".to_owned() });
        self
    }

    /// The last pull request's run without the note of its base.
    fn unnoted(mut self) -> Self {
        let run = 5000 + self.pulls.last().expect("a pull request").number;
        self.notes.insert(run * 100, Vec::new());
        self
    }

    fn written(&self) -> Vec<(u64, String)> {
        self.writes.borrow().clone()
    }
}

impl GitHub for Saved {
    fn repo(&self) -> &'static str {
        "o/r"
    }
    fn commits(&self) -> anyhow::Result<Vec<Commit>> {
        Ok((0..10).map(|i| Commit { sha: m(i) }).collect())
    }
    fn main_runs(&self) -> anyhow::Result<Vec<MainRun>> {
        Ok(self.main_runs.clone())
    }
    fn parents(&self, _: &str) -> anyhow::Result<Vec<Commit>> {
        ensure!(!self.parents.is_empty(), "HTTP 404");
        Ok(self.parents.clone())
    }
    fn jobs(&self, run: u64) -> anyhow::Result<Vec<Job>> {
        self.jobs.get(&run).cloned().with_context(|| format!("no run {run}"))
    }
    fn annotations(&self, job: u64) -> anyhow::Result<Vec<Annotation>> {
        self.notes.get(&job).cloned().with_context(|| format!("no job {job}"))
    }
    fn pulls(&self) -> anyhow::Result<Vec<Pull>> {
        Ok(self.pulls.clone())
    }
    fn pull_runs(&self, head: &str) -> anyhow::Result<Vec<PullRun>> {
        Ok(self.pull_runs[head].clone())
    }
    fn comments(&self, pull: u64) -> anyhow::Result<Vec<String>> {
        Ok(self.comments.get(&pull).cloned().unwrap_or_default())
    }
    fn update_branch(&self, pull: u64, head: &str) -> anyhow::Result<()> {
        ensure!(!self.conflicts.contains(&pull), "HTTP 422: merge conflict");
        self.writes.borrow_mut().push((pull, format!("update {head}")));
        Ok(())
    }
    fn comment(&self, pull: u64, body: &str) -> anyhow::Result<()> {
        ensure!(!self.locked.contains(&pull), "HTTP 403: locked");
        self.writes.borrow_mut().push((pull, body.to_owned()));
        Ok(())
    }
}

/// Main green at commit 6, red at 4 and 2 by the export test, and green again at 0.
fn episode() -> Saved {
    Saved::default()
        .main_run(100, 0, "success", &[])
        .main_run(101, 2, "failure", &[("test", &[EXPORT])])
        .main_run(102, 4, "failure", &[("test", &[EXPORT])])
        .main_run(103, 6, "success", &[])
        .main_run(104, 8, "success", &[])
}

const WRITE: Mode = Mode { dry: false, comment_only: false };

fn refreshed(saved: &Saved, run: Option<u64>, mode: Mode) -> Refreshed {
    refresh(saved, run, "ci", mode).expect("refresh")
}

/// What was decided for each pull request, without why.
fn decided(saved: &Saved, mode: Mode) -> Vec<String> {
    refreshed(saved, Some(100), mode).lines.iter().map(|line| line.split(':').next().unwrap_or_default().to_owned()).collect()
}

#[test]
fn only_the_pull_requests_the_fix_helps_are_refreshed() {
    let mut saved = episode()
        .pr(1, 3, "failure", &[("test", &[EXPORT])]) // tested a red base, and failed the same test
        .pr(2, 3, "failure", &[("test", &[CLOCK])]) // a red base, but its own test
        .pr(3, 7, "failure", &[("test", &[EXPORT])]) // a green base
        .pr(4, 3, "failure", &[("test", &[EXPORT])])
        .fork()
        .pr(5, 4, "failure", &[("lint", &[])]) // a job main never failed
        .pr(6, 3, "success", &[])
        .pr(7, 5, "failure", &[("test", &[EXPORT, CLOCK])]) // a conflict
        .pr(8, 2, "failure", &[("test", &[EXPORT])])
        .unnoted() // the base that GitHub says
        .pr(9, 6, "failure", &[("test", &[EXPORT])]) // the last green run's own commit
        .pr(10, 1, "failure", &[("test", &[EXPORT])]); // the green run is the first that has it
    saved.conflicts.push(7);
    let done = refreshed(&saved, Some(100), WRITE);
    let decisions: Vec<&str> = done.lines.iter().filter_map(|line| line.split(':').next()).collect();
    let want = ["update #1", "skip #2", "skip #3", "comment #4", "skip #5", "skip #6", "comment #7", "update #8", "skip #9", "skip #10"];
    assert_eq!(decisions, want);
    assert!(!done.failed);
    assert_eq!(done.lines[0], format!("update #1: `test` (`{EXPORT}`)"));
    let writes = saved.written();
    assert_eq!(writes.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [1, 4, 7, 8]);
    assert_eq!(writes[0].1, "update h1");
    let body = &writes[1].1;
    assert!(body.starts_with(&format!("<!-- stale-base:{} -->\n", m(0))) && body.contains("`000000003`"), "{body}");
}

#[test]
fn a_job_that_names_no_test_is_compared_by_its_name() {
    let saved = Saved::default()
        .main_run(100, 0, "success", &[])
        .main_run(101, 2, "failure", &[("integration (17)", &[])])
        .main_run(102, 4, "success", &[])
        .pr(1, 3, "failure", &[("integration (16)", &[])])
        .pr(2, 3, "failure", &[("integration (17)", &[EXPORT])]);
    assert_eq!(decided(&saved, WRITE), ["update #1", "update #2"]);
}

/// Ten names are all that GitHub keeps, so the shared one may be the eleventh.
#[test]
fn a_list_of_tests_that_may_be_cut_is_no_proof() {
    let names: Vec<String> = (0..ANNOTATIONS).map(|i| format!("t {i}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let saved = episode().pr(1, 3, "failure", &[("test", &names)]).pr(2, 3, "failure", &[("test", &names[1..])]);
    let lines = refreshed(&saved, Some(100), WRITE).lines;
    assert!(lines[0].starts_with("skip #1: can't tell"), "{}", lines[0]);
    assert_eq!(lines[1], "skip #2: failed for another reason");
    assert!(explained(saved, 3, &[("test", &names)]).contains("Can't tell whether it is the same failure"));
}

#[test]
fn nothing_is_refreshed_unless_main_went_from_red_to_green() {
    let pr = |saved: Saved| saved.pr(1, 3, "failure", &[("test", &[EXPORT])]);
    let green = pr(Saved::default().main_run(100, 0, "success", &[]).main_run(101, 3, "success", &[]));
    assert_eq!(refreshed(&green, Some(100), WRITE).lines, ["main was not red before this run: nothing to refresh"]);
    let red = pr(episode());
    assert_eq!(refreshed(&red, Some(101), WRITE).lines, ["main is not green at that run: nothing to refresh"]);
    assert_eq!(refreshed(&episode(), Some(100), WRITE).lines, ["no pull request is open: nothing to refresh"]);
    assert_eq!((green.written(), red.written()), (Vec::new(), Vec::new()));
    // A run nobody knows, and a main without runs, are no answer.
    for (saved, run) in [(&red, Some(9)), (&Saved::default(), None)] {
        assert!(refresh(saved, run, "ci", WRITE).is_err(), "{run:?}");
    }
}

#[test]
fn main_can_be_red_since_before_the_oldest_run_known() {
    let saved = Saved::default().main_run(100, 0, "success", &[]).main_run(101, 5, "failure", &[("test", &[EXPORT])]);
    assert_eq!(decided(&saved.pr(1, 9, "failure", &[("test", &[EXPORT])]), WRITE), ["update #1"]);
}

#[test]
fn a_cancelled_run_of_main_says_nothing() {
    let saved = episode().main_run(105, 1, "cancelled", &[]).pr(1, 3, "failure", &[("test", &[EXPORT])]);
    assert_eq!(refreshed(&saved, None, WRITE).lines, [format!("update #1: `test` (`{EXPORT}`)")]);
}

#[test]
fn a_dry_run_writes_nothing_and_comment_only_updates_nothing() {
    let saved = || episode().pr(1, 3, "failure", &[("test", &[EXPORT])]);
    for (mode, decision, writes) in [
        (Mode { dry: true, comment_only: false }, "would update #1", 0),
        (Mode { dry: true, comment_only: true }, "would comment #1", 0),
        (Mode { dry: false, comment_only: true }, "comment #1", 1),
    ] {
        let saved = saved();
        assert_eq!(decided(&saved, mode), [decision]);
        let written = saved.written();
        assert!(written.len() == writes && written.iter().all(|(_, text)| text.starts_with("<!-- stale-base:")), "{written:?}");
    }
}

#[test]
fn a_pull_request_is_told_once_about_a_fix() {
    let mut saved = episode().pr(1, 3, "failure", &[("test", &[EXPORT])]).fork();
    assert_eq!(decided(&saved, WRITE), ["comment #1"]);
    saved.comments.insert(1, vec!["hello".to_owned(), saved.written()[0].1.clone()]);
    assert_eq!(refreshed(&saved, Some(100), WRITE).lines, ["skip #1: already told about 000000000"]);
    assert_eq!(saved.written().len(), 1);
}

/// A failure is said and is never exit 0, and the next pull request still gets its turn.
#[test]
fn one_pull_request_that_fails_does_not_stop_the_others() {
    let test: Failed<'_> = &[("test", &[EXPORT])];
    let mut saved = episode().pr(1, 3, "failure", test).fork().pr(2, 3, "failure", test).pr(3, 3, "failure", test);
    saved.locked.push(1);
    saved.jobs.remove(&5002);
    let done = refreshed(&saved, Some(100), WRITE);
    assert_eq!(done.lines[..2], ["failed #1: HTTP 403: locked", "failed #2: no run 5002"]);
    assert!(done.failed && done.lines[2].starts_with("update #3"), "{done:?}");
}

/// The run and its names are the pull request's own: a base that is no commit is not one, and a name is only text.
#[test]
fn what_a_pull_request_names_is_not_trusted() {
    let mut saved = episode().pr(1, 3, "failure", &[("test", &[EXPORT])]);
    let forged = |text: String| vec![Annotation { title: Some("tested base".to_owned()), message: Some(text) }];
    saved.notes.insert(500_100, forged("@everyone".to_owned()));
    saved.pull_runs.get_mut("h1").expect("a run")[0].pull_requests.clear();
    assert_eq!(refreshed(&saved, Some(100), WRITE).lines, ["skip #1: tested an unknown base"]);
    saved.notes.insert(500_100, forged(m(3)));
    assert_eq!(decided(&saved, WRITE), ["update #1"]);
    let text = explained(episode(), 3, &[("x`\n@me", &["<b>`"])]);
    assert!(text.contains("- ``x`\\n@me`` (`` <b>` ``): not red on main"), "{text}");
}

/// What `explain` says of a run that tested main's commit `base`.
fn explained(mut saved: Saved, base: usize, failed: Failed<'_>) -> String {
    saved.run(7, failed, None);
    explain(&saved, 7, &m(base), "ci").expect("explain")
}

#[test]
fn a_failure_that_main_had_at_the_base_is_named_with_the_fix() {
    let text = explained(episode(), 3, &[("test", &[EXPORT])]);
    assert!(text.contains("tested main at `000000003`; main has 3 commit(s) since."), "{text}");
    let line = "): main was red the same way at the base this run tested, and main is green at `000000000`. Update the branch";
    assert!(text.contains(&format!("- `test` (`{EXPORT}`{line}")), "{text}");
}

#[test]
fn a_failure_that_main_never_had_is_the_pull_requests() {
    for (base, test) in [(3, CLOCK), (7, EXPORT)] {
        let text = explained(episode(), base, &[("test", &[test])]);
        let line = format!("- `test` (`{test}`): not red on main at that base, nor now. Likely this pull request's.\n");
        assert!(text.ends_with(&line), "{text}");
    }
}

#[test]
fn a_failure_that_main_has_now_is_not_the_pull_requests() {
    let saved = Saved::default().main_run(100, 0, "failure", &[("lint", &[])]).main_run(101, 2, "success", &[]);
    let text = explained(saved, 2, &[("lint", &[]), ("test", &[EXPORT])]);
    assert!(text.contains("- `lint`: red on main now too. Not this pull request's failure: wait for main's fix.\n"), "{text}");
    assert!(text.contains("Likely this pull request's."), "{text}");
}

/// The script blamed the pull request here.
#[test]
fn a_base_no_finished_run_has_is_not_called_green() {
    let unfinished = Saved::default().main_run(101, 2, "success", &[]);
    let text = explained(unfinished, 1, &[("test", &[EXPORT])]);
    assert!(text.contains("can't tell whether main was red at that base") && !text.contains("Likely"), "{text}");
    // Nor is one that is further back than is known.
    let mut saved = episode();
    saved.run(7, &[("test", &[EXPORT])], None);
    let text = explain(&saved, 7, &"b".repeat(40), "ci").expect("explain");
    assert!(text.contains("not in main's last 100 commits") && text.contains("can't tell") && !text.contains("Likely"), "{text}");
}

#[test]
fn a_green_run_has_nothing_to_explain() {
    assert_eq!(explained(episode(), 3, &[]), "");
}

#[test]
fn the_base_is_the_first_parent_of_the_merge() {
    let commit = |sha: String| Commit { sha };
    let of = |parents: Vec<Commit>, fallback: Option<&str>| tested_base(&Saved { parents, ..Saved::default() }, "merge", fallback);
    let merge = vec![commit(m(3)), commit("head".to_owned())];
    assert_eq!(of(merge, Some(&m(4))).expect("a base"), m(3));
    assert_eq!(of(vec![commit(m(1))], Some(&m(4))).expect("a base"), m(4));
    // GitHub can't be read: --base may be older than the main the run tested, so it doesn't stand in.
    assert_eq!(of(Vec::new(), Some(&m(4))).expect_err("no base").to_string(), "HTTP 404");
    assert!(of(vec![commit(m(1))], None).is_err() && of(Vec::new(), None).is_err());
    assert!(of(vec![commit(m(1))], Some("main\n::error::")).is_err());
    assert_eq!(notice(&m(3)), format!("::notice title=tested base::{}\n", m(3)));
}

#[test]
fn a_failed_test_is_an_annotation_and_the_eleventh_is_only_counted() {
    let test = |i: usize| ("c".to_owned(), format!("t{i:02}"));
    assert_eq!(
        annotations(&BTreeSet::from([(String::new(), "a%b\nc".to_owned()), test(1)])),
        "::error title=failed test::a%25b\\nc\n::error title=failed test::c t01\n"
    );
    let many = annotations(&(0..12).map(test).collect());
    assert_eq!(many.matches("::error").count(), 10);
    assert!(many.ends_with("::c t09\nand 2 more failed tests: GitHub keeps 10 annotations of a step\n"), "{many}");
}
