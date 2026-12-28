//! What GitHub knows about a red run: its failed jobs and their logs, the green pushes before it, the merged pull
//! requests, and a clone with the history. It reads them with the authenticated `gh` command, which holds the token: no
//! HTTP, and the token never on a command line. No report: `src/red.rs` has that.
//!
//! Every function answers with what it read, or an error that names what it asked for. Only a log can be gone without
//! stopping the report, so that is `Option` and the caller says what it left out.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, ensure};
use serde::Deserialize;

use crate::prs::Pr;
use crate::{pin, stale, walltime};

/// A job of the run.
pub(crate) struct Job {
    pub(crate) id: u64,
    pub(crate) name: String,
}

/// What `gh` printed, or an error that names what it asked for.
fn gh(args: &[&str], asked: &str) -> anyhow::Result<String> {
    gh_as(None, args, asked)
}

/// The same, with `token` in place of the one `gh` has. It goes through the environment, as an argument could be read by any
/// process.
fn gh_as(token: Option<&str>, args: &[&str], asked: &str) -> anyhow::Result<String> {
    let mut command = Command::new("gh");
    if let Some(token) = token {
        command.env("GH_TOKEN", token);
    }
    let out = command.args(args).output().with_context(|| format!("start gh to read {asked}"))?;
    ensure!(out.status.success(), "gh can't read {asked}: {}", said(&out.stderr));
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Every page of the list at `url`, or an error that names what was asked for.
fn pages<T: serde::de::DeserializeOwned>(url: &str, asked: &str) -> anyhow::Result<Vec<T>> {
    let text = gh(&["api", "--paginate", url], asked)?;
    // `--paginate` prints one JSON value for each page, back to back.
    let pages = serde_json::Deserializer::from_str(&text).into_iter().collect::<Result<_, _>>();
    pages.with_context(|| format!("gh: {asked} isn't what `gh api` prints"))
}

/// The one answer at `url`.
fn answer<T: serde::de::DeserializeOwned>(url: &str, asked: &str) -> anyhow::Result<T> {
    let text = gh(&["api", url], asked)?;
    serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))
}

/// The first line of what a command said, cut short: a whole log would hide the message.
fn said(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let first = text.trim().lines().next().unwrap_or_default();
    let short: String = first.chars().take(300).collect();
    if short.len() < first.len() { format!("{short}…") } else { short }
}

/// The jobs that failed, were cancelled, or ran out of time. The job that runs this has no conclusion yet.
pub(crate) fn failed_jobs(repo: &str, run: u64) -> anyhow::Result<Vec<Job>> {
    const FAILED: &str =
        r#".jobs[] | select(.conclusion == "failure" or .conclusion == "timed_out" or .conclusion == "cancelled") | "\(.id) \(.name)""#;
    let url = format!("repos/{repo}/actions/runs/{run}/jobs?per_page=100");
    let asked = format!("the failed jobs of run {run} in {repo}");
    let text = gh(&["api", "--paginate", &url, "--jq", FAILED], &asked)?;
    let mut jobs = Vec::new();
    // A name can hold a space, and an answer that isn't `ID NAME` is one we can't read.
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (id, name) = line.split_once(' ').with_context(|| format!("gh: `{}` is not a job of run {run}", crate::escaped(line)))?;
        let id = id.parse().with_context(|| format!("gh: `{}` is not a job id", crate::escaped(id)))?;
        jobs.push(Job { id, name: name.to_owned() });
    }
    Ok(jobs)
}

/// The log of a job, or `None` when `gh` can't read it: one log that is gone is no reason to lose the report.
pub(crate) fn log(repo: &str, job: u64) -> anyhow::Result<Option<String>> {
    let url = format!("repos/{repo}/actions/jobs/{job}/logs");
    // An older `gh` has no `--allow-escape-sequences`, and needs none.
    for args in [&["api", "--allow-escape-sequences", url.as_str()][..], &["api", url.as_str()][..]] {
        let out = Command::new("gh").args(args).output().with_context(|| format!("start gh to read the log of job {job}"))?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
    }
    Ok(None)
}

/// The pushes to `branch` that `workflow` ran green, newest first.
pub(crate) fn green_pushes(repo: &str, workflow: &str, branch: &str) -> anyhow::Result<Vec<String>> {
    let url = format!("repos/{repo}/actions/workflows/{workflow}/runs?branch={branch}&event=push&status=success&per_page=100");
    let asked = format!("the green pushes of {workflow} to {branch} in {repo}");
    let text = gh(&["api", "--paginate", &url, "--jq", ".workflow_runs[].head_sha"], &asked)?;
    Ok(text.lines().map(str::trim).filter(|sha| !sha.is_empty()).map(str::to_owned).collect())
}

