//! Decides which CI checks a change needs, and whether they all passed.

mod audit;
mod blobs;
mod compile;
mod crates;
mod culprit;
mod evidence;
mod explain;
mod fetch;
mod flaky;
mod gate;
mod kani;
mod pin;
mod prs;
mod red;
mod stale;
mod walltime;
mod workflows;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, ensure};
use clap::{Args, Parser, Subcommand};

use ci_verdict::{Config, Plan, ReplaySettings, Settings, Steps};

#[derive(Parser)]
#[command(name = "ci-verdict", version, about, after_help = "Exit codes: 0 planned or green, 1 red, 2 can't decide.")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the checks a change needs, each with the reason, as one line of JSON.
    Plan {
        /// The commit the change is compared with: where `--head` left it, their merge base, as `git diff base...head`.
        /// Where a GitHub run is for a forced push over it, what differs from that commit itself counts too.
        #[arg(long, required_unless_present_any = ["all", "paths"], conflicts_with = "all")]
        base: Option<String>,
        /// Defaults to HEAD.
        #[arg(long, conflicts_with = "all")]
        head: Option<String>,
        /// The changed files, instead of two commits: a file, or `-` for stdin, with one path a line from the top of the
        /// repository. Separated by NUL if there is one.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["all", "base", "head"])]
        paths: Option<PathBuf>,
        /// Plan for each changed file as if it were the only one: a line of JSON for each, with its `path`.
        #[arg(long, conflicts_with_all = ["all", "check"])]
        each: bool,
        /// Run every check, without looking at git.
        #[arg(long)]
        all: bool,
        #[arg(long, default_value = "ci-verdict.toml")]
        config: PathBuf,
        /// Print `NAME=true` or `NAME=false`, and append it to the file `$GITHUB_OUTPUT` names; the reason goes to stderr.
        /// Can be given more than once.
        #[arg(long, value_name = "NAME")]
        check: Vec<String>,
    },
    /// Print `kani=<crates>`: the crates whose Kani harnesses an event runs, and append it to `$GITHUB_OUTPUT`. Where `plan`
    /// would run everything, these are all of them.
    Kani {
        /// The commit the change is compared with: where `--head` left it, their merge base, as `git diff base...head`.
        /// Where a GitHub run is for a forced push over it, what differs from that commit itself counts too. Required
        /// unless `--paths` or `--all`.
        #[arg(long, required_unless_present_any = ["all", "paths"], conflicts_with = "all")]
        base: Option<String>,
        /// Defaults to HEAD.
        #[arg(long, conflicts_with = "all")]
        head: Option<String>,
        /// Classify these paths instead of a diff, ignoring the event: a file, or `-` for stdin, with one path a
        /// line from the top of the repository.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["all", "base", "head"])]
        paths: Option<PathBuf>,
        /// Every crate with Kani harnesses, without looking at a diff.
        #[arg(long)]
        all: bool,
        /// The event. Defaults to `$EVENT`. A pull request, the merge queue and any other event run none; a
        /// push classifies its diff; a `*_dispatch` runs every harness.
        #[arg(long)]
        event: Option<String>,
        #[arg(long, default_value = "ci-verdict.toml")]
        config: PathBuf,
    },
    /// Compare the plan with what the jobs did, and print a summary. On a pull request, a planned check that skipped is green
    /// if a job that its `satisfied_by` names succeeded and gave evidence for exactly the pull request's head commit.
    Result {
        /// The output of `plan`, in a file.
        #[arg(long)]
        plan: PathBuf,
        /// GitHub's `toJSON(needs)`, in a file.
        #[arg(long)]
        needs: PathBuf,
    },
    /// The one required check of a workflow, without a plan: red if a job it needs failed or was cancelled, or if a
    /// dispatch ran no job. Unlike `result`, a skipped job is fine here.
    #[command(after_help = "Exit codes: 0 every job it needs succeeded or was skipped; 1 red: a job failed or was \
cancelled, or a dispatch skipped every job; 2 can't tell: `needs` can't be read or parsed, is empty (the job needs \
nothing, on every event), or a job has no result, an empty one or one other than success, skipped, failure and \
cancelled, one line each naming the job and the result. Red wins over 2.")]
    Gate {
        /// GitHub's `toJSON(needs)`, in a file, or `-` for stdin. Defaults to `$NEEDS`, parsed as JSON.
        #[arg(long, value_name = "FILE")]
        needs: Option<PathBuf>,
        /// The event. Defaults to `$EVENT`.
        #[arg(long)]
        event: Option<String>,
        /// The workflow file name, e.g. `ci.yml`. Defaults to `$WORKFLOW`, else `ci.yml`.
        #[arg(long)]
        workflow: Option<String>,
        /// OWNER/REPO. Defaults to `$REPO`, else `$GITHUB_REPOSITORY`.
        #[arg(long)]
        repo: Option<String>,
        /// The commit the run is for. Defaults to `$SHA`, else `$GITHUB_SHA`.
        #[arg(long)]
        sha: Option<String>,
        /// The id of this run. Defaults to `$RUN_ID`, else `$GITHUB_RUN_ID`. One that isn't a number just skips the
        /// range a push reports.
        #[arg(long = "run", value_name = "ID")]
        run: Option<String>,
    },
    /// Whether a required check always reports, in every workflow in a directory.
    #[command(after_help = "Exit codes: 0 every required check is posted by a job and always reports; 1 one might not \
report, or, with --no-dispatch, a dispatched run posts one, one line each; 2 a directory or workflow can't be read, or a required check isn't posted by any job of these \
workflows by that name: a misspelled name, a check from outside them (a GitHub App), or, when a job's check name \
can't be read from its workflow (an expression other than a matrix value, a matrix that can't be expanded exactly, a \
reusable workflow), one that can't be told; or, with --no-dispatch, whether a dispatched run posts one; or whether a failure of a job that posts one, or of a job \
it needs, would show can't be told, as its continue-on-error: comes from its matrix and isn't true or false there. A line that starts with `not checked:` \
changes no exit code.")]
    Workflows {
        /// The directory of workflows.
        #[arg(long, default_value = ".github/workflows")]
        dir: PathBuf,
        /// A required check, by the name its job posts: the job's `name:` if set, else its id; for a
        /// matrix job, each of its jobs' names as GitHub gives them (`test (Linux)`, or the `name:`
        /// with its `${{ matrix.<key> }}` values put in). Can be given more than once. Defaults to `ci`.
        #[arg(long = "required", value_name = "NAME")]
        required: Vec<String>,
        /// Each one is a job deliberately left out of a required job's `needs:`, or needed there and
        /// meant to have its `continue-on-error:`, as `<workflow>:<job>`, with its reason in the
        /// workflow. Can be given more than once.
        #[arg(long = "outside", value_name = "WORKFLOW:JOB")]
        outside: Vec<String>,
        /// The repository has a merge queue, or is to get one: a required check must run on
        /// `merge_group` too. The workflows can't say whether there is a queue, so without this a
        /// workflow that doesn't run there is no problem, and a line says that it wasn't checked.
        #[arg(long = "merge-queue")]
        merge_queue: bool,
        /// No run that a `workflow_dispatch` or `repository_dispatch` starts may post a required check: it can be asked for
        /// some jobs only, and be green without the others.
        #[arg(long = "no-dispatch")]
        no_dispatch: bool,
        /// The config whose `satisfied_by` names jobs that must not have a `continue-on-error:`. Defaults to
        /// `ci-verdict.toml`, and only that one may be missing: it then names none.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Run an advisory check, and say whether it found some or couldn't run: `result=clean`, `result=advisories` or
    /// `result=broken`, on stdout and in the file `$GITHUB_OUTPUT` names.
    #[command(after_help = "Exit codes: 0 clean: the command exited 0; 1 advisories: it failed and its output says it found \
some, as cargo-deny, `bun audit` and `npm audit` do; 2 broken: it failed without saying so (a wrong flag, no network, a \
crash), can't be started, or its output can't be written.")]
    Audit {
        /// Append the command's output to this file too. Defaults to `$REPORT`; without either there is none.
        #[arg(long, value_name = "FILE")]
        report: Option<PathBuf>,
        /// The command and its arguments, e.g. `cargo deny --locked check advisories`. It is run as it is, without a shell.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
        command: Vec<OsString>,
    },
    /// Name the tests that failed and then passed on a retry, from nextest's `JUnit` report: a warning for each, and a list
    /// in the job summary.
    #[command(after_help = "Exit codes: 0 no test is flaky, or --fail wasn't given; 1 one is, with --fail; 2 the report is \
missing, cut short or has no test in it.")]
    Flaky {
        /// The report.
        #[arg(default_value = "target/nextest/ci/junit.xml")]
        junit: PathBuf,
        /// Exit 1 when a test is flaky. Also with `$FLAKY_FAIL` set to 1.
        #[arg(long)]
        fail: bool,
    },
    /// Run some of a workflow's jobs at one commit, by a `repository_dispatch` event: that takes only write access to the
    /// contents, where `gh workflow run` takes it to the actions.
    #[command(after_help = "Exit codes: 0 GitHub took the event, which says nothing about how the run ends; 2 it wasn't sent: \
no workflow takes it, it can't be asked for one of the jobs, a workflow can't be read, or `gh` failed.")]
    Dispatch {
        /// The event, one of the `types` of a workflow's `repository_dispatch`.
        #[arg(required_unless_present = "list")]
        event: Option<String>,
        /// The jobs, separated by commas, or `all`.
        #[arg(required_unless_present = "list")]
        jobs: Option<String>,
        /// The branch, tag or commit to run at. The short name of a commit of this clone is sent in full.
        #[arg(value_name = "REF", default_value = "main")]
        at: String,
        /// Print each event and the jobs it can be asked for instead, and send nothing.
        #[arg(long, conflicts_with_all = ["event", "jobs", "at", "repo"])]
        list: bool,
        /// OWNER/REPO. Defaults to `$GH_REPO`, else the repository of the remote `origin`.
        #[arg(long)]
        repo: Option<String>,
        /// The directory of workflows.
        #[arg(long, default_value = ".github/workflows")]
        dir: PathBuf,
    },
    /// For this tool's own release: make the commit that the tag of VERSION names, the release commit's child that changes only
    /// `binary.json`, and print its id, also as `sha=` in the file `$GITHUB_OUTPUT` names.
    #[command(after_help = "Reads and writes $GITHUB_REPOSITORY with `gh`. It makes no tag and moves no branch. When the tag is \
there already, its commit is used only if it is that one. Exit codes: 0 there is a commit; 2 there is none, or it can't tell.")]
    Pin {
        version: String,
        /// The full id of the commit that is released.
        release: String,
        /// The folder with the `.sha256` file of each archive.
        dist: PathBuf,
    },
    /// Whether a pull request is red because main was, at the commit its run tested.
    StaleBase {
        #[command(subcommand)]
        command: StaleBaseCmd,
    },
    /// How long pull requests wait for their required check: from when a run's first job was created to the end of that one, and each
    /// job's time in the queue and running.
    #[command(after_help = "Exit codes: 0 there is a report; 2 GitHub or a file can't be read, or no run has the job finished.")]
    WallTime {
        /// The successful runs of these pull requests' head commits, instead of the newest.
        #[arg(value_name = "PR", conflicts_with_all = ["runs", "since", "from"])]
        pulls: Vec<u64>,
        /// How many of the newest successful runs.
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=1000))]
        runs: u16,
        /// The runs created on or after this day, as YYYY-MM-DD, instead of a number of them.
        #[arg(long, value_name = "DAY", conflicts_with = "runs")]
        since: Option<String>,
        /// Read `runs.json` and `jobs-<run id>.json` in this directory, saved from GitHub's answers, instead of asking.
        #[arg(long, value_name = "DIR", conflicts_with_all = ["runs", "since", "repo", "workflow"])]
        from: Option<PathBuf>,
        /// OWNER/REPO. Defaults to `$GH_REPO`, else the repository of the remote `origin`.
        #[arg(long)]
        repo: Option<String>,
        /// The workflow file name.
        #[arg(long, default_value = "ci.yml")]
        workflow: String,
        /// The required job, which ends the wait, by the name of its check.
        #[arg(long, value_name = "NAME", default_value = "ci")]
        job: String,
        /// Print JSON, in seconds, instead of tables.
        #[arg(long)]
        json: bool,
    },
    /// From a red run on main, print the merges it covers and the command that reruns each failed test.
    Main {
        /// Gather the inputs of this run of main itself, with `gh` and a clone, instead of `--base` and `--log`.
        #[arg(long, value_name = "RUN_ID", conflicts_with_all = ["base", "head", "logged_at", "logs", "prs"])]
        fetch: Option<String>,
        /// The last commit that was green.
        #[arg(long, required_unless_present = "fetch")]
        base: Option<String>,
        #[arg(long)]
        head: Option<String>,
        /// The commit the logs are from, whose lines a compile error points to. Defaults to `--head` if that is not given.
        #[arg(long, value_name = "REV")]
        logged_at: Option<String>,
        #[arg(long)]
        workflow: Option<String>,
        /// The log of one failed job, as JOB=FILE. JOB is the workflow's `job` input. Logs with the same JOB are joined.
        #[arg(long = "log", value_name = "JOB=FILE", required_unless_present = "fetch")]
        logs: Vec<String>,
        /// What `gh pr list --state merged --json number,mergeCommit,statusCheckRollup` printed, in a file: says how each
        /// merge passed on its pull request.
        #[arg(long, value_name = "FILE")]
        prs: Option<PathBuf>,
        /// OWNER/REPO. With `--fetch`; defaults to `$GITHUB_REPOSITORY`.
        #[arg(long, requires = "fetch")]
        repo: Option<String>,
        /// The branch. With `--fetch`; defaults to `$BRANCH`.
        #[arg(long, requires = "fetch")]
        branch: Option<String>,
        /// The commit the run is for. With `--fetch`; defaults to `$GITHUB_SHA`.
        #[arg(long, requires = "fetch")]
        sha: Option<String>,
        /// Where the repository is, for the clone. With `--fetch`; defaults to `$GITHUB_SERVER_URL`, else
        /// `https://github.com`.
        #[arg(long = "github-url", requires = "fetch")]
        github_url: Option<String>,
    },
    /// Rerun a failed run's checks through its history, and name the merge that broke it.
    Explain {
        /// The id of the run to explain.
        run_id: String,
        /// OWNER/REPO. Defaults to `$GITHUB_REPOSITORY`.
        #[arg(long)]
        repo: Option<String>,
        /// The default branch the run must be of. Defaults to `$BRANCH`, else `main`.
        #[arg(long)]
        branch: Option<String>,
        /// Where the repository is, for the clone. Defaults to `$GITHUB_SERVER_URL`, else `https://github.com`.
        #[arg(long = "github-url")]
        github_url: Option<String>,
        /// The work tree to check commits out in, kept as it is left. By default one is added from the clone
        /// and removed with it.
        #[arg(long = "work-tree", value_name = "PATH")]
        work_tree: Option<PathBuf>,
        /// A command to run instead of the derived one, for every job that is rerun.
        #[arg(long = "check-cmd", value_name = "CMD")]
        check_cmd: Option<String>,
        /// The host this machine is, as `linux`, `macos` or `windows`. By default this machine's.
        #[arg(long)]
        host: Option<String>,
        /// The config whose `replay` table says which jobs may be rerun. A missing file means none may.
        #[arg(long, default_value = "ci-verdict.toml")]
        config: PathBuf,
    },
    /// Keep the one open "main is red" issue up to date: `report` posts what `explain` found, `close` closes it when
    /// nothing watched is red any more.
    ExplainIssue {
        #[command(subcommand)]
        command: ExplainIssueCmd,
    },
}

#[derive(Subcommand)]
enum StaleBaseCmd {
    /// In the required job of a pull request's run: note the commit of main the run tested, and say of each failed job, in the
    /// job summary, whether main was red the same way there or is now.
    #[command(after_help = "Exit codes: 0 it said so, whatever it found; 2 it can't tell what the run tested, or GitHub can't be read.")]
    Explain {
        /// The commit the run is for: GitHub's merge of the pull request. Defaults to `$SHA`, else `$GITHUB_SHA`.
        #[arg(long)]
        sha: Option<String>,
        /// The commit of main the run tested, where `--sha` is no merge. Defaults to `$BASE_SHA`.
        #[arg(long)]
        base: Option<String>,
        /// The id of this run. Defaults to `$RUN_ID`, else `$GITHUB_RUN_ID`.
        #[arg(long, value_name = "ID")]
        run: Option<String>,
        #[command(flatten)]
        shared: StaleBaseShared,
    },
    /// After main went green again: update the branch of each open pull request whose last run tested a commit main was red at
    /// and failed the same way. Where the branch can't be updated (a fork, a conflict), comment.
    #[command(after_help = "Writes with the token in `$WRITE_TOKEN`, else with the one `gh` has. A push made with a workflow's \
own GITHUB_TOKEN starts no CI, so give an App's token, or --comment-only. Exit codes: 0 every pull request was judged, and \
updated or told where that helps; 2 one couldn't be, or GitHub can't be read.")]
    Refresh {
        /// The id of main's green run. Defaults to `$RUN_ID`, else main's newest finished run.
        #[arg(long, value_name = "ID")]
        run: Option<String>,
        /// Only print what it would do. Also with `$DRY_RUN` set to 1.
        #[arg(long)]
        dry_run: bool,
        /// Comment, and update no branch. Also with `$COMMENT_ONLY` set to 1.
        #[arg(long)]
        comment_only: bool,
        #[command(flatten)]
        shared: StaleBaseShared,
    },
    /// In the job that ran nextest: print an `::error` line for each of the first ten failed tests of its `JUnit` report, for
    /// `explain` and `refresh` to compare.
    #[command(after_help = "Exit codes: 0 the report was read, whether or not a test failed; 2 it is missing, cut short or has no \
test in it.")]
    FailedTests {
        /// The report.
        #[arg(default_value = "target/nextest/ci/junit.xml")]
        junit: PathBuf,
    },
}

