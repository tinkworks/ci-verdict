//! Whether a pull request is red because of main. Its run tests it merged with main as main was when the run started: if main
//! was red then, the pull request is red for a failure it didn't cause, and a rerun tests the same base again. [`explain`]
//! says so in the pull request's run, and [`refresh`] updates the pull requests that a fix on main helps.
//!
//! What is compared is a job, and a test too where both runs name the ones that failed: by annotations titled `failed test`,
//! which [`annotations`] prints. Main's state at a commit is that of its first finished run that has the commit, as a push
//! can be superseded by the next. What GitHub says comes through [`GitHub`], so the tests here make it up.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, ensure};
use serde::Deserialize;

use crate::red::inert;

/// GitHub keeps the first ten annotations of a kind that a step prints.
const ANNOTATIONS: usize = 10;
/// How many of main's newest commits are known.
pub(crate) const HISTORY: usize = 100;
const FAILED_TEST: &str = "failed test";
const TESTED_BASE: &str = "tested base";

/// A finished run of main.
#[derive(Deserialize, Clone)]
pub(crate) struct MainRun {
    pub(crate) id: u64,
    pub(crate) head_sha: String,
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
}

impl MainRun {
    fn green(&self) -> bool {
        self.conclusion.as_deref() == Some("success")
    }
}

#[derive(Deserialize, Clone)]
pub(crate) struct Job {
    pub(crate) id: u64,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
}

#[derive(Deserialize, Clone)]
pub(crate) struct Annotation {
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) message: Option<String>,
}

/// An open pull request.
#[derive(Deserialize, Clone)]
pub(crate) struct Pull {
    pub(crate) number: u64,
    pub(crate) head: Head,
}

#[derive(Deserialize, Clone)]
pub(crate) struct Head {
    pub(crate) sha: String,
    /// `None` when the fork is gone.
    #[serde(default)]
    pub(crate) repo: Option<Repo>,
}

#[derive(Deserialize, Clone)]
pub(crate) struct Repo {
    pub(crate) full_name: String,
}

/// A run for a pull request.
#[derive(Deserialize, Clone)]
pub(crate) struct PullRun {
    pub(crate) id: u64,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
    #[serde(default)]
    pub(crate) pull_requests: Vec<RunPull>,
}

#[derive(Deserialize, Clone)]
pub(crate) struct RunPull {
    pub(crate) number: u64,
    pub(crate) base: Commit,
}

#[derive(Deserialize, Clone)]
pub(crate) struct Commit {
    pub(crate) sha: String,
}

/// What is read from GitHub, and the two writes of [`refresh`]. `src/fetch.rs` asks `gh`.
pub(crate) trait GitHub {
    /// `OWNER/REPO`.
    fn repo(&self) -> &str;
    /// Main's newest [`HISTORY`] commits, newest first.
    fn commits(&self) -> anyhow::Result<Vec<Commit>>;
    /// The newest finished runs of main's pushes.
    fn main_runs(&self) -> anyhow::Result<Vec<MainRun>>;
    fn parents(&self, sha: &str) -> anyhow::Result<Vec<Commit>>;
    fn jobs(&self, run: u64) -> anyhow::Result<Vec<Job>>;
    fn annotations(&self, job: u64) -> anyhow::Result<Vec<Annotation>>;
    /// The open pull requests into main.
    fn pulls(&self) -> anyhow::Result<Vec<Pull>>;
    /// The runs for the head commit `head` of a pull request, newest first.
    fn pull_runs(&self, head: &str) -> anyhow::Result<Vec<PullRun>>;
    fn comments(&self, pull: u64) -> anyhow::Result<Vec<String>>;
    /// Merges main into the branch of `pull`, if `head` is still its head.
    fn update_branch(&self, pull: u64, head: &str) -> anyhow::Result<()>;
    fn comment(&self, pull: u64, body: &str) -> anyhow::Result<()>;
}

/// Main's recent commits and the verdicts of its finished runs.
struct Main {
    /// How many commits each is behind main's head.
    behind: HashMap<String, usize>,
    /// Newest commit first. Only green and red ones: a cancelled run was superseded.
    runs: Vec<MainRun>,
}

impl Main {
    fn read(github: &impl GitHub) -> anyhow::Result<Self> {
        let behind: HashMap<String, usize> = github.commits()?.into_iter().enumerate().map(|(i, commit)| (commit.sha, i)).collect();
        let mut runs = github.main_runs()?;
        runs.retain(|run| matches!(run.conclusion.as_deref(), Some("success" | "failure")) && behind.contains_key(&run.head_sha));
        runs.sort_by_key(|run| behind[&run.head_sha]);
        Ok(Self { behind, runs })
    }

