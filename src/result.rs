//! Whether the jobs did what the plan asked.

use std::collections::BTreeMap;
use std::fmt::Write;

use serde::de::{Error, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::Plan;

/// How a job ended: one entry of GitHub's `needs`, whose `outputs` don't matter here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    result: String,
}

/// From an object with one `result`. Written out, as serde's own takes a list for the struct too: `["success"]` would be
/// a result.
impl<'de> Deserialize<'de> for Job {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JobVisitor;

        impl<'de> Visitor<'de> for JobVisitor {
            type Value = Job;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with the job's result")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Job, A::Error> {
                let mut result: Option<String> = None;
                while let Some(key) = access.next_key::<String>()? {
                    if key != "result" {
                        access.next_value::<IgnoredAny>()?;
                    } else if result.replace(access.next_value()?).is_some() {
                        return Err(A::Error::duplicate_field("result"));
                    }
                }
                result.map(Job::new).ok_or_else(|| A::Error::missing_field("result"))
            }
        }

        deserializer.deserialize_map(JobVisitor)
    }
}

impl Job {
    /// In GitHub's words: `success`, `skipped`, `failure` or `cancelled`. Any other is a failure.
    pub fn new(result: impl Into<String>) -> Self {
        Self { result: result.into() }
    }
}

/// What a job says was checked elsewhere, such as by a gate that signed it. Nothing here verifies that: the job did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence(Result<(String, BTreeMap<String, String>), String>);

impl Evidence {
    /// For the full id of one commit: the names of the checks that passed on it, each with who says so.
    pub fn new(commit: impl Into<String>, checks: BTreeMap<String, String>) -> Self {
        Self(Ok((commit.into(), checks)))
    }

    /// The job gave something that can't be read, for this reason. It satisfies nothing.
    pub fn unreadable(why: impl Into<String>) -> Self {
        Self(Err(why.into()))
    }

    /// Who says that `check` passed on `commit`, or why this doesn't say so.
    fn says(&self, check: &str, commit: Option<&str>) -> Result<&str, String> {
        let (of, checks) = self.0.as_ref().map_err(|why| format!("can't be read: {}", code(&cut(why))))?;
        let commit = commit.ok_or("can't be matched, as the pull request's commit isn't known")?;
        // A short id, or none, could be the start of many.
        if !full_id(commit) || of != commit {
            return Err(format!("is for commit {}, not {}", code(&cut(of)), code(commit)));
        }
        let by = checks.get(check).ok_or("doesn't name this check")?;
        if by.trim().is_empty() { Err("doesn't say by whom it was checked".into()) } else { Ok(by) }
    }
}

/// A commit's id as git and GitHub write it in full, with SHA-1 or SHA-256.
fn full_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether a change passed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Verdict {
    /// Every planned check succeeded, and nothing else failed.
    pub green: bool,
    /// What is missing, and what each check did, in Markdown.
    pub summary: String,
}

/// Compares what the jobs did with the plan. A job has the name of its check, and a planned check without one is red.
/// A job the plan doesn't name is green when it succeeded or was skipped, and red when it failed, was cancelled or ended any
/// other way.
pub fn judge(plan: &Plan, needs: &BTreeMap<String, Job>) -> Verdict {
    judge_with_evidence(plan, needs, None, &BTreeMap::new())
}

/// [`judge`], but a planned check that skipped is green too if a job that its [`Check::satisfied_by`](crate::Check) names
/// succeeded and its evidence, in `evidence` by the job's name, says that the check passed on exactly `commit`. The summary
/// lists such checks with the job and who says so.
///
/// `commit` is the full id of the commit that the evidence has to be for, from a source that whoever wrote the change can't
/// choose. Without it no evidence counts.
pub fn judge_with_evidence(
    plan: &Plan,
    needs: &BTreeMap<String, Job>,
    commit: Option<&str>,
    evidence: &BTreeMap<String, Evidence>,
) -> Verdict {
    let mut problems = Vec::new();
    let mut satisfied = String::new();
    let mut rows = String::new();
    for (name, check) in &plan.checks {
        let result = needs.get(name).map_or("missing", |j| j.result.as_str());
        match (check.run, result) {
            (true, "success") | (false, "success" | "skipped") => {}
            (true, "skipped") => match satisfied_by(name, &check.satisfied_by, needs, commit, evidence) {
                Ok((job, by)) => {
                    let _ = writeln!(satisfied, "- {}: job {} says {}", code(name), code(job), code(&cut(by)));
                }
                Err(why) => problems.push(format!("{} was planned but skipped{why}", code(name))),
            },
            (_, "missing") => problems.push(format!("{} is in the plan but not in `needs`", code(name))),
            (_, other) => problems.push(format!("{}: {}", code(name), word(other))),
        }
        let planned = if check.run { "yes" } else { "no" };
        let _ = writeln!(rows, "| {} | {planned} | {} | {} |", cell(name), word(result), cell(&check.why));
    }
    // Jobs the plan doesn't know, such as the one that made it, must not fail either. One that was skipped was never asked for.
    for (name, job) in needs.iter().filter(|(name, _)| !plan.checks.contains_key(*name)) {
        if !matches!(job.result.as_str(), "success" | "skipped") {
            problems.push(format!("{}: {}", code(name), word(&job.result)));
        }
    }
    if plan.checks.is_empty() {
        problems.push("the plan has no checks".into());
    }
    let mut out = format!("## {}\n\n", if problems.is_empty() { "Green" } else { "Red" });
    for p in &problems {
        let _ = writeln!(out, "- {p}");
    }
    if !problems.is_empty() {
        out.push('\n');
    }
    if !satisfied.is_empty() {
        let _ = writeln!(out, "Didn't run here, satisfied by evidence for commit {}:\n\n{satisfied}", code(commit.unwrap_or_default()));
    }
    let _ = write!(out, "| Check | Planned | Result | Why |\n| --- | --- | --- | --- |\n{rows}");
    Verdict { green: problems.is_empty(), summary: out }
}