/// A run of a workflow, as `explain` needs it.
pub(crate) struct Run {
    pub(crate) name: String,
    pub(crate) workflow_id: u64,
    pub(crate) head_sha: String,
    pub(crate) created_at: String,
    pub(crate) head_branch: String,
    pub(crate) path: String,
    pub(crate) event: String,
    pub(crate) head_repository: String,
    pub(crate) html_url: String,
}

#[derive(Deserialize)]
struct RunJson {
    #[serde(default)]
    name: String,
    #[serde(default)]
    workflow_id: u64,
    #[serde(default)]
    head_sha: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    head_branch: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    head_repository: Option<HeadRepository>,
    #[serde(default)]
    html_url: String,
}

#[derive(Deserialize)]
struct HeadRepository {
    #[serde(default)]
    full_name: String,
}

/// The run `run` in `repo`.
pub(crate) fn run(repo: &str, run: u64) -> anyhow::Result<Run> {
    let url = format!("repos/{repo}/actions/runs/{run}");
    let asked = format!("run {run} in {repo}");
    let text = gh(&["api", &url], &asked)?;
    let raw: RunJson = serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    Ok(Run {
        name: raw.name,
        workflow_id: raw.workflow_id,
        head_sha: raw.head_sha,
        created_at: raw.created_at,
        head_branch: raw.head_branch,
        path: raw.path,
        event: raw.event,
        head_repository: raw.head_repository.map_or_default(|head| head.full_name),
        html_url: raw.html_url,
    })
}

/// A job of a run, with the labels it ran on and the steps it took.
pub(crate) struct RunJob {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) conclusion: Option<String>,
    pub(crate) labels: Vec<String>,
    pub(crate) steps: Vec<RunStep>,
}

/// A step of a job.
pub(crate) struct RunStep {
    pub(crate) name: String,
    pub(crate) conclusion: Option<String>,
}

#[derive(Deserialize)]
struct JobsJson {
    #[serde(default)]
    jobs: Vec<RunJobJson>,
}

#[derive(Deserialize)]
struct RunJobJson {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    steps: Vec<RunStepJson>,
}

#[derive(Deserialize)]
struct RunStepJson {
    #[serde(default)]
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
}

/// The jobs of run `run` in `repo`, as the run last reported them. One page, like the script's
/// read: a run with more than 100 jobs is beyond what `explain` is for.
pub(crate) fn run_jobs(repo: &str, run: u64) -> anyhow::Result<Vec<RunJob>> {
    let url = format!("repos/{repo}/actions/runs/{run}/jobs?per_page=100&filter=latest");
    let asked = format!("the jobs of run {run} in {repo}");
    let text = gh(&["api", &url], &asked)?;
    let raw: JobsJson = serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    Ok(raw
        .jobs
        .into_iter()
        .map(|job| RunJob {
            id: job.id,
            name: job.name,
            conclusion: job.conclusion,
            labels: job.labels,
            steps: job.steps.into_iter().map(|step| RunStep { name: step.name, conclusion: step.conclusion }).collect(),
        })
        .collect())
}

/// A successful run of a workflow, before a moment.
pub(crate) struct GreenRun {
    pub(crate) id: u64,
    pub(crate) head_sha: String,
    pub(crate) created_at: String,
}

/// The successful runs of workflow `workflow` on `branch` for `event`, created before `before`.
pub(crate) fn green_runs(repo: &str, workflow: u64, branch: &str, event: &str, before: &str) -> anyhow::Result<Vec<GreenRun>> {
    let url = format!(
        "repos/{repo}/actions/workflows/{workflow}/runs?branch={branch}&event={event}&status=success&created=%3C{before}&per_page=100"
    );
    let asked = format!("the successful {event} runs of workflow {workflow} in {repo}");
    let text = gh(&["api", &url], &asked)?;
    let raw: WorkflowRunsJson = serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    Ok(raw.workflow_runs.into_iter().map(|run| GreenRun { id: run.id, head_sha: run.head_sha, created_at: run.created_at }).collect())
}

#[derive(Deserialize)]
struct WorkflowRunsJson {
    #[serde(default)]
    workflow_runs: Vec<WorkflowRunJson>,
}