/// The flags `stale-base explain` and `refresh` share.
#[derive(Args)]
struct StaleBaseShared {
    /// OWNER/REPO. Defaults to `$REPO`, else `$GITHUB_REPOSITORY`.
    #[arg(long)]
    repo: Option<String>,
    /// The workflow file name. Defaults to `$WORKFLOW`, else `ci.yml`.
    #[arg(long)]
    workflow: Option<String>,
    /// The branch the pull requests are for. Defaults to `$BRANCH`, else `main`.
    #[arg(long)]
    branch: Option<String>,
    /// The job that only reports the others, by the name of its check: the one `explain` runs in.
    #[arg(long, value_name = "NAME", default_value = "ci")]
    job: String,
}

#[derive(Subcommand)]
enum ExplainIssueCmd {
    /// Post the report of run `RUN_ID`, unless its workflow is not red any more, a newer run finished, or it was refused.
    Report {
        /// The id of the run the report is of.
        run_id: String,
        /// The report file, as `explain` prints it.
        #[arg(long, value_name = "FILE")]
        report: PathBuf,
        /// How the explain-red job ended: `success`, or what it ended with.
        #[arg(long, value_name = "RESULT")]
        result: String,
        /// The URL of the explain-red run, said when `--result` is not `success`.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        #[command(flatten)]
        shared: ExplainIssueShared,
    },
    /// Close the issue when nothing watched is red on the branch any more, or say what still is.
    Close {
        /// The id of the run that passed: its workflow and URL are said in the comment.
        run_id: String,
        #[command(flatten)]
        shared: ExplainIssueShared,
    },
}

/// The flags `explain-issue report` and `close` share.
#[derive(Args)]
struct ExplainIssueShared {
    /// OWNER/REPO. Defaults to `$GITHUB_REPOSITORY`.
    #[arg(long)]
    repo: Option<String>,
    /// The branch watched. Defaults to `$BRANCH`, else `main`.
    #[arg(long)]
    branch: Option<String>,
    /// A workflow to watch for red on the branch, by the name it posts. Can be given more than once.
    #[arg(long = "watch", value_name = "NAME", required = true)]
    watch: Vec<String>,
    /// The label of the one open issue.
    #[arg(long, default_value = "main-red-explained")]
    label: String,
    /// The title of the issue when it is opened.
    #[arg(long, default_value = "Main is red: what broke it")]
    title: String,
    /// The user whose comments count as the verdict already said.
    #[arg(long, default_value = "github-actions[bot]")]
    bot: String,
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ci-verdict: {e:#}");
            ExitCode::from(2)
        }
    }
}

#[expect(clippy::too_many_lines, reason = "one arm per subcommand, each handing its flags to a function below")]
fn run(command: Cmd) -> anyhow::Result<ExitCode> {
    match command {
        Cmd::Plan { base, head, paths, each, all, config, check } => {
            let path = config;
            let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            let settings = Settings::parse(&text).with_context(|| format!("{}", path.display()))?;
            let mut crates = Crates { config: &path, head: head.as_deref(), read: None };
            // Without a change to judge, no crate needs to be found, and they are anywhere.
            let find = |check: &str, named: &[String]| if all { Ok(vec![PathBuf::new()]) } else { crates.find(check, named) };
            let workflow_readers = settings.workflow_readers.clone();
            let evidence = settings.check.values().any(|check| !check.satisfied_by.is_empty());
            let kani_check = settings.check.iter().find(|(_, check)| check.kani).map(|(name, _)| name.clone());
            let config = Config::with_crates(settings, find).with_context(|| format!("{}", path.display()))?;
            if !check.is_empty() {
                // A name becomes an output's name, and a quoted TOML key can hold a newline or `=`.
                if let Some(name) = config.names().find(|n| !output_name(n)) {
                    anyhow::bail!("check `{}` can't be an output name: use only letters, digits, `_` and `-`", escaped(name));
                }
            }
            let plan = if all {
                config.all("--all was given")
            } else {
                // A `kani` check is judged against the harnesses at --head; without one nothing is scanned.
                let harness = if config.has_kani() { Some(harness_crates_at(head.as_deref())?) } else { None };
                let own = in_work_tree(&path)?;
                // A submodule or a linked directory changes under its own name, not the config's.
                let is_own = |p: &String| own.iter().any(|own| own.starts_with(p));
                let (change, changed, behind, unsure) = match compare(paths.as_deref(), base.as_deref(), head.as_deref(), &is_own)? {
                    Compared::Everything(why) => return finish(&config.all(&why), &check),
                    Compared::Files { change, changed, behind, unsure } => (change, changed, behind, unsure),
                };
                // One budget for the whole command: neither the paths nor the config can make each path cost it again.
                let mut steps = config.steps(&changed);
                if config.strict() {
                    // A change to the config can take the rule of a file that didn't change.
                    if changed.iter().any(is_own) {
                        let files = change.files()?;
                        steps.more(&files);
                        all_covered(&uncovered(&mut steps, files, &is_own)?)?;
                    } else if !uncovered(&mut steps, changed.clone(), &is_own)?.is_empty() {
                        // A file that is gone needs no rule, so it only runs everything.
                        let there = change.still_there()?;
                        steps.more(&there);
                        all_covered(&uncovered(&mut steps, there, &is_own)?)?;
                    }
                }
                // A workflow change is an input only of the jobs whose blocks it touches, when this job is
                // one of that workflow's jobs and doesn't read workflow files itself. The strict checks
                // above ran on the unscoped list, so scoping can't hide a file without a rule. A branch
                // behind `--base` isn't scoped: which blocks a job needs may have changed on `--base`. Nor is one whose
                // merge base with a commit that was pushed over can't be told.
                let (scoped, scoped_out, scoped_job) = match &change {
                    Change::Commits(bases, head) if behind.is_none() && !unsure => {
                        scope_workflow(&changed, &bases[0], head, &workflow_readers)
                    }
                    Change::Commits(..) | Change::Listed(_) => (changed.clone(), Vec::new(), String::new()),
                };
                let only_scoped_out = |paths: &[String]| {
                    format!("only {} changed, outside job {}'s block and the blocks it needs: not its input", paths.join(", "), scoped_job)
                };
                // Two commits are judged by the files of the newer one, a list by the work tree.
                let read: Reader<'_> = match &change {
                    Change::Commits(bases, head) => Box::new(commit_reader(bases, head)),
                    Change::Listed(_) => Box::new(file_reader(work_tree().ok().flatten())),
                };
                let mut plan = |changed: &[String]| match everything(changed, unsure, &is_own) {
                    Some(why) => config.all(&why),
                    None => match &harness {
                        Some(found) => {
                            let mut plan = steps.plan_with_contents_and_kani(changed, &read, &found.names);
                            if let Some(check) = kani_check.as_ref().and_then(|name| plan.checks.get_mut(name)) {
                                run_linked(check, &found.linked);
                                if check.run && !found.absent.is_empty() {
                                    check.why = format!("{} ({})", check.why, not_checked_out(&found.absent));
                                }
                            }
                            plan
                        }
                        None => steps.plan_with_contents(changed, &read),
                    },
                };
                if each {
                    ensure!(!changed.is_empty(), "--each: no changed files");
                    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
                    for path in &changed {
                        let plan = match scoped_out.iter().find(|p| *p == path) {
                            Some(p) => config.only_always(&only_scoped_out(std::slice::from_ref(p))),
                            None => plan(std::slice::from_ref(path)),
                        };
                        serde_json::to_writer(&mut out, &PlanFor { path, plan })?;
                        writeln!(out)?;
                    }
                    out.flush()?;
                    return Ok(ExitCode::SUCCESS);
                }
                let mut plan = if scoped.is_empty() && !scoped_out.is_empty() {
                    config.only_always(&only_scoped_out(&scoped_out))
                } else {
                    plan(&scoped)
                };
                // A pull request must not say itself what stands in for a check, so in doubt nothing does.
                if let (Change::Commits(_, head), Some(base), Some(pr)) = (&change, &base, evidence::PullRequest::of_this_run())
                    && evidence
                    && !unsure
                    && !changed.iter().any(is_own)
                    && pr.left_config(&own, &text, base, head)
                {
                    config.accept_evidence(&mut plan);
                }
                plan
            };
            finish(&plan, &check)
        }
        Cmd::Kani { base, head, paths, all, event, config } => kani_cmd(base, head, paths, all, event, config),
        Cmd::Result { plan, needs } => {
            let plan: Plan = read_json(&plan)?;
            let text = std::fs::read_to_string(&needs).with_context(|| format!("read {}", needs.display()))?;
            let jobs = serde_json::from_str(&text).with_context(|| format!("{}", needs.display()))?;
            let given = evidence::given(&plan, &text).with_context(|| format!("{}", needs.display()))?;
            let head = evidence::PullRequest::of_this_run().map(|pr| pr.head);
            let verdict = ci_verdict::judge_with_evidence(&plan, &jobs, head.as_deref(), &given);
            print!("{}", verdict.summary);
            Ok(if verdict.green { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        Cmd::Gate { needs, event, workflow, repo, sha, run } => gate_cmd(needs, event, workflow, repo, sha, run),
        Cmd::Workflows { dir, required, outside, merge_queue, no_dispatch, config } => {
            workflows(&dir, required, &outside, merge_queue, no_dispatch, &evidence::vouching(config.as_deref())?)
        }
        Cmd::Audit { report, command } => audit_cmd(report, &command),
        Cmd::Flaky { junit, fail } => flaky_cmd(&junit, fail),
        Cmd::Dispatch { event, jobs, at, list, repo, dir } => {
            let request = event.zip(jobs).filter(|_| !list);
            dispatch_cmd(request.as_ref().map(|(event, jobs)| (event.as_str(), jobs.as_str())), at, repo, &dir)
        }
        Cmd::Pin { version, release, dist } => Ok(pin_cmd(&version, &release, &dist)),
        Cmd::StaleBase { command } => stale_base_cmd(command),
        Cmd::WallTime { pulls, runs, since, from, repo, workflow, job, json } => {
            let found = match from {
                Some(dir) => saved_runs(&dir)?,
                None => live_runs(&repo_or_origin(repo)?, &workflow, &pulls, usize::from(runs), since.as_deref())?,
            };
            wall_time_cmd(&found, &job, json)
        }
        Cmd::Main { fetch, base, head, logged_at, workflow, logs, prs, repo, branch, sha, github_url } => {
            if let Some(run) = fetch {
                return fetch_main(&run, repo, branch, sha, workflow, github_url);
            }
            let logs = logs.iter().map(|arg| read_log(arg)).collect::<anyhow::Result<Vec<_>>>()?;
            let prs_data: Option<Vec<prs::Pr>> = match &prs {
                Some(file) => Some(read_json(file).with_context(|| format!("{}", file.display()))?),
                None => None,
            };
            let report = main_report(
                Path::new("."),
                workflow.as_deref().unwrap_or("ci.yml"),
                base.as_deref().unwrap_or_default(),
                head.as_deref().unwrap_or("HEAD"),
                // Lines are of the red commit, which `--head` is only until the range is narrowed.
                logged_at.as_deref().or_else(|| head.is_none().then_some("HEAD")),
                &logs,
                prs_data.as_deref(),
            )?;
            print!("{report}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Explain { run_id, repo, branch, github_url, work_tree, check_cmd, host, config } => {
            explain_cmd(ExplainFlags { run_id, repo, branch, github_url, work_tree, check_cmd, host, config })
        }
        Cmd::ExplainIssue { command } => explain_issue_cmd(command),
    }
}

/// Each workflow in `dir`, by name: its name, path and text. None at all is an error.
fn workflow_files(dir: &Path) -> anyhow::Result<Vec<(String, PathBuf, String)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let path = entry.path();
        if matches!(path.extension().and_then(|ext| ext.to_str()), Some("yml" | "yaml")) {
            let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            files.push((entry.file_name().to_string_lossy().into_owned(), path, text));
        }
    }
    files.sort();
    ensure!(!files.is_empty(), "{}: no workflows (.yml or .yaml) in it", dir.display());
    Ok(files)
}

/// `workflows`: one line per problem on stderr and exit 1, nothing and exit 0. A directory or
/// workflow that can't be read or parsed is an error (exit 2), never a pass, and so is a required
/// check that no job of them posts by its name: one line each, saying whether a job whose check
/// name isn't written in the workflow could be the one. So is one whose job may or may not fail the
/// run. Lines that start with `not checked:` come last and change no exit code: one for each step of a
/// job with a required check that may fail without failing it and, without `merge_queue`, one that names
/// the workflows that would never report in a queue. With `no_dispatch`, a required check that a dispatched run posts
/// is a problem too.
fn workflows(
    dir: &Path,
    required: Vec<String>,
    outside: &[String],
    merge_queue: bool,
    no_dispatch: bool,
    vouching: &BTreeSet<String>,
) -> anyhow::Result<ExitCode> {
    ensure!(required.iter().all(|name| !name.is_empty()), "--required: a name is empty");
    let by_default = required.is_empty();
    let required = if by_default { vec!["ci".to_owned()] } else { required };
    let mut by_file: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for entry in outside {
        let (file, job) = entry
            .split_once(':')
            .filter(|(file, job)| !file.is_empty() && !job.is_empty())
            .with_context(|| format!("--outside {entry}: expected WORKFLOW:JOB"))?;
        by_file.entry(file.to_owned()).or_default().push(job.to_owned());
    }
    let files = workflow_files(dir)?;
    // A job of another workflow can post the same check.
    let mut posters = workflows::Posters::default();
    for (file, path, text) in &files {
        workflows::add_posters(file, text, &required, &mut posters).with_context(|| format!("{}", path.display()))?;
    }
    let (mut red, mut unsure, mut seen) = (false, false, BTreeSet::new());
    let mut no_merge_group: Vec<&str> = Vec::new();
    let mut lenient_steps: Vec<String> = Vec::new();
    let (mut posted, mut unknown, mut doubts) = (BTreeSet::new(), Vec::new(), Vec::new());
    for (file, path, text) in &files {
        seen.insert(file.clone());
        let jobs = by_file.get(file).map_or(&[][..], Vec::as_slice);
        let mut judged =
            workflows::problems(file, text, &required, jobs, merge_queue, &posters).with_context(|| format!("{}", path.display()))?;
        judged.problems.extend(workflows::vouching_problems(file, text, vouching)?);
        if no_dispatch {
            let dispatched = workflows::dispatched(file, text, &required).with_context(|| format!("{}", path.display()))?;
            judged.problems.extend(dispatched.problems);
            judged.unsure.extend(dispatched.unsure);
        }
        for problem in judged.problems.iter().chain(&judged.unsure) {
            eprintln!("ci-verdict workflows: {}", escaped(problem));
        }
        red |= !judged.problems.is_empty();
        unsure |= !judged.unsure.is_empty();
        if judged.no_merge_group {
            no_merge_group.push(file);
        }
        lenient_steps.extend(judged.lenient_steps);
        posted.extend(judged.posted);
        unknown.extend(judged.unknown);
        doubts.extend(judged.doubts);
    }
    for (file, jobs) in &by_file {
        if seen.contains(file) {
            continue;
        }
        let mut named = BTreeSet::new();
        for job in jobs {
            if named.insert(job.as_str()) {
                eprintln!("ci-verdict workflows: {}", escaped(&workflows::outside_problem(file, job)));
                red = true;
            }
        }
    }
    // Where no job surely posts the check, the line below says so for all of them.
    for (_, line) in doubts.iter().filter(|(check, _)| posted.contains(check)) {
        eprintln!("ci-verdict workflows: {}", escaped(line));
        unsure = true;
    }
    let mut missing = false;
    for name in required.iter().collect::<BTreeSet<_>>() {
        if posted.contains(name) {
            continue;
        }
        missing = true;
        let default = if by_default { " (the default: name yours with --required)" } else { "" };
        let line = if unknown.is_empty() {
            format!(
                "{}: no job of these workflows posts the required check {name}{default}, so nothing was judged for it: check the name; a check posted from outside them, as by a GitHub App, can't be judged here",
                dir.display()
            )
        } else {
            format!(
                "{}: can't tell whether a job of these workflows posts the required check {name}{default}: none surely does, but the workflows don't settle which checks these jobs post: {}",
                dir.display(),
                unknown.join(", ")
            )
        };
        eprintln!("ci-verdict workflows: {}", escaped(&line));
    }
    for line in &lenient_steps {
        eprintln!("ci-verdict workflows: {}", escaped(line));
    }
    if !no_merge_group.is_empty() {
        let line = format!(
            "not checked: merge_group, which these workflows with a required check don't run on: {}. In a merge queue the check would never come: if this repository has one, give --merge-queue",
            no_merge_group.join(", ")
        );
        eprintln!("ci-verdict workflows: {}", escaped(&line));
    }
    Ok(if missing || unsure {
        ExitCode::from(2)
    } else if red {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// A flag's value, or the first environment variable that is set and not empty.
fn gate_value(flag: Option<String>, envs: &[&str]) -> Option<String> {
    flag.filter(|value| !value.is_empty())
        .or_else(|| envs.iter().find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty())))
}

/// `gate`: the verdict of `gate::verdict`, its head and, on a push, the range it covers, to `$GITHUB_STEP_SUMMARY`
/// when that names a file and to stdout otherwise. The range is best-effort: without a repo, a sha and a run id that
/// parses, or when `gh` can't read what it asks for, there is none, and the verdict stands. What `needs` can't be
/// read or parsed is an error (exit 2), and so is a verdict that can't tell, with one line each on stderr.
fn gate_cmd(
    needs: Option<PathBuf>,
    event: Option<String>,
    workflow: Option<String>,
    repo: Option<String>,
    sha: Option<String>,
    run: Option<String>,
) -> anyhow::Result<ExitCode> {
    let (text, asked) = match &needs {
        Some(path) if path == Path::new("-") => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).context("read stdin")?;
            (text, "--needs -".to_owned())
        }
        Some(path) => (std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?, format!("{}", path.display())),
        None => (
            gate_value(None, &["NEEDS"]).context("missing --needs ($NEEDS): give a file or set the environment variable")?,
            "--needs ($NEEDS)".to_owned(),
        ),
    };
    let needs: gate::Needs = serde_json::from_str(&text).with_context(|| format!("{asked} isn't GitHub's toJSON(needs)"))?;
    let event = gate_value(event, &["EVENT"]).unwrap_or_default();
    let workflow = gate_value(workflow, &["WORKFLOW"]).unwrap_or_else(|| "ci.yml".to_owned());
    let repo = gate_value(repo, &["REPO", "GITHUB_REPOSITORY"]);
    let sha = gate_value(sha, &["SHA", "GITHUB_SHA"]).unwrap_or_default();
    let run_id = gate_value(run, &["RUN_ID", "GITHUB_RUN_ID"]).and_then(|text| text.trim().parse::<u64>().ok());

    let verdict = gate::verdict(&needs, &event, &workflow, &sha);
    if verdict.nothing_ran {
        println!("::error title=nothing ran::no job matched the requested names");
    }
    let dest = std::env::var_os("GITHUB_STEP_SUMMARY").filter(|value| !value.is_empty()).map(PathBuf::from);
    append_summary(&verdict.summary, dest.as_deref())?;
    if let Some((range, error)) = gate_range(&verdict, &event, &workflow, repo.as_deref(), &sha, run_id) {
        append_summary(&range, dest.as_deref())?;
        if let Some(error) = error {
            println!("{error}");
        }
    }
    for line in &verdict.unknown {
        eprintln!("ci-verdict gate: {}", escaped(line));
    }
    Ok(match verdict.state {
        gate::State::Green => ExitCode::SUCCESS,
        gate::State::Red => ExitCode::from(1),
        gate::State::CantTell => ExitCode::from(2),
    })
}