/// The first of `jobs` that vouches for `check`, with who says so, or why none does, to end a sentence.
fn satisfied_by<'a>(
    check: &str,
    jobs: &'a [String],
    needs: &BTreeMap<String, Job>,
    commit: Option<&str>,
    evidence: &'a BTreeMap<String, Evidence>,
) -> Result<(&'a str, &'a str), String> {
    let mut why = String::new();
    for job in jobs {
        let said = match needs.get(job).map(|job| job.result.as_str()) {
            None => Err("is not in `needs`".to_owned()),
            Some("success") => match evidence.get(job) {
                Some(evidence) => evidence.says(check, commit).map_err(|why| format!("gave evidence that {why}")),
                None => Err("gave no evidence".to_owned()),
            },
            Some(result) => Err(format!("ended with {}, so its evidence doesn't count", word(result))),
        };
        match said {
            Ok(by) => return Ok((job, by)),
            Err(reason) => {
                let _ = write!(why, "; job {} {reason}", code(job));
            }
        }
    }
    Err(why)
}

/// The start of a text that a job wrote, which can be long.
fn cut(text: &str) -> String {
    const MAX: usize = 200;
    let mut start: String = text.chars().take(MAX).collect();
    if start.len() < text.len() {
        start.push_str("...");
    }
    start
}

/// Text that a stranger may have written, between backticks: there, GitHub makes no link, mention or image of it. Nothing but a
/// backtick ends it.
fn code(text: &str) -> String {
    format!("`{}`", visible(text).replace('`', "'"))
}

/// The same in a table, where `|` would start the next cell.
fn cell(text: &str) -> String {
    code(text).replace('|', "\\|")
}

/// A result in GitHub's words is safe as it is.
fn word(result: &str) -> String {
    if matches!(result, "success" | "skipped" | "failure" | "cancelled" | "missing") { result.into() } else { cell(result) }
}