#[derive(Deserialize)]
struct WorkflowRunJson {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    head_sha: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    conclusion: Option<String>,
}

/// A pull request a commit came from.
pub(crate) struct Pull {
    pub(crate) number: u64,
    pub(crate) head_sha: String,
}

#[derive(Deserialize)]
struct PullJson {
    #[serde(default)]
    number: u64,
    #[serde(default)]
    head: Option<PullHead>,
}

#[derive(Deserialize)]
struct PullHead {
    #[serde(default)]
    sha: String,
}

/// The pull requests `sha` in `repo` is the merge of.
pub(crate) fn pulls_for_commit(repo: &str, sha: &str) -> anyhow::Result<Vec<Pull>> {
    let url = format!("repos/{repo}/commits/{sha}/pulls");
    let asked = format!("the pull requests of {sha} in {repo}");
    let text = gh(&["api", &url], &asked)?;
    let raw: Vec<PullJson> = serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    Ok(raw.into_iter().map(|pull| Pull { number: pull.number, head_sha: pull.head.map_or_default(|head| head.sha) }).collect())
}

/// The latest run of each workflow at a commit, as `explain` looks for a pull request's own run.
pub(crate) struct HeadRun {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) event: String,
    pub(crate) created_at: String,
}

/// The runs in `repo` whose head is `sha`.
pub(crate) fn runs_by_head_sha(repo: &str, sha: &str) -> anyhow::Result<Vec<HeadRun>> {
    let url = format!("repos/{repo}/actions/runs?head_sha={sha}&per_page=100");
    let asked = format!("the runs at {sha} in {repo}");
    let text = gh(&["api", &url], &asked)?;
    let raw: WorkflowRunsJson = serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    Ok(raw
        .workflow_runs
        .into_iter()
        .map(|run| HeadRun { id: run.id, name: run.name, event: run.event, created_at: run.created_at })
        .collect())
}