/// Appends `text` to the summary file `dest` names, or prints it when there is none: the script's destination rule.
fn append_summary(text: &str, dest: Option<&Path>) -> anyhow::Result<()> {
    if let Some(path) = dest {
        let mut out =
            std::fs::OpenOptions::new().append(true).create(true).open(path).with_context(|| format!("append to {}", path.display()))?;
        out.write_all(text.as_bytes()).with_context(|| format!("append to {}", path.display()))
    } else {
        print!("{text}");
        Ok(())
    }
}

/// The range a push covers, and the error line for it when this run is red: the previous completed run of this
/// workflow on `main`, and the commits since it. `None` — silently, as the script's `|| true` — when any of the
/// repo, the sha and the run id is missing, when there is no such run, or when it is this run's own commit.
fn gate_range(
    verdict: &gate::Verdict,
    event: &str,
    workflow: &str,
    repo: Option<&str>,
    sha: &str,
    run_id: Option<u64>,
) -> Option<(String, Option<String>)> {
    if event != "push" {
        return None;
    }
    let (repo, run_id) = (repo.filter(|repo| !repo.is_empty())?, run_id?);
    if sha.is_empty() {
        return None;
    }
    let (prev_sha, prev_conclusion) = fetch::previous_completed_run(repo, workflow, run_id)?;
    if prev_sha.is_empty() || prev_sha == sha {
        return None;
    }
    let commits = fetch::compare_commits(repo, &prev_sha, sha);
    let prev_state = if prev_conclusion == "success" { "green" } else { "red" };
    let mut range = format!("\nCovers {} merge(s) since {} ({prev_state}):\n\n", commits.len(), escaped(&gate::short(&prev_sha)));
    if commits.is_empty() {
        range.push('\n');
    } else {
        for (commit, subject) in &commits {
            range += &format!("- `{}` {}\n", escaped(&gate::short(commit)), escaped(subject));
        }
    }
    let red = verdict.state == gate::State::Red;
    if red && prev_state == "green" {
        range += "\nMain turned red in this range. Bisect one job at one commit:\n\n```bash\n";
        for job in &verdict.failed {
            range += &format!("gh workflow run {} -f job={} -f ref=<full sha>\n", escaped(workflow), escaped(job));
        }
        range += "```\n";
    }
    let error = red.then(|| {
        let stem = workflow.strip_suffix(".yml").unwrap_or(workflow);
        format!(
            "::error title=main is red::{} red at {}; {} merge(s) since {} ({prev_state}). Failed: {}",
            escaped(stem),
            escaped(&gate::short(sha)),
            commits.len(),
            escaped(&gate::short(&prev_sha)),
            verdict.failed.iter().map(|job| escaped(job)).collect::<Vec<_>>().join(" ")
        )
    });
    Some((range, error))
}

/// The report for `logs` over the merges after `base` up to `head` in `dir`, as Markdown.
fn main_report(
    dir: &Path,
    workflow: &str,
    base: &str,
    head: &str,
    logged_at: Option<&str>,
    logs: &[red::Log],
    prs: Option<&[prs::Pr]>,
) -> anyhow::Result<String> {
    let (base, head) = (commit(dir, base)?, commit(dir, head)?);
    ensure!(is_ancestor(dir, &base, &head)?, "{base} is not an ancestor of {head}");
    let mut merges = merges(dir, &base, &head)?;
    let failed = logs.iter().flat_map(|log| red::failed_functions(&log.text)).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
    // Only a help: the report stands without it.
    let changes = changed_functions(dir, &base, &head, &failed).unwrap_or_else(|e| {
        eprintln!("ci-verdict: can't tell which merge added a failed test: {e:#}");
        red::Changes::new()
    });
    for merge in &mut merges {
        let names = red::added(&changes, &failed, &merge.sha);
        if !names.is_empty() {
            let what = if names.len() == 1 { "the name of a failed test" } else { "the names of failed tests" };
            merge.notes.push(format!("adds {}, {what}", red::functions(&names)));
        }
    }
    let logged_at = logged_at.map(|rev| commit(dir, rev)).transpose()?;
    let compile = compile_errors(dir, &base, &head, logged_at, &merges, logs);
    for merge in &mut merges {
        for errors in &compile.logs {
            for note in compile::notes(&errors.blames, &merge.sha) {
                if !merge.notes.contains(&note) {
                    merge.notes.push(note);
                }
            }
        }
    }
    if let Some(prs) = prs {
        how_they_passed(dir, prs, &mut merges, &head, logs, &changes, &compile)?;
    }
    red::report(workflow, &base, &merges, logs, &compile)
}

/// A flag's value, or the environment variable's when the flag has none. Empty counts as missing.
fn flag_or_env(flag: Option<String>, env: &str) -> Option<String> {
    flag.filter(|value| !value.is_empty()).or_else(|| std::env::var(env).ok().filter(|value| !value.is_empty()))
}

/// `main --fetch RUN_ID`: gather what the report needs from GitHub and a clone, and print it.
fn fetch_main(
    run_id: &str,
    repo: Option<String>,
    branch: Option<String>,
    sha: Option<String>,
    workflow: Option<String>,
    github_url: Option<String>,
) -> anyhow::Result<ExitCode> {
    let run: u64 = run_id.parse().with_context(|| format!("--fetch {}: not a run id", escaped(run_id)))?;
    ensure!(run > 0, "--fetch {}: not a run id", escaped(run_id));
    let repo = flag_or_env(repo, "GITHUB_REPOSITORY");
    let branch = flag_or_env(branch, "BRANCH");
    let sha = flag_or_env(sha, "GITHUB_SHA");
    let mut missing: Vec<&str> = Vec::new();
    if repo.is_none() {
        missing.push("--repo ($GITHUB_REPOSITORY)");
    }
    if branch.is_none() {
        missing.push("--branch ($BRANCH)");
    }
    if sha.is_none() {
        missing.push("--sha ($GITHUB_SHA)");
    }
    ensure!(missing.is_empty(), "--fetch: missing {}: give the flag or set the environment variable", missing.join(", "));
    let (repo, branch, sha) = (repo.unwrap_or_default(), branch.unwrap_or_default(), sha.unwrap_or_default());
    if let Some(git_ref) = std::env::var("GITHUB_REF").ok().filter(|value| !value.is_empty())
        && git_ref != format!("refs/heads/{branch}")
    {
        println!("::warning title=red-main::this is {} and not {}, so there is no report", escaped(&git_ref), escaped(&branch));
        return Ok(ExitCode::SUCCESS);
    }
    let workflow = workflow
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("GITHUB_WORKFLOW_REF").ok().filter(|value| !value.is_empty()).map(|value| {
                let file = value.split('@').next().unwrap_or_default();
                file.rsplit('/').next().unwrap_or_default().to_owned()
            })
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            // Outside Actions no GITHUB_WORKFLOW_REF names the running workflow; the run knows its own.
            fetch::run(&repo, run).ok().and_then(|raw| raw.path.rsplit('/').next().map(str::to_owned)).filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "ci.yml".to_owned());
    let github_url = flag_or_env(github_url, "GITHUB_SERVER_URL").unwrap_or_else(|| "https://github.com".to_owned());

    let mut logs: Vec<red::Log> = Vec::new();
    for job in fetch::failed_jobs(&repo, run)? {
        match fetch::log(&repo, job.id)? {
            Some(text) => logs.push(red::Log { job: job.name.clone(), file: format!("job {}", job.id), text }),
            None => println!("::warning::no log of {}", escaped(&job.name)),
        }
    }
    if logs.is_empty() {
        println!("::warning::no failed job has a log");
        return Ok(ExitCode::SUCCESS);
    }

    let clone = fetch::Clone::new(&repo, &github_url)?;
    let dir = clone.repo();
    let mut base: Option<String> = None;
    for green in fetch::green_pushes(&repo, &workflow, &branch)? {
        // One that isn't in the clone, or isn't before this run, can't be the one to compare with.
        if green != sha && matches!(is_ancestor(&dir, &green, &sha), Ok(true)) {
            base = Some(green);
            break;
        }
    }
    let Some(base) = base else {
        println!("::warning::no green push to {} to compare with", escaped(&branch));
        return Ok(ExitCode::SUCCESS);
    };

    // Only a help: without the pull requests the report stands, as the script runs it then too.
    let prs_data: Option<Vec<prs::Pr>> = match fetch::merged_prs(&repo, &branch) {
        Ok(prs) => Some(prs),
        Err(e) => {
            eprintln!("ci-verdict: can't read the merged pull requests, so the report won't say how the merges passed: {e:#}");
            None
        }
    };
    let report = match &prs_data {
        Some(prs) => match main_report(&dir, &workflow, &base, &sha, Some(&sha), &logs, Some(prs)) {
            Ok(report) => report,
            Err(e) => {
                eprintln!("ci-verdict: can't use the merged pull requests ({e:#}), so the report is made without them");
                main_report(&dir, &workflow, &base, &sha, Some(&sha), &logs, None)?
            }
        },
        None => main_report(&dir, &workflow, &base, &sha, Some(&sha), &logs, None)?,
    };

    if let Some(file) = std::env::var_os("GITHUB_STEP_SUMMARY").filter(|value| !value.is_empty()) {
        let path = Path::new(&file);
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .and_then(|mut out| out.write_all(report.as_bytes()))
            .with_context(|| format!("append the report to {}", path.display()))?;
    }
    print!("{report}");
    Ok(ExitCode::SUCCESS)
}

/// What `explain` is asked for, after the flags have been judged.
struct ExplainArgs {
    repo: String,
    branch: String,
    github_url: String,
    host: String,
    work_tree: Option<PathBuf>,
    check_cmd: Option<String>,
    replay: Vec<ReplaySettings>,
}

/// The flags of `explain`, before they are judged.
struct ExplainFlags {
    run_id: String,
    repo: Option<String>,
    branch: Option<String>,
    github_url: Option<String>,
    work_tree: Option<PathBuf>,
    check_cmd: Option<String>,
    host: Option<String>,
    config: PathBuf,
}