/// Without characters that end a line or make it read backwards.
fn visible(text: &str) -> String {
    let hidden = |c: char| c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars().map(|c| if hidden(c) { c.escape_default().to_string() } else { c.to_string() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge_json(needs: &str) -> (bool, String) {
        let judge = |plan: &Plan, needs: &BTreeMap<String, Job>| (judge(plan, needs).green, judge(plan, needs).summary);
        let plan = r#"{"checks":{"deny":{"run":false,"why":"no"},"rust":{"run":true,"why":"a|b changed"}}}"#;
        judge(&serde_json::from_str(plan).unwrap(), &serde_json::from_str(needs).unwrap())
    }

    #[test]
    fn green_needs_every_planned_check() {
        let (green, summary) =
            judge_json(r#"{"rust":{"result":"success","outputs":{}},"deny":{"result":"skipped"},"plan":{"result":"success"}}"#);
        assert!(green, "{summary}");
        assert!(summary.contains("| `rust` | yes | success | `a\\|b changed` |"), "{summary}");
    }

    #[test]
    fn a_plan_that_needs_nothing_is_green_but_an_empty_one_is_not() {
        let nothing = r#"{"checks":{"rust":{"run":false,"why":"docs only"}}}"#;
        let needs = serde_json::from_str(r#"{"rust":{"result":"skipped"}}"#).unwrap();
        assert!(judge(&serde_json::from_str(nothing).unwrap(), &needs).green);
        assert!(!judge(&serde_json::from_str(r#"{"checks":{}}"#).unwrap(), &BTreeMap::new()).green);
    }

    #[test]
    fn anything_else_is_red_and_says_why() {
        for (needs, says) in [
            (r#"{"rust":{"result":"failure"},"deny":{"result":"skipped"}}"#, "`rust`: failure"),
            (r#"{"rust":{"result":"cancelled"},"deny":{"result":"skipped"}}"#, "`rust`: cancelled"),
            (r#"{"rust":{"result":"skipped"},"deny":{"result":"success"}}"#, "`rust` was planned but skipped"),
            (r#"{"deny":{"result":"success"}}"#, "`rust` is in the plan but not in `needs`"),
            (r#"{"rust":{"result":"success"}}"#, "`deny` is in the plan but not in `needs`"),
            (r#"{"rust":{"result":"success"},"deny":{"result":"failure"}}"#, "`deny`: failure"),
            (r#"{"rust":{"result":"success"},"deny":{"result":"skipped"},"plan":{"result":"failure"}}"#, "`plan`: failure"),
            (r#"{"rust":{"result":"success"},"deny":{"result":"skipped"},"plan":{"result":"cancelled"}}"#, "`plan`: cancelled"),
            (r#"{"rust":{"result":"success"},"deny":{"result":"skipped"},"plan":{"result":"odd"}}"#, "`plan`: `odd`"),
        ] {
            let (green, summary) = judge_json(needs);
            assert!(!green && summary.contains(says), "{needs}: {summary}");
        }
    }

    /// #104, for `result`: a list was read as the job's fields in order, so `["success"]` was green.
    #[test]
    fn a_job_that_is_not_an_object_with_one_result_is_refused() {
        for entry in [
            r#"["success"]"#,
            "[]",
            r#""success""#,
            "null",
            "{}",
            r#"{"result":null}"#,
            r#"{"result":["success"]}"#,
            r#"{"result":"failure","result":"success"}"#,
        ] {
            assert!(serde_json::from_str::<BTreeMap<String, Job>>(&format!(r#"{{"rust":{entry}}}"#)).is_err(), "{entry}");
        }
    }

    /// What a job wrote can't start a line, a cell or a link, and is cut.
    #[test]
    fn evidence_cannot_write_the_summary() {
        let plan = r#"{"checks":{"rust":{"run":true,"why":"x","satisfied_by":["attest"]}}}"#;
        let needs = serde_json::from_str(r#"{"rust":{"result":"skipped"},"attest":{"result":"success"}}"#).unwrap();
        let (plan, commit) = (serde_json::from_str(plan).unwrap(), "a".repeat(40));
        let judge =
            |commit: &str, evidence| judge_with_evidence(&plan, &needs, Some(commit), &BTreeMap::from([("attest".to_owned(), evidence)]));
        let by = |by: &str| BTreeMap::from([("rust".to_owned(), by.to_owned())]);
        let verdict = judge(&commit, Evidence::new(&commit, by(&format!("`\n# @a{}", "x".repeat(1000)))));
        assert!(verdict.green && verdict.summary.contains("says `'\\n# @axxx"), "{}", verdict.summary);
        assert!(verdict.summary.contains("xxx...`") && verdict.summary.len() < 700, "{}", verdict.summary);
        for (known, evidence) in [
            (commit.as_str(), Evidence::new(&commit, by(" "))),
            (&commit, Evidence::unreadable("`\n## Green")),
            (&commit, Evidence::new(&commit[..39], by("a"))),
            (&commit, Evidence::new("`\n## Green", by("a"))),
            // Equal, but not the id of one commit.
            ("", Evidence::new("", by("a"))),
            ("main", Evidence::new("main", by("a"))),
        ] {
            let verdict = judge(known, evidence.clone());
            assert!(!verdict.green && !verdict.summary.contains("\n## Green"), "{evidence:?}: {}", verdict.summary);
        }
    }

    #[test]
    fn a_job_the_plan_does_not_name_is_green_when_skipped() {
        let (green, summary) = judge_json(r#"{"rust":{"result":"success"},"deny":{"result":"skipped"},"coverage":{"result":"skipped"}}"#);
        assert!(green, "{summary}");
    }

    #[test]
    fn a_skipped_job_is_green_only_when_not_planned() {
        let skipped = r#"{"rust":{"result":"skipped"},"deny":{"result":"skipped"},"coverage":{"result":"skipped"}}"#;
        let (green, summary) = judge_json(skipped);
        assert!(!green && summary.contains("`rust` was planned but skipped") && !summary.contains("coverage"), "{summary}");
    }

    /// Every result for a job in no plan, and for one in it that isn't asked for: red exactly when it is not success or skipped.
    #[test]
    fn the_result_of_an_unplanned_job_decides_alone() {
        for result in ["success", "skipped", "failure", "cancelled", "", "unknown"] {
            let needs = format!(r#"{{"rust":{{"result":"success"}},"deny":{{"result":"skipped"}},"extra":{{"result":"{result}"}}}}"#);
            assert_eq!(judge_json(&needs).0, matches!(result, "success" | "skipped"), "{result}");
        }
    }
}