    /// The first finished run that has the commit `sha`.
    fn at(&self, sha: &str) -> Option<&MainRun> {
        let at = self.behind.get(sha)?;
        self.runs.iter().rfind(|run| self.behind[&run.head_sha] <= *at)
    }
}

/// The tests that a failed job named: none if it doesn't name them.
#[derive(Default)]
struct Failure {
    tests: BTreeSet<String>,
    /// It named as many as GitHub keeps, so there may be more.
    cut: bool,
}

type Failures = BTreeMap<String, Failure>;

/// The failed jobs of `run`, but `aggregate`, the job that reports the others. The jobs of a matrix are one.
fn failures(github: &impl GitHub, run: u64, aggregate: &str) -> anyhow::Result<Failures> {
    let mut failures = Failures::new();
    for job in github.jobs(run)? {
        let failed = matches!(job.conclusion.as_deref(), Some("failure" | "cancelled" | "timed_out"));
        if job.name == aggregate || !failed {
            continue;
        }
        let name = job.name.split(" (").next().unwrap_or_default().to_owned();
        let tests = titled(github.annotations(job.id)?, FAILED_TEST);
        let failure = failures.entry(name).or_default();
        failure.cut |= tests.len() >= ANNOTATIONS;
        failure.tests.extend(tests);
    }
    Ok(failures)
}

/// The messages of the annotations with `title`.
fn titled(annotations: Vec<Annotation>, title: &str) -> Vec<String> {
    let of_title = annotations.into_iter().filter(|note| note.title.as_deref() == Some(title));
    of_title.filter_map(|note| note.message).map(|message| message.trim().to_owned()).collect()
}

/// Whether two runs failed the same way.
enum Same {
    No,
    /// Both name tests and share none, but one names only the first ten.
    Unsure,
    /// With the tests that both name.
    Yes(BTreeSet<String>),
}

/// Compares the failure of a job with what that job did in another run.
fn same(mine: &Failure, theirs: Option<&Failure>) -> Same {
    let Some(theirs) = theirs else { return Same::No };
    if mine.tests.is_empty() || theirs.tests.is_empty() {
        return Same::Yes(BTreeSet::new());
    }
    let both: BTreeSet<String> = mine.tests.intersection(&theirs.tests).cloned().collect();
    match (both.is_empty(), mine.cut || theirs.cut) {
        (false, _) => Same::Yes(both),
        (true, true) => Same::Unsure,
        (true, false) => Same::No,
    }
}

/// A job and some tests of it as Markdown that can't be anything else: a pull request chooses the names.
fn describe(job: &str, tests: &BTreeSet<String>) -> String {
    let short = |name: &String| inert(&name.chars().take(200).collect::<String>());
    let named: Vec<String> = tests.iter().take(ANNOTATIONS).map(short).collect();
    if named.is_empty() { inert(job) } else { format!("{} ({})", inert(job), named.join(", ")) }
}

/// Whether `text` is the full name of a commit, so that it can go into a report as it is.
fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The start of a full commit name.
fn short(sha: &str) -> &str {
    sha.get(..9).unwrap_or(sha)
}

/// The line that records which commit of main a pull request's run tested, for [`refresh`] to read.
pub(crate) fn notice(base: &str) -> String {
    format!("::notice title={TESTED_BASE}::{base}\n")
}

/// The commit of main that a run at `sha` tested. That is the merge of main, its first parent, and the pull request; for any
/// other commit it is `fallback`. A commit that can't be read is an error, `fallback` or not: it may be a merge of a newer main,
/// and `refresh` takes the notice of the wrong commit for what the run tested.
pub(crate) fn tested_base(github: &impl GitHub, sha: &str, fallback: Option<&str>) -> anyhow::Result<String> {
    let parents = github.parents(sha)?;
    let base = match fallback {
        _ if parents.len() == 2 => parents[0].sha.clone(),
        Some(fallback) => fallback.to_owned(),
        None => anyhow::bail!("{} is not the merge of a pull request, and there is no --base", crate::escaped(sha)),
    };
    ensure!(is_sha(&base), "`{}` is not the full name of a commit", crate::escaped(&base));
    Ok(base)
}