/// `explain RUN_ID`: judge the flags first (exit 2 on stderr when they cannot be judged), then
/// gather a report. A finished report exits 0 whatever its verdict; one that stops early prints
/// what it has, ending in the failure line, and exits 2.
fn explain_cmd(flags: ExplainFlags) -> anyhow::Result<ExitCode> {
    let ExplainFlags { run_id, repo, branch, github_url, work_tree, check_cmd, host, config } = flags;
    let run: u64 = run_id.parse().with_context(|| format!("explain {}: not a run id", escaped(&run_id)))?;
    ensure!(run > 0, "explain {}: not a run id", escaped(&run_id));
    let Some(repo) = flag_or_env(repo, "GITHUB_REPOSITORY") else {
        anyhow::bail!("explain: missing --repo ($GITHUB_REPOSITORY): give the flag or set the environment variable");
    };
    let branch = flag_or_env(branch, "BRANCH").unwrap_or_else(|| "main".to_owned());
    let github_url = flag_or_env(github_url, "GITHUB_SERVER_URL").unwrap_or_else(|| "https://github.com".to_owned());
    let host = host.filter(|value| !value.is_empty()).map_or_else(
        || match std::env::consts::OS {
            "macos" => "macos".to_owned(),
            "windows" => "windows".to_owned(),
            _ => "linux".to_owned(),
        },
        |value| value.to_lowercase(),
    );
    let replay = match std::fs::read_to_string(&config) {
        Ok(text) => {
            let settings = Settings::parse(&text).with_context(|| format!("{}", config.display()))?;
            settings.validate().with_context(|| format!("{}", config.display()))?;
            settings.replay
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", config.display())),
    };
    let args = ExplainArgs { repo, branch, github_url, host, work_tree, check_cmd: check_cmd.filter(|cmd| !cmd.is_empty()), replay };
    let mut report = String::new();
    match explain_inner(&mut report, &args, run) {
        Ok((workflow, verdict)) => {
            print!("{report}\n<!-- explain-red verdict: {} {} -->\n", escaped(&workflow), escaped(&verdict));
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            let reason = format!("{e:#}");
            eprintln!("ci-verdict explain: failed: {}", escaped(&reason));
            print!("{report}\n**explain-red failed**: {}\n", escaped(&reason));
            Ok(ExitCode::from(2))
        }
    }
}

/// What `explain-issue` is asked for, after the flags have been judged.
struct ExplainIssueArgs {
    repo: String,
    branch: String,
    watch: Vec<String>,
    label: String,
    title: String,
    bot: String,
}

/// Judge the flags of `explain-issue` (exit 2 on stderr when they cannot be judged).
fn explain_issue_args(shared: ExplainIssueShared, run_id: &str) -> anyhow::Result<(u64, ExplainIssueArgs)> {
    let run: u64 = run_id.parse().with_context(|| format!("explain-issue {}: not a run id", escaped(run_id)))?;
    ensure!(run > 0, "explain-issue {}: not a run id", escaped(run_id));
    let Some(repo) = flag_or_env(shared.repo, "GITHUB_REPOSITORY") else {
        anyhow::bail!("explain-issue: missing --repo ($GITHUB_REPOSITORY): give the flag or set the environment variable");
    };
    ensure!(
        !shared.watch.is_empty() && shared.watch.iter().all(|name| !name.is_empty()),
        "explain-issue: missing --watch NAME: give at least one workflow to watch"
    );
    let ExplainIssueShared { branch, watch, label, title, bot, .. } = shared;
    let branch = flag_or_env(branch, "BRANCH").unwrap_or_else(|| "main".to_owned());
    Ok((run, ExplainIssueArgs { repo, branch, watch, label, title, bot }))
}

fn explain_issue_cmd(command: ExplainIssueCmd) -> anyhow::Result<ExitCode> {
    match command {
        ExplainIssueCmd::Report { run_id, report, result, url, shared } => {
            let (run, args) = explain_issue_args(shared, &run_id)?;
            explain_issue_report(run, &args, &report, &result, url.as_deref())
        }
        ExplainIssueCmd::Close { run_id, shared } => {
            let (run, args) = explain_issue_args(shared, &run_id)?;
            explain_issue_close(run, &args)
        }
    }
}

/// The finished push and scheduled runs of a workflow on the branch, one list per event.
fn finished_runs(repo: &str, workflow: u64, branch: &str) -> anyhow::Result<Vec<Vec<explain::LatestRun>>> {
    ["push", "schedule"]
        .iter()
        .map(|event| {
            let runs = fetch::workflow_runs(repo, workflow, branch, event)?;
            Ok(runs
                .into_iter()
                .map(|run| explain::LatestRun { created_at: run.created_at, conclusion: run.conclusion, id: run.id })
                .collect())
        })
        .collect()
}

/// The watched workflows red on the branch now, sorted, as the script's `red_now`. A watched
/// name with no workflow, or no picked run, is not red, as the script's `none` was not.
fn red_now(args: &ExplainIssueArgs) -> anyhow::Result<Vec<String>> {
    let workflows = fetch::workflows(&args.repo)?;
    let mut red = Vec::new();
    for name in &args.watch {
        let Some(workflow) = workflows.iter().find(|workflow| &workflow.name == name) else {
            continue;
        };
        let events = finished_runs(&args.repo, workflow.id, &args.branch)?;
        let picked = explain::pick_latest(&events, |run| run.conclusion != "cancelled" && run.conclusion != "skipped");
        if let Some(picked) = picked
            && picked.conclusion != "success"
            && picked.conclusion != "neutral"
        {
            red.push(name.clone());
        }
    }
    red.sort();
    red.dedup();
    Ok(red)
}

/// Closes every open labeled issue but the oldest, and answers with the oldest.
fn dedupe_issue(args: &ExplainIssueArgs) -> anyhow::Result<u64> {
    let open = fetch::open_issues(&args.repo, &args.label)?;
    let Some(&keep) = open.first() else {
        anyhow::bail!("gh: no open issue labeled {} in {}", args.label, args.repo);
    };
    for &number in &open[1..] {
        fetch::close_issue(&args.repo, number, &format!("Opened at the same time as #{keep}, which goes on."))?;
    }
    Ok(keep)
}

/// `explain-issue report`: an unreadable or empty report is an error before anything is read.
fn explain_issue_report(
    run: u64,
    args: &ExplainIssueArgs,
    report_file: &Path,
    result: &str,
    url: Option<&str>,
) -> anyhow::Result<ExitCode> {
    let text = std::fs::read_to_string(report_file).with_context(|| format!("read {}", report_file.display()))?;
    ensure!(!text.is_empty(), "{} is empty: no report", report_file.display());
    if text.lines().any(|line| line.starts_with("**explain-red failed**: refused")) {
        println!("explain-red refused run {run}: no issue.");
        return Ok(ExitCode::SUCCESS);
    }
    let raw = fetch::run(&args.repo, run).with_context(|| format!("can't read run {run} of {}", args.repo))?;
    let red = red_now(args)?;
    if !red.iter().any(|name| name == &raw.name) {
        let red = if red.is_empty() { "none".to_owned() } else { red.join(",") };
        println!("{} is not red on main now (red: {red}): no issue.", raw.name);
        return Ok(ExitCode::SUCCESS);
    }
    let events = finished_runs(&args.repo, raw.workflow_id, &args.branch)?;
    let newest = explain::pick_latest(&events, |run| run.conclusion == "failure");
    if let Some(newest) = newest
        && newest.id != run
        && newest.created_at > raw.created_at
    {
        println!("A newer run of {} on main finished ({}): run {run}'s report is stale, no issue.", raw.name, newest.id);
        return Ok(ExitCode::SUCCESS);
    }
    let sanitized = explain::sanitized_report(&text, result, url);
    let body = format!("{sanitized}\n{}\n", explain::red_line(&red.join(",")));
    let verdict = explain::verdict_marker(&sanitized).unwrap_or_default();
    let number = if let Some(number) = fetch::open_issues(&args.repo, &args.label)?.first().copied() {
        number
    } else {
        fetch::create_label(&args.repo, &args.label);
        let mine = fetch::create_issue(&args.repo, &args.title, &args.label, &body)?;
        let keep = dedupe_issue(args)?;
        if keep == mine {
            println!("Opened #{mine}.");
            return Ok(ExitCode::SUCCESS);
        }
        keep
    };
    let prev = fetch::issue_body(&args.repo, number)?;
    fetch::edit_issue_body(&args.repo, number, &body)?;
    let bot_comments = fetch::bot_comment_bodies(&args.repo, number, &args.bot)?;
    if explain::said_contains(&prev, &bot_comments, &verdict) {
        println!("Updated #{number}; its verdict is already there.");
    } else {
        fetch::comment_issue(&args.repo, number, &sanitized)?;
        println!("Updated #{number} and commented.");
    }
    Ok(ExitCode::SUCCESS)
}

/// `explain-issue close`, in the script's order: no issue is decided before the run is read.
fn explain_issue_close(run: u64, args: &ExplainIssueArgs) -> anyhow::Result<ExitCode> {
    let open = fetch::open_issues(&args.repo, &args.label)?;
    if open.is_empty() {
        println!("No open issue.");
        return Ok(ExitCode::SUCCESS);
    }
    let raw = fetch::run(&args.repo, run).with_context(|| format!("can't read run {run} of {}", args.repo))?;
    let red = red_now(args)?;
    if red.is_empty() {
        for &number in &open {
            fetch::close_issue(&args.repo, number, &format!("{} passed on main ({}): main is green.", raw.name, raw.html_url))?;
            println!("Closed #{number}.");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let red = red.join(",");
    let number = open[0];
    let prev = fetch::issue_body(&args.repo, number)?;
    let line = explain::red_line(&red);
    if prev.lines().any(|prev| prev == line) {
        println!("#{number} already says: {red}.");
        return Ok(ExitCode::SUCCESS);
    }
    let mut body = String::new();
    for prev in prev.lines().filter(|prev| !prev.starts_with("Red on main now: ")) {
        body.push_str(prev);
        body.push('\n');
    }
    body.push_str(&line);
    body.push('\n');
    fetch::edit_issue_body(&args.repo, number, &body)?;
    fetch::comment_issue_text(&args.repo, number, &format!("{} passed on main ({}). Still red: {red}.", raw.name, raw.html_url))?;
    println!("Updated #{number}: still red: {red}.");
    Ok(ExitCode::SUCCESS)
}

/// The report for run `run`, appended to `report` as it goes, and its verdict. An error is a
/// refusal or a failure partway: the caller prints the report so far with the reason.
#[expect(
    clippy::too_many_lines,
    reason = "the steps are one report in the script's order, each feeding the next: steps 1 and 2, then why the pull request was green"
)]
fn explain_inner(report: &mut String, args: &ExplainArgs, run: u64) -> anyhow::Result<(String, String)> {
    let raw = fetch::run(&args.repo, run).with_context(|| format!("can't read run {run} of {}", args.repo))?;
    let workflow = raw.name.clone();
    if (raw.event != "push" && raw.event != "schedule") || raw.head_branch != args.branch || raw.head_repository != args.repo {
        anyhow::bail!(
            "refused: run {run} is a {} of {}:{}, not a push to {}'s {} or a scheduled run",
            raw.event,
            raw.head_repository,
            raw.head_branch,
            args.repo,
            args.branch
        );
    }
    let run_kind = if raw.event == "schedule" { "scheduled run" } else { "run" };
    let base_url = args.github_url.trim_end_matches('/');
    let clone = fetch::Clone::new(&args.repo, &args.github_url).with_context(|| format!("can't clone {}", args.repo))?;
    let dir = clone.repo();
    // Only a commit on the branch, when the clone is judged: the checks run that commit's code.
    let refused = |sha: &str| anyhow::anyhow!("refused: the run's commit {sha} is not on {} in this clone", args.branch);
    let red = commit(&dir, &raw.head_sha).map_err(|_| refused(&raw.head_sha))?;
    let tip = commit(&dir, &format!("refs/heads/{}", args.branch)).map_err(|_| refused(&raw.head_sha))?;
    if !is_ancestor(&dir, &red, &tip).unwrap_or(false) {
        return Err(refused(&raw.head_sha));
    }
    report
        .push_str(&format!("## {workflow} is red on {}: [{run_kind} {run}]({base_url}/{}/actions/runs/{run})\n\n", args.branch, args.repo));
    report.push_str(&format!("Red commit: {} {}\n", red::short(&red), subject_at(&dir, &red)));

    let mut failed: Vec<fetch::RunJob> = fetch::run_jobs(&args.repo, run)
        .with_context(|| format!("can't read the jobs of run {run}"))?
        .into_iter()
        .filter(|job| job.conclusion.as_deref() == Some("failure"))
        .collect();
    // The job named exactly `ci` only sums up the others: drop it when another job also failed.
    if failed.iter().any(|job| job.name != "ci") {
        failed.retain(|job| job.name != "ci");
    }
    if failed.is_empty() {
        report.push_str("\nNo job of this run failed (cancelled or still running?): nothing to explain.\n");
        return Ok((workflow, format!("nothing-failed {red}")));
    }

    let wf_text = git_in(&dir, &["show", &format!("{red}:{}", raw.path)])
        .ok()
        .filter(|out| out.status.success())
        .map_or_else(String::new, |out| String::from_utf8_lossy(&out.stdout).into_owned());
    let wf_file = raw.path.rsplit('/').next().unwrap_or(&raw.path).to_owned();
    let workflow_stem = wf_file.strip_suffix(".yaml").or_else(|| wf_file.strip_suffix(".yml")).unwrap_or(&wf_file).to_owned();
    let (mut checks, mut kinds, mut ran_jobs, mut not_here): (Vec<String>, Vec<explain::Kind>, Vec<String>, Vec<String>) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    // The job behind each check, and its failed step where the workflow tells which one that is.
    let mut ran_steps: Vec<(String, Option<String>)> = Vec::new();
    // What the workflow's own `env:` sets, which no rerun has.
    let mut left_out: BTreeSet<String> = BTreeSet::new();
    let (mut all_tests_set, mut all_log): (BTreeSet<(String, String)>, String) = (BTreeSet::new(), String::new());
    report.push_str("\nFailed:\n");
    for job in &failed {
        let log = match fetch::log(&args.repo, job.id) {
            Ok(Some(text)) => text,
            _ => String::new(),
        };
        all_log.push_str(&log);
        let tests: Vec<(String, String)> = red::failed_tests(&log).into_iter().collect::<BTreeSet<_>>().into_iter().collect();
        all_tests_set.extend(tests.iter().cloned());
        let step =
            job.steps.iter().find(|step| step.conclusion.as_deref() == Some("failure")).map_or_else(String::new, |step| step.name.clone());
        report.push_str(&format!("- job `{}`, step `{}`", job.name, if step.is_empty() { "?" } else { &step }));
        if !tests.is_empty() {
            report.push_str(&format!(", tests: {}", tests.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ")));
        }
        report.push('\n');
        let needs = explain::host_of(&format!("{} {}", job.name, job.labels.join(" ")));
        if needs != "linux" && needs != args.host {
            not_here.push(format!("`{}`: it needs {needs}", job.name));
            continue;
        }
        let entry = args.replay.iter().find(|entry| entry.job == format!("{workflow_stem}/{}", job.name));
        let info = workflows::job_info(&wf_file, &wf_text, &job.name).ok().flatten();
        let envs = match explain::replay_env(&workflow_stem, &wf_file, &job.name, info.as_ref(), entry) {
            Ok(envs) => envs,
            Err(reason) => {
                not_here.push(format!("`{}`: {reason}", job.name));
                continue;
            }
        };
        let (command, kind) = match &args.check_cmd {
            Some(cmd) => (cmd.clone(), explain::Kind::Plain),
            None => {
                if let Some(found) = explain::command_for(&step, &tests) {
                    found
                } else {
                    not_here.push(format!("`{}`: no command known for step '{}'", job.name, if step.is_empty() { "?" } else { &step }));
                    continue;
                }
            }
        };
        let envs = match explain::step_env(envs, &step, info.as_ref(), entry) {
            Ok(envs) => envs,
            Err(reason) => {
                not_here.push(format!("`{}`: {reason}", job.name));
                continue;
            }
        };
        let ignored = |key: &String| entry.is_some_and(|entry| entry.ignore.contains(key)) || envs.iter().any(|(held, _)| held == key);
        left_out.extend(info.iter().flat_map(|info| &info.outer).filter(|key| !ignored(key)).cloned());
        checks.push(format!("{}{command}", explain::export_prefix(&envs)));
        kinds.push(kind);
        ran_jobs.push(format!("`{}`", job.name));
        let known = info.iter().flat_map(|info| &info.steps).any(|one| one.called.as_deref() == Some(step.as_str()));
        ran_steps.push((job.name.clone(), known.then_some(step)));
    }
    let all_tests: Vec<(String, String)> = all_tests_set.into_iter().collect();
    let key_log = explain::excerpt(&all_log, 200);

    let greens = fetch::green_runs(&args.repo, raw.workflow_id, &args.branch, &raw.event, &raw.created_at)
        .with_context(|| "can't read the earlier green runs")?;
    let red_run = culprit::Red { sha: &red, created_at: &raw.created_at, scheduled: raw.event == "schedule" };
    let green =
        culprit::last_green(greens, &red_run, |sha| commit(&dir, sha).ok().filter(|full| is_ancestor(&dir, full, &red).unwrap_or(false)));
    let Some((green, green_run)) = green else {
        report.push_str(&format!(
            "\nNo earlier green {run_kind} of {workflow} on {} at an ancestor of the red commit: nothing to compare with.\n",
            args.branch
        ));
        return Ok((workflow, format!("no-green {red}")));
    };
    let merges = rev_list(&dir, &format!("{green}..{red}"))?;
    let n = merges.len();
    report.push_str(&format!(
        "\nLast green: {} {} ([{run_kind} {green_run}]({base_url}/{}/actions/runs/{green_run})). Merges since: {n}.\n\n",
        red::short(&green),
        subject_at(&dir, &green),
        args.repo
    ));
    for merge in &merges {
        report.push_str(&format!("- {} {}\n", red::short(merge), subject_at(&dir, merge)));
    }
    let blame = blame_places(&dir, &red, &key_log);
    let mut checker = Checker {
        dir: &dir,
        checks: &checks,
        kinds: &kinds,
        all_tests: &all_tests,
        user_wt: args.work_tree.clone(),
        default_wt: clone.worktree(),
        wt: None,
        outputs: std::collections::HashMap::new(),
    };
    let culprit;
    if checks.is_empty() {
        report.push_str("\n### 1, 2. Inferred, not rerun\n\n");
        for reason in &not_here {
            report.push_str(&format!("- Inferred, not rerun: {reason}.\n"));
        }
        report.push('\n');
        if n == 0 {
            report.push_str(&format!(
                "Nothing merged since the last green {run_kind}, at the same commit: **something outside the repository changed** (an advisory, a tool, a service, the runner), or the failure is flaky. No merge is to blame.\n"
            ));
            return Ok((workflow, format!("outside-or-flaky {red}")));
        }
        let found = culprit::inferred(&merges, &all_tests, |name| added_by(&dir, name, &green, &red));
        let rerun = format!("`gh workflow run {} -f job=<job> -f ref=<sha>`", raw.path);
        let Some((sha, how)) = found else {
            report.push_str(&format!("Can't tell which of the {n} merges without running the job at them: {rerun}.\n"));
            return Ok((workflow, format!("unknown {green}..{red}")));
        };
        culprit = sha;
        report.push_str(&format!(
            "Inferred from the history: {} {} ({how}). Run the job at the merges to confirm: {rerun}.\n",
            red::short(&culprit),
            subject_at(&dir, &culprit)
        ));
    } else {
        report.push_str("\n### 1. The last green commit, again\n\n");
        report.push_str(&format!("Checks ({}): ", ran_jobs.join(", ")));
        for check in &checks {
            report.push_str(&format!("`{check}` "));
        }
        report.push('\n');
        for reason in &not_here {
            report.push_str(&format!("Inferred, not rerun: {reason}.\n"));
        }
        report.push('\n');
        match checker.check_at(&green)? {
            2 | 4 => {
                report.push_str(&format!(
                    "It can't run at {} (a command or package it needs isn't there, or it fails before running a test), so the check came in since. It counts as passing there.\n",
                    red::short(&green)
                ));
                push_block(report, output_at(&checker, &green), 5);
            }
            3 => {
                report.push_str(&format!(
                    "It fails at {}, but not in the tests that failed on main: it can't run there, so this can't tell what changed.\n",
                    red::short(&green)
                ));
                push_fence(report, output_at(&checker, &green), 20);
                return Ok((workflow, format!("other-tests {green}")));
            }
            1 => {
                // The rerun has the red commit's command and environment, and CI passed there with that commit's own.
                if let Some(changed) = workflow_changes(&dir, &raw.path, &ran_steps, &green, &red)? {
                    report.push_str(&format!(
                        "It fails at {} too, but {workflow} passed there with another command or environment: the workflow changed since. **This can't tell** whether that broke it or something outside the repository did.\n",
                        red::short(&green)
                    ));
                    if !changed.is_empty() {
                        report.push_str("\nWhat changed how the failed step runs:\n\n");
                    }
                    for merge in &changed {
                        let (sha, jobs) = (&merge.sha, merge.jobs.join(", "));
                        report.push_str(&format!("- **{} {}**: in {jobs}\n", red::short(sha), subject_at(&dir, sha)));
                    }
                    push_fence(report, output_at(&checker, &green), 20);
                    return Ok((workflow, format!("unknown {green}..{red}")));
                }
                report.push_str(&format!(
                    "It fails at {} too, where {workflow} passed before: **something outside the repository changed** (an advisory, a tool, a service, the runner). No merge is to blame.\n",
                    red::short(&green)
                ));
                push_fence(report, output_at(&checker, &green), 20);
                return Ok((workflow, format!("outside {green}")));
            }
            _ => report.push_str(&format!("It passes at {}.\n", red::short(&green))),
        }
        report.push_str("\n### 2. The first failing merge\n\n");
        let at_red = checker.check_at(&red)?;
        match at_red {
            2..=4 => {
                if at_red == 3 {
                    report.push_str(&format!(
                        "It fails at the red commit {}, but not in the tests that failed on main: this can't tell which merge.\n",
                        red::short(&red)
                    ));
                } else {
                    report.push_str(&format!(
                        "It can't run at the red commit {} either (a command or package it needs isn't there, or it fails before running a test): this can't tell which merge.\n",
                        red::short(&red)
                    ));
                }
                push_block(report, output_at(&checker, &red), 10);
                return Ok((workflow, format!("cant-run {red}")));
            }
            1 => {
                let Some(found) = culprit::first_failing(&merges, |sha| checker.check_at(sha))? else {
                    report.push_str(&format!(
                        "It passed at {} and fails there now, with nothing merged since: **something outside the repository changed**, or the failure is flaky. No merge is to blame.\n",
                        red::short(&green)
                    ));
                    push_block(report, output_at(&checker, &red), 15);
                    return Ok((workflow, format!("outside-or-flaky {red}")));
                };
                culprit = merges[found.index].clone();
                // The green commit and the red one were rerun before.
                let runs = found.reruns + 2;
                report.push_str(&format!(
                    "It fails at the red commit. The first failing merge: **{} {}** ({n} merge(s), {runs} runs).\n",
                    red::short(&culprit),
                    subject_at(&dir, &culprit)
                ));
                push_fence(report, output_at(&checker, &culprit), 15);
            }
            _ => {
                if not_here.is_empty() {
                    report.push_str(&format!(
                        "It passes at the red commit {}: **the failure doesn't reproduce**. A flaky test or the runner, not a merge.\n",
                        red::short(&red)
                    ));
                } else {
                    report.push_str(&format!(
                        "It passes at the red commit {}: **the failure of {} doesn't reproduce**. A flaky test or the runner, not a merge. The jobs above it didn't rerun may still have failed for a merge.\n",
                        red::short(&red),
                        ran_jobs.join(", ")
                    ));
                }
                if !left_out.is_empty() {
                    let keys = left_out.into_iter().collect::<Vec<_>>().join(", ");
                    report.push_str(&format!(
                        "It ran without what the workflow sets for every job: {keys}. If the check reads that, this may be why.\n"
                    ));
                }
                push_fence(report, &all_log, 15);
                return Ok((workflow, format!("flaky {red}")));
            }
        }
    }

    report.push_str("\n### 3. Why its pull request was green\n\n");
    for (_, test) in &all_tests {
        let name = test.rsplit("::").next().unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        if added_by(&dir, name, &format!("{culprit}^"), &culprit).is_some() {
            report.push_str(&format!("- The failed test `{name}` is new in this merge.\n"));
        }
    }
    let pulls = fetch::pulls_for_commit(&args.repo, &culprit).unwrap_or_default();
    let Some(pr) = pulls.first() else {
        report.push_str(&format!("- {} came from no pull request: it was pushed to {}.\n", red::short(&culprit), args.branch));
        return Ok((workflow, format!("culprit {culprit}")));
    };
    let (pr_number, pr_head) = (pr.number, pr.head_sha.clone());
    let pr_runs = fetch::runs_by_head_sha(&args.repo, &pr_head).with_context(|| format!("can't read the runs at {pr_head}"))?;
    let mut ran_names: BTreeSet<String> = BTreeSet::new();
    for candidate in &pr_runs {
        if candidate.event.starts_with("pull_request") {
            ran_names.insert(candidate.name.clone());
        }
    }
    let mut candidates: Vec<fetch::HeadRun> = pr_runs
        .into_iter()
        .filter(|candidate| candidate.name == workflow && (candidate.event.starts_with("pull_request") || candidate.event == "merge_group"))
        .collect();
    candidates.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    let Some(pr_run) = candidates.last() else {
        let ran = if ran_names.is_empty() { "none".to_owned() } else { ran_names.into_iter().collect::<Vec<_>>().join(", ") };
        let when = if raw.event == "schedule" { "on a schedule" } else { "after a merge" };
        report.push_str(&format!("- #{pr_number} never ran {workflow}: its checks were {ran}. {workflow} runs only {when}, so this is the first time the change met it.\n"));
        return Ok((workflow, format!("culprit {culprit}")));
    };
    let (pr_run_id, pr_run_at) = (pr_run.id, pr_run.created_at.clone());
    let pr_url = format!("{base_url}/{}/actions/runs/{pr_run_id}", args.repo);
    let pr_jobs = fetch::run_jobs(&args.repo, pr_run_id).with_context(|| format!("can't read the jobs of run {pr_run_id}"))?;
    for job in &failed {
        let ended =
            pr_jobs.iter().find(|candidate| candidate.name == job.name).map_or("absent", |ran| ran.conclusion.as_deref().unwrap_or("null"));
        match ended {
            "success" => {}
            "absent" | "skipped" | "null" => report.push_str(&format!(
                "- #{pr_number}'s {workflow} run ([{pr_run_id}]({pr_url})) didn't run `{}` ({ended}): the change skipped it.\n",
                job.name
            )),
            _ => report.push_str(&format!(
                "- #{pr_number}'s own run of `{}` ended {ended}, and it merged anyway ([{pr_run_id}]({pr_url})).\n",
                job.name
            )),
        }
    }
    // The pull request's run tested it on main as main was when the run started.
    let base_out =
        git_out(&dir, &["rev-list", "-1", "--first-parent", &format!("--before={pr_run_at}"), "--end-of-options", &format!("{culprit}^")])
            .with_context(|| "can't find the main the pull request's run tested")?;
    let Some(base) = base_out.lines().next().map(str::trim).filter(|sha| !sha.is_empty()) else {
        anyhow::bail!("can't find the main pull request {pr_number} tested");
    };
    let unseen = rev_list(&dir, &format!("{base}..{culprit}^"))?;
    if unseen.is_empty() {
        report.push_str(&format!(
            "- #{pr_number}'s run ([{pr_run_id}]({pr_url})) tested it on {}, the main it merged onto: nothing changed underneath it.\n",
            red::short(base)
        ));
        return Ok((workflow, format!("culprit {culprit}")));
    }
    report.push_str(&format!(
        "- #{pr_number}'s last {workflow} run ([{pr_run_id}]({pr_url}), {pr_run_at}) tested it on main at {}. {} merge(s) landed before it that the run never saw:\n",
        red::short(base),
        unseen.len()
    ));
    let changed_by_pr = diff_names(&dir, &format!("{culprit}^"), &culprit);
    let mut named = false;
    for unseen_sha in &unseen {
        let mut why = String::new();
        let at: Vec<&str> = blame.iter().filter(|(sha, _)| sha == unseen_sha).map(|(_, place)| place.as_str()).collect();
        if at.is_empty() {
            for file in diff_names(&dir, &format!("{unseen_sha}^"), unseen_sha) {
                if key_log.contains(&file) {
                    why = format!("changes {file}, which the failure names");
                    break;
                }
                if why.is_empty() && changed_by_pr.contains(&file) {
                    why = format!("changes {file}, as #{pr_number} does");
                }
            }
        } else {
            why = format!("wrote {}, where the failure points", at.join(", "));
        }
        if why.is_empty() {
            report.push_str(&format!("  - {} {}\n", red::short(unseen_sha), subject_at(&dir, unseen_sha)));
        } else {
            named = true;
            report.push_str(&format!("  - **{} {}**: {why}\n", red::short(unseen_sha), subject_at(&dir, unseen_sha)));
        }
    }
    if !named {
        report.push_str(&format!("  None of them touches a file the failure names or #{pr_number} changes.\n"));
    }
    Ok((workflow, format!("culprit {culprit}")))
}

/// A merge that changed how the workflow runs a failed step.
struct WorkflowChange {
    sha: String,
    /// The jobs of those steps.
    jobs: Vec<String>,
}

/// Whether the workflow file `path` runs any of `steps`, each a job and its step, otherwise at `red` than at `green`: `None`
/// when it runs them all the same, or else the merges between that changed one. In a file that
/// changed, what can't be read at either commit counts as changed.
fn workflow_changes(
    dir: &Path,
    path: &str,
    steps: &[(String, Option<String>)],
    green: &str,
    red: &str,
) -> anyhow::Result<Option<Vec<WorkflowChange>>> {
    let same = git_in(dir, &["diff", "--quiet", "--end-of-options", green, red, "--", &format!(":(literal){path}")])?;
    if same.status.success() {
        return Ok(None);
    }
    // For each step how it runs at `sha`, and `None` where that can't be read.
    let at = |sha: &str| -> anyhow::Result<Vec<Option<Option<String>>>> {
        let out = git_in(dir, &["show", &format!("{sha}:{path}")])?;
        let text = out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned());
        Ok(steps.iter().map(|(job, step)| workflows::how_it_runs(path, text.as_deref()?, job, step.as_deref()).ok()).collect())
    };
    let differs = |a: &Option<Option<String>>, b: &Option<Option<String>>| a.is_none() || a != b;
    let mut before = at(green)?;
    if !before.iter().zip(&at(red)?).any(|(a, b)| differs(a, b)) {
        return Ok(None);
    }
    let (range, file) = (format!("{green}..{red}"), format!(":(literal){path}"));
    let log = git_out(dir, &["log", "--first-parent", "--reverse", "--format=%H", "--end-of-options", &range, "--", &file])?;
    let mut changed = Vec::new();
    for sha in log.lines().map(str::trim).filter(|sha| !sha.is_empty()) {
        let after = at(sha)?;
        let jobs: Vec<String> = steps
            .iter()
            .zip(before.iter().zip(&after))
            .filter(|(_, (a, b))| differs(a, b))
            .map(|((job, _), _)| format!("`{job}`"))
            .collect();
        if !jobs.is_empty() {
            changed.push(WorkflowChange { sha: sha.to_owned(), jobs });
        }
        before = after;
    }
    Ok(Some(changed))
}

/// What finds the function `name` in a file, as an extended regular expression: `fn adds(` or `fn adds<`, and not
/// `fn adds_twice(`. `None` for a name that isn't a function's, as one with a sign that means something in the expression.
fn function_pattern(name: &str) -> Option<String> {
    let is_name = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    is_name.then(|| format!("(^|[^[:alnum:]_])fn[[:space:]]+(r#)?{name}[[:space:]]*[(<]"))
}

/// The one merge after `from`, up to `to`, that added the function `name`. `None` when none did, and when it can't be told:
/// there was a function of that name at `from`, more than one merge added one, or git can't say.
fn added_by(dir: &Path, name: &str, from: &str, to: &str) -> Option<String> {
    let pattern = function_pattern(name)?;
    let range = format!("{from}..{to}");
    let log = ["log", "--first-parent", "--reverse", "--format=%H", "--pickaxe-regex", "-S", &pattern, "--end-of-options", &range];
    let log = git_out(dir, &log).ok()?;
    let mut touched = log.lines().map(str::trim).filter(|sha| !sha.is_empty()).peekable();
    // The lines of the files at `rev` that have it.
    let count = |rev: &str| -> Option<usize> {
        let out = git_in(dir, &["grep", "-c", "-h", "-I", "-E", "-e", &pattern, rev]).ok()?;
        match out.status.code() {
            Some(0) => String::from_utf8_lossy(&out.stdout).lines().map(|n| n.trim().parse::<usize>().ok()).sum(),
            Some(1) => Some(0),
            _ => None,
        }
    };
    touched.peek()?;
    if count(from)? > 0 {
        return None;
    }
    let mut found = None;
    for sha in touched {
        // A merge that only moves it, or takes one out, adds none.
        if count(sha)? > count(&format!("{sha}^"))? && found.replace(sha.to_owned()).is_some() {
            return None;
        }
    }
    found
}

/// Runs the derived checks at commits already judged to be on the branch, in one work tree.
struct Checker<'a> {
    dir: &'a Path,
    checks: &'a [String],
    kinds: &'a [explain::Kind],
    all_tests: &'a [(String, String)],
    user_wt: Option<PathBuf>,
    default_wt: PathBuf,
    wt: Option<PathBuf>,
    outputs: std::collections::HashMap<String, String>,
}

impl Checker<'_> {
    /// The verdict at `sha`, its output remembered for the excerpt: 0 passes, 1 fails, 2 can't
    /// run there, 3 other tests fail, 4 fails before any test. A checkout that fails is an error.
    /// The checks run without `GH_TOKEN` or `GITHUB_TOKEN`, which only `gh` gets.
    fn check_at(&mut self, sha: &str) -> anyhow::Result<u8> {
        let wt = if let Some(wt) = &self.wt {
            wt.clone()
        } else {
            let wt = self.user_wt.clone().unwrap_or_else(|| self.default_wt.clone());
            if !wt.join(".git").exists() {
                let out = Command::new("git")
                    .arg("-C")
                    .arg(self.dir)
                    .args(["worktree", "add", "-q", "--detach"])
                    .arg(&wt)
                    .arg(sha)
                    .output()
                    .context("start git worktree")?;
                ensure!(out.status.success(), "can't make a work tree in {}", wt.display());
            }
            // A work tree the caller named is checked out with --force below: refuse one with changes
            // in it rather than discard them. One explain made itself is clean by construction.
            if self.user_wt.is_some() {
                let status = git_in(&wt, &["status", "--porcelain"])?;
                ensure!(status.status.success(), "git status in {}: {}", wt.display(), String::from_utf8_lossy(&status.stderr).trim());
                ensure!(
                    status.stdout.is_empty(),
                    "refusing to check out commits in the dirty work tree {}: --work-tree is checked out with --force, so commit, stash or remove its changes first, or leave --work-tree out",
                    wt.display()
                );
            }
            self.wt = Some(wt.clone());
            wt
        };
        let out = git_in(&wt, &["checkout", "-q", "--detach", "--force", sha])?;
        ensure!(out.status.success(), "can't check out {} in {}", red::short(sha), wt.display());
        eprintln!("ci-verdict explain: checking {}", red::short(sha));
        let (mut combined, mut at) = (String::new(), 0_u8);
        for (i, check) in self.checks.iter().enumerate() {
            let out = Command::new("bash")
                .arg("-c")
                .arg(check)
                .current_dir(&wt)
                .env_remove("GH_TOKEN")
                .env_remove("GITHUB_TOKEN")
                .output()
                .context("start bash to rerun a check")?;
            let rc = out.status.code().unwrap_or(1);
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            combined.push_str(&text);
            if rc != 0 {
                at = explain::classify_at(rc, &text, self.kinds[i], self.all_tests);
                break;
            }
        }
        self.outputs.insert(sha.to_owned(), combined);
        Ok(at)
    }
}