/// The merged pull requests into `branch`, as `gh pr list --json number,mergeCommit,statusCheckRollup` describes them.
pub(crate) fn merged_prs(repo: &str, branch: &str) -> anyhow::Result<Vec<Pr>> {
    const FIELDS: &str = "number,mergeCommit,statusCheckRollup";
    let asked = format!("the merged pull requests into {branch} in {repo}");
    let args = ["pr", "list", "--repo", repo, "--state", "merged", "--base", branch, "--limit", "60", "--json", FIELDS];
    let text = gh(&args, &asked)?;
    serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh pr list` prints"))
}

/// A workflow of a repository, by name and id.
pub(crate) struct Workflow {
    pub(crate) id: u64,
    pub(crate) name: String,
}

#[derive(Deserialize)]
struct WorkflowsJson {
    #[serde(default)]
    workflows: Vec<WorkflowJson>,
}

#[derive(Deserialize)]
struct WorkflowJson {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
}

/// The workflows of `repo`, first page.
pub(crate) fn workflows(repo: &str) -> anyhow::Result<Vec<Workflow>> {
    let url = format!("repos/{repo}/actions/workflows?per_page=100");
    let asked = format!("the workflows of {repo}");
    let text = gh(&["api", &url], &asked)?;
    let raw: WorkflowsJson = serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    Ok(raw.workflows.into_iter().map(|workflow| Workflow { id: workflow.id, name: workflow.name }).collect())
}

/// A finished run of a workflow, as `explain-issue` picks the latest of.
pub(crate) struct WorkflowRunSummary {
    pub(crate) id: u64,
    pub(crate) created_at: String,
    pub(crate) conclusion: String,
}

/// The newest finished runs of workflow `workflow` on `branch` for `event`, in API order.
pub(crate) fn workflow_runs(repo: &str, workflow: u64, branch: &str, event: &str) -> anyhow::Result<Vec<WorkflowRunSummary>> {
    let url = format!("repos/{repo}/actions/workflows/{workflow}/runs?branch={branch}&event={event}&status=completed&per_page=20");
    let asked = format!("the finished {event} runs of workflow {workflow} on {branch} in {repo}");
    let text = gh(&["api", &url], &asked)?;
    let raw: WorkflowRunsJson = serde_json::from_str(&text).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    Ok(raw
        .workflow_runs
        .into_iter()
        .map(|run| WorkflowRunSummary { id: run.id, created_at: run.created_at, conclusion: run.conclusion.unwrap_or_default() })
        .collect())
}

/// The last completed run of `workflow` on `main` with a verdict, other than run `run_id`: its head and conclusion
/// (`success` or `failure`), or `None` when `gh` can't read it or there is none. Best-effort, like the script's `|| true`:
/// the caller goes without the range, and the verdict stands.
pub(crate) fn previous_completed_run(repo: &str, workflow: &str, run_id: u64) -> Option<(String, String)> {
    let url = format!("repos/{repo}/actions/workflows/{workflow}/runs?branch=main&event=push&status=completed&per_page=20");
    let asked = format!("the last completed run of {workflow} in {repo}");
    let text = gh(&["api", &url], &asked).ok()?;
    let raw: WorkflowRunsJson = serde_json::from_str(&text).ok()?;
    raw.workflow_runs
        .into_iter()
        .find(|run| run.id != run_id && matches!(run.conclusion.as_deref(), Some("success" | "failure")))
        .map(|run| (run.head_sha, run.conclusion.unwrap_or_default()))
}

#[derive(Deserialize)]
struct CompareJson {
    #[serde(default)]
    commits: Vec<CompareCommit>,
}

#[derive(Deserialize)]
struct CompareCommit {
    #[serde(default)]
    sha: String,
    #[serde(default)]
    commit: Option<CompareCommitInner>,
}

#[derive(Deserialize)]
struct CompareCommitInner {
    #[serde(default)]
    message: String,
}

/// The commits of `base...head` in `repo`, oldest or newest as `gh` lists them: each full sha and its subject (the
/// first line of its message). Empty when `gh` can't read the compare: best-effort, like the script's `|| true`.
pub(crate) fn compare_commits(repo: &str, base: &str, head: &str) -> Vec<(String, String)> {
    let url = format!("repos/{repo}/compare/{base}...{head}");
    let asked = format!("the commits {base}...{head} in {repo}");
    let Some(text) = gh(&["api", &url], &asked).ok() else {
        return Vec::new();
    };
    let Ok(raw) = serde_json::from_str::<CompareJson>(&text) else {
        return Vec::new();
    };
    raw.commits
        .into_iter()
        .map(|commit| {
            let subject = commit.commit.map_or_else(String::new, |inner| inner.message.split('\n').next().unwrap_or_default().to_owned());
            (commit.sha, subject)
        })
        .collect()
}

/// The open issues with `label` in `repo`, oldest first.
pub(crate) fn open_issues(repo: &str, label: &str) -> anyhow::Result<Vec<u64>> {
    let asked = format!("the open issues labeled {label} in {repo}");
    let args = ["issue", "list", "--repo", repo, "--label", label, "--state", "open", "--json", "number", "--jq", ".[].number"];
    let text = gh(&args, &asked)?;
    let mut numbers = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let number = line.trim().parse().with_context(|| format!("gh: `{}` is not an issue number", crate::escaped(line)))?;
        numbers.push(number);
    }
    numbers.sort_unstable();
    Ok(numbers)
}

/// The body of issue `number` in `repo`.
pub(crate) fn issue_body(repo: &str, number: u64) -> anyhow::Result<String> {
    let asked = format!("issue {number} in {repo}");
    let n = number.to_string();
    gh(&["issue", "view", &n, "--repo", repo, "--json", "body", "--jq", ".body"], &asked)
}

#[derive(Deserialize)]
struct CommentJson {
    #[serde(default)]
    body: String,
    #[serde(default)]
    user: Option<CommentUser>,
}

#[derive(Deserialize)]
struct CommentUser {
    #[serde(default)]
    login: String,
}

/// The comments on issue or pull request `number`, every page.
fn comments(repo: &str, number: u64) -> anyhow::Result<impl Iterator<Item = CommentJson>> {
    let url = format!("repos/{repo}/issues/{number}/comments?per_page=100");
    Ok(pages::<Vec<CommentJson>>(&url, &format!("the comments on issue {number} in {repo}"))?.into_iter().flatten())
}

/// The bodies of the comments on issue `number` by `bot`, every page.
pub(crate) fn bot_comment_bodies(repo: &str, number: u64, bot: &str) -> anyhow::Result<Vec<String>> {
    let by_bot = comments(repo, number)?.filter(|comment| comment.user.as_ref().is_some_and(|user| user.login == bot));
    Ok(by_bot.map(|comment| comment.body).collect())
}

/// `text` in a file of its own under the temp dir, and the folder holding it: the caller removes
/// the folder after the call, whatever it said.
fn temp_body(text: &str) -> anyhow::Result<PathBuf> {
    let dir = temporary()?;
    let file = dir.join("body");
    if let Err(e) = std::fs::write(&file, text) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e).with_context(|| format!("write {}", file.display()));
    }
    Ok(file)
}

fn remove_temp_body(file: &Path) {
    if let Some(dir) = file.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Creates `label` in `repo` if it is not there. Its failure is ignored, as the script's was: the
/// label may already exist, and creating the issue is what tells.
pub(crate) fn create_label(repo: &str, label: &str) {
    let asked = format!("create the label {label} in {repo}");
    let _created: anyhow::Result<String> =
        gh(&["label", "create", label, "--repo", repo, "--color", "B60205", "--description", "explain-red: why main is red"], &asked);
}

/// Opens an issue in `repo` with `title`, `label` and `body`, and answers with its number, read
/// from the URL `gh` prints.
pub(crate) fn create_issue(repo: &str, title: &str, label: &str, body: &str) -> anyhow::Result<u64> {
    let file = temp_body(body)?;
    let path = file.to_string_lossy().into_owned();
    let asked = format!("create an issue in {repo}");
    let made = gh(&["issue", "create", "--repo", repo, "--title", title, "--label", label, "--body-file", &path], &asked);
    remove_temp_body(&file);
    let text = made?;
    let url = text.split_whitespace().last().unwrap_or_default().trim_end_matches('/');
    let number = url.rsplit('/').next().unwrap_or_default();
    number.parse().with_context(|| format!("gh: `{}` is not the URL of an issue in {repo}", crate::escaped(url)))
}

/// Replaces the body of issue `number` in `repo` with `body`.
pub(crate) fn edit_issue_body(repo: &str, number: u64, body: &str) -> anyhow::Result<()> {
    let file = temp_body(body)?;
    let path = file.to_string_lossy().into_owned();
    let n = number.to_string();
    let asked = format!("edit issue {number} in {repo}");
    let edited = gh(&["issue", "edit", &n, "--repo", repo, "--body-file", &path], &asked);
    remove_temp_body(&file);
    edited.map(|_| ())
}

/// Comments `body` on issue `number` in `repo`, through a body file.
pub(crate) fn comment_issue(repo: &str, number: u64, body: &str) -> anyhow::Result<()> {
    let file = temp_body(body)?;
    let path = file.to_string_lossy().into_owned();
    let n = number.to_string();
    let asked = format!("comment on issue {number} in {repo}");
    let commented = gh(&["issue", "comment", &n, "--repo", repo, "--body-file", &path], &asked);
    remove_temp_body(&file);
    commented.map(|_| ())
}

/// Comments `body` on issue `number` in `repo`, as the script's `--body` for a short comment.
pub(crate) fn comment_issue_text(repo: &str, number: u64, body: &str) -> anyhow::Result<()> {
    let n = number.to_string();
    let asked = format!("comment on issue {number} in {repo}");
    gh(&["issue", "comment", &n, "--repo", repo, "--body", body], &asked).map(|_| ())
}

/// Closes issue `number` in `repo` with `comment`.
pub(crate) fn close_issue(repo: &str, number: u64, comment: &str) -> anyhow::Result<()> {
    let n = number.to_string();
    let asked = format!("close issue {number} in {repo}");
    gh(&["issue", "close", &n, "--repo", repo, "--comment", comment], &asked).map(|_| ())
}

/// Sends the `repository_dispatch` event `event` to `repo`, asking for `jobs` at the commit or branch `at`.
pub(crate) fn dispatch(repo: &str, event: &str, jobs: &str, at: &str) -> anyhow::Result<()> {
    let url = format!("repos/{repo}/dispatches");
    let (event_type, jobs) = (format!("event_type={event}"), format!("client_payload[jobs]={jobs}"));
    let at = format!("client_payload[ref]={at}");
    let asked = format!("the answer to the event {event} sent to {repo}");
    // `-f` sends the text as it is; `-F` would read one that starts with `@` as a file.
    gh(&["api", "-X", "POST", &url, "-f", &event_type, "-f", &jobs, "-f", &at], &asked).map(|_| ())
}

/// The tags whose names start with `v<version>`.
pub(crate) fn version_refs(repo: &str, version: &str) -> anyhow::Result<Vec<pin::Ref>> {
    pages(&format!("repos/{repo}/git/matching-refs/tags/v{version}"), &format!("the tags v{version} of {repo}"))
        .map(|pages: Vec<Vec<_>>| pages.into_iter().flatten().collect())
}

/// The annotated tag's object `sha`.
pub(crate) fn tag_object(repo: &str, sha: &str) -> anyhow::Result<pin::TagObject> {
    answer(&format!("repos/{repo}/git/tags/{sha}"), &format!("the tag object {sha} of {repo}"))
}

pub(crate) fn commit(repo: &str, sha: &str) -> anyhow::Result<pin::Commit> {
    answer(&format!("repos/{repo}/git/commits/{sha}"), &format!("the commit {sha} of {repo}"))
}

/// The files at the root of the tree `sha`.
pub(crate) fn tree(repo: &str, sha: &str) -> anyhow::Result<pin::Tree> {
    answer(&format!("repos/{repo}/git/trees/{sha}"), &format!("the tree {sha} of {repo}"))
}

/// The text of `binary.json` at a commit.
pub(crate) fn binary_json(repo: &str, commit: &str) -> anyhow::Result<String> {
    let url = format!("repos/{repo}/contents/binary.json?ref={commit}");
    gh(&["api", "-H", "Accept: application/vnd.github.raw", &url], &format!("binary.json of {repo} at {commit}"))
}

/// Makes a child of `parent` that changes only `binary.json`, to `text`, and answers with its id. It is on no branch.
pub(crate) fn commit_binary_json(repo: &str, parent: &pin::Commit, text: &str, message: &str) -> anyhow::Result<String> {
    let entry = serde_json::json!({"path": "binary.json", "mode": "100644", "type": "blob", "content": text});
    let tree = make(repo, "trees", &serde_json::json!({"base_tree": parent.tree.sha, "tree": [entry]}))?;
    make(repo, "commits", &serde_json::json!({"message": message, "tree": tree, "parents": [parent.sha]}))
}

/// The id of the object that `body` makes among the repository's `kind` (`trees`, `commits`).
fn make(repo: &str, kind: &str, body: &serde_json::Value) -> anyhow::Result<String> {
    let file = temp_body(&body.to_string())?;
    let (url, path) = (format!("repos/{repo}/git/{kind}"), file.to_string_lossy().into_owned());
    let asked = format!("the answer to a new object in {url}");
    let made = gh(&["api", "--method", "POST", &url, "--input", &path], &asked);
    remove_temp_body(&file);
    let made: pin::Id = serde_json::from_str(&made?).with_context(|| format!("gh: {asked} isn't what `gh api` prints"))?;
    ensure!(pin::is_sha(&made.sha), "gh: {asked} names no object");
    Ok(made.sha)
}

/// What `stale-base` reads and writes, for the workflow `workflow` and the pull requests into `branch`.
pub(crate) struct Stale {
    pub(crate) repo: String,
    pub(crate) workflow: String,
    pub(crate) branch: String,
    /// The token to write with, when it isn't the one `gh` has.
    pub(crate) token: Option<String>,
}

impl Stale {
    fn runs<T: serde::de::DeserializeOwned>(&self, filter: &str, asked: &str) -> anyhow::Result<Vec<T>> {
        #[derive(Deserialize)]
        struct Runs<T> {
            workflow_runs: Vec<T>,
        }
        let url = format!("repos/{}/actions/workflows/{}/runs?{filter}", self.repo, self.workflow);
        Ok(answer::<Runs<T>>(&url, &format!("{asked} of {} in {}", self.workflow, self.repo))?.workflow_runs)
    }
}

impl stale::GitHub for Stale {
    fn repo(&self) -> &str {
        &self.repo
    }

    fn commits(&self) -> anyhow::Result<Vec<stale::Commit>> {
        let Self { repo, branch, .. } = self;
        answer(&format!("repos/{repo}/commits?sha={branch}&per_page={}", stale::HISTORY), &format!("the commits of {branch} in {repo}"))
    }

    fn main_runs(&self) -> anyhow::Result<Vec<stale::MainRun>> {
        self.runs(&format!("branch={}&event=push&status=completed&per_page=100", self.branch), "the finished pushes")
    }

    fn parents(&self, sha: &str) -> anyhow::Result<Vec<stale::Commit>> {
        #[derive(Deserialize)]
        struct Parents {
            parents: Vec<stale::Commit>,
        }
        let asked = format!("the parents of {} in {}", crate::escaped(sha), self.repo);
        Ok(answer::<Parents>(&format!("repos/{}/commits/{sha}", self.repo), &asked)?.parents)
    }

    fn jobs(&self, run: u64) -> anyhow::Result<Vec<stale::Job>> {
        #[derive(Deserialize)]
        struct Jobs {
            jobs: Vec<stale::Job>,
        }
        let url = format!("repos/{}/actions/runs/{run}/jobs?per_page=100", self.repo);
        let pages = pages::<Jobs>(&url, &format!("the jobs of run {run} in {}", self.repo))?;
        Ok(pages.into_iter().flat_map(|page| page.jobs).collect())
    }

    fn annotations(&self, job: u64) -> anyhow::Result<Vec<stale::Annotation>> {
        let url = format!("repos/{}/check-runs/{job}/annotations?per_page=100", self.repo);
        Ok(pages::<Vec<_>>(&url, &format!("the annotations of job {job} in {}", self.repo))?.into_iter().flatten().collect())
    }

    fn pulls(&self) -> anyhow::Result<Vec<stale::Pull>> {
        let url = format!("repos/{}/pulls?state=open&base={}&per_page=100", self.repo, self.branch);
        let asked = format!("the open pull requests into {} in {}", self.branch, self.repo);
        Ok(pages::<Vec<_>>(&url, &asked)?.into_iter().flatten().collect())
    }

    fn pull_runs(&self, head: &str) -> anyhow::Result<Vec<stale::PullRun>> {
        self.runs(&format!("event=pull_request&head_sha={head}&per_page=20"), &format!("the runs at {head}"))
    }

    fn comments(&self, pull: u64) -> anyhow::Result<Vec<String>> {
        Ok(comments(&self.repo, pull)?.map(|comment| comment.body).collect())
    }

    fn update_branch(&self, pull: u64, head: &str) -> anyhow::Result<()> {
        let url = format!("repos/{}/pulls/{pull}/update-branch", self.repo);
        let (head, asked) = (format!("expected_head_sha={head}"), format!("the answer to the update of #{pull} in {}", self.repo));
        gh_as(self.token.as_deref(), &["api", "-X", "PUT", &url, "-f", &head], &asked).map(|_| ())
    }

    fn comment(&self, pull: u64, body: &str) -> anyhow::Result<()> {
        let url = format!("repos/{}/issues/{pull}/comments", self.repo);
        let (body, asked) = (format!("body={body}"), format!("the answer to the comment on #{pull} in {}", self.repo));
        gh_as(self.token.as_deref(), &["api", "-X", "POST", &url, "-f", &body], &asked).map(|_| ())
    }
}

/// The newest `limit` successful pull request runs of `workflow` that `filter`, more of the query, lets through. GitHub lists
/// at most 1000.
pub(crate) fn pull_request_runs(repo: &str, workflow: &str, filter: &str, limit: usize) -> anyhow::Result<Vec<walltime::Run>> {
    let size = limit.clamp(1, 100);
    let asked = format!("the successful pull request runs of {workflow} in {repo}");
    let mut runs = Vec::new();
    for page in 1..=limit.min(1000).div_ceil(size) {
        let url =
            format!("repos/{repo}/actions/workflows/{workflow}/runs?event=pull_request&status=success{filter}&per_page={size}&page={page}");
        let more = walltime::listed(&gh(&["api", &url], &asked)?).with_context(|| format!("gh: {asked}"))?;
        let last = more.len() < size;
        runs.extend(more);
        if last {
            break;
        }
    }
    runs.truncate(limit);
    Ok(runs)
}

/// The head commit of pull request `pull`.
pub(crate) fn pull_head(repo: &str, pull: u64) -> anyhow::Result<String> {
    Ok(answer::<stale::Pull>(&format!("repos/{repo}/pulls/{pull}"), &format!("pull request {pull} in {repo}"))?.head.sha)
}

/// The times of the jobs of `run`, of the last attempt of each.
pub(crate) fn job_times(repo: &str, run: u64) -> anyhow::Result<Vec<walltime::Job>> {
    let asked = format!("the jobs of run {run} in {repo}");
    let text = gh(&["api", "--paginate", &format!("repos/{repo}/actions/runs/{run}/jobs?filter=latest&per_page=100")], &asked)?;
    walltime::listed(&text).with_context(|| format!("gh: {asked}"))
}

/// A bare clone of the repository in a folder of its own, removed when this is dropped.
pub(crate) struct Clone {
    dir: PathBuf,
}

impl Clone {
    /// Clones `repo` from `url`. The token goes through the environment: an argument could be read by any process.
    pub(crate) fn new(repo: &str, url: &str) -> anyhow::Result<Self> {
        let clone = Self { dir: temporary()? };
        let (from, to) = (format!("{}/{repo}", url.trim_end_matches('/')), clone.repo());
        let mut command = Command::new("git");
        command.args(["clone", "--quiet", "--bare"]).arg(&from).arg(&to).env("GIT_TERMINAL_PROMPT", "0");
        if let Some(key) = extra_header_key(url)
            && let Some(token) = std::env::var("GH_TOKEN").ok().filter(|token| !token.is_empty())
        {
            command.env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", key).env("GIT_CONFIG_VALUE_0", extra_header(&token));
        }
        let out = command.output().context("start git clone")?;
        ensure!(out.status.success(), "git clone {from}: {}", said(&out.stderr));
        Ok(clone)
    }

    /// The clone itself, a bare repository.
    pub(crate) fn repo(&self) -> PathBuf {
        self.dir.join("repo")
    }

    /// Where a work tree added from the clone goes; removed with it.
    pub(crate) fn worktree(&self) -> PathBuf {
        self.dir.join("tree")
    }
}

impl Drop for Clone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A folder that nothing else has: `$TMPDIR`, or the platform's.
fn temporary() -> anyhow::Result<PathBuf> {
    let root = ["TMPDIR", "TEMP", "TMP"]
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.subsec_nanos());
    for attempt in 0..100 {
        let dir = root.join(format!("ci-verdict-{}-{nanos}-{attempt}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("make {}", dir.display())),
        }
    }
    anyhow::bail!("no free name for a clone in {}", root.display())
}

/// git's config for the host of `url`, which is where the token goes. `None` for a scheme that takes no token.
fn extra_header_key(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "https" | "http") {
        return None;
    }
    let host = rest.split('/').next().filter(|host| !host.is_empty())?;
    Some(format!("http.{scheme}://{host}/.extraheader"))
}

/// The `http.*.extraheader` git takes, for reading a private repository.
fn extra_header(token: &str) -> String {
    format!("AUTHORIZATION: basic {}", base64(format!("x-access-token:{token}").as_bytes()))
}

/// Base64 as git's header takes it, without a dependency for the one line that needs it.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0_u32, |n, (i, byte)| n | (u32::from(*byte) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i)) as usize & 0x3f]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_what_git_takes() {
        for (text, want) in [("", ""), ("a", "YQ=="), ("ab", "YWI="), ("abc", "YWJj"), ("abcd", "YWJjZA==")] {
            assert_eq!(base64(text.as_bytes()), want, "{text}");
        }
        assert_eq!(extra_header("abc"), "AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46YWJj");
        assert_eq!(extra_header(""), "AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46");
    }

    #[test]
    fn the_token_goes_to_the_host_of_the_url() {
        assert_eq!(extra_header_key("https://github.com").as_deref(), Some("http.https://github.com/.extraheader"));
        assert_eq!(extra_header_key("http://git.example:8080/").as_deref(), Some("http.http://git.example:8080/.extraheader"));
        // A clone from a folder has no token to send.
        assert_eq!(extra_header_key("file:///tmp/x"), None);
        assert_eq!(extra_header_key("git@github.com:o/r"), None);
        assert_eq!(extra_header_key("https://"), None);
    }

    #[test]
    fn a_folder_nothing_else_has_is_made_and_removed() {
        let clone = Clone { dir: temporary().expect("a folder") };
        let (dir, repo) = (clone.dir.clone(), clone.repo());
        assert!(dir.is_dir(), "{}", dir.display());
        assert_eq!(repo.file_name().and_then(|name| name.to_str()), Some("repo"));
        drop(clone);
        assert!(!dir.exists(), "{}", dir.display());
        // Two at once are not the same folder.
        let (a, b) = (temporary().expect("a folder"), temporary().expect("a folder"));
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        let _ = (std::fs::remove_dir_all(a), std::fs::remove_dir_all(b));
    }

    #[test]
    fn a_message_is_one_short_line() {
        assert_eq!(said(b"fatal: not a repository\nsecond line\n"), "fatal: not a repository");
        assert_eq!(said(b"  \n\n"), "");
        assert_eq!(said("x".repeat(400).as_bytes()).chars().count(), 301);
    }
}