/// Says of each failed job of the pull request's `run`, which tested main at `base`, whether main was red the same way there or
/// is now. Empty when no job failed.
pub(crate) fn explain(github: &impl GitHub, run: u64, base: &str, aggregate: &str) -> anyhow::Result<String> {
    let mine = failures(github, run, aggregate)?;
    if mine.is_empty() {
        return Ok(String::new());
    }
    let main = Main::read(github)?;
    let mut out = match main.behind.get(base) {
        None => format!("\nThis run tested main at `{}`, which is not in main's last {HISTORY} commits.\n\n", short(base)),
        Some(n) => format!("\nThis run tested main at `{}`; main has {n} commit(s) since.\n\n", short(base)),
    };
    let red = |run: Option<&MainRun>| match run {
        Some(run) if !run.green() => failures(github, run.id, aggregate),
        _ => Ok(Failures::new()),
    };
    let (then, now) = (main.at(base), main.runs.first());
    let (red_then, red_now) = (red(then)?, red(now)?);
    for (job, failure) in &mine {
        let line = match (same(failure, red_now.get(job)), same(failure, red_then.get(job))) {
            (Same::Yes(tests), _) => {
                format!("{}: red on main now too. Not this pull request's failure: wait for main's fix.", describe(job, &tests))
            }
            (_, Same::Yes(tests)) => {
                let since = match now {
                    Some(now) if now.green() => format!("main is green at `{}`", short(&now.head_sha)),
                    _ => "main's newest run isn't known to fail this way".to_owned(),
                };
                format!(
                    "{}: main was red the same way at the base this run tested, and {since}. Update the branch (merge main) to test the \
                     fixed base: a rerun tests the old one again.",
                    describe(job, &tests)
                )
            }
            (Same::Unsure, _) | (_, Same::Unsure) => format!(
                "{}: this job is red on main too. Can't tell whether it is the same failure: only the first {ANNOTATIONS} failed tests are \
                 named, and none is in both.",
                describe(job, &failure.tests)
            ),
            (Same::No, Same::No) if then.is_none() => format!(
                "{}: can't tell whether main was red at that base, as no finished run of main is known to have it.",
                describe(job, &failure.tests)
            ),
            (Same::No, Same::No) => {
                format!("{}: not red on main at that base, nor now. Likely this pull request's.", describe(job, &failure.tests))
            }
        };
        out.push_str(&format!("- {line}\n"));
    }
    Ok(out)
}

/// How [`refresh`] writes.
#[derive(Clone, Copy)]
pub(crate) struct Mode {
    /// Write nothing, and say what would be.
    pub(crate) dry: bool,
    /// Update no branch: without a token whose push starts CI, that would leave the pull request without a run.
    pub(crate) comment_only: bool,
}

/// What [`refresh`] did.
#[derive(Default, Debug)]
pub(crate) struct Refreshed {
    /// A line for each pull request, or the one that says why there is nothing to do.
    pub(crate) lines: Vec<String>,
    /// A pull request couldn't be judged or told.
    pub(crate) failed: bool,
}

/// The commits that main was red at, and how.
struct Episode {
    /// How far behind main's head they are.
    red: std::ops::Range<usize>,
    failures: Failures,
    fixed_at: String,
}

/// After the green `run` of main, or its newest one, that follows a red one: updates the branch of each open pull request whose
/// last run tested a base that main was red at and failed the same way, or comments on it where the branch can't be updated.
pub(crate) fn refresh(github: &impl GitHub, run: Option<u64>, aggregate: &str, mode: Mode) -> anyhow::Result<Refreshed> {
    let main = Main::read(github)?;
    let nothing = |why: &str| Ok(Refreshed { lines: vec![format!("{why}: nothing to refresh")], failed: false });
    let this = match run {
        Some(id) => main
            .runs
            .iter()
            .position(|run| run.id == id)
            .with_context(|| format!("run {id} is no finished run of main's last {HISTORY} commits"))?,
        None => 0,
    };
    let fixed = main.runs.get(this).context("main has no finished run")?;
    if !fixed.green() {
        return nothing("main is not green at that run");
    }
    let at = |run: &MainRun| main.behind[&run.head_sha];
    // A second run of the same commit says nothing of the ones before it.
    let older: Vec<&MainRun> = main.runs[this..].iter().filter(|run| at(run) > at(fixed)).collect();
    let red: Vec<&MainRun> = older.iter().copied().take_while(|run| !run.green()).collect();
    let Some(newest) = red.first() else {
        return nothing("main was not red before this run");
    };
    let mut broken = Failures::new();
    for run in &red {
        for (job, failure) in failures(github, run.id, aggregate)? {
            let all = broken.entry(job).or_default();
            all.cut |= failure.cut;
            all.tests.extend(failure.tests);
        }
    }
    let episode = Episode {
        red: at(newest)..older.get(red.len()).map_or(main.behind.len(), |green| at(green)),
        failures: broken,
        fixed_at: fixed.head_sha.clone(),
    };
    let mut refreshed = Refreshed::default();
    for pull in github.pulls()? {
        // One that can't be read is no reason to leave the others.
        let line = refresh_one(github, &main, &episode, &pull, aggregate, mode).unwrap_or_else(|e| {
            refreshed.failed = true;
            format!("failed #{}: {}", pull.number, crate::escaped(&format!("{e:#}")))
        });
        refreshed.lines.push(line);
    }
    if refreshed.lines.is_empty() {
        return nothing("no pull request is open");
    }
    Ok(refreshed)
}