fn output_at<'a>(checker: &'a Checker<'_>, sha: &str) -> &'a str {
    checker.outputs.get(sha).map_or("", String::as_str)
}

/// A fenced excerpt, always: as the script prints it where a verdict rests on it.
fn push_fence(report: &mut String, text: &str, limit: usize) {
    report.push_str(&format!("\n```text\n{}\n```\n", explain::excerpt(text, limit)));
}

/// A fenced excerpt, or nothing when it is empty.
fn push_block(report: &mut String, text: &str, limit: usize) {
    let shown = explain::excerpt(text, limit);
    if !shown.trim().is_empty() {
        report.push_str(&format!("\n```text\n{shown}\n```\n"));
    }
}

/// `git` in `dir`, its stdout as text, or an error naming what it said.
fn git_out(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = git_in(dir, args)?;
    ensure!(out.status.success(), "git {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The subject of `sha`.
fn subject_at(dir: &Path, sha: &str) -> String {
    git_out(dir, &["log", "-1", "--format=%s", "--end-of-options", sha])
        .map_or_else(|_| String::new(), |s| s.trim_end_matches('\n').to_owned())
}

/// The commits `range` names, oldest first.
fn rev_list(dir: &Path, range: &str) -> anyhow::Result<Vec<String>> {
    let out = git_out(dir, &["rev-list", "--first-parent", "--reverse", "--end-of-options", range])?;
    Ok(out.lines().map(str::trim).filter(|sha| !sha.is_empty()).map(str::to_owned).collect())
}

/// The files that changed from `a` to `b`.
fn diff_names(dir: &Path, a: &str, b: &str) -> Vec<String> {
    git_out(dir, &["diff", "--name-only", "--end-of-options", a, b])
        .map_or_default(|out| out.lines().filter(|file| !file.is_empty()).map(str::to_owned).collect())
}

/// `<sha> <path>:<line>` for each place the failure points at: the commit that last changed
/// that line, at `red`. Paths are trimmed from the left until one is tracked, as the script did.
fn blame_places(dir: &Path, red: &str, key_log: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = key_log.chars().collect();
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-');
    let mut places: BTreeSet<String> = BTreeSet::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ':' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                let mut k = i;
                while k > 0 && allowed(chars[k - 1]) {
                    k -= 1;
                }
                let path: String = chars[k..i].iter().collect();
                if let Some(dot) = path.rfind('.') {
                    let (stem, ext) = path.split_at(dot);
                    if !stem.is_empty() && !ext[1..].is_empty() && ext[1..].bytes().all(|b| b.is_ascii_alphabetic()) {
                        places.insert(format!("{path}:{}", chars[i + 1..j].iter().collect::<String>()));
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    let mut blame = Vec::new();
    for place in places.into_iter().take(50) {
        let (mut path, line) = match place.rsplit_once(':') {
            Some((path, line)) => (path.to_owned(), line),
            None => continue,
        };
        while !path.is_empty() && !git_in(dir, &["cat-file", "-e", &format!("{red}:{path}")]).is_ok_and(|out| out.status.success()) {
            match path.find('/') {
                Some(at) => path = path[at + 1..].to_owned(),
                None => path = String::new(),
            }
        }
        if path.is_empty() {
            continue;
        }
        let out = git_in(dir, &["blame", "--porcelain", "--first-parent", "-L", &format!("{line},{line}"), red, "--", &path]);
        if let Ok(out) = out
            && out.status.success()
            && let Some(sha) = String::from_utf8_lossy(&out.stdout).split_whitespace().next()
            && !sha.is_empty()
        {
            blame.push((sha.to_owned(), format!("{path}:{line}")));
        }
    }
    blame
}

/// The plan for one path.
#[derive(serde::Serialize)]
struct PlanFor<'a> {
    path: &'a str,
    #[serde(flatten)]
    plan: Plan,
}

/// Finds the folders of the crates that checks name, in the workspace beside the config.
struct Crates<'a> {
    config: &'a Path,
    head: Option<&'a str>,
    read: Option<crates::Graph>,
}

impl Crates<'_> {
    fn find(&mut self, check: &str, named: &[String]) -> anyhow::Result<Vec<PathBuf>> {
        let graph = match &mut self.read {
            Some(graph) => graph,
            read => read.insert(Self::read(self.config, self.head)?),
        };
        graph.folders(named).with_context(|| format!("check `{}`", escaped(check)))
    }

    fn read(config: &Path, head: Option<&str>) -> anyhow::Result<crates::Graph> {
        let top = work_tree()?.context("`crates` needs a work tree")?;
        if let Some(head) = head {
            ensure!(
                is_checkout(head)?,
                "`crates` reads the manifests of the checkout, and that isn't --head {}. Leave --head out to judge the checkout",
                escaped(head)
            );
        }
        let folder = std::path::absolute(config)?.parent().context("a config without a folder")?.canonicalize()?;
        // A config from a pipe has no workspace beside it.
        let root = if folder.starts_with(&top) { folder } else { top.clone() };
        crates::Graph::read(top, &root)
    }
}

/// Runs the `kani` check for harness crates that are links, whatever changed: git names a change to their files where the
/// link leads, which may be through more links, so the paths don't say whether they changed.
fn run_linked(check: &mut ci_verdict::Check, linked: &[String]) {
    if !check.run && !linked.is_empty() {
        check.run = true;
        check.why = format!("a crate with Kani harnesses that is a link runs for every change: {}", linked.join(" "));
    }
}

/// Why these crates count as ones with Kani harnesses.
fn not_checked_out(absent: &[String]) -> String {
    format!("counted as having harnesses, as a submodule there isn't checked out: {}", absent.join(" "))
}

/// Prints the plan, as JSON or as the answers for `check`.
fn finish(plan: &Plan, check: &[String]) -> anyhow::Result<ExitCode> {
    if check.is_empty() {
        println!("{}", serde_json::to_string(plan)?);
    } else {
        print_checks(plan, check)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// What `plan` and `kani` judge. Both ask [`compare`] and then [`everything`], so that they agree on when everything runs.
enum Compared {
    /// Everything runs, for this reason.
    Everything(String),
    Files {
        change: Change,
        /// The files of `change`.
        changed: Vec<String>,
        /// For a branch behind `--base`, what differs from `--base` itself.
        behind: Option<Vec<String>>,
        /// Whether what a commit that was pushed over left undone can't be told.
        unsure: bool,
    },
}

/// The change from `base` to `head`, or the one that the list `paths` names. `is_own` says which file is the config.
fn compare(paths: Option<&Path>, base: Option<&str>, head: Option<&str>, is_own: &dyn Fn(&String) -> bool) -> anyhow::Result<Compared> {
    // A branch is compared with where it left `--base`, not with what `--base` gained since.
    let (mut behind, mut unsure) = (None, false);
    let change = match (paths, base) {
        (Some(list), _) => Change::Listed(listed(list)?),
        (None, Some(base)) => {
            let head = head.unwrap_or("HEAD");
            let over = pushed_over(base, head)?;
            match fork_point(base, head)? {
                Fork::Same => {
                    // Pushed over, `--head` isn't on top of it, so the merge base couldn't be told.
                    unsure = over;
                    Change::Commits(vec![base.to_owned()], head.to_owned())
                }
                Fork::At(fork) => {
                    behind = Some(changed(base, head, &[])?);
                    // Without a change since the fork everything runs, so nothing may be added to that.
                    let both = over && !changed(&fork, head, &[])?.is_empty();
                    Change::Commits(if both { vec![fork, base.to_owned()] } else { vec![fork] }, head.to_owned())
                }
                Fork::None => {
                    let why = format!("{} and {} have no commit in common, so everything runs", escaped(base), escaped(head));
                    return Ok(Compared::Everything(why));
                }
            }
        }
        (None, None) => anyhow::bail!("give --base, --paths or --all"),
    };
    let changed = change.paths()?;
    // A change to the config on `--base` since the fork changes how the merge is judged, too.
    if let Some(p) = behind.iter().flatten().find(|p| is_own(p)) {
        let why = format!("{p} differs between --base and --head, and it decides the plan, so everything runs");
        return Ok(Compared::Everything(why));
    }
    Ok(Compared::Files { change, changed, behind, unsure })
}

/// Why everything runs for these files, before the config is asked about them.
fn everything(changed: &[String], unsure: bool, is_own: &dyn Fn(&String) -> bool) -> Option<String> {
    if unsure {
        return Some("what a commit that was pushed over left undone can't be told, so everything runs".into());
    }
    // A change that narrows the config must not be judged by the narrowed one.
    let own = changed.iter().find(|p| is_own(p))?;
    Some(format!("{own} changed, and it decides the plan, so everything runs"))
}

/// The paths of `paths` that no pattern covers and that aren't the config. Past the steps a strict config can't tell.
fn uncovered(steps: &mut Steps<'_>, paths: Vec<String>, is_own: &dyn Fn(&String) -> bool) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    for path in paths {
        let covered = steps
            .covers(&path)
            .context("the config is strict, and the change takes too long to look at to tell whether every file has a rule")?;
        if !covered && !is_own(&path) {
            found.push(path);
        }
    }
    Ok(found)
}

/// Where `head` left `base`.
enum Fork {
    /// At `base`, or where it can't be told: in a shallow clone, or with more than one merge base. Then the two
    /// commits are compared, which names every file a merge of the two can change, and maybe more.
    Same,
    /// At this merge base, before `base`.
    At(String),
    /// Nowhere: they have no commit in common.
    None,
}

/// Whether the clone lacks older commits.
fn is_shallow() -> anyhow::Result<bool> {
    let shallow = git(&["rev-parse", "--is-shallow-repository"])?;
    ensure!(shallow.status.success(), "git rev-parse: {}", String::from_utf8_lossy(&shallow.stderr).trim());
    Ok(shallow.stdout != b"false\n")
}

/// As `git diff base...head` reads it, but only where that is sure: see [`Fork`].
fn fork_point(base: &str, head: &str) -> anyhow::Result<Fork> {
    if is_shallow()? {
        // A merge base found above the cut may not be the one a merge would use.
        return Ok(Fork::Same);
    }
    let out = git(&["merge-base", "--all", "--end-of-options", base, head])?;
    let found = match out.status.code() {
        Some(0) => split_lines(&out.stdout),
        Some(1) if out.stdout.is_empty() && out.stderr.is_empty() => return Ok(Fork::None),
        _ => anyhow::bail!("git merge-base: {}", String::from_utf8_lossy(&out.stderr).trim()),
    };
    let [fork] = found.as_slice() else { return Ok(Fork::Same) };
    Ok(if *fork == commit(Path::new("."), base)? { Fork::Same } else { Fork::At(fork.clone()) })
}

/// Whether this is a GitHub run for a forced push, to a branch or a pull request, and `base` is the commit that was pushed
/// over. Its checks may have failed or been cancelled, or they passed where the merge base never ran, so what differs from
/// either counts. If GitHub's file about the event can't be read, or a push doesn't say, it may be. A shallow clone may not
/// show that `head` is on top of `base`; there a push that says it wasn't forced is believed.
fn pushed_over(base: &str, head: &str) -> anyhow::Result<bool> {
    let Some(name) = std::env::var_os("GITHUB_EVENT_NAME").filter(|name| !name.is_empty()) else { return Ok(false) };
    let here = Path::new(".");
    let text = std::env::var_os("GITHUB_EVENT_PATH").and_then(|file| std::fs::read(file).ok());
    let event = text.and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok());
    let maybe = match event.as_ref().map(|event| event.get("before").and_then(serde_json::Value::as_str)) {
        // For an annotated tag it is the tag's own id. One that isn't in the clone, such as all zeros, isn't `base`.
        Some(Some(before)) => commit(here, before).ok() == Some(commit(here, base)?),
        Some(None) => name == "push",
        None => true,
    };
    if !maybe || is_ancestor(here, base, head)? {
        return Ok(false);
    }
    let Some(event) = event.filter(|event| event.get("forced") == Some(&serde_json::Value::Bool(false))) else { return Ok(true) };
    // What the event says is about the commit it names.
    let pushed = match event.get("after").and_then(serde_json::Value::as_str) {
        Some(after) => commit(here, after).ok() == Some(commit(here, head)?),
        None => true,
    };
    Ok(!(pushed && is_shallow()?))
}

fn split_lines(text: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(text).lines().map(str::to_owned).collect()
}

/// Where the changed files come from.
enum Change {
    /// What differs between any of the first ones, of which there is at least one, and the last one.
    Commits(Vec<String>, String),
    Listed(Vec<String>),
}

impl Change {
    fn paths(&self) -> anyhow::Result<Vec<String>> {
        match self {
            Self::Commits(bases, head) => changed_since(bases, head, &[]),
            Self::Listed(paths) => Ok(paths.clone()),
        }
    }

    /// The changed files without the deleted ones.
    fn still_there(&self) -> anyhow::Result<Vec<String>> {
        match self {
            Self::Commits(bases, head) => changed_since(bases, head, &["--diff-filter=d"]),
            Self::Listed(paths) => {
                let there = There::now()?;
                Ok(paths.iter().filter(|p| there.has(p)).cloned().collect())
            }
        }
    }

    /// Every file, changed or not.
    fn files(&self) -> anyhow::Result<Vec<String>> {
        match self {
            Self::Commits(_, head) => files(&["ls-tree", "-r", "--full-tree", "--name-only", "-z", "--end-of-options", head]),
            // A listed file may be one git doesn't know yet.
            Self::Listed(paths) => {
                let there = There::now()?;
                let mut all: BTreeSet<&String> = there.tracked.difference(&there.deleted).collect();
                all.extend(paths.iter().filter(|p| there.has(p)));
                Ok(all.into_iter().cloned().collect())
            }
        }
    }
}

/// Which files the work tree has now. Git knows a file that a sparse checkout leaves out from one that was deleted; the
/// disk only tells about a file that git doesn't track.
struct There {
    root: PathBuf,
    tracked: BTreeSet<String>,
    deleted: BTreeSet<String>,
}

impl There {
    fn now() -> anyhow::Result<Self> {
        Self::at(work_tree()?.context("--paths with a strict config needs a work tree")?)
    }

    /// Two runs of git, however many files are asked about.
    fn at(root: PathBuf) -> anyhow::Result<Self> {
        // From the top and without a pathspec: an environment variable can make git take `:/` literally.
        let list = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&root).args(args).output().context("start git")?;
            ensure!(out.status.success(), "git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
            anyhow::Ok(split_nul(&out.stdout).into_iter().collect())
        };
        Ok(Self { tracked: list(&["ls-files", "-z"])?, deleted: list(&["ls-files", "--deleted", "-z"])?, root })
    }

    fn has(&self, path: &str) -> bool {
        if self.tracked.contains(path) {
            return !self.deleted.contains(path);
        }
        // Any other error is no proof that the file is gone.
        let gone = |e: std::io::Error| matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory);
        !std::fs::symlink_metadata(self.root.join(path)).is_err_and(gone)
    }
}

