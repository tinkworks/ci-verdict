//! The one required check, without a plan: what the jobs that ran did, in the script's words. `src/result.rs` judges
//! against a plan, where a planned job that skipped is red; here a skipped job is fine, as it is for a dispatch that ran
//! a subset or a pull-request-only job on main.

use std::fmt::Write;

use serde::de::{Error, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

/// One entry of GitHub's `toJSON(needs)`, as `result`'s `Job` is in the library: only its result matters here, and
/// this is the command's own copy, so the library's type need not grow a way to read it back. `None` when the entry has
/// no `result`, or a `null` one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NeedsJob {
    pub(crate) result: Option<String>,
}

/// Written out, as serde's own takes a list for the struct too: `["success"]` would be a result.
impl<'de> Deserialize<'de> for NeedsJob {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JobVisitor;

        impl<'de> Visitor<'de> for JobVisitor {
            type Value = NeedsJob;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with the job's result")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<NeedsJob, A::Error> {
                let mut result: Option<Option<String>> = None;
                while let Some(key) = access.next_key::<String>()? {
                    if key != "result" {
                        access.next_value::<IgnoredAny>()?;
                    } else if result.replace(access.next_value()?).is_some() {
                        return Err(A::Error::duplicate_field("result"));
                    }
                }
                Ok(NeedsJob { result: result.flatten() })
            }
        }

        deserializer.deserialize_map(JobVisitor)
    }
}

/// `needs` as a list, in the order the JSON gives them, as the script's `jq` listed them: the map that
/// `serde_json` would collect them into sorts the names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Needs(pub(crate) Vec<(String, NeedsJob)>);

impl<'de> Deserialize<'de> for Needs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NeedsVisitor;

        impl<'de> Visitor<'de> for NeedsVisitor {
            type Value = Needs;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("GitHub's toJSON(needs), an object of jobs")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Needs, A::Error> {
                let mut needs: Vec<(String, NeedsJob)> = Vec::new();
                while let Some(name) = access.next_key::<String>()? {
                    let job = access.next_value().map_err(|e| A::Error::custom(format!("job {}: {e}", visible(&name))))?;
                    // A name repeated in the JSON is one job, with the last result, as in `jq`'s object.
                    match needs.iter_mut().find(|(seen, _)| seen == &name) {
                        Some((_, seen)) => *seen = job,
                        None => needs.push((name, job)),
                    }
                }
                Ok(Needs(needs))
            }
        }

        deserializer.deserialize_map(NeedsVisitor)
    }
}

/// What `gate` says: green is exit 0, red exit 1, and can't tell exit 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Green,
    Red,
    CantTell,
}

/// The verdict of `gate`, and the head of its summary: the range on a push is added by the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub(crate) state: State,
    pub(crate) failed: Vec<String>,
    pub(crate) skipped: Vec<String>,
    /// A `*_dispatch` whose every job was skipped.
    pub(crate) nothing_ran: bool,
    /// Why it can't tell, one line each, for stderr: a job with a result GitHub doesn't name, or no job at all.
    pub(crate) unknown: Vec<String>,
    pub(crate) summary: String,
}

/// Red when a job failed or was cancelled, or when a dispatch ran no job: every one skipped. A skipped job is otherwise
/// fine. Can't tell when a job has no result, an empty one or one other than GitHub's `success`, `skipped`, `failure` and
/// `cancelled`, or when `needs` is empty, for every event: the job that runs the gate needs nothing, so nothing would be
/// judged. Red wins over can't tell. Jobs are listed in the order `needs` gives them, as the script's `jq` listed them.
pub(crate) fn verdict(needs: &Needs, event: &str, workflow: &str, sha: &str) -> Verdict {
    let needs = &needs.0;
    let is = |job: &NeedsJob, results: &[&str]| job.result.as_deref().is_some_and(|result| results.contains(&result));
    let failed: Vec<String> = needs.iter().filter(|(_, job)| is(job, &["failure", "cancelled"])).map(|(name, _)| name.clone()).collect();
    let skipped: Vec<String> = needs.iter().filter(|(_, job)| is(job, &["skipped"])).map(|(name, _)| name.clone()).collect();
    let mut unknown: Vec<String> = needs
        .iter()
        .filter(|(_, job)| !is(job, &["success", "skipped", "failure", "cancelled"]))
        .map(|(name, job)| match &job.result {
            None => format!("job {} has no result", visible(name)),
            Some(result) => {
                format!("job {} has the result {result:?}, which is none of success, skipped, failure and cancelled", visible(name))
            }
        })
        .collect();
    if needs.is_empty() {
        unknown.push("needs is empty: the job that runs the gate needs nothing, so no job was judged".to_owned());
    }
    let nothing_ran = event.ends_with("_dispatch") && !needs.is_empty() && skipped.len() == needs.len();
    let state = if !failed.is_empty() || nothing_ran {
        State::Red
    } else if !unknown.is_empty() {
        State::CantTell
    } else {
        State::Green
    };
    let stem = workflow.strip_suffix(".yml").unwrap_or(workflow);
    let word = match state {
        State::Green => "green",
        State::Red => "red",
        State::CantTell => "can't tell",
    };
    let mut summary = format!("## {}: {word} at {}\n", visible(stem), visible(&short(sha)));
    if !failed.is_empty() {
        let _ = write!(summary, "\nFailed: {}\n", failed.iter().map(|name| visible(name)).collect::<Vec<_>>().join(" "));
    }
    if !skipped.is_empty() {
        let _ = write!(summary, "\nSkipped: {}\n", skipped.iter().map(|name| visible(name)).collect::<Vec<_>>().join(" "));
    }
    for line in &unknown {
        let _ = write!(summary, "\nCan't tell: {line}\n");
    }
    Verdict { state, failed, skipped, nothing_ran, unknown, summary }
}

