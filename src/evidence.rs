//! What GitHub says about a pull request, and the evidence that jobs gave, for checks with `satisfied_by`. `main.rs` drives
//! it, and `src/result.rs` decides. Whatever can't be read here is no evidence.

use std::collections::BTreeMap;
use std::path::Path;

use ci_verdict::{Evidence, Plan};
use serde_json::Value;

use crate::{commit, git};

/// The output of a job that holds its evidence.
const OUTPUT: &str = "evidence";

/// The commits of the pull request that this run is for, from the file GitHub's runner writes about the event.
pub(crate) struct PullRequest {
    base: String,
    /// The newest commit of its branch, not the merge that GitHub makes of it.
    pub(crate) head: String,
}

impl PullRequest {
    /// `None` for any other event, `pull_request_target` too, and when the file can't be read.
    pub(crate) fn of_this_run() -> Option<Self> {
        if std::env::var_os("GITHUB_EVENT_NAME")? != "pull_request" {
            return None;
        }
        let event: Value = serde_json::from_slice(&std::fs::read(std::env::var_os("GITHUB_EVENT_PATH")?).ok()?).ok()?;
        let sha = |side: &str| event.get("pull_request")?.get(side)?.get("sha")?.as_str().map(str::to_owned);
        Some(Self { base: sha("base")?, head: sha("head")? })
    }

    /// Whether `text` is what the config `own` (its paths in the repository) says at `base`, and `base` is where the pull
    /// request goes, not a commit of its own: GitHub's base, or the first parent of its merge commit.
    pub(crate) fn left_config(&self, own: &[impl AsRef<Path>], text: &str, base: &str, head: &str) -> bool {
        let id = |rev: &str| commit(Path::new("."), rev).ok();
        let (Some(base), Some(at)) = (id(base), id(head)) else { return false };
        let merge = id(&format!("{at}^2")).is_some_and(|second| second == self.head);
        let known = (merge || at == self.head) && (base == self.base || (merge && id(&format!("{at}^1")).as_ref() == Some(&base)));
        let same = |path: &Path| {
            let Some(path) = path.to_str() else { return false };
            git(&["cat-file", "blob", &format!("{base}:{path}")]).is_ok_and(|out| out.status.success() && out.stdout == text.as_bytes())
        };
        known && !own.is_empty() && own.iter().all(|path| same(path.as_ref()))
    }
}

/// The evidence of each job that `plan` accepts one from, from GitHub's `needs`.
pub(crate) fn given(plan: &Plan, needs: &Value) -> BTreeMap<String, Evidence> {
    let jobs = plan.checks.values().flat_map(|check| &check.satisfied_by);
    jobs.filter_map(|job| Some((job.clone(), read(needs.get(job)?.get("outputs")?.get(OUTPUT)?)?))).collect()
}

/// `None` for an output that wasn't set, which GitHub also gives as an empty text.
fn read(output: &Value) -> Option<Evidence> {
    match output {
        Value::Null => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(parse(text).unwrap_or_else(Evidence::unreadable)),
        _ => Some(Evidence::unreadable("it isn't a text")),
    }
}

fn parse(text: &str) -> Result<Evidence, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let fields = value.as_object().ok_or("it isn't an object")?;
    if let Some(odd) = fields.keys().find(|key| !matches!(key.as_str(), "commit" | "checks")) {
        return Err(format!("unknown field {odd}"));
    }
    let commit = fields.get("commit").and_then(Value::as_str).ok_or("`commit` isn't a text")?;
    let checks = fields.get("checks").and_then(Value::as_object).ok_or("`checks` isn't an object")?;
    let by = |(name, by): (&String, &Value)| match by.as_str() {
        Some(by) if !by.trim().is_empty() => Ok((name.clone(), by.to_owned())),
        _ => Err(format!("it doesn't say by whom {name} was checked")),
    };
    Ok(Evidence::new(commit, checks.iter().map(by).collect::<Result<_, _>>()?))
}