/// The paths in `file`, or on stdin for `-`.
fn listed(file: &Path) -> anyhow::Result<Vec<String>> {
    let mut text = Vec::new();
    if file == Path::new("-") {
        std::io::stdin().read_to_end(&mut text).context("read stdin")?;
    } else {
        text = std::fs::read(file).with_context(|| format!("read {}", file.display()))?;
    }
    paths_in(&text, work_tree().ok().flatten().as_deref())
}

/// The paths in a list. Anything that may not be what git calls the file is refused: under a wrong name a file can match
/// a pattern that says it needs no check.
fn paths_in(list: &[u8], top: Option<&Path>) -> anyhow::Result<Vec<String>> {
    let text = std::str::from_utf8(list).context("--paths: a name isn't UTF-8")?;
    let nul = text.contains('\0');
    // Two lists in one, only one of them made with `-z`, would hide the files of the other.
    ensure!(!nul || text.ends_with('\0'), "--paths: the list has a NUL but doesn't end in one: was all of it made with `-z`?");
    let paths: Vec<&str> = if nul { text.split('\0').collect() } else { text.lines().collect() };
    let mut named = Vec::new();
    for path in paths.into_iter().filter(|p| !p.is_empty()) {
        // `git ls-files --others` names a repository inside this one with a slash at the end, and `git diff` without.
        // Any other folder would hide the files in it.
        let nested = |folder: &&str| top.is_some_and(|top| top.join(folder).join(".git").exists());
        let path = path.strip_suffix('/').filter(nested).unwrap_or(path);
        let wrong = if path.contains(char::is_control) || path.starts_with('\u{feff}') {
            "has a control character or a byte order mark in it, as in a list that only partly has `-z`"
        } else if !nul && path.contains(['"', '\\']) {
            "has a quote or a backslash: use `-z` in the git command, or it quotes such names"
        } else if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            "isn't a file's path from the top of the repository, like `src/main.rs`. For a folder, list its files"
        } else {
            named.push(path.to_owned());
            continue;
        };
        anyhow::bail!("--paths: `{}` {wrong}", escaped(path));
    }
    Ok(named)
}

/// One line for each of `names`, on stdout and in the file `$GITHUB_OUTPUT` names: all of them, or none.
fn print_checks(plan: &Plan, names: &[String]) -> anyhow::Result<()> {
    let (mut lines, mut reasons) = (String::new(), String::new());
    for name in names {
        let Some(c) = plan.checks.get(name) else {
            let known: Vec<&str> = plan.checks.keys().map(String::as_str).collect();
            anyhow::bail!("no check `{}` in the config; the checks are: {}", escaped(name), known.join(", "));
        };
        lines += &format!("{name}={}\n", c.run);
        reasons += &format!("ci-verdict: {name}: {}\n", escaped(&c.why));
    }
    append_output(&lines)?;
    print!("{lines}");
    eprint!("{reasons}");
    Ok(())
}

/// Appends `lines` to the file `$GITHUB_OUTPUT` names, when it names one.
fn append_output(lines: &str) -> anyhow::Result<()> {
    if let Some(file) = std::env::var_os("GITHUB_OUTPUT").filter(|f| !f.is_empty()) {
        // What an earlier command left without a newline would swallow the answer.
        let open_line = std::fs::read(&file).is_ok_and(|b| b.last().is_some_and(|last| *last != b'\n'));
        let text = if open_line { format!("\n{lines}") } else { lines.to_owned() };
        let out = std::fs::OpenOptions::new().append(true).create(true).open(&file);
        out.and_then(|mut f| f.write_all(text.as_bytes())).with_context(|| format!("append to {}", Path::new(&file).display()))?;
    }
    Ok(())
}

/// `audit`: runs `command`, with its output on stdout and in the report, then the `result=` line and, when nothing is known
/// about the dependencies, an `::error` line that says why. The result is written for a report that can't be opened too: a
/// later job that reads it must not take that for a clean one.
fn audit_cmd(report: Option<PathBuf>, command: &[OsString]) -> anyhow::Result<ExitCode> {
    let line = command.iter().map(|arg| escaped(&arg.to_string_lossy())).collect::<Vec<_>>().join(" ");
    let report = report.or_else(|| std::env::var_os("REPORT").map(PathBuf::from)).filter(|path| !path.as_os_str().is_empty());
    let opened = report.map(|path| {
        let file = std::fs::OpenOptions::new().append(true).create(true).open(&path);
        file.and_then(|mut file| writeln!(file, "+ {line}").map(|()| file)).map_err(|e| format!("append to {}: {e}", path.display()))
    });
    let mut out = std::io::stdout();
    let audit = match opened.transpose() {
        Err(why) => audit::Audit { outcome: audit::Outcome::Broken, why },
        Ok(mut file) => {
            // What is lost here is lost for the command's output too, which says so.
            let _ = writeln!(out, "+ {line}");
            let mut copies: Vec<&mut dyn Write> = vec![&mut out];
            copies.extend(file.as_mut().map(|file| file as &mut dyn Write));
            audit::run(command, &mut copies)
        }
    };
    let result = format!("result={}\n", audit.outcome.word());
    append_output(&result)?;
    out.write_all(result.as_bytes()).context("write to stdout")?;
    if audit.outcome == audit::Outcome::Broken {
        writeln!(out, "::error title=audit::{}", audit::message(&format!("{}: {line}", audit.why))).context("write to stdout")?;
    }
    Ok(ExitCode::from(audit.outcome.code()))
}

