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
    let mut problems = Vec::new();
    let mut rows = String::new();
    for (name, check) in &plan.checks {
        let result = needs.get(name).map_or("missing", |j| j.result.as_str());
        match (check.run, result) {
            (true, "success") | (false, "success" | "skipped") => {}
            (true, "skipped") => problems.push(format!("{} was planned but skipped", code(name))),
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
    let _ = write!(out, "| Check | Planned | Result | Why |\n| --- | --- | --- | --- |\n{rows}");
    Verdict { green: problems.is_empty(), summary: out }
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