fn refresh_one(github: &impl GitHub, main: &Main, episode: &Episode, pull: &Pull, aggregate: &str, mode: Mode) -> anyhow::Result<String> {
    let n = pull.number;
    let skip = |why: &str| Ok(format!("skip #{n}: {why}"));
    let Some(last) = github.pull_runs(&pull.head.sha)?.into_iter().find(|run| run.status == "completed") else {
        return skip("no finished run");
    };
    let conclusion = last.conclusion.as_deref().unwrap_or("without a conclusion");
    if conclusion != "failure" {
        return skip(&format!("last run {}", crate::escaped(conclusion)));
    }
    let Some(base) = base_of(github, &last, n, aggregate)? else {
        return skip("tested an unknown base");
    };
    if !main.behind.get(&base).is_some_and(|at| episode.red.contains(at)) {
        return skip(&format!("tested {}, not one main was red at", short(&base)));
    }
    let (mut why, mut unsure) = (Vec::new(), false);
    for (job, failure) in failures(github, last.id, aggregate)? {
        match same(&failure, episode.failures.get(&job)) {
            Same::Yes(tests) => why.push(describe(&job, &tests)),
            Same::Unsure => unsure = true,
            Same::No => {}
        }
    }
    if why.is_empty() {
        return skip(if unsure {
            "can't tell whether it failed the same way: not every failed test is named"
        } else {
            "failed for another reason"
        });
    }
    let why = why.join(", ");
    let would = if mode.dry { "would " } else { "" };
    if pull.head.repo.as_ref().is_some_and(|repo| repo.full_name == github.repo()) && !mode.comment_only {
        let updated = if mode.dry { Ok(()) } else { github.update_branch(n, &pull.head.sha) };
        match updated {
            Ok(()) => return Ok(format!("{would}update #{n}: {why}")),
            Err(e) => eprintln!("ci-verdict stale-base: #{n}: {}", crate::escaped(&format!("{e:#}"))),
        }
    }
    let marker = format!("<!-- stale-base:{} -->", episode.fixed_at);
    if github.comments(n)?.iter().any(|body| body.contains(&marker)) {
        return skip(&format!("already told about {}", short(&episode.fixed_at)));
    }
    if !mode.dry {
        let body = format!(
            "{marker}\nThe last CI run of this pull request tested main at `{}`, where main was red: {why}. Main is green again at `{}`. \
             Merge main into this branch to run CI on the fixed base: a rerun tests the old base again.",
            short(&base),
            short(&episode.fixed_at)
        );
        github.comment(n, &body)?;
    }
    Ok(format!("{would}comment #{n}: {why}"))
}

/// The base that a pull request's run tested: what its aggregate job noted, else what GitHub says of the run.
fn base_of(github: &impl GitHub, run: &PullRun, pull: u64, aggregate: &str) -> anyhow::Result<Option<String>> {
    for job in github.jobs(run.id)?.into_iter().filter(|job| job.name == aggregate) {
        if let Some(base) = titled(github.annotations(job.id)?, TESTED_BASE).into_iter().find(|base| is_sha(base)) {
            return Ok(Some(base));
        }
    }
    Ok(run.pull_requests.iter().find(|of| of.number == pull).map(|of| of.base.sha.clone()).filter(|base| is_sha(base)))
}

/// The lines that name failed tests for other runs to read, up to as many as GitHub keeps, and how many are left out.
pub(crate) fn annotations(tests: &BTreeSet<crate::flaky::Test>) -> String {
    let line = |(class, name): &crate::flaky::Test| {
        let test = crate::audit::message(crate::escaped(&format!("{class} {name}")).trim());
        format!("::error title={FAILED_TEST}::{test}\n")
    };
    let mut out: String = tests.iter().take(ANNOTATIONS).map(line).collect();
    if tests.len() > ANNOTATIONS {
        out.push_str(&format!("and {} more failed tests: GitHub keeps {ANNOTATIONS} annotations of a step\n", tests.len() - ANNOTATIONS));
    }
    out
}

#[cfg(test)]
mod tests;