/// The first nine characters, as the script's `${SHA:0:9}` prints them.
pub(crate) fn short(sha: &str) -> String {
    sha.chars().take(9).collect()
}

/// Without characters that could start a line of their own in a summary or on stdout.
fn visible(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge(needs: &str, event: &str) -> Verdict {
        let needs: Needs = serde_json::from_str(needs).expect("needs");
        verdict(&needs, event, "ci.yml", "1234567890abcdef")
    }

    #[test]
    fn failed_and_cancelled_are_red_and_success_and_skipped_are_green() {
        for (needs, state) in [
            (r#"{"a":{"result":"failure"}}"#, State::Red),
            (r#"{"a":{"result":"cancelled"},"b":{"result":"skipped"}}"#, State::Red),
            (r#"{"a":{"result":"success"},"b":{"result":"skipped"}}"#, State::Green),
            (r#"{"a":{"result":"skipped"}}"#, State::Green),
            (r#"{"a":{"result":"success","outputs":{}}}"#, State::Green),
        ] {
            assert_eq!(judge(needs, "push").state, state, "{needs}");
        }
    }

    /// The script's rule was red only for `failure` and `cancelled`, and green for anything else: what the gate can't
    /// read would be merged. Each row of #100, on each event.
    #[test]
    fn a_missing_empty_or_unknown_result_can_not_tell_and_names_the_job() {
        for (needs, says) in [
            (r#"{"rust":{}}"#, "job rust has no result"),
            (r#"{"rust":{"result":null}}"#, "job rust has no result"),
            (r#"{"rust":{"result":""}}"#, r#"job rust has the result "", which is none of"#),
            (r#"{"rust":{"result":"timed_out"}}"#, r#"job rust has the result "timed_out", which is none of"#),
            (r#"{"rust":{"Result":"failure"}}"#, "job rust has no result"),
            (r#"{"rust":{"result":"Success"}}"#, r#"job rust has the result "Success""#),
            (r#"{"lint":{"result":"success"},"rust":{"result":"odd"}}"#, r#"job rust has the result "odd""#),
        ] {
            for event in ["push", "pull_request", "merge_group", "workflow_dispatch"] {
                let v = judge(needs, event);
                assert_eq!(v.state, State::CantTell, "{needs} on {event}");
                assert!(v.unknown.len() == 1 && v.unknown[0].starts_with(says), "{needs} on {event}: {v:?}");
                assert!(v.summary.starts_with("## ci: can't tell at 123456789\n"), "{}", v.summary);
                assert!(v.summary.contains(&format!("\nCan't tell: {}\n", v.unknown[0])), "{}", v.summary);
            }
        }
    }

    /// #104: a list was read as the job's fields in order, so `["success"]` was green. What isn't an object with a text
    /// or `null` as its one `result` isn't GitHub's `needs`, and the error names the job.
    #[test]
    fn an_entry_or_a_result_of_another_shape_is_refused() {
        for entry in [
            r#"["success"]"#,
            "[]",
            r#"[["success"]]"#,
            r#""success""#,
            "null",
            "true",
            "1",
            r#"{"result":["success"]}"#,
            r#"{"result":{"success":true}}"#,
            r#"{"result":true}"#,
            r#"{"result":0}"#,
            r#"{"result":"failure","result":"success"}"#,
            r#"{"result":null,"result":"success"}"#,
        ] {
            let needs = format!(r#"{{"lint":{{"result":"success"}},"rust":{entry}}}"#);
            let e = serde_json::from_str::<Needs>(&needs).expect_err(&needs).to_string();
            assert!(e.starts_with("job rust: "), "{needs}: {e}");
        }
        for needs in [r#"[["rust",{"result":"success"}]]"#, "[]", "null", r#""success""#] {
            assert!(serde_json::from_str::<Needs>(needs).is_err(), "{needs}");
        }
    }

    #[test]
    fn an_empty_needs_can_not_tell_on_every_event() {
        for event in ["push", "pull_request", "merge_group", "workflow_dispatch", "repository_dispatch", ""] {
            let v = judge(r"{}", event);
            assert_eq!(v.state, State::CantTell, "{event}");
            assert!(!v.nothing_ran, "{event}");
            assert_eq!(v.unknown, ["needs is empty: the job that runs the gate needs nothing, so no job was judged"], "{event}");
        }
    }

    #[test]
    fn red_wins_over_can_not_tell() {
        for (needs, event) in [
            (r#"{"a":{"result":"failure"},"b":{"result":"timed_out"}}"#, "push"),
            (r#"{"a":{},"b":{"result":"cancelled"}}"#, "pull_request"),
            (r#"{"a":{"result":"skipped"},"b":{"result":"skipped"}}"#, "workflow_dispatch"),
        ] {
            assert_eq!(judge(needs, event).state, State::Red, "{needs} on {event}");
        }
        let v = judge(r#"{"a":{"result":"failure"},"b":{"result":"timed_out"}}"#, "push");
        assert_eq!(
            v.summary,
            "## ci: red at 123456789\n\nFailed: a\n\nCan't tell: job b has the result \"timed_out\", which is none of success, skipped, failure and cancelled\n"
        );
        // A skipped job beside one without a result is not a dispatch that ran nothing: it can't tell what b did.
        let v = judge(r#"{"a":{"result":"skipped"},"b":{}}"#, "workflow_dispatch");
        assert!(v.state == State::CantTell && !v.nothing_ran, "{v:?}");
    }

    #[test]
    fn a_name_twice_is_one_job_with_the_last_result() {
        let v = judge(r#"{"a":{"result":"failure"},"b":{"result":"success"},"a":{"result":"success"}}"#, "push");
        assert!(v.state == State::Green && v.failed.is_empty(), "{v:?}");
        // The last entry wins even when it has no result.
        assert_eq!(judge(r#"{"a":{"result":"success"},"a":{}}"#, "push").state, State::CantTell);
    }

    #[test]
    fn a_dispatch_that_ran_nothing_is_red() {
        for event in ["workflow_dispatch", "repository_dispatch"] {
            assert_eq!(judge(r#"{"a":{"result":"skipped"}}"#, event).state, State::Red, "{event}");
            assert_ne!(judge(r"{}", event).state, State::Green, "{event}: no entries");
            assert!(judge(r#"{"a":{"result":"skipped"}}"#, event).nothing_ran, "{event}");
        }
        // Something ran, even if it failed: that is red for failing, not for running nothing.
        let ran = judge(r#"{"a":{"result":"failure"}}"#, "workflow_dispatch");
        assert!(ran.state == State::Red && !ran.nothing_ran, "{ran:?}");
        let ok = judge(r#"{"a":{"result":"success"},"b":{"result":"skipped"}}"#, "workflow_dispatch");
        assert!(ok.state == State::Green && !ok.nothing_ran, "{ok:?}");
        // Off a dispatch, all skipped is the usual subset.
        assert_eq!(judge(r#"{"a":{"result":"skipped"}}"#, "push").state, State::Green);
    }

    #[test]
    fn the_summary_head_is_the_scripts() {
        let v = judge(r#"{"rust":{"result":"failure"},"deny":{"result":"skipped"},"lint":{"result":"success"}}"#, "push");
        assert_eq!(v.summary, "## ci: red at 123456789\n\nFailed: rust\n\nSkipped: deny\n");
        assert_eq!(judge(r#"{"rust":{"result":"success"}}"#, "push").summary, "## ci: green at 123456789\n");
        assert_eq!(judge(r#"{"rust":{"result":"skipped"}}"#, "push").summary, "## ci: green at 123456789\n\nSkipped: rust\n");
        // A dispatch that ran nothing is red in the head too, with what was skipped in the order given.
        assert_eq!(
            judge(r#"{"b":{"result":"skipped"},"a":{"result":"skipped"}}"#, "workflow_dispatch").summary,
            "## ci: red at 123456789\n\nSkipped: b a\n"
        );
    }

    #[test]
    fn only_a_yml_suffix_is_the_stem() {
        let needs: Needs = serde_json::from_str(r#"{"a":{"result":"success"}}"#).expect("needs");
        assert!(verdict(&needs, "push", "ci.yaml", "abc").summary.starts_with("## ci.yaml: green at abc\n"));
        assert!(verdict(&needs, "push", "ci.yml", "abc").summary.starts_with("## ci: green at abc\n"));
        assert!(verdict(&needs, "push", ".github/workflows/ci.yml", "abc").summary.starts_with("## .github/workflows/ci:"));
    }
}