/// `flaky`: a warning on stdout for each test of the report that passed only on retry, and a list in the file
/// `$GITHUB_STEP_SUMMARY` names, else on stdout. A report that isn't there says nothing about the tests, so it is an error.
fn flaky_cmd(junit: &Path, fail: bool) -> anyhow::Result<ExitCode> {
    let text = std::fs::read_to_string(junit).with_context(|| format!("read {}", junit.display()))?;
    let tests = flaky::tests(&text).with_context(|| format!("{}", junit.display()))?;
    if tests.is_empty() {
        println!("no flaky tests");
        return Ok(ExitCode::SUCCESS);
    }
    let summary = std::env::var_os("GITHUB_STEP_SUMMARY").filter(|path| !path.is_empty()).map(PathBuf::from);
    append_summary(&flaky::summary(&tests), summary.as_deref())?;
    print!("{}", flaky::warnings(&tests));
    let fail = fail || std::env::var("FLAKY_FAIL").is_ok_and(|value| value == "1");
    Ok(if fail { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

/// `dispatch`: sends the event of `request`, with its jobs and the ref `at`, when the workflows in `dir` take it; without a
/// `request`, prints what they take.
fn dispatch_cmd(request: Option<(&str, &str)>, at: String, repo: Option<String>, dir: &Path) -> anyhow::Result<ExitCode> {
    let files = workflow_files(dir)?;
    let texts = files.iter().map(|(name, _, text)| (name.as_str(), text.as_str())).collect();
    let table = workflows::dispatch::Table::read(&texts).with_context(|| format!("{}", dir.display()))?;
    let Some((event, jobs)) = request else {
        for line in table.lines() {
            println!("{}", escaped(&line));
        }
        return Ok(ExitCode::SUCCESS);
    };
    if let Some(doubt) = table.check(event, jobs)? {
        eprintln!("ci-verdict dispatch: {}", escaped(&doubt));
    }
    ensure!(!at.is_empty(), "the ref is empty");
    // GitHub checks out no short name of a commit.
    let short = (7..40).contains(&at.len()) && at.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let at = if short { commit(Path::new("."), &at).unwrap_or(at) } else { at };
    let repo = repo_or_origin(repo)?;
    fetch::dispatch(&repo, event, jobs, &at)?;
    let server = flag_or_env(None, "GITHUB_SERVER_URL").unwrap_or_else(|| "https://github.com".to_owned());
    println!("dispatched {event} jobs={jobs} ref={} on {repo}", escaped(&at));
    println!("runs: {server}/{repo}/actions?query=event%3Arepository_dispatch");
    Ok(ExitCode::SUCCESS)
}

/// `stale-base`: `src/stale.rs` judges, and `gh` reads and writes.
fn stale_base_cmd(command: StaleBaseCmd) -> anyhow::Result<ExitCode> {
    let github = |shared: StaleBaseShared, token: Option<String>| {
        let repo = gate_value(shared.repo, &["REPO", "GITHUB_REPOSITORY"]).context("missing --repo ($REPO, $GITHUB_REPOSITORY)")?;
        ensure!(is_repo(&repo), "`{}` is not OWNER/REPO", escaped(&repo));
        let workflow = gate_value(shared.workflow, &["WORKFLOW"]).unwrap_or_else(|| "ci.yml".to_owned());
        let branch = gate_value(shared.branch, &["BRANCH"]).unwrap_or_else(|| "main".to_owned());
        anyhow::Ok((fetch::Stale { repo, workflow, branch, token }, shared.job))
    };
    let run_id = |id: String| id.trim().parse::<u64>().with_context(|| format!("`{}` is not a run id", escaped(&id)));
    let set = |name: &str| std::env::var(name).is_ok_and(|value| value == "1");
    match command {
        StaleBaseCmd::Explain { sha, base, run, shared } => {
            let sha = gate_value(sha, &["SHA", "GITHUB_SHA"]).context("missing --sha ($SHA, $GITHUB_SHA)")?;
            let run = run_id(gate_value(run, &["RUN_ID", "GITHUB_RUN_ID"]).context("missing --run ($RUN_ID, $GITHUB_RUN_ID)")?)?;
            let (github, job) = github(shared, None)?;
            let base = stale::tested_base(&github, &sha, gate_value(base, &["BASE_SHA"]).as_deref())?;
            // First, so that `refresh` has it when the rest can't be read.
            print!("{}", stale::notice(&base));
            let text = stale::explain(&github, run, &base, &job)?;
            if !text.is_empty() {
                let summary = std::env::var_os("GITHUB_STEP_SUMMARY").filter(|path| !path.is_empty()).map(PathBuf::from);
                append_summary(&text, summary.as_deref())?;
            }
            Ok(ExitCode::SUCCESS)
        }
        StaleBaseCmd::Refresh { run, dry_run, comment_only, shared } => {
            let run = gate_value(run, &["RUN_ID"]).map(run_id).transpose()?;
            let (github, job) = github(shared, gate_value(None, &["WRITE_TOKEN"]))?;
            let mode = stale::Mode { dry: dry_run || set("DRY_RUN"), comment_only: comment_only || set("COMMENT_ONLY") };
            let refreshed = stale::refresh(&github, run, &job, mode)?;
            for line in &refreshed.lines {
                println!("{line}");
            }
            Ok(if refreshed.failed { ExitCode::from(2) } else { ExitCode::SUCCESS })
        }
        StaleBaseCmd::FailedTests { junit } => {
            let text = std::fs::read_to_string(&junit).with_context(|| format!("read {}", junit.display()))?;
            let tests = flaky::failed(&text).with_context(|| format!("{}", junit.display()))?;
            print!("{}", if tests.is_empty() { "no failed tests\n".to_owned() } else { stale::annotations(&tests) });
            Ok(ExitCode::SUCCESS)
        }
    }
}

type RunJobs = (walltime::Run, Vec<walltime::Job>);

/// The runs in `dir`, saved from GitHub's answers.
fn saved_runs(dir: &Path) -> anyhow::Result<Vec<RunJobs>> {
    fn read<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Vec<T>> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        walltime::listed(&text).with_context(|| format!("{}", path.display()))
    }
    let runs = read::<walltime::Run>(&dir.join("runs.json"))?;
    runs.into_iter().map(|run| read(&dir.join(format!("jobs-{}.json", run.id))).map(|jobs| (run, jobs))).collect()
}

/// The successful runs of `pulls`, or the newest `limit`, or all `since` a day, with their jobs.
fn live_runs(repo: &str, workflow: &str, pulls: &[u64], limit: usize, since: Option<&str>) -> anyhow::Result<Vec<RunJobs>> {
    const LISTED: usize = 1000;
    let mut runs = Vec::new();
    if let Some(day) = since {
        walltime::seconds(&format!("{day}T00:00:00Z")).with_context(|| format!("--since {}: not a day like 2026-12-01", escaped(day)))?;
        runs = fetch::pull_request_runs(repo, workflow, &format!("&created=%3E%3D{day}"), LISTED)?;
        if runs.len() == LISTED {
            eprintln!("ci-verdict wall-time: only the newest {LISTED} runs since {day}: GitHub lists no more");
        }
    } else if pulls.is_empty() {
        runs = fetch::pull_request_runs(repo, workflow, "", limit)?;
    }
    for &pull in pulls {
        let head = fetch::pull_head(repo, pull)?;
        let found = fetch::pull_request_runs(repo, workflow, &format!("&head_sha={head}"), LISTED)?;
        if found.is_empty() {
            eprintln!("ci-verdict wall-time: #{pull} has no successful run of {} at its head", escaped(workflow));
        }
        runs.extend(found);
    }
    // One `gh` for each run, eight at a time.
    let mut jobs = Vec::with_capacity(runs.len());
    for some in runs.chunks(8) {
        std::thread::scope(|scope| {
            let asked: Vec<_> = some.iter().map(|run| scope.spawn(|| fetch::job_times(repo, run.id))).collect();
            for answer in asked {
                jobs.push(answer.join().map_err(|_| anyhow::anyhow!("reading the jobs of a run ended early"))??);
            }
            anyhow::Ok(())
        })?;
    }
    Ok(runs.into_iter().zip(jobs).collect())
}

/// `wall-time`: the report of `runs`, whose job `last` ends the wait. One without it finished is left out, which is said.
fn wall_time_cmd(runs: &[RunJobs], last: &str, json: bool) -> anyhow::Result<ExitCode> {
    let mut reports = Vec::new();
    for (run, jobs) in runs {
        match walltime::report(run, jobs, last).with_context(|| format!("run {}", run.id))? {
            Some(report) => reports.push(report),
            None => eprintln!("ci-verdict wall-time: run {} is left out: it has no finished job {}", run.id, escaped(last)),
        }
    }
    ensure!(!reports.is_empty(), "no run with a finished job {}", escaped(last));
    if json {
        println!("{}", serde_json::to_string_pretty(&walltime::as_json(&reports))?);
    } else {
        print!("{}", walltime::table(&reports));
    }
    Ok(ExitCode::SUCCESS)
}

/// The repository to ask GitHub about: the flag, else `$GH_REPO`, else the remote `origin`.
fn repo_or_origin(repo: Option<String>) -> anyhow::Result<String> {
    let repo = match flag_or_env(repo, "GH_REPO") {
        Some(repo) => repo,
        None => origin_repo(&git_out(Path::new("."), &["remote", "get-url", "origin"]).context("no --repo, no $GH_REPO")?)?,
    };
    ensure!(is_repo(&repo), "`{}` is not OWNER/REPO", escaped(&repo));
    Ok(repo)
}

/// Whether `repo` is written as `OWNER/REPO`.
fn is_repo(repo: &str) -> bool {
    let part =
        |part: &str| !matches!(part, "" | "." | "..") && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    repo.split_once('/').is_some_and(|(owner, name)| part(owner) && part(name))
}

/// The `OWNER/REPO` that the URL of a remote ends with: `https://host/OWNER/REPO.git`, `git@host:OWNER/REPO`. The URL can hold
/// a token, so an error doesn't show it.
fn origin_repo(url: &str) -> anyhow::Result<String> {
    let url = url.trim().trim_end_matches('/');
    let path = url.strip_suffix(".git").unwrap_or(url);
    let mut parts = path.rsplit(['/', ':']);
    let repo = parts.next().zip(parts.next()).map(|(name, owner)| format!("{owner}/{name}"));
    repo.filter(|repo| is_repo(repo)).context("the URL of the remote origin doesn't end with OWNER/REPO: give --repo")
}

/// `pin`: an error is a workflow command, so that it shows on the release run.
fn pin_cmd(version: &str, release: &str, dist: &Path) -> ExitCode {
    let Err(e) = pin_commit(version, release, dist) else { return ExitCode::SUCCESS };
    eprintln!("::error::ci-verdict pin: {}", audit::message(&format!("{e:#}")));
    ExitCode::from(2)
}

fn pin_commit(version: &str, release: &str, dist: &Path) -> anyhow::Result<()> {
    let plain = !version.is_empty() && version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
    ensure!(plain, "`{}` is not a version", escaped(version));
    ensure!(pin::is_sha(release), "`{}` is not a full commit id", escaped(release));
    let repo = flag_or_env(None, "GITHUB_REPOSITORY").context("$GITHUB_REPOSITORY is not set")?;
    ensure!(is_repo(&repo), "`{}` is not OWNER/REPO", escaped(&repo));
    let tagged = match pin::tagged(version, fetch::version_refs(&repo, version)?)? {
        None => None,
        Some(pin::Tagged::Commit(sha)) => Some(sha),
        Some(pin::Tagged::Tag(object)) => Some(pin::peel(version, fetch::tag_object(&repo, &object)?)?),
    };
    let commit = fetch::commit(&repo, release)?;
    let rendered = pin::render(version, dist, &fetch::binary_json(&repo, release)?)?;
    let sha = if let Some(sha) = tagged {
        let on = fetch::commit(&repo, &sha)?;
        let trees = (fetch::tree(&repo, &on.tree.sha)?, fetch::tree(&repo, &commit.tree.sha)?);
        pin::reusable(&on, &commit, trees, &fetch::binary_json(&repo, &sha)?, &rendered)
            .with_context(|| format!("the tag v{version} is on {sha}, which can't be this release's"))?;
        println!("tag v{version} is already on {sha}, the pinning commit of {release}");
        sha
    } else {
        let sha = fetch::commit_binary_json(&repo, &commit, &rendered, &format!("Pin ci-verdict {version} in binary.json"))?;
        println!("pinning commit {sha} of {release} made for v{version}");
        sha
    };
    append_output(&format!("sha={sha}\n"))
}

/// `kani`: the harness crates the event runs, as one `kani=<crates>` line on stdout and in `$GITHUB_OUTPUT`.
/// A pull request and the merge queue run none, a dispatch runs every harness, and a push classifies its diff;
/// `--paths` classifies its list whatever the event. [`kani_changed`] classifies.
fn kani_cmd(
    base: Option<String>,
    head: Option<String>,
    paths: Option<PathBuf>,
    all: bool,
    event: Option<String>,
    path: PathBuf,
) -> anyhow::Result<ExitCode> {
    let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let settings = Settings::parse(&text).with_context(|| format!("{}", path.display()))?;
    let mut crates = Crates { config: &path, head: head.as_deref(), read: None };
    let find = |check: &str, named: &[String]| if all { Ok(vec![PathBuf::new()]) } else { crates.find(check, named) };
    let config = Config::with_crates(settings, find).with_context(|| format!("{}", path.display()))?;
    // The work tree is needed whatever the event; the scan of harness crates only when the event can run one.
    kani_top()?;
    let event = flag_or_env(event, "EVENT").unwrap_or_default();
    let selected = if all || (paths.is_none() && event.ends_with("_dispatch")) {
        harness_crates_at(head.as_deref())?
    } else if paths.is_some() || event == "push" {
        kani_changed(&config, &path, paths.as_deref(), base.as_deref(), head.as_deref())?
    } else {
        kani::Harnesses::default()
    };
    let line = format!("kani={}\n", selected.names.join(" "));
    append_output(&line)?;
    print!("{line}");
    let absent: Vec<String> = selected.absent.into_iter().filter(|name| selected.names.contains(name)).collect();
    if !absent.is_empty() {
        eprintln!("ci-verdict: kani: {}", escaped(&not_checked_out(&absent)));
    }
    Ok(ExitCode::SUCCESS)
}

/// The harness crates that a change needs: every one where `plan` would run everything, and also where a strict config
/// makes it refuse the change, and always those that are links. It judges the files that `plan` judges, but scopes no workflow change to a job.
fn kani_changed(
    config: &Config,
    path: &Path,
    paths: Option<&Path>,
    base: Option<&str>,
    head: Option<&str>,
) -> anyhow::Result<kani::Harnesses> {
    let every = harness_crates_at(head)?;
    let own = in_work_tree(path)?;
    let is_own = |p: &String| own.iter().any(|own| own.starts_with(p));
    let changed = match compare(paths, base, head, &is_own)? {
        Compared::Files { changed, unsure, .. } if everything(&changed, unsure, &is_own).is_none() => changed,
        Compared::Everything(_) | Compared::Files { .. } => return Ok(every),
    };
    let mut steps = config.steps(&changed);
    // `plan` spends steps on this too, so it can run out of them where a list alone wouldn't.
    if config.strict() && !uncovered(&mut steps, changed.clone(), &is_own).is_ok_and(|none| none.is_empty()) {
        return Ok(every);
    }
    let mut needed = steps.kani_crates(&changed, &every.names);
    // As `run_linked` for `plan`.
    let linked: Vec<String> = every.linked.iter().filter(|name| !needed.contains(name)).cloned().collect();
    needed.extend(linked);
    Ok(kani::Harnesses { names: needed, ..every })
}

/// The top of the work tree, where the harness crates live.
fn kani_top() -> anyhow::Result<PathBuf> {
    work_tree().ok().flatten().context("`kani` needs a work tree")
}

/// The crates with Kani harnesses at `head`: in the checkout when `head` is none or has the checkout's tree, else in the
/// tree of `head`, read from git, as `contains` reads it.
fn harness_crates_at(head: Option<&str>) -> anyhow::Result<kani::Harnesses> {
    /// Links to folders that are followed: each costs a run of git.
    const MAX_LINKS: usize = 100;
    let top = kani_top()?;
    match head {
        Some(head) if !is_checkout(head)? => {
            let out = git_in(&top, &["ls-tree", "-r", "-z", "--full-tree", "--end-of-options", head, "crates", "apps"])?;
            ensure!(out.status.success(), "git ls-tree: {}", String::from_utf8_lossy(&out.stderr).trim());
            let entries = blobs::parse_ls_tree(&out.stdout)?;
            let mut blobs = blobs::Blobs::start(&top)?;
            let (mut links, mut followed) = (None, 0);
            let target = |path: &str, only_src: bool| {
                let (tree, git) = match &mut links {
                    Some(links) => links,
                    none => none.insert((tree_of(head)?, blobs::Blobs::links(&top)?)),
                };
                let Some(folder) = git.target(tree, path)? else { return Ok(None) };
                followed += 1;
                ensure!(followed <= MAX_LINKS, "more than {MAX_LINKS} links to folders");
                let only = if only_src { &["src"][..] } else { &[] };
                // Without a `--`: after `--end-of-options` git takes it for a path, and lists only that.
                let out = git_in(&top, &[&["ls-tree", "-r", "-z", "--full-tree", "--end-of-options", &folder][..], only].concat())?;
                ensure!(out.status.success(), "git ls-tree: {}", String::from_utf8_lossy(&out.stderr).trim());
                blobs::parse_ls_tree(&out.stdout).map(Some)
            };
            // A file that isn't UTF-8 holds no harness, as in the checkout.
            kani::harness_crates_in_tree(entries, target, |oid| Ok(blobs.read(oid, None)?.and_then(|bytes| String::from_utf8(bytes).ok())))
        }
        _ => {
            let out = git_in(&top, &["ls-files", "-s", "-z", "--", "crates", "apps"])?;
            ensure!(out.status.success(), "git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
            // A submodule that is checked out has a `.git`. Without one, what else is in the folder isn't the submodule's.
            let mut absent = blobs::submodules_in_index(&out.stdout)?;
            absent.retain(|path| !top.join(path).join(".git").exists());
            kani::harness_crates(&top, &absent)
        }
    }
}

/// The id of the tree of `rev`.
fn tree_of(rev: &str) -> anyhow::Result<String> {
    let out = git(&["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{tree}}")])?;
    ensure!(out.status.success(), "git rev-parse: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Whether `rev` has the tree of the checkout's commit.
fn is_checkout(rev: &str) -> anyhow::Result<bool> {
    let tree = |commit: &str| git(&["rev-parse", "--verify", "--end-of-options", &format!("{commit}^{{tree}}")]);
    let (asked, here) = (tree(rev)?, tree("HEAD")?);
    ensure!(asked.status.success(), "git rev-parse: {}", String::from_utf8_lossy(&asked.stderr).trim());
    Ok(here.status.success() && asked.stdout == here.stdout)
}

/// Whether GitHub takes `name` as the name of a step's output.
fn output_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Text that can't give the GitHub runner a command: control characters are written out, so a path can't start a new
/// line (`::cmd::`), and so is the older `##[cmd]`, which counts anywhere in a line.
fn escaped(text: &str) -> String {
    let text: String = text.chars().map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() }).collect();
    text.replace("##[", "##\\[")
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    serde_json::from_reader(std::io::BufReader::new(file)).with_context(|| format!("{}", path.display()))
}

/// Paths that differ between the two commits. A rename counts as both its paths, and a submodule counts even if
/// `.gitmodules` says to ignore it.
fn changed(base: &str, head: &str, more: &[&str]) -> anyhow::Result<Vec<String>> {
    let out = Command::new("git")
        .args(["diff", "--name-only", "--no-renames", "--no-relative", "--ignore-submodules=none", "-z"])
        .args(more)
        .args(["--end-of-options", base, head, "--"])
        .output()
        .context("start git")?;
    ensure!(out.status.success(), "git diff: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(split_nul(&out.stdout))
}

/// [`changed`] for each of these commits, every path once.
fn changed_since(bases: &[String], head: &str, more: &[&str]) -> anyhow::Result<Vec<String>> {
    let (mut all, mut seen) = (Vec::new(), BTreeSet::new());
    for base in bases {
        all.extend(changed(base, head, more)?.into_iter().filter(|path| seen.insert(path.clone())));
    }
    Ok(all)
}

/// The files that this git command names.
fn files(command: &[&str]) -> anyhow::Result<Vec<String>> {
    let out = git(command)?;
    ensure!(out.status.success(), "git {}: {}", command[0], String::from_utf8_lossy(&out.stderr).trim());
    Ok(split_nul(&out.stdout))
}

fn split_nul(nul_separated: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(nul_separated).split_terminator('\0').map(str::to_owned).collect()
}

/// An error that names the files a strict config has no rule for, if there are any.
fn all_covered(uncovered: &[String]) -> anyhow::Result<()> {
    const SHOWN: usize = 100;
    // The dash keeps a path from being the first thing on a line, where GitHub would look for a command.
    let mut list = String::new();
    for path in uncovered.iter().take(SHOWN) {
        list += &format!("\n- {}", escaped(path));
    }
    if uncovered.len() > SHOWN {
        list += &format!("\nand {} more", uncovered.len() - SHOWN);
    }
    let n = match uncovered.len() {
        0 => return Ok(()),
        1 => "1 file has".to_owned(),
        n => format!("{n} files have"),
    };
    anyhow::bail!("the config is strict and {n} no rule; add a pattern to a check's `paths`, `full` or `nothing`:{list}")
}

/// `file` as `changed` would name it: as given, with its directory resolved, and what it points to if it's a link. Empty
/// when it isn't in the work tree: elsewhere, a pipe, or a repository without one.
fn in_work_tree(file: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let Some(root) = work_tree()? else {
        return Ok(Vec::new());
    };
    let dir = file.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let resolved = dir.canonicalize().map(|dir| dir.join(file.file_name().unwrap_or_default()));
    // On Linux a pipe resolves to a path that doesn't exist.
    let names = [std::path::absolute(file), resolved, file.canonicalize()];
    Ok(names.into_iter().flatten().filter_map(|p| p.strip_prefix(&root).ok().map(Path::to_owned)).collect())
}

/// The top of the work tree, if there is one.
fn work_tree() -> anyhow::Result<Option<PathBuf>> {
    if git(&["rev-parse", "--is-inside-work-tree"])?.stdout == b"false\n" {
        return Ok(None);
    }
    let out = git(&["rev-parse", "--show-toplevel"])?;
    ensure!(out.status.success(), "git rev-parse: {}", String::from_utf8_lossy(&out.stderr).trim());
    let root = String::from_utf8_lossy(&out.stdout);
    Path::new(root.trim_end_matches('\n')).canonicalize().context("resolve the work tree").map(Some)
}

/// `JOB=FILE`, with the file read.
fn read_log(arg: &str) -> anyhow::Result<red::Log> {
    let (job, file) = arg
        .split_once('=')
        .filter(|(job, file)| !job.is_empty() && !file.is_empty())
        .with_context(|| format!("--log {arg}: expected JOB=FILE"))?;
    let text = std::fs::read_to_string(file).with_context(|| format!("read {file}"))?;
    Ok(red::Log { job: job.to_owned(), file: file.to_owned(), text })
}

/// `changed` without the workflow files that are not inputs of the job asking, with those files and the
/// job: the job `$GITHUB_JOB` names, of the workflow `$GITHUB_WORKFLOW_REF` names, when it doesn't read
/// workflow files itself (`workflow_readers`). A file whose two versions can't be compared stays.
fn scope_workflow(changed: &[String], base: &str, head: &str, workflow_readers: &[String]) -> (Vec<String>, Vec<String>, String) {
    let job = std::env::var("GITHUB_JOB").unwrap_or_default();
    let workflow_ref = std::env::var("GITHUB_WORKFLOW_REF").unwrap_or_default();
    let (mut scoped, mut scoped_out, mut scoped_job) = (changed.to_vec(), Vec::new(), String::new());
    if job.is_empty() || workflow_readers.contains(&job) {
        return (scoped, scoped_out, scoped_job);
    }
    let named = workflow_ref.split('@').next().unwrap_or_default();
    for path in changed {
        if !path.starts_with(".github/workflows/") || !named.ends_with(&format!("/{path}")) {
            continue;
        }
        let (Some(old), Some(new)) = (git_show(base, path), git_show(head, path)) else {
            continue;
        };
        if let Some(touched) = workflows::jobs_touched(&old, &new)
            && !touched.contains(&job)
        {
            eprintln!("ci-verdict: {} changed outside job {}'s block and the blocks it needs: not its input", escaped(path), escaped(&job));
            scoped_out.push(path.clone());
            scoped_job.clone_from(&job);
        }
    }
    if !scoped_out.is_empty() {
        scoped.retain(|p| !scoped_out.contains(p));
    }
    (scoped, scoped_out, scoped_job)
}

/// The text of `path` in `rev`, or `None` when git can't give it (a workflow added or deleted).
fn git_show(rev: &str, path: &str) -> Option<String> {
    let out = Command::new("git").args(["show", &format!("{rev}:{path}")]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// The text of a changed file, for a check's `contains` substrings.
type Reader<'a> = Box<dyn Fn(&str) -> Option<String> + 'a>;

/// The changed files at `head` by name, for [`commit_reader`]: `None` for a name that two files have once it is made
/// UTF-8, so neither is read for the other.
type AtHead = (BTreeMap<String, Option<blobs::Entry>>, blobs::Blobs);

fn at_head(bases: &[String], head: &str) -> anyhow::Result<AtHead> {
    let mut named: BTreeMap<String, Option<blobs::Entry>> = BTreeMap::new();
    for base in bases {
        let out = Command::new("git")
            .args(["diff", "--raw", "-z", "--no-abbrev", "--no-renames", "--no-relative", "--ignore-submodules=none"])
            .args(["--end-of-options", base, head, "--"])
            .output()
            .context("start git")?;
        ensure!(out.status.success(), "git diff: {}", String::from_utf8_lossy(&out.stderr).trim());
        let mut one: BTreeMap<String, Option<blobs::Entry>> = BTreeMap::new();
        for entry in blobs::parse_raw_diff(&out.stdout)? {
            one.entry(entry.path.clone()).and_modify(|twice| *twice = None).or_insert(Some(entry));
        }
        // A file that differs from both commits is the same one in both lists.
        for (path, entry) in one {
            let known = named.entry(path).or_insert_with(|| entry.clone());
            if *known != entry {
                *known = None;
            }
        }
    }
    Ok((named, blobs::Blobs::start(Path::new("."))?))
}

/// Reads a changed file as it is at `head`, from git's object store, for a check's `contains` substrings: at most 1 MiB,
/// a larger, unreadable or non-UTF-8 file is `None`, and so is a link, a submodule, a Git LFS pointer, and all of them when
/// git can't say.
/// A file deleted at `head` is `Some("")`. Its object is found from the diff, so a name that isn't UTF-8 is read too.
fn commit_reader<'a>(bases: &'a [String], head: &'a str) -> impl Fn(&str) -> Option<String> + 'a {
    // Asked for once, on the first file read; `None` inside once git has failed.
    let state: RefCell<Option<Option<AtHead>>> = RefCell::new(None);
    move |path: &str| {
        let mut state = state.borrow_mut();
        let (named, blobs) = state.get_or_insert_with(|| at_head(bases, head).ok()).as_mut()?;
        let entry = named.get(path)?.as_ref()?;
        if entry.mode == "000000" {
            return Some(String::new());
        }
        if !entry.is_file() {
            return None;
        }
        let Ok(bytes) = blobs.read(&entry.oid, Some(1_048_576)) else {
            // Its answers can't be trusted after one went wrong.
            *state = Some(None);
            return None;
        };
        text_of(bytes?)
    }
}

/// A changed file's text, for `contains`: `None` when it isn't UTF-8, or is a Git LFS pointer to text that isn't here.
fn text_of(bytes: Vec<u8>) -> Option<String> {
    String::from_utf8(bytes).ok().filter(|text| !blobs::is_lfs_pointer(text))
}

/// Reads a changed file under `root`, for a check's `contains` substrings: at most 1 MiB, a larger or
/// unreadable file or a Git LFS pointer is `None`, a deleted (or never-there) one is `Some("")`, and without a work tree
/// everything is `None`. A file a sparse checkout leaves out is absent but not deleted, so it is `None`.
fn file_reader(root: Option<PathBuf>) -> impl Fn(&str) -> Option<String> {
    // What git tracks, asked for once, on the first file that isn't on disk; `None` inside once git has failed.
    let index: RefCell<Option<Option<There>>> = RefCell::new(None);
    move |path: &str| {
        let root = root.as_ref()?;
        let rel = Path::new(path);
        if rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            return None;
        }
        // Only a regular file is read: opening a fifo or device in its place would block the check.
        if let Ok(meta) = std::fs::metadata(root.join(rel))
            && !meta.is_file()
        {
            return None;
        }
        match File::open(root.join(rel)) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                if Read::by_ref(&mut file).take(1_048_577).read_to_end(&mut bytes).is_err() || bytes.len() > 1_048_576 {
                    return None;
                }
                text_of(bytes)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut index = index.borrow_mut();
                absent(index.get_or_insert_with(|| There::at(root.clone()).ok()).as_ref()?, path)
            }
            Err(_) => None,
        }
    }
}

/// A path that isn't on disk: `Some("")` when git knows it deleted, or never knew it, and `None` when git
/// tracks it there -- a sparse checkout took it, which proves nothing about its contents.
fn absent(there: &There, path: &str) -> Option<String> {
    if there.deleted.contains(path) {
        return Some(String::new());
    }
    if there.tracked.contains(path) {
        return None;
    }
    Some(String::new())
}

fn git(args: &[&str]) -> anyhow::Result<std::process::Output> {
    git_in(Path::new("."), args)
}

fn git_in(dir: &Path, args: &[&str]) -> anyhow::Result<std::process::Output> {
    Command::new("git").arg("-C").arg(dir).args(args).output().context("start git")
}

/// The full id of a commit.
fn commit(dir: &Path, rev: &str) -> anyhow::Result<String> {
    let out = git_in(dir, &["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{commit}}")])?;
    ensure!(out.status.success(), "unknown commit {rev}");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn is_ancestor(dir: &Path, base: &str, head: &str) -> anyhow::Result<bool> {
    let out = git_in(dir, &["merge-base", "--is-ancestor", base, head])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!("git merge-base: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// Notes on each merge what the failed jobs did on its pull request.
fn how_they_passed(
    dir: &Path,
    prs: &[prs::Pr],
    merges: &mut [red::Commit],
    head: &str,
    logs: &[red::Log],
    changes: &red::Changes,
    compile: &compile::Compile,
) -> anyhow::Result<()> {
    let jobs = red::by_job(logs);
    for (job, _) in &jobs {
        ensure!(prs::knows(prs, job), "no pull request has a check named `{}`", escaped(job));
    }
    ensure!(merges.iter().any(|m| prs::merged_as(prs, &m.sha).is_some()), "no pull request is in the range, so list more of them");
    let mut oldest: Option<&str> = None;
    for pr in merges.iter().filter_map(|m| prs::merged_as(prs, &m.sha)) {
        for (_, ran) in jobs.iter().flat_map(|(job, _)| pr.ran(job)) {
            if let prs::Ran::Passed(started) = ran {
                ensure!(prs::is_time(started), "pull request {}: a check that passed has no start time", pr.number);
                oldest = Some(oldest.map_or(started, |o| o.min(started)));
            }
        }
    }
    let main = oldest.map(|time| landed(dir, head, time)).transpose()?.unwrap_or_default();
    let functions = |logs: &Vec<&red::Log>| logs.iter().flat_map(|log| red::failed_functions(&log.text)).collect::<BTreeSet<_>>();
    let failed: Vec<Vec<String>> = jobs.iter().map(|(_, logs)| functions(logs).into_iter().collect()).collect();
    let order: Vec<String> = merges.iter().map(|m| m.sha.clone()).collect();
    for (at, merge) in merges.iter_mut().enumerate() {
        let Some(pr) = prs::merged_as(prs, &merge.sha) else {
            merge.notes.push("not the merge of a pull request in the list".to_owned());
            continue;
        };
        for (i, ((name, _), failed)) in jobs.iter().zip(&failed).enumerate() {
            let ran = pr.ran(name);
            if ran.is_empty() {
                merge.notes.push(format!("pull request {} has no check named `{name}`", pr.number));
            }
            let several = ran.len() > 1;
            for (workflow, ran) in ran {
                let job = if several { format!("`{name}` of {}", escaped(workflow)) } else { format!("`{name}`") };
                let what = match ran {
                    prs::Ran::Ended("") => "hadn't finished".to_owned(),
                    prs::Ran::Ended(how) => format!("didn't pass ({})", escaped(&how.to_lowercase())),
                    prs::Ran::Passed(started) => {
                        let missed = prs::missed(prs, &main, &merge.sha, started);
                        let mut what = format!("passed {}", prs::age(&missed));
                        // The merges that its run was too early for, newest first.
                        for sha in order[..at].iter().map(String::as_str).chain(missed) {
                            let names = red::added_only(changes, failed, sha);
                            if !names.is_empty() {
                                what += &format!(", before `{}` added {}", red::short(sha), red::functions(&names));
                            }
                            let names = compile.logs.get(i).map_or_else(Vec::new, |errors| compile::changed_names(&errors.blames, sha));
                            if !names.is_empty() {
                                let list = compile::names_list(&names);
                                what += &format!(
                                    ", before `{}` may have changed a definition of {list}, which a compile error quotes",
                                    red::short(sha)
                                );
                            }
                        }
                        what
                    }
                };
                merge.notes.push(format!("on pull request {}, {job} {what}", pr.number));
            }
        }
    }
    Ok(())
}

/// How the merges after `base` up to `head` changed the functions in `names`.
fn changed_functions(dir: &Path, base: &str, head: &str, names: &[String]) -> anyhow::Result<red::Changes> {
    if names.is_empty() {
        return Ok(red::Changes::new());
    }
    // Not the names: git refuses a pattern with a few thousand of them.
    let patches = patches(dir, base, head, "fn +[A-Za-z0-9_]")?;
    Ok(red::changes(&patches, &names.iter().cloned().collect()))
}

/// How the merges after `base` up to `head` changed the definitions of `names`: of items, and of what may be a variant or a
/// field.
fn changed_definitions(dir: &Path, base: &str, head: &str, names: &BTreeSet<String>) -> anyhow::Result<(red::Moves, red::Moves)> {
    let words = names.iter().cloned().collect::<Vec<_>>().join("|");
    let patches = patches(dir, base, head, &format!("(^|[^A-Za-z0-9_])({words})([^A-Za-z0-9_]|$)"))?;
    let names: std::collections::HashSet<String> = names.iter().cloned().collect();
    Ok((red::moves_by(&patches, &names, compile::item), red::moves_by(&patches, &names, compile::member)))
}

/// The patches of the Rust files that the merges after `base` up to `head` changed, for the lines that match `pattern`.
fn patches(dir: &Path, base: &str, head: &str, pattern: &str) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["log", "--first-parent", "--diff-merges=first-parent", "--no-show-signature", "--format=commit %H"])
        .args(["--unified=0", "--no-ext-diff", "--no-textconv", "--no-color", "--no-relative", "-O/dev/null"])
        .args(["--extended-regexp", &format!("-G{pattern}"), "--end-of-options", &format!("{base}..{head}"), "--", ":(top)*.rs"])
        // In a partial clone, do without rather than use the network.
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .context("start git")?;
    ensure!(out.status.success(), "git log: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The compile errors of `logs`, tied to the merges after `base`: the one that last changed the line of each, as of
/// `logged_at`, and the ones that changed a definition of a name it quotes.
fn compile_errors(
    dir: &Path,
    base: &str,
    head: &str,
    logged_at: Option<String>,
    merges: &[red::Commit],
    logs: &[red::Log],
) -> compile::Compile {
    // The empty line ends an error that the log before it stops in.
    let joined = |logs: &[&red::Log]| logs.iter().map(|log| log.text.as_str()).collect::<Vec<_>>().join("\n\n");
    let parsed: Vec<_> = red::by_job(logs).iter().map(|(_, logs)| compile::diagnostics(&joined(logs))).collect();
    let names: BTreeSet<String> = parsed.iter().flat_map(|(found, _)| found).flat_map(|d| d.names.iter().cloned()).collect();
    let definitions = if names.is_empty() {
        Some(Default::default())
    } else {
        changed_definitions(dir, base, head, &names)
            .inspect_err(|e| eprintln!("ci-verdict: can't tell which merges define what a compile error quotes: {e:#}"))
            .ok()
    };
    let order: Vec<String> = merges.iter().map(|m| m.sha.clone()).collect();
    let after_base = logged_at.as_deref().is_some_and(|at| matches!(is_ancestor(dir, base, at), Ok(true)));
    // Blame would pass the lines of those commits on to an older one, which isn't the merge that changed them.
    let ignoring = git_in(dir, &["config", "--get-all", "blame.ignoreRevsFile"]).is_ok_and(|out| out.status.success());
    let line_of = |place: &compile::Place, source: Option<&str>| match place {
        compile::Place::Missing => compile::Origin::Unknown(compile::NO_PLACE),
        compile::Place::NotAFile => compile::Origin::Unknown(compile::NOT_A_FILE),
        compile::Place::Found { .. } if logged_at.is_none() => {
            compile::Origin::Unknown("the commit the log is from isn't known: give `--logged-at`")
        }
        compile::Place::Found { .. } if ignoring => compile::Origin::Unknown("`blame.ignoreRevsFile` is set, so blame would skip commits"),
        compile::Place::Found { .. } if !after_base => compile::Origin::Unknown("the commit the log is from isn't after the base"),
        compile::Place::Found { path, line } => blamed(dir, base, logged_at.as_deref().unwrap_or_default(), path, *line, source),
    };
    let logs = parsed
        .into_iter()
        .map(|(found, more)| {
            let blames = found
                .into_iter()
                .map(|diagnostic| {
                    let line = line_of(&diagnostic.place, diagnostic.source.as_deref());
                    let quoted = definitions.as_ref().map(|(items, members)| compile::named(&diagnostic.names, &order, items, members));
                    compile::Blame { diagnostic, line, named: quoted }
                })
                .collect();
            compile::Errors { blames, more }
        })
        .collect();
    compile::Compile { logged_at, logs }
}

/// Which merge last changed line `line` of `path` as of `at`, going by the first parents after `base`. Only if the line git
/// blames reads as the line rustc showed (`source`): a log from a job in a subfolder, or from another commit than `at`, has
/// the numbers of other files.
fn blamed(dir: &Path, base: &str, at: &str, path: &str, line: u32, source: Option<&str>) -> compile::Origin {
    let range = format!("{line},{line}");
    let out = git_in(dir, &["blame", "--first-parent", "--porcelain", "-L", &range, at, &format!("^{base}"), "--", path]);
    let Ok(out) = out.map_err(|e| eprintln!("ci-verdict: {e:#}")) else {
        return compile::Origin::Unknown("git couldn't be run");
    };
    if !out.status.success() {
        return compile::Origin::Unknown("the file or the line isn't in the repository at that commit");
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // The header ends where the line of the file starts, with a tab.
    let header: Vec<&str> = text.lines().take_while(|l| !l.starts_with('\t')).collect();
    let sha = header
        .first()
        .and_then(|l| l.split(' ').next())
        .filter(|sha| [40, 64].contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()));
    let file_line = text.lines().find_map(|l| l.strip_prefix('\t'));
    let said = source.zip(file_line).map(|(shown, file)| compile::compare(shown, file));
    match sha {
        None => compile::Origin::Unknown("git blame said something unexpected"),
        Some(_) if source.is_none() => compile::Origin::Unknown(compile::NO_SOURCE),
        Some(_) if said.is_none() => compile::Origin::Unknown("git blame said something unexpected"),
        Some(_) if said == Some(compile::Line::Empty) => compile::Origin::Unknown(compile::EMPTY_SOURCE),
        Some(_) if said == Some(compile::Line::Cut) => compile::Origin::Unknown(compile::CUT_SOURCE),
        Some(_) if said != Some(compile::Line::Same) => compile::Origin::Unknown(compile::OTHER_SOURCE),
        Some(_) if header.contains(&"boundary") => compile::Origin::Unchanged,
        Some(sha) => compile::Origin::Merge(sha.to_ascii_lowercase()),
    }
}

/// The commits on main up to `head` that landed after `time`, newest first.
fn landed(dir: &Path, head: &str, time: &str) -> anyhow::Result<Vec<prs::Landed>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["log", "--first-parent", "--no-show-signature", "--date=format-local:%Y-%m-%dT%H:%M:%SZ", "--format=%H %cd"])
        .args([&format!("--after={time}"), "--end-of-options", head])
        .env("TZ", "UTC")
        .output()
        .context("start git")?;
    ensure!(out.status.success(), "git log: {}", String::from_utf8_lossy(&out.stderr).trim());
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(sha, time)| prs::Landed { sha: sha.to_owned(), time: time.to_owned() })
        .collect())
}

/// The merges after `base` up to `head`, newest first.
fn merges(dir: &Path, base: &str, head: &str) -> anyhow::Result<Vec<red::Commit>> {
    let out = git_in(
        dir,
        &["log", "--first-parent", "--no-show-signature", "-z", "--format=%H%x1f%s", "--end-of-options", &format!("{base}..{head}")],
    )?;
    ensure!(out.status.success(), "git log: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout)
        .split_terminator('\0')
        .filter_map(|entry| entry.split_once('\x1f'))
        .map(|(sha, subject)| red::Commit { sha: sha.to_owned(), subject: subject.to_owned(), notes: Vec::new() })
        .collect())
}
