//! What GitHub says about a pull request, and the evidence that jobs gave, for checks with `satisfied_by`. `main.rs` drives
//! it, and `src/result.rs` decides. Whatever can't be read here is no evidence.

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::path::Path;

use anyhow::Context;
use ci_verdict::{Evidence, Plan, Settings};
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use serde_json::value::RawValue;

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

/// The jobs whose evidence the checks of `given` accept, or of `ci-verdict.toml` when no config is given. Only that one may be
/// missing, and then there are none.
pub(crate) fn vouching(given: Option<&Path>) -> anyhow::Result<BTreeSet<String>> {
    let config = given.unwrap_or(Path::new("ci-verdict.toml"));
    let text = match std::fs::read_to_string(config) {
        Err(e) if given.is_none() && e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        text => text.with_context(|| format!("read {}", config.display()))?,
    };
    let settings = Settings::parse(&text).with_context(|| format!("{}", config.display()))?;
    Ok(settings.check.into_values().flat_map(|check| check.satisfied_by).collect())
}

/// The evidence of each job that `plan` accepts one from, from the text of GitHub's `needs`. Nothing else in it is decoded: what
/// another job gave decides nothing here, so it can't be an error either.
pub(crate) fn given(plan: &Plan, needs: &str) -> serde_json::Result<BTreeMap<String, Evidence>> {
    let accepted: BTreeSet<&String> = plan.checks.values().flat_map(|check| &check.satisfied_by).collect();
    if accepted.is_empty() {
        return Ok(BTreeMap::new());
    }
    let needs: BTreeMap<String, &RawValue> = serde_json::from_str(needs)?;
    let read = |job: &String| match read(needs.get(job)?.get()) {
        Ok(None) => None,
        Ok(Some(evidence)) => Some((job.clone(), evidence)),
        Err(why) => Some((job.clone(), Evidence::unreadable(why.to_string()))),
    };
    Ok(accepted.into_iter().filter_map(read).collect())
}

/// The evidence in one entry of `needs`. `None` for an output that wasn't set, which GitHub also gives as an empty text.
fn read(job: &str) -> serde_json::Result<Option<Evidence>> {
    let job: Once<&RawValue> = serde_json::from_str(job)?;
    let Some(outputs) = job.0.get("outputs") else { return Ok(None) };
    let outputs: Option<Once<&RawValue>> = serde_json::from_str(outputs.get())?;
    let Some(output) = outputs.as_ref().and_then(|outputs| outputs.0.get(OUTPUT)) else { return Ok(None) };
    match serde_json::from_str::<Option<String>>(output.get())? {
        Some(text) if !text.is_empty() => parse(&text).map(Some),
        _ => Ok(None),
    }
}

fn parse(text: &str) -> serde_json::Result<Evidence> {
    let fields: Once<&RawValue> = serde_json::from_str(text)?;
    if let Some(odd) = fields.0.keys().find(|key| !matches!(key.as_str(), "commit" | "checks")) {
        return Err(Error::custom(format!("unknown field {odd}")));
    }
    let field = |name| fields.0.get(name).map(|value| value.get()).ok_or_else(|| Error::missing_field(name));
    let commit: String = serde_json::from_str(field("commit")?)?;
    let checks: Once<String> = serde_json::from_str(field("checks")?)?;
    if let Some((name, _)) = checks.0.iter().find(|(_, by)| by.trim().is_empty()) {
        return Err(Error::custom(format!("it doesn't say by whom {name} was checked")));
    }
    Ok(Evidence::new(commit, checks.0))
}

/// An object with each key once. serde's own map takes the last of a repeated key, so a text with two commits would be for the
/// second.
struct Once<V>(BTreeMap<String, V>);

impl<'de, V: Deserialize<'de>> Deserialize<'de> for Once<V> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OnceVisitor<V>(PhantomData<V>);

        impl<'de, V: Deserialize<'de>> Visitor<'de> for OnceVisitor<V> {
            type Value = Once<V>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Once<V>, A::Error> {
                let mut fields = BTreeMap::new();
                while let Some((key, value)) = access.next_entry::<String, V>()? {
                    if fields.contains_key(&key) {
                        return Err(A::Error::custom(format!("{key} is given twice")));
                    }
                    fields.insert(key, value);
                }
                Ok(Once(fields))
            }
        }

        deserializer.deserialize_map(OnceVisitor(PhantomData))
    }
}
