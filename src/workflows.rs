//! Whether a required check always reports: on a pull request and, when asked, on a merge queue
//! entry, whatever the jobs it needs did, and with every other job of the workflow feeding it. Pure:
//! it takes the text of a workflow and answers with one line per problem, or refuses text it cannot
//! judge.
//!
//! The parser is saphyr's, with its defaults kept: aliases are resolved by cloning the anchored
//! node (past a budget of nodes, so a crafted workflow cannot expand without bound), and a mapping
//! with the same key twice is an error. What it leaves as a `BadValue` -- an alias to nothing, a
//! scalar that didn't parse under its tag -- is refused here wherever a judged field holds one.

pub(crate) mod dispatch;

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use anyhow::{Context as _, bail};
use saphyr::{LoadableYamlNode, Scalar, ScalarStyle, Yaml, YamlLoader};

/// The problem with an `--outside` entry naming a job `file` doesn't have.
pub(crate) fn outside_problem(file: &str, job: &str) -> String {
    format!("--outside {file}:{job} names a job that {file} doesn't have")
}

/// What one workflow says about the required checks.
pub(crate) struct Judged {
    /// Every way a required check it posts could fail to report, one line each.
    pub(crate) problems: Vec<String>,
    /// The required checks a job of it posts by name.
    pub(crate) posted: BTreeSet<String>,
    /// Each job whose check name can't be read from the text, and why: it may post any check.
    pub(crate) unknown: Vec<String>,
    /// Each required check that a job of `unknown` is written with the name of, where that job has a problem if it posts
    /// it, and a line that says this can't be told. The line says nothing new when no job surely posts the check.
    pub(crate) doubts: Vec<(String, String)>,
    /// What can't be told of a required check it posts, one line each: never a pass.
    pub(crate) unsure: Vec<String>,
    /// It posts a required check and doesn't run on `merge_group`, which wasn't asked about: with a
    /// merge queue the check would never come.
    pub(crate) no_merge_group: bool,
    /// Each step of a job posting a required check that may fail without failing the job, one line each:
    /// no problem, as an advisory step is meant to.
    pub(crate) lenient_steps: Vec<String>,
}

/// A job of a workflow, with the fields it was written with.
struct Job<'a> {
    id: String,
    /// The check it posts as written: its `name:` if set, else its id.
    check: String,
    /// The checks GitHub names it by: `check`, or one for each job of its matrix. `None` when only
    /// GitHub knows them: a name with an expression, a matrix this can't expand, or a `uses:`.
    checks: Option<Vec<String>>,
    /// The check of each job of its matrix, twice when two post the same one, and also of those that may be left out.
    /// Empty when `checks` is `None`.
    every: Vec<String>,
    /// Its name with the matrix not put in: `check`, and also as GitHub writes that when it skips the job, if that differs.
    unexpanded: Vec<String>,
    /// The jobs it needs, or none when that can't be read.
    needs: Vec<String>,
    /// Why `checks` is `None`.
    why: String,
    /// Why GitHub may post another name than `check`, for a `name:` that is a bare number.
    odd_name: Option<String>,
    /// For a `continue-on-error:` that is one value of its matrix, what it is for each of `checks`.
    tolerated: Option<BTreeMap<String, Tolerated>>,
    /// For the same, the worst of all jobs of its matrix, also when `checks` is `None` for its name.
    worst: Option<Tolerated>,
    fields: Vec<(&'a Yaml<'a>, &'a Yaml<'a>)>,
}

/// Whether GitHub lets a job of a matrix fail without failing the run. Jobs that post the same check
/// count as the worst of them, the last of these.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tolerated {
    No,
    /// Not told by the matrix, and why.
    Unsure(String),
    Yes,
}

/// Whether a job's failure turns a required check red, the best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Covered {
    /// Each check it posts is required and posted by no other job, or a job that posts such a check needs it.
    Yes,
    /// That depends on a job whose checks the workflows don't settle.
    Unsure,
    No,
}

/// The jobs of a workflow around the one that is judged.
struct Around<'a> {
    file: &'a str,
    jobs: &'a [Job<'a>],
    ids: BTreeSet<&'a str>,
    outside: BTreeSet<&'a str>,
    /// For each of `jobs`.
    covered: Vec<Covered>,
}

/// What a trigger is written with.
enum Event<'a> {
    /// The event, with nothing after it: `pull_request:`.
    Bare,
    /// The event's filters, as a mapping.
    Fields(Vec<(&'a Yaml<'a>, &'a Yaml<'a>)>),
    /// Anything else, which can't be read as filters.
    Other,
}

/// Every way a required check in `text` (the workflow `file`) could fail to report, or report green
/// when a job it needed failed. `required` names the checks and `outside` the jobs of this workflow
/// deliberately left out of a required job's `needs:`. It also says which required checks the
/// workflow posts, and which of its jobs post a check whose name only GitHub knows. A workflow that
/// doesn't run on `merge_group` is a problem only with `merge_queue`: the text can't say whether the
/// repository has a queue. Without it, the answer says that this was left out. `posters` counts the
/// jobs of all workflows, this one too.
pub(crate) fn problems(
    file: &str,
    text: &str,
    required: &[String],
    outside: &[String],
    merge_queue: bool,
    posters: &Posters,
) -> anyhow::Result<Judged> {
    let docs = one_workflow(file, text)?;
    let top = entries_of(file, &docs[0], "the workflow")?;

    let (jobs, unknown) = jobs_of(file, text, &top, required)?;
    let mut required_names: Vec<&str> = Vec::new();
    for name in required {
        if !required_names.contains(&name.as_str()) {
            required_names.push(name);
        }
    }

    let around = Around {
        file,
        jobs: &jobs,
        ids: jobs.iter().map(|job| job.id.as_str()).collect(),
        outside: outside.iter().map(String::as_str).collect(),
        covered: covered(&jobs, &required_names, posters),
    };
    // Which jobs need each job, with the needs that the lines so far ask for.
    let mut needed_by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for job in &jobs {
        for need in &job.needs {
            needed_by.entry(need).or_default().push(&job.id);
        }
    }

    let (mut found, mut unsure): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut lenient_steps: Vec<String> = Vec::new();
    // The first check that a job surely posts, and that one may post.
    let (mut posting, mut maybe_posting): (Option<&str>, Option<(&str, &Job<'_>)>) = (None, None);
    let mut posted: BTreeSet<String> = BTreeSet::new();
    let mut doubts: Vec<(String, String)> = Vec::new();
    for job in &jobs {
        let needing = dependents(&needed_by, &job.id);
        let Some(checks) = &job.checks else {
            // It is judged by the name it is written with, but as only GitHub knows its checks, a problem is a doubt.
            for check in job.unexpanded.iter().filter(|check| required_names.contains(&check.as_str())) {
                lenient_steps.extend(lenient_steps_of(file, job, "may post", check)?);
                maybe_posting.get_or_insert((check.as_str(), job));
                let mut open = Vec::new();
                let judged = job_problems(&around, job, check, &needing, &mut open)?;
                if !judged.problems.is_empty() || !open.is_empty() {
                    doubts.push((check.clone(), doubt(file, job, check)));
                }
            }
            continue;
        };
        // GitHub skips a matrix job before it expands the matrix: the one check it then posts, as
        // skipped, has the name unexpanded.
        let skipped: &[String] = if !checks.contains(&job.check) && can_skip(file, job)? { &job.unexpanded } else { &[] };
        let mut judged = false;
        let mut advised: Vec<&str> = Vec::new();
        for check in checks.iter().chain(skipped) {
            if !required_names.contains(&check.as_str()) {
                continue;
            }
            // The steps are the same for each check of a matrix job.
            if !std::mem::replace(&mut judged, true) {
                lenient_steps.extend(lenient_steps_of(file, job, "posts", check)?);
            }
            posting.get_or_insert(check.as_str());
            posted.insert(check.clone());
            let of_job = job_problems(&around, job, check, &needing, &mut unsure)?;
            found.extend(of_job.problems);
            advised = of_job.advised;
        }
        for need in advised {
            needed_by.entry(need).or_default().push(&job.id);
        }
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for job in outside {
        if seen.insert(job.as_str()) && !around.ids.contains(job.as_str()) {
            found.push(outside_problem(file, job));
        }
    }

    let mut no_merge_group = false;
    if let Some(check) = posting {
        let events = events_of(file, &top)?;
        no_merge_group = !merge_queue && !events.iter().any(|(name, _)| name == "merge_group");
        found.extend(trigger_problems(file, &events, check, merge_queue)?);
    } else if let Some((check, job)) = maybe_posting {
        let events = events_of(file, &top)?;
        no_merge_group = !merge_queue && !events.iter().any(|(name, _)| name == "merge_group");
        if !trigger_problems(file, &events, check, merge_queue)?.is_empty() && !doubts.iter().any(|(of, _)| of == check) {
            doubts.push((check.to_owned(), doubt(file, job, check)));
        }
    }
    Ok(Judged { problems: found, posted, unknown, doubts, unsure, no_merge_group, lenient_steps })
}

/// `text` as the one document of a workflow.
fn one_workflow<'a>(file: &str, text: &'a str) -> anyhow::Result<Vec<Yaml<'a>>> {
    let docs = Yaml::load_from_str(text).map_err(|e| anyhow::anyhow!("{file}: can't be read as YAML: {e}"))?;
    if docs.len() != 1 {
        bail!("{file}: can't be read as one workflow: it has {} YAML documents", docs.len());
    }
    if docs[0].is_badvalue() {
        bail!("{file}: can't be read as YAML: it is empty, or an alias to nothing");
    }
    Ok(docs)
}

/// The jobs of the workflow `text`, whose fields are `top`, and each whose checks can't be told, or not all of the
/// `required` ones, with why.
fn jobs_of<'a>(
    file: &str,
    text: &str,
    top: &[(&'a Yaml<'a>, &'a Yaml<'a>)],
    required: &[String],
) -> anyhow::Result<(Vec<Job<'a>>, Vec<String>)> {
    let (mut jobs, mut unknown): (Vec<Job<'a>>, Vec<String>) = (Vec::new(), Vec::new());
    if let Some(jobs_node) = field(top, "jobs")
        && !is_null(jobs_node)
    {
        for (id_node, job_node) in entries_of(file, jobs_node, "jobs")? {
            let id = key_text(file, id_node, "a job id")?;
            if id.is_empty() {
                bail!("{file}: a job with an empty id can't be read");
            }
            if is_null(job_node) {
                bail!("{file}: job {id} has nothing under it, so it can't be read");
            }
            let fields = entries_of(file, job_node, &format!("job {id}"))?;
            let name = match field(&fields, "name") {
                None => None,
                Some(name) => scalar_text(file, name, &format!("job {id}'s name"))?.filter(|name| !name.is_empty()),
            };
            let check = name.clone().unwrap_or_else(|| id.clone());
            let needs = field(&fields, "needs").and_then(|node| name_list(file, node, "needs", false).ok()).unwrap_or_default();
            let unexpanded = std::iter::once(check.clone()).chain(as_github_writes(&check).filter(|name| *name != check)).collect();
            jobs.push(Job {
                id,
                check,
                checks: None,
                every: Vec::new(),
                unexpanded,
                needs,
                why: String::new(),
                odd_name: None,
                tolerated: None,
                worst: None,
                fields,
            });
        }
    }
    // A matrix's values and a name that is a number are read again as written, and only when a job has one.
    let raw = if jobs.iter().any(|job| field(&job.fields, "strategy").is_some_and(|node| !is_null(node)) || may_be_number(job)) {
        Some(load_as_written(text))
    } else {
        None
    };
    let written = raw.as_ref().map(|docs| docs.as_ref().map_err(Clone::clone).and_then(|docs| written_jobs(docs)));
    for job in &mut jobs {
        if may_be_number(job)
            && let Some(written) = &written
        {
            let jobs = written.as_ref().map_err(Clone::clone);
            let job_node = jobs.and_then(|jobs| jobs.get(job.id.as_str()).ok_or_else(|| "its name can't be read as written".to_owned()));
            let name = job_node.and_then(|node| written_field(node, "name", "the job")).and_then(|node| matrix_scalar(node, "its name"));
            job.odd_name = name.err();
        }
        let matrix = matrix_of(file, job, written.as_ref());
        if let (Ok(Some(matrix)), Some(key)) = (&matrix, tolerance_key(job)) {
            job.worst = (0..matrix.combos.len()).map(|i| tolerated_by_job(key, matrix, i)).max();
        }
        match checks_of(job, matrix) {
            Ok(posts) => {
                let open = posts.maybe.iter().filter(|name| required.contains(name));
                unknown.extend(
                    open.map(|name| format!("{file} job {} (an exclude entry with an expression may leave out its job {name})", job.id)),
                );
                (job.checks, job.every, job.tolerated) = (Some(posts.checks), posts.every, posts.tolerated);
            }
            Err(why) => {
                unknown.push(format!("{file} job {} ({why})", job.id));
                (job.checks, job.why) = (None, why);
            }
        }
    }
    Ok((jobs, unknown))
}

/// Whether the `name:` of `job` may be a number to GitHub, which then posts it as .NET prints that: `1.10` as `1.1`. Quoted,
/// it is a text, which only the workflow as written tells.
fn may_be_number(job: &Job<'_>) -> bool {
    let node = field(&job.fields, "name").map(plain);
    matches!(node, Some(Yaml::Value(Scalar::Integer(_) | Scalar::FloatingPoint(_)))) || number(&job.check) != Number::No
}

/// The line for `job`, whose checks only GitHub knows, when it is written with the name of the required check `check` and
/// would have a problem if it posts it.
fn doubt(file: &str, job: &Job<'_>, check: &str) -> String {
    format!(
        "{file}: can't tell whether job {} posts the required check {check}, whose name it is written with: {}. If it does, the check might not report, or not see a failure",
        job.id, job.why
    )
}

/// How many jobs of all workflows post each required check: a job counts as turning one red only when no other posts it.
#[derive(Debug, Default)]
pub(crate) struct Posters(BTreeMap<String, Count>);

#[derive(Debug, Default)]
struct Count {
    surely: usize,
    maybe: usize,
}

/// Adds the jobs of the workflow `text` to `posters`, for each of the `required` checks.
pub(crate) fn add_posters(file: &str, text: &str, required: &[String], posters: &mut Posters) -> anyhow::Result<()> {
    let docs = one_workflow(file, text)?;
    let (jobs, _) = jobs_of(file, text, &entries_of(file, &docs[0], "the workflow")?, required)?;
    for job in &jobs {
        for name in required.iter().collect::<BTreeSet<_>>() {
            let of_job = count(file, job, name)?;
            let count = posters.0.entry(name.clone()).or_default();
            count.surely += of_job.surely;
            count.maybe += of_job.maybe;
        }
    }
    Ok(())
}

/// How many times `job` posts the check `name`.
fn count(file: &str, job: &Job<'_>, name: &str) -> anyhow::Result<Count> {
    let mut count = Count::default();
    let Some(checks) = &job.checks else {
        count.maybe = usize::from(may_post(job, name));
        return Ok(count);
    };
    let times = job.every.iter().filter(|check| *check == name).count();
    *(if checks.iter().any(|check| check == name) { &mut count.surely } else { &mut count.maybe }) += times;
    count.maybe += job.every.iter().filter(|check| *check != name && may_be_same(check, name)).count();
    // When it is skipped, a matrix job posts its name unexpanded instead.
    let skippable = !checks.contains(&job.check) && can_skip(file, job)?;
    count.maybe += usize::from(skippable && job.unexpanded.iter().any(|written| may_be_same(written, name)));
    count.maybe += usize::from(job.check.trim().is_empty() && may_post(job, name));
    Ok(count)
}

/// The jobs of a workflow that a dispatch starts which post a required check, one line each, and those that may.
#[derive(Debug, Default)]
pub(crate) struct Dispatched {
    pub(crate) problems: Vec<String>,
    /// Never a pass.
    pub(crate) unsure: Vec<String>,
}

/// Which jobs of the workflow `text` post one of the `required` checks in a run that a dispatch starts. Such a run can be asked
/// for some jobs only, and its check then says nothing of the others. An `if:` that leaves the job out changes nothing: GitHub
/// posts the check of a skipped job too, and takes it for a pass.
pub(crate) fn dispatched(file: &str, text: &str, required: &[String]) -> anyhow::Result<Dispatched> {
    let mut found = Dispatched::default();
    let docs = one_workflow(file, text)?;
    let top = entries_of(file, &docs[0], "the workflow")?;
    let events: Vec<String> = events_of(file, &top)?.into_iter().map(|(name, _)| name).filter(|name| name.ends_with("_dispatch")).collect();
    if events.is_empty() {
        return Ok(found);
    }
    let events = events.join(" and ");
    for job in &jobs_of(file, text, &top, required)?.0 {
        for name in required.iter().collect::<BTreeSet<_>>() {
            let count = count(file, job, name)?;
            if count.surely > 0 {
                found.problems.push(format!(
                    "{file} runs on {events}, and its job {} posts the required check {name}: a run of only some jobs can turn it green. Dispatch a workflow that calls this one instead, so that the check has another name",
                    job.id
                ));
            } else if count.maybe > 0 {
                found.unsure.push(format!(
                    "{file} runs on {events}, and it can't be told whether its job {} posts the required check {name} there",
                    job.id
                ));
            }
        }
    }
    Ok(found)
}

/// A part of a check's name.
#[derive(Clone, Copy)]
enum Part<'a> {
    Text(&'a str),
    /// What only GitHub knows. It can be anything, and also empty.
    Any,
}

/// Whether `job`, whose checks only GitHub knows, may post the check `name`, by what is written of its name. The answer
/// is no only where the written text rules it out.
fn may_post(job: &Job<'_>, name: &str) -> bool {
    if job.odd_name.is_some() {
        // However GitHub prints a number: `1E+15`, `-Infinity`, `NaN`. A matrix or a call only adds to its end.
        let name = name.trim_start().to_lowercase();
        return name.starts_with(|c: char| c.is_ascii_digit() || "-\u{221e}".contains(c))
            || name.starts_with("inf")
            || name.starts_with("nan");
    }
    // What GitHub does with a blank name isn't documented: it may take the id, as without a name.
    let written = if job.check.trim().is_empty() { &job.id } else { &job.check };
    let (mut own, mut rest) = (Vec::new(), written.as_str());
    while let Some((before, after)) = rest.split_once("${{") {
        let Some((expression, after)) = after.split_once("}}") else { return true };
        // A `}}` in a text of the expression doesn't end it.
        if expression.matches('\'').count() % 2 == 1 {
            return true;
        }
        own.extend([Part::Text(before), Part::Any]);
        rest = after;
    }
    own.push(Part::Text(rest));
    if let Some(Part::Text(first)) = own.first()
        && cut(name, first)
    {
        return true;
    }
    // A matrix puts its values after the name, and a called workflow the names of its jobs, after those of the calls in it.
    let values = [Part::Text(" ("), Part::Any];
    let called = [Part::Text(" / "), Part::Any];
    let matrix = field(&job.fields, "strategy").is_some_and(|node| !is_null(node));
    let calls = field(&job.fields, "uses").is_some();
    let with = |tail: &[Part<'_>]| fits(&[own.as_slice(), tail].concat(), name);
    with(&[]) || (matrix && !calls && with(&values)) || (calls && with(&called)) || (calls && matrix && with(&[values, called].concat()))
}

/// Whether GitHub may take the checks `written` and `name` for one. Its documentation doesn't say whether it trims a name
/// or tells upper from lower case, so names that differ only so may be the same.
fn may_be_same(written: &str, name: &str) -> bool {
    fits(&[Part::Text(written)], name) || (written.encode_utf16().count() > NAME_CHARS && cut(name, written))
}

/// Whether `parts`, one after the other, can be `name`, without regard to case, to spaces at either end and to how many
/// there are in a row.
fn fits(parts: &[Part<'_>], name: &str) -> bool {
    let name = folded(name.trim());
    // How much of `name` the parts so far can be.
    let mut ends = BTreeSet::from([0]);
    for part in parts {
        let Part::Text(text) = part else {
            ends = ends.first().map_or_else(BTreeSet::new, |first| (*first..=name.len()).collect());
            continue;
        };
        for c in folded(text) {
            let mut next = BTreeSet::new();
            for end in ends {
                if name.get(end) == Some(&c) {
                    next.insert(end + 1);
                }
                // A space at an end of the name, or after another one, may not count.
                if c == ' ' && (end == 0 || end == name.len() || name[end - 1] == ' ') {
                    next.insert(end);
                }
            }
            ends = next;
        }
    }
    ends.contains(&name.len())
}

/// `text` without case, and with each run of spaces as one.
fn folded(text: &str) -> Vec<char> {
    let mut out: Vec<char> = Vec::new();
    for c in text.chars() {
        if !c.is_whitespace() {
            out.extend(c.to_lowercase().flat_map(char::to_uppercase));
        } else if out.last() != Some(&' ') {
            out.push(' ');
        }
    }
    out
}

/// Whether `name` is as long as GitHub lets a name be, so that it may be cut, and begins as `start` does.
fn cut(name: &str, start: &str) -> bool {
    // Neither the `...` nor a character that the cut splits is compared.
    let mut units = 0;
    let kept = name.trim_start().chars().take_while(|c| {
        units += c.len_utf16();
        units < NAME_CHARS - 3
    });
    let kept = folded(&kept.collect::<String>());
    name.encode_utf16().count() >= NAME_CHARS && kept.iter().zip(folded(start.trim_start())).all(|(a, b)| *a == b)
}

/// Whether each of `jobs` turns one of the `required` checks red when it fails, with `posters` the jobs of all workflows.
/// What else is wrong with the job that posts the check, such as an `if:` that can skip it, is a problem of that job.
/// That a job looks at the results of what it needs is taken for granted.
fn covered(jobs: &[Job<'_>], required: &[&str], posters: &Posters) -> Vec<Covered> {
    // Of two jobs that post the same check, the text doesn't say which one counts.
    let alone = |name: &String| match posters.0.get(name) {
        _ if !required.contains(&name.as_str()) => Covered::No,
        Some(count) if count.surely > 1 => Covered::No,
        Some(count) if count.surely + count.maybe > 1 => Covered::Unsure,
        _ => Covered::Yes,
    };
    let (mut needed, mut maybe_needed): (BTreeSet<&str>, BTreeSet<&str>) = (BTreeSet::new(), BTreeSet::new());
    for job in jobs {
        let needs = job.needs.iter().map(String::as_str);
        let sees = match &job.checks {
            Some(checks) => checks.iter().map(alone).min().unwrap_or(Covered::No),
            None if job.unexpanded.iter().any(|name| required.contains(&name.as_str())) => Covered::Unsure,
            None => Covered::No,
        };
        match sees {
            Covered::Yes => needed.extend(needs),
            Covered::Unsure => maybe_needed.extend(needs),
            Covered::No => {}
        }
    }
    let covered = |job: &Job<'_>| {
        let own = match &job.checks {
            Some(_) => job.every.iter().map(alone).max().unwrap_or(Covered::No),
            None if job.unexpanded.iter().any(|name| required.contains(&name.as_str())) => Covered::Unsure,
            None => Covered::No,
        };
        let by_need = if needed.contains(job.id.as_str()) {
            Covered::Yes
        } else if maybe_needed.contains(job.id.as_str()) {
            Covered::Unsure
        } else {
            Covered::No
        };
        own.min(by_need)
    };
    jobs.iter().map(covered).collect()
}

/// The jobs that need `job`, themselves or through others.
fn dependents<'a>(needed_by: &BTreeMap<&'a str, Vec<&'a str>>, job: &str) -> BTreeSet<&'a str> {
    let mut found: BTreeSet<&str> = BTreeSet::new();
    let mut left: Vec<&str> = needed_by.get(job).cloned().unwrap_or_default();
    while let Some(id) = left.pop() {
        if found.insert(id) {
            left.extend(needed_by.get(id).into_iter().flatten());
        }
    }
    found
}

/// `name` as GitHub writes it for a matrix job that it skips: it keeps each expression, with one space on either side.
/// `None` when one is more than `matrix.<key>`: how GitHub writes a longer one hasn't been seen.
fn as_github_writes(name: &str) -> Option<String> {
    let (mut out, mut rest) = (String::new(), name);
    while let Some(start) = rest.find("${{") {
        let (before, after) = (&rest[..start], &rest[start + 3..]);
        let end = after.find("}}")?;
        let key = matrix_key(after[..end].trim()).filter(|key| !key.contains('.'))?;
        out.push_str(before);
        out.push_str("${{ matrix.");
        out.push_str(key);
        out.push_str(" }}");
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Some(out)
}

/// The checks a job posts.
#[derive(Debug)]
struct Posts {
    checks: Vec<String>,
    /// The check of each job, with those of `maybe`.
    every: Vec<String>,
    /// Other checks it posts only when an expression in its matrix's `exclude` doesn't leave their jobs out.
    maybe: Vec<String>,
    /// What a `continue-on-error:` from its matrix is for each of `checks`.
    tolerated: Option<BTreeMap<String, Tolerated>>,
}

/// The matrix of `job`, expanded, or why it can't be; `None` for a job without one, or with a `uses:`,
/// whose checks aren't named by it. `written` is each job of the workflow read again with its values as
/// written, for a job with a strategy.
fn matrix_of(file: &str, job: &Job<'_>, written: Option<&Result<BTreeMap<&str, &Yaml<'_>>, String>>) -> Result<Option<Matrix>, String> {
    if field(&job.fields, "uses").is_some() {
        return Ok(None);
    }
    let Some(node) = field(&job.fields, "strategy").filter(|node| !is_null(node)) else {
        return Ok(None);
    };
    // A strategy that can't be read as a mapping without a matrix may well have one.
    if !entries_of(file, node, "a strategy").map_or(true, |entries| field(&entries, "matrix").is_some()) {
        return Ok(None);
    }
    written
        .ok_or_else(|| "it wasn't read as written".to_owned())
        .and_then(|written| written.as_ref().map_err(Clone::clone))
        .and_then(|jobs| written_matrix(jobs, &job.id))
        .and_then(expand)
        .map(Some)
        .map_err(|why| format!("its matrix can't be expanded here: {why}"))
}

/// The checks `job` posts, by the names GitHub gives them, or why only GitHub knows them. A job
/// that calls a reusable workflow posts one check for each job there, named `<this job> / <that
/// job>`. A matrix makes one job of each of its combinations, named by its `name:` with
/// `${{ matrix.<key> }}` put in, or else by its `name:` or id with the combination's values after it:
/// `test (Linux, 1)`. Any other expression in the name is known only when the job runs. `matrix` is
/// what [`matrix_of`] says of the job.
/// With the checks comes what a `continue-on-error:` that is one value of the matrix is for each.
fn checks_of(job: &Job<'_>, matrix: Result<Option<Matrix>, String>) -> Result<Posts, String> {
    if field(&job.fields, "uses").is_some() {
        return Err("it calls a reusable workflow, whose checks are named `<caller> / <called job>`".to_owned());
    }
    if let Some(why) = &job.odd_name {
        return Err(why.clone());
    }
    if let Some(matrix) = matrix? {
        let names = matrix_names(&job.check, &matrix)?;
        let (mut checks, mut maybe): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        for ((_, sure), name) in matrix.combos.iter().zip(&names) {
            let list = if *sure { &mut checks } else { &mut maybe };
            if !list.contains(name) {
                list.push(name.clone());
            }
        }
        if checks.is_empty() && !maybe.is_empty() {
            return Err("an exclude entry with an expression may leave out each job of its matrix".to_owned());
        }
        maybe.retain(|name| !checks.contains(name));
        let tolerated = tolerance_key(job).map(|key| {
            let mut all = tolerated_by(key, &names, &matrix);
            all.retain(|name, _| checks.contains(name));
            all
        });
        return Ok(Posts { checks, every: names, maybe, tolerated });
    }
    if job.check.contains("${{") {
        return Err("its name is an expression".to_owned());
    }
    Ok(Posts { checks: vec![job.check.clone()], every: vec![job.check.clone()], maybe: Vec::new(), tolerated: None })
}

/// The key of a `continue-on-error: ${{ matrix.<key> }}` of `job`.
fn tolerance_key<'a>(job: &Job<'a>) -> Option<&'a str> {
    match plain(field(&job.fields, "continue-on-error")?) {
        Yaml::Value(Scalar::String(s)) => whole_expression(s).and_then(matrix_key),
        _ => None,
    }
}

/// What `continue-on-error: ${{ matrix.<key> }}` is for each check of `names`, the check of each job
/// of `matrix`.
fn tolerated_by(key: &str, names: &[String], matrix: &Matrix) -> BTreeMap<String, Tolerated> {
    let mut out: BTreeMap<String, Tolerated> = BTreeMap::new();
    for (i, name) in names.iter().enumerate() {
        let one = tolerated_by_job(key, matrix, i);
        let worst = out.entry(name.clone()).or_insert(Tolerated::No);
        if one > *worst {
            *worst = one;
        }
    }
    out
}

/// What `continue-on-error: ${{ matrix.<key> }}` is for the job `index` of `matrix`: one that may be left out
/// is never told to be lenient.
fn tolerated_by_job(key: &str, matrix: &Matrix, index: usize) -> Tolerated {
    let (combo, sure) = &matrix.combos[index];
    match tolerated_for(key, matrix, combo) {
        Tolerated::Yes if !sure => {
            Tolerated::Unsure("which is true for a job that an exclude entry with an expression may leave out".to_owned())
        }
        other => other,
    }
}

/// What `continue-on-error: ${{ matrix.<key> }}` is for the job `combo` of `matrix`. GitHub takes only
/// a boolean there, so any other value, a missing one or text such as `'false'` isn't told.
fn tolerated_for(key: &str, matrix: &Matrix, combo: &Combo) -> Tolerated {
    match matrix.value(combo, key) {
        Some(Value::Bool(false)) => Tolerated::No,
        Some(Value::Bool(true)) => Tolerated::Yes,
        Some(Value::Str(text)) => Tolerated::Unsure(format!("which is the text {text:?} for it, not true or false")),
        Some(Value::Num(n)) => Tolerated::Unsure(format!("which is the number {n} for it, not true or false")),
        Some(Value::Null | Value::Unknown(_)) => Tolerated::Unsure("which is null for it, not true or false".to_owned()),
        Some(Value::List(_) | Value::Map(_)) => Tolerated::Unsure("which is a list or a mapping for it, not true or false".to_owned()),
        None => Tolerated::Unsure(format!("and its matrix gives it no {key}")),
    }
}

/// The expression `text` is, when it is one `${{ }}` and nothing else, no space around it either.
fn whole_expression(text: &str) -> Option<&str> {
    text.strip_prefix("${{")?.strip_suffix("}}").map(str::trim)
}

/// The key of `matrix.<key>`, when that is all `expression` is. A key of a mapping in the matrix follows
/// its own after a dot: `job.os`.
fn matrix_key(expression: &str) -> Option<&str> {
    let name = |key: &str| {
        key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    expression.strip_prefix("matrix.").filter(|path| path.split('.').all(name))
}

/// The most jobs GitHub makes of one matrix: more, and the run fails. It is also the most `include`
/// and `exclude` entries read here.
const MATRIX_JOBS: usize = 256;

/// The most characters GitHub keeps of a matrix job's name: it cuts a longer one.
const NAME_CHARS: usize = 100;

/// The most lists and mappings one value of a matrix may be nested in.
const MATRIX_DEPTH: usize = 8;

/// A value of a matrix as GitHub reads it.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Str(String),
    /// A number, as GitHub prints it: at most 15 digits, so it is that number exactly.
    Num(String),
    Bool(bool),
    Null,
    List(Vec<Value>),
    Map(Entries),
    /// Only in an `exclude` entry: an expression that is one of these texts or falsy (`false`, `0`, `''` or
    /// null), or without them anything.
    Unknown(Option<Vec<Value>>),
}

/// A mapping of a matrix: each key with its value, in order.
#[derive(Clone, Debug, Default, PartialEq)]
struct Entries {
    pairs: Vec<(String, Value)>,
    /// Where each key of `pairs` is, by the key in lower case.
    keys: BTreeMap<String, usize>,
}

impl Entries {
    fn push(&mut self, key: String, value: Value) {
        self.keys.insert(key.to_ascii_lowercase(), self.pairs.len());
        self.pairs.push((key, value));
    }

    /// The value of `key`, in lower case: GitHub looks keys up without case.
    fn value(&self, key: &str) -> Option<&Value> {
        self.keys.get(key).map(|i| &self.pairs[*i].1)
    }
}

/// Whether a job of a matrix has the values of an entry. `Maybe` when an expression decides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    No,
    Maybe,
    Yes,
}

impl From<bool> for Match {
    fn from(yes: bool) -> Self {
        if yes { Match::Yes } else { Match::No }
    }
}

impl Value {
    /// The value as GitHub writes it into a name; `None` for null, a list or a mapping.
    fn text(&self) -> Option<&str> {
        match self {
            Value::Str(s) | Value::Num(s) => Some(s),
            Value::Bool(b) => Some(if *b { "true" } else { "false" }),
            Value::Null | Value::List(_) | Value::Map(_) | Value::Unknown(_) => None,
        }
    }

    /// Each value in it that is no list or mapping, in the order written, as `Traverse` of GitHub's runner
    /// goes through them, with where it is.
    fn leaves(&self) -> Vec<(Vec<Step>, &Value)> {
        fn walk<'a>(value: &'a Value, path: &mut Vec<Step>, out: &mut Vec<(Vec<Step>, &'a Value)>) {
            match value {
                Value::List(items) => {
                    for (i, item) in items.iter().enumerate() {
                        path.push(Step::Index(i));
                        walk(item, path, out);
                        path.pop();
                    }
                }
                Value::Map(entries) => {
                    for (key, item) in &entries.pairs {
                        path.push(Step::Key(key.to_ascii_lowercase().into()));
                        walk(item, path, out);
                        path.pop();
                    }
                }
                leaf => out.push((path.clone(), leaf)),
            }
        }
        let mut out = Vec::new();
        walk(self, &mut Vec::new(), &mut out);
        out
    }

    /// The value at `path` in it. GitHub reads one that isn't there as null.
    fn at(&self, path: &[Step]) -> Result<&Value, String> {
        let mut value = self;
        for step in path {
            value = match (value, step) {
                (Value::Map(entries), Step::Key(key)) => entries.value(key).unwrap_or(&Value::Null),
                (Value::List(items), Step::Index(i)) => items.get(*i).unwrap_or(&Value::Null),
                // GitHub then converts the key to a number, or the index to text.
                (Value::Map(_), Step::Index(_)) | (Value::List(_), Step::Key(_)) => {
                    return Err("it compares a list with a mapping".to_owned());
                }
                _ => &Value::Null,
            };
        }
        Ok(value)
    }

    /// Whether `self == other` in GitHub's expressions, where `other` is no list or mapping: strings compare
    /// without case, and values of different types as numbers. What this can't tell is an error.
    fn equals(&self, other: &Value) -> Result<Match, String> {
        match (self, other) {
            (_, Value::Unknown(None)) => Ok(Match::Maybe),
            (_, Value::Unknown(Some(texts))) => {
                // Each falsy value is null, or the number 0 where the types differ.
                let mut any = self.equals(&Value::Null)?;
                for text in texts {
                    any = any.max(self.equals(text)?);
                }
                Ok(any.min(Match::Maybe))
            }
            // A list or a mapping equals only itself.
            (Value::List(_) | Value::Map(_) | Value::Unknown(_), _) | (_, Value::List(_) | Value::Map(_)) => Ok(Match::No),
            (Value::Str(a), Value::Str(b)) => match equal_without_case(a, b) {
                Some(equal) => Ok(equal.into()),
                None => Err(format!("it compares {a:?} with {b:?}, which GitHub compares without case")),
            },
            (Value::Null, Value::Null) => Ok(Match::Yes),
            (Value::Bool(a), Value::Bool(b)) => Ok((a == b).into()),
            (a, b) => Ok(matches!((a.as_number()?, b.as_number()?), (Some(a), Some(b)) if a == b).into()),
        }
    }

    /// The value as the number GitHub converts it to for a comparison, as it prints it. `None` when it equals
    /// no number a matrix has here: text that isn't one, or is infinite.
    fn as_number(&self) -> Result<Option<String>, String> {
        let text = match self {
            Value::Num(n) => return Ok(Some(n.clone())),
            Value::Bool(b) => return Ok(Some(if *b { "1" } else { "0" }.to_owned())),
            Value::Null => return Ok(Some("0".to_owned())),
            Value::List(_) | Value::Map(_) | Value::Unknown(_) => return Ok(None),
            Value::Str(text) => text.trim(),
        };
        // .NET allows zero bytes after a number.
        let unsure = || Err(format!("it compares the text {text:?} with a number"));
        if text.contains('\0') {
            return unsure();
        }
        match number(text) {
            _ if text.is_empty() => Ok(Some("0".to_owned())),
            Number::No => Ok(None),
            Number::Is(n) if n == "-0" => Ok(Some("0".to_owned())),
            Number::Is(n) => Ok(Some(n)),
            Number::Unsure => unsure(),
        }
    }
}

/// Whether two texts are equal without case, as GitHub compares them: one character with one. The runner's
/// source says `OrdinalIgnoreCase`, whose pairs outside ASCII depend on the version of .NET, so they were
/// measured on GitHub on 2026-12-25, with a matrix whose `exclude` left out each pair that is equal: those that
/// are the same in upper case by way of lower case, but for the dotless `ı`, which is neither `i` nor `I`.
/// `None` when they differ only in the case of letters new in Unicode 18: GitHub didn't pair those then, and
/// will with a newer .NET.
fn equal_without_case(a: &str, b: &str) -> Option<bool> {
    let folded = |c: char| c.to_lowercase().flat_map(char::to_uppercase);
    let (mut left, mut right) = (a.chars(), b.chars());
    let mut sure = true;
    loop {
        match (left.next(), right.next()) {
            (None, None) => return sure.then_some(true),
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) if a != 'ı' && b != 'ı' && folded(a).eq(folded(b)) => sure &= !(new_letter(a) || new_letter(b)),
            _ => return Some(false),
        }
    }
}

/// Whether `c` is one of the letters with an upper or lower case that Unicode 18 brought.
fn new_letter(c: char) -> bool {
    matches!(c, '\u{a7dd}' | '\u{a7e2}' | '\u{ab6c}' | '\u{ab6d}' | '\u{1df40}'..='\u{1df95}')
}

/// `text` loaded again with each scalar left as written.
fn load_as_written(text: &str) -> Result<Vec<Yaml<'_>>, String> {
    let mut loader: YamlLoader<'_, Yaml<'_>> = YamlLoader::default();
    loader.early_parse(false);
    saphyr_parser::Parser::new_from_str(text).load(&mut loader, true).map_err(|e| e.to_string())?;
    if let Some(e) = loader.error() {
        return Err(e.to_string());
    }
    Ok(loader.into_documents())
}

/// Each job of the workflow `docs` as written, by its id: read once, as every job with a matrix is
/// looked up in it.
fn written_jobs<'a>(docs: &'a [Yaml<'a>]) -> Result<BTreeMap<&'a str, &'a Yaml<'a>>, String> {
    let [doc] = docs else {
        return Err("it isn't one YAML document".to_owned());
    };
    let Yaml::Mapping(mapping) = written_field(doc, "jobs", "the workflow")? else {
        return Err("jobs isn't a mapping".to_owned());
    };
    let mut jobs = BTreeMap::new();
    for (key, job) in mapping {
        if let Yaml::Representation(id, style, _) = key {
            if *style == ScalarStyle::Plain && id == "<<" {
                return Err("jobs has a merge key".to_owned());
            }
            jobs.insert(id.as_ref(), job);
        }
    }
    Ok(jobs)
}

/// The matrix of job `id` as written.
fn written_matrix<'a>(jobs: &BTreeMap<&str, &'a Yaml<'a>>, id: &str) -> Result<&'a Yaml<'a>, String> {
    let job = jobs.get(id).ok_or_else(|| format!("jobs has no {id} as written"))?;
    let strategy = written_field(job, "strategy", "the job")?;
    written_field(strategy, "matrix", "its strategy")
}

/// The value under `key` in the mapping `node` as written. A merge key, which GitHub doesn't read
/// as one, is refused.
fn written_field<'a>(node: &'a Yaml<'a>, key: &str, what: &str) -> Result<&'a Yaml<'a>, String> {
    let mapping = match node {
        Yaml::Mapping(mapping) => mapping,
        Yaml::Representation(text, ..) if text.contains("${{") => return Err(format!("{what} is an expression")),
        _ => return Err(format!("{what} isn't a mapping")),
    };
    let mut found = None;
    for (k, value) in mapping {
        if let Yaml::Representation(text, style, _) = k {
            if *style == ScalarStyle::Plain && text == "<<" {
                return Err(format!("{what} has a merge key"));
            }
            if text == key {
                found = Some(value);
            }
        }
    }
    found.ok_or_else(|| format!("{what} has no {key} as written"))
}

/// The entries of a mapping of a matrix as GitHub reads them: each key a string, and no key twice
/// without regard to case. `what` names the mapping.
fn matrix_entries<'a>(node: &'a Yaml<'a>, what: &str) -> Result<Vec<(String, &'a Yaml<'a>)>, String> {
    let mapping = match node {
        Yaml::Mapping(mapping) => mapping,
        Yaml::Representation(text, ..) if text.contains("${{") => return Err(format!("{what} is an expression")),
        _ => return Err(format!("{what} isn't a mapping")),
    };
    let (mut entries, mut seen): (Vec<(String, &Yaml<'_>)>, BTreeSet<String>) = (Vec::new(), BTreeSet::new());
    for (k, value) in mapping {
        if matches!(k, Yaml::Representation(text, ScalarStyle::Plain, None) if text == "<<") {
            return Err(format!("{what} has a merge key"));
        }
        let key = match matrix_scalar(k, &format!("a key of {what}"))? {
            Value::Str(key) if key.is_ascii() && !key.is_empty() => key,
            other => return Err(format!("{what} has the key {:?}, which isn't a name in ASCII", other.text().unwrap_or("null"))),
        };
        if !seen.insert(key.to_ascii_lowercase()) {
            return Err(format!("{what} has the key {key} twice, as GitHub reads keys without case"));
        }
        entries.push((key, value));
    }
    Ok(entries)
}

/// The items of the list `node` as written.
fn matrix_list<'a>(node: &'a Yaml<'a>, what: &str) -> Result<&'a [Yaml<'a>], String> {
    match node {
        Yaml::Sequence(items) => Ok(items),
        Yaml::Representation(text, ..) if text.contains("${{") => Err(format!("{what} is an expression")),
        _ => Err(format!("{what} isn't a list")),
    }
}

/// A value as written, read as GitHub reads it: a list or a mapping of values, or a scalar
/// ([`matrix_scalar`]). `open` says whether an expression may stand for one, as in an `exclude` entry.
fn matrix_value(node: &Yaml<'_>, what: &str, open: bool, depth: usize) -> Result<Value, String> {
    if depth > MATRIX_DEPTH {
        return Err(format!("{what} is nested more than {MATRIX_DEPTH} deep"));
    }
    match node {
        Yaml::Sequence(items) => {
            let items = items.iter().map(|item| matrix_value(item, what, open, depth + 1)).collect::<Result<Vec<_>, _>>()?;
            // GitHub puts the items of an expression that is a list in its place, which moves those after it.
            Ok(if items.contains(&Value::Unknown(None)) { Value::Unknown(None) } else { Value::List(items) })
        }
        Yaml::Mapping(_) => {
            let mut entries = Entries::default();
            for (key, node) in matrix_entries(node, what)? {
                entries.push(key, matrix_value(node, what, open, depth + 1)?);
            }
            Ok(Value::Map(entries))
        }
        Yaml::Representation(text, _, None) if open && text.contains("${{") => Ok(Value::Unknown(possible_texts(text))),
        _ => matrix_scalar(node, what),
    }
}

/// A scalar as written, read as GitHub's YAML reads it: quoted, a string; plain, YAML 1.2's core
/// schema. A number GitHub may print another way than here, a tag or an expression is an error.
fn matrix_scalar(node: &Yaml<'_>, what: &str) -> Result<Value, String> {
    let Yaml::Representation(text, style, tag) = node else {
        return Err(format!("{what} can't be read as one value"));
    };
    if tag.is_some() {
        return Err(format!("{what} has a tag"));
    }
    if text.contains("${{") {
        return Err(format!("{what} is an expression"));
    }
    if *style != ScalarStyle::Plain {
        return Ok(Value::Str(text.clone().into_owned()));
    }
    match text.as_ref() {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Value::Null),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    let endless = matches!(text.strip_prefix(['-', '+']).unwrap_or(text), ".inf" | ".Inf" | ".INF");
    match number(text) {
        Number::Is(n) if n != "-0" => Ok(Value::Num(n)),
        Number::No if !endless && !matches!(text.as_ref(), ".nan" | ".NaN" | ".NAN") => Ok(Value::Str(text.clone().into_owned())),
        _ => Err(format!("{what} is the number {text}, which GitHub may print another way")),
    }
}

/// The texts that `text`, a value with an expression in it, can be when it isn't falsy; `None` when it can be
/// anything. Read are texts joined by `&&` and `||`, with any other condition before an `&&`:
/// `github.event_name == 'push' && 'macos-latest'`.
fn possible_texts(text: &str) -> Option<Vec<Value>> {
    let expression = whole_expression(text).filter(|e| !e.contains("${{") && !e.contains("}}"))?;
    // `a && b` is `b`, or `a` when that is falsy; `a || b` is `a` when that is truthy, or else `b`.
    let texts = split_outside(expression, "||")?.into_iter().map(|side| {
        let last = split_outside(side, "&&")?.pop()?.trim();
        let quoted = last.strip_prefix('\'')?.strip_suffix('\'')?;
        // A quote in a text is written twice.
        let inner = quoted.replace("''", "");
        (!inner.contains('\'')).then(|| Value::Str(quoted.replace("''", "'")))
    });
    texts.collect()
}

/// `expression` split at each `operator` that is outside its quoted texts, parentheses and brackets; `None`
/// when those don't close.
fn split_outside<'a>(expression: &'a str, operator: &str) -> Option<Vec<&'a str>> {
    let (mut parts, mut start) = (Vec::new(), 0);
    let (mut quoted, mut depth) = (false, 0_usize);
    for (i, c) in expression.char_indices() {
        match c {
            '\'' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.checked_sub(1)?,
            _ if depth == 0 && i >= start && expression[i..].starts_with(operator) => {
                parts.push(&expression[start..i]);
                start = i + operator.len();
            }
            _ => {}
        }
    }
    parts.push(&expression[start..]);
    (!quoted && depth == 0).then_some(parts)
}

/// What a text is as a number of GitHub's YAML and expressions.
#[derive(Debug, PartialEq)]
enum Number {
    /// Not one.
    No,
    /// One, as GitHub prints it. `-0` stays apart, as .NET's versions print it in two ways.
    Is(String),
    /// One of more than 15 digits, which may lose some; one GitHub prints with an exponent; or hex or
    /// octal past 31 bits, which wraps.
    Unsure,
}

/// `text` as a number: `[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?`, `0x` hex or `0o` octal, printed
/// as .NET's `G15` does. Up to 15 digits a double keeps them all, so they are taken from the text.
fn number(text: &str) -> Number {
    for (prefix, radix) in [("0x", 16), ("0o", 8)] {
        if let Some(digits) = text.strip_prefix(prefix).filter(|s| !s.is_empty() && s.chars().all(|c| c.is_digit(radix))) {
            return match i32::from_str_radix(digits, radix) {
                Ok(i) => Number::Is(i.to_string()),
                Err(_) => Number::Unsure,
            };
        }
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let sign = if text.starts_with('-') { "-" } else { "" };
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let power = exponent.map(|e| e.strip_prefix(['-', '+']).unwrap_or(e));
    if !digits(whole) || !digits(fraction) || (whole.is_empty() && fraction.is_empty()) || power.is_some_and(|e| e.is_empty() || !digits(e))
    {
        return Number::No;
    }
    let all = format!("{whole}{fraction}");
    let leading = all.len() - all.trim_start_matches('0').len();
    let kept = all.trim_matches('0');
    if kept.is_empty() {
        return Number::Is(format!("{sign}0"));
    }
    // Where the point is, counted from the first digit kept.
    let place = exponent.map_or(Some(0), |e| e.parse::<i64>().ok()).and_then(|e| {
        let before = i64::try_from(whole.len()).ok()?.checked_sub(i64::try_from(leading).ok()?)?;
        before.checked_add(e)
    });
    match place {
        // `G15` writes no exponent from 0.0001 up to 15 digits before the point.
        Some(place @ -3..=15) if kept.len() <= 15 => {
            let zeros = |n: i64| "0".repeat(usize::try_from(n).unwrap_or(0));
            let len = i64::try_from(kept.len()).unwrap_or(0);
            Number::Is(if place <= 0 {
                format!("{sign}0.{}{kept}", zeros(-place))
            } else if place >= len {
                format!("{sign}{kept}{}", zeros(place - len))
            } else {
                let (whole, fraction) = kept.split_at(usize::try_from(place).unwrap_or(0));
                format!("{sign}{whole}.{fraction}")
            })
        }
        _ => Number::Unsure,
    }
}

/// The most values compared and copied to expand one matrix: past it, a matrix is too costly to
/// expand here. GitHub's own limit of 256 jobs, each with a few lists, needs far fewer.
const MATRIX_STEPS: usize = 1 << 18;

/// One job of a matrix.
enum Combo {
    /// A combination of the lists: the index of its value in each list, and the `include` entries
    /// that add values to it, in order (a later one's value wins).
    Of { values: Vec<usize>, added: Vec<usize> },
    /// The `include` entry that matched no combination, as a job of its own.
    Own(usize),
}

/// An `include` entry: the values that pick the combinations it adds to, and every value it has.
struct Include {
    filter: Filter,
    entries: Entries,
}

/// Where to go in a value: to a key, in lower case, or an item.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    Key(Rc<str>),
    Index(usize),
}

/// Values that pick combinations of a matrix, one by one as GitHub compares them: the index of a list, where
/// in its value, and the value there, no list or mapping. An empty list or mapping compares nothing.
type Filter = Vec<(usize, Vec<Step>, Value)>;

/// Adds to `filter` what `value`, given for the list `index`, compares.
fn compare_in(filter: &mut Filter, index: usize, value: &Value) {
    filter.extend(value.leaves().into_iter().map(|(path, leaf)| (index, path, leaf.clone())));
}

/// The jobs a matrix makes.
struct Matrix {
    /// Each list, by key, with its values.
    vectors: Vec<(String, Vec<Value>)>,
    /// Where each list is, by its key in lower case.
    lists: BTreeMap<String, usize>,
    includes: Vec<Include>,
    /// Each job, and whether GitHub makes it for sure: an expression in an `exclude` entry may leave it out.
    combos: Vec<(Combo, bool)>,
}

impl Matrix {
    /// The values GitHub names `combo` by, in order: one of each list, or all of an `include`
    /// entry that is a job of its own, with the values that pick a combination first.
    fn named(&self, combo: &Combo) -> Vec<&Value> {
        match combo {
            Combo::Of { values, .. } => self.vectors.iter().zip(values).map(|((_, list), i)| &list[*i]).collect(),
            Combo::Own(entry) => {
                let entry = &self.includes[*entry];
                let (picked, added): (Vec<_>, Vec<_>) =
                    entry.entries.pairs.iter().partition(|(key, _)| self.list(&key.to_ascii_lowercase()).is_some());
                picked.into_iter().chain(added).map(|(_, value)| value).collect()
            }
        }
    }

    /// The index of the list `key`, in lower case: GitHub looks keys up without case.
    fn list(&self, key: &str) -> Option<usize> {
        self.lists.get(key).copied()
    }

    /// The value of `key` in `combo`: a key of the matrix, and after each dot one of the mapping there.
    fn value(&self, combo: &Combo, key: &str) -> Option<&Value> {
        let key = key.to_ascii_lowercase();
        let mut path = key.split('.');
        let first = path.next()?;
        let value = match combo {
            Combo::Of { values, added } => match self.list(first) {
                Some(list) => Some(&self.vectors[list].1[values[list]]),
                None => added.iter().rev().find_map(|entry| self.includes[*entry].entries.value(first)),
            },
            Combo::Own(entry) => self.includes[*entry].entries.value(first),
        };
        path.try_fold(value?, |value, key| match value {
            Value::Map(entries) => entries.value(key),
            _ => None,
        })
    }
}

/// Whether the combination `values` of `vectors` has each value of `filter`. One it doesn't have settles it,
/// whatever can't be told of the others.
fn picks(vectors: &[(String, Vec<Value>)], filter: &Filter, values: &[usize]) -> Result<Match, String> {
    let mut all = Ok(Match::Yes);
    for (list, path, want) in filter {
        match vectors[*list].1[values[*list]].at(path).and_then(|value| value.equals(want)) {
            Ok(Match::No) => return Ok(Match::No),
            Ok(one) => all = all.map(|all| one.min(all)),
            Err(why) => all = Err(why),
        }
    }
    all
}

/// The jobs a matrix makes, as GitHub's runner builds them: every combination of its lists' values,
/// less those an `exclude` entry matches, each with the values of the `include` entries that match
/// it; then each `include` entry that matched none, as a job of its own. A combination that an `exclude`
/// entry matches only for some values of an expression is a job that isn't sure, and so is that of an
/// `include` entry that matches no other combination.
fn expand(matrix: &Yaml<'_>) -> Result<Matrix, String> {
    let mut vectors: Vec<(String, Vec<Value>)> = Vec::new();
    let (mut include, mut exclude): (&[Yaml<'_>], &[Yaml<'_>]) = (&[], &[]);
    for (key, node) in matrix_entries(matrix, "the matrix")? {
        match key.as_str() {
            "include" => include = matrix_list(node, "its include")?,
            "exclude" => exclude = matrix_list(node, "its exclude")?,
            _ => {
                let mut values = Vec::new();
                for item in matrix_list(node, &format!("its {key}"))? {
                    values.push(matrix_value(item, &format!("a value of {key}"), false, 0)?);
                }
                if values.is_empty() {
                    return Err(format!("its {key} has no values"));
                }
                vectors.push((key, values));
            }
        }
    }
    if vectors.is_empty() && include.is_empty() {
        return Err("it has no values".to_owned());
    }
    if include.len() > MATRIX_JOBS || exclude.len() > MATRIX_JOBS {
        return Err(format!("it has more than {MATRIX_JOBS} include or exclude entries"));
    }
    let mut product = usize::from(!vectors.is_empty());
    for (_, values) in &vectors {
        product = product.saturating_mul(values.len());
    }
    if product > MATRIX_JOBS {
        return Err(format!("it makes more than {MATRIX_JOBS} jobs, GitHub's limit"));
    }
    let lists: BTreeMap<String, usize> = vectors.iter().enumerate().map(|(i, (key, _))| (key.to_ascii_lowercase(), i)).collect();
    let (excludes, includes) = filters(&lists, exclude, include)?;
    let cost = |(_, _, want): &(usize, Vec<Step>, Value)| match want {
        Value::Unknown(Some(texts)) => texts.len() + 1,
        _ => 1,
    };
    let compared: usize = excludes.iter().chain(includes.iter().map(|entry| &entry.filter)).flatten().map(cost).sum();
    // The values a name is put together from: at most the most of each list.
    let named: usize = vectors.iter().map(|(_, list)| list.iter().map(|value| value.leaves().len()).max().unwrap_or(0).max(1)).sum();
    if product.saturating_mul(named.saturating_add(compared).saturating_add(includes.len())) > MATRIX_STEPS {
        return Err(format!("it takes more than {MATRIX_STEPS} steps to expand"));
    }

    let mut combos: Vec<(Combo, bool)> = Vec::new();
    // Whether each include entry matches a job.
    let mut used = vec![Match::No; includes.len()];
    'combos: for index in 0..product {
        let mut values = Vec::with_capacity(vectors.len());
        let mut block = product;
        for (_, list) in &vectors {
            block /= list.len();
            values.push((index / block) % list.len());
        }
        let mut sure = true;
        for filter in &excludes {
            match picks(&vectors, filter, &values)? {
                Match::Yes => continue 'combos,
                Match::Maybe => sure = false,
                Match::No => {}
            }
        }
        let mut added = Vec::new();
        for (i, (entry, used)) in includes.iter().zip(used.iter_mut()).enumerate() {
            if picks(&vectors, &entry.filter, &values)? == Match::Yes {
                *used = (*used).max(if sure { Match::Yes } else { Match::Maybe });
                added.push(i);
            }
        }
        combos.push((Combo::Of { values, added }, sure));
    }
    combos.extend(used.iter().enumerate().filter(|(_, used)| **used != Match::Yes).map(|(i, used)| (Combo::Own(i), *used == Match::No)));
    if combos.len() > MATRIX_JOBS {
        return Err(format!("it makes more than {MATRIX_JOBS} jobs, GitHub's limit"));
    }
    Ok(Matrix { vectors, lists, includes, combos })
}

/// The `exclude` and `include` entries of a matrix whose lists are `lists` (by key in lower case),
/// read.
fn filters(lists: &BTreeMap<String, usize>, exclude: &[Yaml<'_>], include: &[Yaml<'_>]) -> Result<(Vec<Filter>, Vec<Include>), String> {
    let list = |key: &str| lists.get(&key.to_ascii_lowercase()).copied();
    let mut excludes = Vec::new();
    for item in exclude {
        let (mut filter, entries) = (Vec::new(), matrix_entries(item, "an exclude entry")?);
        if entries.is_empty() {
            return Err("an exclude entry is empty".to_owned());
        }
        for (key, node) in entries {
            let index = list(&key).ok_or_else(|| format!("an exclude entry names {key}, which isn't one of its lists"))?;
            compare_in(&mut filter, index, &matrix_value(node, "a value of an exclude entry", true, 0)?);
        }
        excludes.push(filter);
    }
    let mut includes = Vec::new();
    for item in include {
        let mut entry = Include { filter: Vec::new(), entries: Entries::default() };
        for (key, node) in matrix_entries(item, "an include entry")? {
            let value = matrix_value(node, "a value of an include entry", false, 0)?;
            if let Some(index) = list(&key) {
                compare_in(&mut entry.filter, index, &value);
            }
            entry.entries.push(key, value);
        }
        if entry.entries.pairs.is_empty() {
            return Err("an include entry is empty".to_owned());
        }
        includes.push(entry);
    }
    Ok((excludes, includes))
}

/// The check each job of `matrix` posts, in the order of its jobs, for a job whose check is `check`
/// as written. Two jobs can post the same one.
fn matrix_names(check: &str, matrix: &Matrix) -> Result<Vec<String>, String> {
    if check.matches("${{").count() > NAME_CHARS {
        return Err(format!("its name has more than {NAME_CHARS} expressions"));
    }
    let mut names: Vec<String> = Vec::new();
    for (combo, _) in &matrix.combos {
        let name = if check.contains("${{") {
            let name = put_in(check, matrix, combo)?;
            if name.is_empty() || name.trim() != name {
                return Err(format!("its name is {name:?} for one of its jobs, which GitHub may change"));
            }
            if name.encode_utf16().count() > NAME_CHARS {
                return Err(format!("the name of one of its jobs is longer than {NAME_CHARS} characters, which GitHub cuts"));
            }
            name
        } else {
            default_name(check, &matrix.named(combo))?
        };
        names.push(name);
    }
    Ok(names)
}

/// The name GitHub's `JobNameBuilder` gives a job without an expression in its name: `check`, then each of
/// `values`, or what is in them, without the empty ones. One of more than 100 characters, counted in UTF-16 as
/// .NET does, is cut to 97 and `...`.
fn default_name(check: &str, values: &[&Value]) -> Result<String, String> {
    let (mut name, mut open) = (check.to_owned(), false);
    for (_, value) in values.iter().flat_map(|value| value.leaves()) {
        let Some(text) = value.text().filter(|text| !text.is_empty()) else {
            continue;
        };
        name.push_str(if open { ", " } else { " (" });
        open = true;
        // No more than decides where it is cut.
        name.extend(text.chars().take(NAME_CHARS + 1));
        if name.len() > 4 * NAME_CHARS {
            break;
        }
    }
    if open {
        name.push(')');
    }
    if name.encode_utf16().count() <= NAME_CHARS {
        return Ok(name);
    }
    let units: Vec<u16> = name.encode_utf16().take(NAME_CHARS - 3).collect();
    let cut = String::from_utf16(&units).map_err(|_| "GitHub cuts the name of one of its jobs inside a character".to_owned())?;
    Ok(format!("{cut}..."))
}

/// `template` with each `${{ matrix.<key> }}` replaced by the value of `combo`. Any other
/// expression is an error.
fn put_in(template: &str, matrix: &Matrix, combo: &Combo) -> Result<String, String> {
    let (mut out, mut rest) = (String::new(), template);
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let end = after.find("}}").ok_or_else(|| "its name has a `${{` without `}}`".to_owned())?;
        let expression = after[..end].trim();
        let key =
            matrix_key(expression).ok_or_else(|| format!("its name has the expression `{expression}`, which isn't one matrix value"))?;
        let value = matrix.value(combo, key).ok_or_else(|| format!("its name has matrix.{key}, which one of its jobs doesn't have"))?;
        let text =
            value.text().ok_or_else(|| format!("its name has matrix.{key}, which is null, a list or a mapping in one of its jobs"))?;
        out.push_str(text);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The jobs of a workflow that an edit from `old` to `new` is an input of: a job whose parsed mapping
/// differs between the two versions, or that one version lacks, and every job that transitively
/// `needs:` one of those (the `needs:` of both versions). `None` -- an input of every job -- when
/// anything outside `jobs:` differs, or when either text can't be read as one workflow. The
/// comparison is of what the YAML means, so a comment, a quoting or the order of jobs is no edit.
pub(crate) fn jobs_touched(old: &str, new: &str) -> Option<BTreeSet<String>> {
    let (old, new) = (parsed_workflow(old)?, parsed_workflow(new)?);
    if old.outside != new.outside {
        return None;
    }
    let mut touched: BTreeSet<String> =
        old.jobs.keys().chain(new.jobs.keys()).filter(|id| old.jobs.get(*id) != new.jobs.get(*id)).cloned().collect();
    loop {
        let mut added: Vec<String> = Vec::new();
        for version in [&old, &new] {
            for (job, needs) in &version.needs {
                if !touched.contains(job) && needs.iter().any(|need| touched.contains(need)) {
                    added.push(job.clone());
                }
            }
        }
        if added.is_empty() {
            return Some(touched);
        }
        touched.extend(added);
    }
}

/// What `explain` needs to judge one job of a workflow: why it cannot be rerun as written, if
/// that is already clear from the job alone, its job-level `env:` as written, and its steps.
#[derive(Default)]
pub(crate) struct JobInfo {
    pub(crate) blocked: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) steps: Vec<StepInfo>,
    /// The keys of the workflow's own `env:` that the job doesn't set again.
    pub(crate) outer: Vec<String>,
}

/// A step of a job.
pub(crate) struct StepInfo {
    /// What GitHub calls it: its `name:`, or else `Run ` and the first line of what it runs. `None` when that has an
    /// expression or can't be read.
    pub(crate) called: Option<String>,
    /// Its own `env:` as written, or `None` when that can't be read, as one that is an expression.
    pub(crate) env: Option<Vec<(String, String)>>,
}

/// Job `job` of the workflow `text` (`file` names it in refusals), or `None` when it has no such
/// job. Anything that cannot be read as one workflow answering for one job is an error, as in
/// [`problems`].
pub(crate) fn job_info(file: &str, text: &str, job: &str) -> anyhow::Result<Option<JobInfo>> {
    let docs = Yaml::load_from_str(text).map_err(|e| anyhow::anyhow!("{file}: can't be read as YAML: {e}"))?;
    if docs.len() != 1 {
        bail!("{file}: can't be read as one workflow: it has {} YAML documents", docs.len());
    }
    let doc = &docs[0];
    if doc.is_badvalue() {
        bail!("{file}: can't be read as YAML: it is empty, or an alias to nothing");
    }
    let top = entries_of(file, doc, "the workflow")?;
    let Some(all_jobs) = field(&top, "jobs").filter(|node| !is_null(node)) else {
        return Ok(None);
    };
    let mut found: Option<&Yaml<'_>> = None;
    for (id_node, one_job) in entries_of(file, all_jobs, "jobs")? {
        if key_text(file, id_node, "a job id")? == job {
            found = Some(one_job);
            break;
        }
    }
    let Some(one_job) = found else {
        return Ok(None);
    };
    if is_null(one_job) {
        bail!("{file}: job {job} has nothing under it, so it can't be read");
    }
    let fields = entries_of(file, one_job, &format!("job {job}"))?;
    let blocked = if ["services", "container", "strategy"].iter().any(|key| field(&fields, key).is_some()) {
        Some("it needs services, a container or a matrix".to_owned())
    } else if contains_features(one_job) {
        Some("it builds with features".to_owned())
    } else {
        None
    };
    let env = env_of(file, &fields, &format!("job {job}'s env"))?;
    let steps = match field(&fields, "steps").map(plain) {
        None | Some(Yaml::Value(Scalar::Null)) => Vec::new(),
        Some(Yaml::Sequence(steps)) => steps.iter().map(|step| step_info(file, step)).collect(),
        Some(_) => bail!("{file}: job {job}'s steps aren't a list, so they can't be read"),
    };
    let outer = match env_of(file, &top, "the workflow's env") {
        Ok(outer) => outer.into_iter().map(|(key, _)| key).filter(|key| !env.iter().any(|(own, _)| own == key)).collect(),
        Err(_) => vec!["an `env:` that can't be read".to_owned()],
    };
    Ok(Some(JobInfo { blocked, env, steps, outer }))
}

/// How the workflow `text` (`file` names it in refusals) runs the step `step` of `job`, as one text to compare with the same of
/// another version: the steps called that, what the job sets for them, and the workflow's own `env:` and `defaults:`. Without
/// a `step`, every step of the job counts. `None` when there is no such job, and an error for what can't be read.
pub(crate) fn how_it_runs(file: &str, text: &str, job: &str, step: Option<&str>) -> anyhow::Result<Option<String>> {
    let docs = Yaml::load_from_str(text).map_err(|e| anyhow::anyhow!("{file}: can't be read as YAML: {e}"))?;
    let [doc] = docs.as_slice() else {
        bail!("{file}: can't be read as one workflow: it has {} YAML documents", docs.len());
    };
    let top = entries_of(file, doc, "the workflow")?;
    let jobs = match field(&top, "jobs") {
        Some(jobs) if !is_null(jobs) => entries_of(file, jobs, "jobs")?,
        _ => return Ok(None),
    };
    let Some(one_job) = field(&jobs, job) else {
        return Ok(None);
    };
    let fields = entries_of(file, one_job, &format!("job {job}"))?;
    let as_text = |node: &Yaml<'_>| canonical(node).with_context(|| format!("{file}: job {job} can't be read"));
    let mut parts = Vec::new();
    let job_keys = ["env", "defaults", "if", "runs-on", "container", "services", "strategy"];
    for (from, keys) in [(&top, &["env", "defaults"][..]), (&fields, &job_keys[..])] {
        for key in keys {
            parts.push(framed(field(from, key).map_or_else(|| Ok(String::new()), as_text)?));
        }
    }
    let steps = match field(&fields, "steps").map(plain) {
        None | Some(Yaml::Value(Scalar::Null)) => &[][..],
        Some(Yaml::Sequence(steps)) => steps.as_slice(),
        Some(_) => bail!("{file}: job {job}'s steps aren't a list, so they can't be read"),
    };
    for node in steps.iter().filter(|node| step.is_none() || step_info(file, node).called.as_deref() == step) {
        parts.push(framed(as_text(node)?));
    }
    Ok(Some(parts.concat()))
}

/// The `env:` of `fields`, each value as written.
fn env_of(file: &str, fields: &[(&Yaml<'_>, &Yaml<'_>)], what: &str) -> anyhow::Result<Vec<(String, String)>> {
    let Some(node) = field(fields, "env").filter(|node| !is_null(node)) else {
        return Ok(Vec::new());
    };
    let mut env: Vec<(String, String)> = Vec::new();
    for (key_node, value) in entries_of(file, node, what)? {
        let key = key_text(file, key_node, what)?;
        let value = scalar_text(file, value, &format!("{what} {key}"))?.unwrap_or_default();
        env.push((key, value));
    }
    Ok(env)
}

/// What `explain` needs of the step `node`. What can't be read is left open.
fn step_info(file: &str, node: &Yaml<'_>) -> StepInfo {
    let Ok(fields) = entries_of(file, node, "a step") else {
        return StepInfo { called: None, env: None };
    };
    let text = |key: &str| field(&fields, key).and_then(|node| scalar_text(file, node, key).ok().flatten()).filter(|text| !text.is_empty());
    let run = || text("run").or_else(|| text("uses")).map(|text| format!("Run {}", text.trim_start().lines().next().unwrap_or_default()));
    StepInfo { called: text("name").or_else(run).filter(|name| !name.contains("${{")), env: env_of(file, &fields, "a step's env").ok() }
}

/// Whether any scalar under `node` asks cargo for features, as the script's grep of the job did.
fn contains_features(node: &Yaml<'_>) -> bool {
    match plain(node) {
        Yaml::Value(Scalar::String(s)) => s.as_ref().contains("--features") || s.as_ref().contains("--all-features"),
        Yaml::Sequence(seq) => seq.iter().any(contains_features),
        Yaml::Mapping(mapping) => mapping.iter().any(|(key, value)| contains_features(key) || contains_features(value)),
        _ => false,
    }
}

/// A workflow as it is compared between two versions: everything but its `jobs:` as one canonical
/// text, each job's mapping as one, and what each job needs.
struct Parsed {
    outside: String,
    jobs: BTreeMap<String, String>,
    needs: BTreeMap<String, Vec<String>>,
}

/// `text` read as one workflow, or `None` for anything that can't be read as one.
fn parsed_workflow(text: &str) -> Option<Parsed> {
    let docs = Yaml::load_from_str(text).ok()?;
    if docs.len() != 1 {
        return None;
    }
    let top = entries_of("", &docs[0], "the workflow").ok()?;
    let is_jobs = |key: &Yaml<'_>| matches!(plain(key), Yaml::Value(Scalar::String(s)) if s.as_ref() == "jobs");
    if top.iter().filter(|(key, _)| is_jobs(key)).count() > 1 {
        return None;
    }
    let mut outside: Vec<String> = Vec::new();
    for (key, value) in &top {
        if !is_jobs(key) {
            outside.push(framed(format!("{}={}", framed(canonical(key)?), framed(canonical(value)?))));
        }
    }
    outside.sort();
    let (mut jobs, mut needs) = (BTreeMap::new(), BTreeMap::new());
    if let Some(jobs_node) = field(&top, "jobs")
        && !is_null(jobs_node)
    {
        for (id_node, job_node) in entries_of("", jobs_node, "jobs").ok()? {
            let id = key_text("", id_node, "a job id").ok()?;
            if id.is_empty() || is_null(job_node) {
                return None;
            }
            let fields = entries_of("", job_node, "a job").ok()?;
            let job_needs = match field(&fields, "needs") {
                None => Vec::new(),
                Some(node) => name_list("", node, "its needs", false).ok()?,
            };
            if jobs.insert(id.clone(), canonical(job_node)?).is_some() {
                return None;
            }
            needs.insert(id, job_needs);
        }
    }
    Some(Parsed { outside: outside.join(","), jobs, needs })
}

/// `s` with its length in front, so two different values can't read as one when canonical texts are
/// joined: an author who can edit a workflow could otherwise craft strings whose joins collide, and
/// make a touched job look untouched.
fn framed(s: String) -> String {
    format!("{}:{s}", s.len())
}

/// A YAML value as canonical text: mappings by their entries in any order (a merge key's entries
/// brought in, as [`entries_of`] reads them), sequences in order, scalars as parsed. `None` for what
/// didn't parse or wasn't resolved.
fn canonical(node: &Yaml<'_>) -> Option<String> {
    match plain(node) {
        Yaml::Value(Scalar::Null) => Some("null".to_owned()),
        Yaml::Value(Scalar::Boolean(b)) => Some(format!("bool:{b}")),
        Yaml::Value(Scalar::Integer(i)) => Some(format!("int:{i}")),
        Yaml::Value(Scalar::FloatingPoint(f)) => Some(format!("float:{}", f.to_bits())),
        Yaml::Value(Scalar::String(s)) => Some(format!("str:{s:?}", s = s.clone().into_owned())),
        Yaml::Sequence(seq) => {
            let mut out = String::from("[");
            for item in seq {
                out.push_str(&framed(canonical(item)?));
                out.push(',');
            }
            Some(out + "]")
        }
        Yaml::Mapping(_) => {
            let entries = entries_of("", node, "a mapping").ok()?;
            let mut parts: Vec<String> = Vec::new();
            for (key, value) in entries {
                parts.push(framed(format!("{}={}", framed(canonical(key)?), framed(canonical(value)?))));
            }
            parts.sort();
            Some(format!("{{{}}}", parts.join(",")))
        }
        _ => None,
    }
}

/// Whether GitHub can skip `job`: by its `if:`, or, without one that always runs it, by a failed
/// need.
fn can_skip(file: &str, job: &Job<'_>) -> anyhow::Result<bool> {
    let cond = match field(&job.fields, "if") {
        None => return Ok(field(&job.fields, "needs").is_some()),
        Some(node) => scalar_text(file, node, &format!("job {}'s if", job.id))?,
    };
    Ok(!cond.is_some_and(|cond| always(&cond)))
}

/// What [`job_problems`] finds.
struct OfJob<'a> {
    problems: Vec<String>,
    /// The jobs that `problems` say to add to its `needs:`.
    advised: Vec<&'a str>,
}

/// The problems with one job that posts the required check `check`: its `if:`, its `continue-on-error:`, and
/// the jobs it does or doesn't need. What can't be told goes to `unsure`. `dependents` are the jobs that need it, so none
/// of them is one to add to its `needs:`.
fn job_problems<'a>(
    around: &Around<'a>,
    job: &Job<'_>,
    check: &str,
    dependents: &BTreeSet<&str>,
    unsure: &mut Vec<String>,
) -> anyhow::Result<OfJob<'a>> {
    let Around { file, jobs, ids: job_ids, outside: outside_set, .. } = around;
    let mut found: Vec<String> = Vec::new();
    let needs = match field(&job.fields, "needs") {
        None => Vec::new(),
        Some(node) => name_list(file, node, &format!("job {}'s needs", job.id), false)?,
    };
    let has_needs = !needs.is_empty();
    // A matrix job that is skipped posts one check, by its name unexpanded, and none by this one.
    let skipped = if job.checks.is_some() && !job.unexpanded.iter().any(|name| name == check) {
        let only = job.unexpanded.last().unwrap_or(&job.check);
        format!("and a skipped matrix job posts no {check}, only {only}: the check never comes")
    } else {
        "and a skipped check counts as passing".to_owned()
    };
    let if_node = field(&job.fields, "if");
    if has_needs {
        let cond = match if_node {
            None => None,
            Some(node) => scalar_text(file, node, &format!("job {}'s if", job.id))?,
        };
        match cond {
                Some(cond) if always(&cond) => {}
                Some(cond) => found.push(format!(
                    "{file}: job {} posts the required check {} and needs other jobs, but its if: is {cond}: a failed need would skip it, {skipped}. Make it `if: always()`",
                    job.id, check
                )),
                None => found.push(format!(
                    "{file}: job {} posts the required check {} and needs other jobs, but its if: is missing: a failed need would skip it, {skipped}. Make it `if: always()`",
                    job.id, check
                )),
            }
    } else if let Some(node) = if_node {
        let shown = scalar_text(file, node, &format!("job {}'s if", job.id))?.unwrap_or_default();
        found.push(format!("{file}: job {} posts the required check {}, but its if: ({shown}) can skip it, {skipped}", job.id, check));
    }
    if let Some(shown) = continue_on_error(file, job)? {
        match tolerated(job, Some(check), &shown) {
            Tolerated::No => {}
            Tolerated::Yes => found.push(format!(
                "{file}: job {} posts the required check {} with continue-on-error: {shown}: its failure wouldn't fail the run",
                job.id, check
            )),
            Tolerated::Unsure(why) => unsure.push(format!(
                "{file}: can't tell whether a failure of job {}, which posts the required check {}, would fail the run: its continue-on-error: is {shown}, {why}",
                job.id, check
            )),
        }
    }
    for need in &needs {
        if need == &job.id {
            found.push(format!(
                "{file}: job {} posts the required check {} but needs itself, so the run never starts and the check never comes",
                job.id, check
            ));
        } else if !job_ids.contains(need.as_str()) {
            found.push(format!(
                    "{file}: job {} posts the required check {} but needs {need}, which isn't a job of this workflow, so the run never starts and the check never comes",
                    job.id, check
                ));
        } else if !outside_set.contains(need.as_str())
            && let Some(needed) = jobs.iter().find(|other| &other.id == need)
            && let Some(shown) = continue_on_error(file, needed)?
        {
            // GitHub gives a job that needs it `success` for its result, whatever it was.
            match tolerated(needed, None, &shown) {
                Tolerated::No => {}
                Tolerated::Yes => found.push(format!(
                    "{file}: job {} posts the required check {} and needs {need}, which has continue-on-error: {shown}: when it fails, its result there is still success, so the check can't see it. Take that out, or add --outside {file}:{need} with a reason",
                    job.id, check
                )),
                Tolerated::Unsure(why) => unsure.push(format!(
                    "{file}: can't tell whether job {}, which posts the required check {}, would see a failure of {need}, which it needs: the continue-on-error: of {need} is {shown}, {why}. If it may fail, add --outside {file}:{need} with a reason",
                    job.id, check
                )),
            }
        }
    }
    let advised = not_needed(around, job, check, dependents, &mut found, unsure);
    Ok(OfJob { problems: found, advised })
}

/// Names in `found` each job whose failure `job`, which posts the required check `check`, doesn't see and no other job with
/// a required check does, and gives those it is told to need. What can't be told goes to `unsure`.
fn not_needed<'a>(
    around: &Around<'a>,
    job: &Job<'_>,
    check: &str,
    dependents: &BTreeSet<&str>,
    found: &mut Vec<String>,
    unsure: &mut Vec<String>,
) -> Vec<&'a str> {
    let Around { file, jobs, outside, covered, .. } = around;
    let mut advised: Vec<&str> = Vec::new();
    for (other, covered) in jobs.iter().zip(covered) {
        if other.id == job.id || job.needs.contains(&other.id) || outside.contains(other.id.as_str()) {
            continue;
        }
        match covered {
            Covered::Yes => {}
            Covered::Unsure => {
                let line = format!(
                    "{file}: can't tell whether a failure of job {} turns a required check red: that depends on which checks another job posts, which the workflows don't settle",
                    other.id
                );
                if !unsure.contains(&line) {
                    unsure.push(line);
                }
            }
            // Needed the other way round, it would make a cycle, and GitHub refuses the workflow.
            Covered::No if dependents.contains(other.id.as_str()) => found.push(format!(
                "{file}: job {} posts the required check {} but doesn't need {}: its failure wouldn't turn the check red. It can't be added to needs:, as {} needs {} or is told to here. Require each check it posts, by a name that no other job posts, or add --outside {file}:{} with a reason",
                job.id, check, other.id, other.id, job.id, other.id
            )),
            Covered::No => {
                advised.push(&other.id);
                found.push(format!(
                    "{file}: job {} posts the required check {} but doesn't need {}: its failure wouldn't turn the check red. Add it to needs:, or to --outside {file}:{} with a reason",
                    job.id, check, other.id, other.id
                ));
            }
        }
    }
    advised
}

/// Each job of `vouching`, the jobs whose evidence can stand in for a check, that another job of the workflow needs and that has a
/// `continue-on-error:` other than `false`. No `--outside` allows it, as `result` then can't tell that the job failed.
pub(crate) fn vouching_problems(file: &str, text: &str, vouching: &BTreeSet<String>) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    if vouching.is_empty() {
        return Ok(found);
    }
    let docs = Yaml::load_from_str(text).map_err(|e| anyhow::anyhow!("{file}: can't be read as YAML: {e}"))?;
    let Some(doc) = docs.first() else { return Ok(found) };
    let Some(jobs) = field(&entries_of(file, doc, "the workflow")?, "jobs").filter(|jobs| !is_null(jobs)) else { return Ok(found) };
    let (mut tolerating, mut needed) = (Vec::new(), BTreeSet::new());
    for (id, job) in entries_of(file, jobs, "jobs")? {
        let id = key_text(file, id, "a job id")?;
        let fields = entries_of(file, job, &format!("job {id}"))?;
        if let Some(needs) = field(&fields, "needs") {
            needed.extend(name_list(file, needs, &format!("job {id}'s needs"), true)?);
        }
        if vouching.contains(&id)
            && let Some(node) = field(&fields, "continue-on-error")
        {
            let shown = scalar_text(file, node, &format!("job {id}'s continue-on-error"))?.unwrap_or_else(|| "(empty)".to_owned());
            if shown.trim() != "false" {
                tolerating.push((id, shown));
            }
        }
    }
    for (id, shown) in tolerating.into_iter().filter(|(id, _)| needed.contains(id)) {
        found.push(format!(
            "{file}: job {id} is in the config's satisfied_by and has continue-on-error: {shown}: when it fails, its result can still be success, so its evidence would count. Take that out: --outside doesn't allow it"
        ));
    }
    Ok(found)
}

/// The `continue-on-error:` of `job` as written, if it has one.
fn continue_on_error(file: &str, job: &Job<'_>) -> anyhow::Result<Option<String>> {
    let Some(node) = field(&job.fields, "continue-on-error") else {
        return Ok(None);
    };
    let shown = scalar_text(file, node, &format!("job {}'s continue-on-error", job.id))?;
    Ok(Some(shown.unwrap_or_else(|| "(empty)".to_owned())))
}

/// The steps of `job`, which `posts` ("posts" or "may post") the required check `check`, that may fail without failing the
/// job: each whose `continue-on-error:` isn't `false`. Whether that is meant, the workflow doesn't say.
fn lenient_steps_of(file: &str, job: &Job<'_>, posts: &str, check: &str) -> anyhow::Result<Vec<String>> {
    let steps = match field(&job.fields, "steps").map(plain) {
        None | Some(Yaml::Value(Scalar::Null)) => return Ok(Vec::new()),
        Some(Yaml::Sequence(steps)) => steps,
        Some(_) => bail!("{file}: job {}'s steps aren't a list, so they can't be read", job.id),
    };
    let mut out = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let what = format!("step {} of job {}", i + 1, job.id);
        let fields = entries_of(file, step, &what)?;
        let Some(node) = field(&fields, "continue-on-error") else {
            continue;
        };
        let shown = scalar_text(file, node, &format!("the continue-on-error of {what}"))?.unwrap_or_else(|| "(empty)".to_owned());
        if shown.trim() == "false" {
            continue;
        }
        let called = ["name", "id"].iter().find_map(|key| scalar_text(file, field(&fields, key)?, &what).ok().flatten());
        let called = called.map_or_default(|called| format!(" ({called})"));
        let may = if shown.trim() == "true" { "doesn't" } else { "may not" };
        out.push(format!(
            "not checked: {file}: {what}{called} has continue-on-error: {shown}, so its failure {may} fail the job, which {posts} the required check {check}. Fine for a step that is only advice, or whose outcome a later step reads"
        ));
    }
    Ok(out)
}

/// Whether `job` may fail without failing the run, by its `continue-on-error:` as `written`: where it posts
/// `check`, or any job of it without one. Only `false` is no. A value of its matrix is judged by the jobs that post
/// `check`, or by all of them without one and for the check of a skipped job, which none of them posts. An
/// expression that may use the matrix in another way isn't told; any other may be true.
fn tolerated(job: &Job<'_>, check: Option<&str>, written: &str) -> Tolerated {
    if written.trim() == "false" {
        return Tolerated::No;
    }
    if !(written.contains("${{") && written.to_ascii_lowercase().contains("matrix")) {
        return Tolerated::Yes;
    }
    check
        .and_then(|check| job.tolerated.as_ref()?.get(check))
        .or(job.worst.as_ref())
        .cloned()
        .unwrap_or_else(|| Tolerated::Unsure("which isn't one value of a matrix that can be read here".to_owned()))
}

/// How the triggers filter or miss the events a required check must report on. Not running on
/// `merge_group` counts only with `merge_queue`; how a trigger that is written filters always does.
fn trigger_problems(file: &str, events: &[(String, Event<'_>)], check: &str, merge_queue: bool) -> anyhow::Result<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    for event in ["pull_request", "merge_group"] {
        let Some((_, config)) = events.iter().find(|(name, _)| name == event) else {
            if event == "pull_request" {
                found.push(format!("{file} posts the required check {check} but doesn't run on {event}: the check never comes"));
            } else if merge_queue {
                found.push(format!(
                    "{file} posts the required check {check} but doesn't run on {event}: in a merge queue the check never comes"
                ));
            }
            continue;
        };
        let bare: Vec<(&Yaml<'_>, &Yaml<'_>)> = Vec::new();
        let fields: &[(&Yaml<'_>, &Yaml<'_>)] = match config {
            Event::Bare => &bare,
            Event::Fields(fields) => fields,
            Event::Other => bail!("{file}: the {event} trigger isn't a mapping, so it can't be read"),
        };
        for (key_node, value) in fields {
            let key = key_text(file, key_node, "a trigger filter")?;
            match key.as_str() {
                "paths" | "paths-ignore" => found.push(format!(
                    "{file} posts the required check {check} but filters {event} by {key}: on a change outside it the check never comes. Decide in a first step instead"
                )),
                "types" if event == "pull_request" => {
                    let types = name_list(file, value, &format!("{file}'s pull_request types"), true)?;
                    for want in ["opened", "synchronize", "reopened"] {
                        if !types.iter().any(|t| t == want) {
                            found.push(format!("{file} posts the required check {check} but its pull_request types leave out {want}"));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(found)
}

/// The triggers of a workflow: whether it runs on `event`, and written with what.
fn events_of<'a>(file: &str, top: &[(&'a Yaml<'a>, &'a Yaml<'a>)]) -> anyhow::Result<Vec<(String, Event<'a>)>> {
    // YAML 1.1 reads a plain `on:` as the boolean true, YAML 1.2 (saphyr) as the string "on".
    // Either key is the triggers; both at once can't be told apart.
    let mut triggers: Vec<&Yaml<'_>> = Vec::new();
    for (key, value) in top {
        let is_on = match plain(key) {
            Yaml::Value(Scalar::String(s)) => s.as_ref() == "on",
            Yaml::Value(Scalar::Boolean(true)) => true,
            _ => false,
        };
        if is_on {
            triggers.push(value);
        }
    }
    let triggers = match triggers.len() {
        0 => return Ok(Vec::new()),
        1 => triggers[0],
        _ => bail!("{file}: both `on:` and `true:` are its triggers, so it can't be read"),
    };
    let mut events = Vec::new();
    match plain(triggers) {
        Yaml::Value(Scalar::Null) => {}
        Yaml::Sequence(seq) => {
            for item in seq {
                events.push((name(file, item, "a trigger")?, Event::Bare));
            }
        }
        Yaml::Mapping(_) => {
            for (key, value) in entries_of(file, triggers, "on")? {
                let name = key_text(file, key, "a trigger")?;
                let config = match plain(value) {
                    Yaml::Value(Scalar::Null) => Event::Bare,
                    Yaml::Mapping(_) => Event::Fields(entries_of(file, value, &format!("the {name} trigger"))?),
                    Yaml::BadValue | Yaml::Alias(_) | Yaml::Representation(..) => {
                        bail!("{file}: the {name} trigger can't be read")
                    }
                    _ => Event::Other,
                };
                events.push((name, config));
            }
        }
        _ => {
            let name = name(file, triggers, "a trigger")?;
            events.push((name, Event::Bare));
        }
    }
    Ok(events)
}

/// `node` without its tag.
fn plain<'a>(node: &'a Yaml<'a>) -> &'a Yaml<'a> {
    match node {
        Yaml::Tagged(_, inner) => plain(inner),
        _ => node,
    }
}

fn is_null(node: &Yaml<'_>) -> bool {
    matches!(plain(node), Yaml::Value(Scalar::Null))
}

/// The entries of the mapping `node` is, with a merge key's entries brought in under the ones
/// written beside it. `what` names the mapping for a refusal.
fn entries_of<'a>(file: &str, node: &'a Yaml<'a>, what: &str) -> anyhow::Result<Vec<(&'a Yaml<'a>, &'a Yaml<'a>)>> {
    let mapping = match plain(node) {
        Yaml::Mapping(mapping) => mapping,
        Yaml::BadValue => bail!("{file}: {what} can't be read (an alias to nothing, or a value that didn't parse)"),
        Yaml::Alias(_) => bail!("{file}: {what} can't be read (an alias that wasn't resolved)"),
        _ => bail!("{file}: {what} isn't a mapping, so it can't be read"),
    };
    let mut out: Vec<(&Yaml<'_>, &Yaml<'_>)> = Vec::new();
    let mut merges: Vec<&Yaml<'_>> = Vec::new();
    for (key, value) in mapping {
        if matches!(plain(key), Yaml::Value(Scalar::String(s)) if s.as_ref() == "<<") {
            merges.push(value);
        } else {
            out.push((key, value));
        }
    }
    for merge in merges {
        let sources: Vec<&Yaml<'_>> = match plain(merge) {
            Yaml::Mapping(_) => vec![merge],
            Yaml::Sequence(seq) => seq.iter().collect(),
            _ => bail!("{file}: {what}'s merge key isn't a mapping, so it can't be read"),
        };
        for source in sources {
            for (key, value) in entries_of(file, source, what)? {
                if !out.iter().any(|(seen, _)| *seen == key) {
                    out.push((key, value));
                }
            }
        }
    }
    Ok(out)
}

/// The value written under `key` in `entries`, if it is written at all.
fn field<'a>(entries: &[(&'a Yaml<'a>, &'a Yaml<'a>)], key: &str) -> Option<&'a Yaml<'a>> {
    entries.iter().find_map(|(k, v)| if matches!(plain(k), Yaml::Value(Scalar::String(s)) if s.as_ref() == key) { Some(*v) } else { None })
}

/// `node` as the text of a scalar: a string as written, a boolean or number as it reads, and
/// nothing for a null. A mapping or a sequence where one value was expected can't be read.
fn scalar_text(file: &str, node: &Yaml<'_>, what: &str) -> anyhow::Result<Option<String>> {
    match plain(node) {
        Yaml::Value(Scalar::Null) => Ok(None),
        Yaml::Value(Scalar::String(s)) => Ok(Some(s.clone().into_owned())),
        Yaml::Value(Scalar::Boolean(b)) => Ok(Some(b.to_string())),
        Yaml::Value(Scalar::Integer(i)) => Ok(Some(i.to_string())),
        Yaml::Value(Scalar::FloatingPoint(f)) => Ok(Some(f.to_string())),
        Yaml::BadValue | Yaml::Alias(_) | Yaml::Representation(..) => {
            bail!("{file}: {what} can't be read (an alias to nothing, or a value that didn't parse)")
        }
        _ => bail!("{file}: {what} isn't a single value, so it can't be read"),
    }
}

/// The text of a mapping key, which a workflow writes as a name.
fn key_text(file: &str, node: &Yaml<'_>, what: &str) -> anyhow::Result<String> {
    scalar_text(file, node, what)?.ok_or_else(|| anyhow::anyhow!("{file}: {what} is empty, so it can't be read"))
}

/// One name: the scalar `node` itself.
fn name(file: &str, node: &Yaml<'_>, what: &str) -> anyhow::Result<String> {
    match scalar_text(file, node, what)? {
        Some(name) if !name.is_empty() => Ok(name),
        _ => bail!("{file}: {what} is empty, so it can't be read"),
    }
}

/// The names `node` holds: one scalar, or a list of them. An empty `node` is refused unless
/// `empty_ok`, where it reads as no names at all.
fn name_list(file: &str, node: &Yaml<'_>, what: &str, empty_ok: bool) -> anyhow::Result<Vec<String>> {
    match plain(node) {
        Yaml::Value(Scalar::Null) => {
            if empty_ok {
                Ok(Vec::new())
            } else {
                bail!("{file}: {what} is empty, so it can't be read")
            }
        }
        Yaml::Sequence(seq) => {
            let mut names = Vec::new();
            for item in seq {
                names.push(name(file, item, what)?);
            }
            Ok(names)
        }
        _ => Ok(vec![name(file, node, what)?]),
    }
}

/// Whether `cond` is `always()` or `!cancelled()`, with or without the `${{ }}` around it.
fn always(cond: &str) -> bool {
    let cond = cond.trim();
    let cond = cond.strip_prefix("${{").and_then(|cond| cond.strip_suffix("}}")).map_or(cond, str::trim);
    matches!(cond, "always()" | "!cancelled()")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`super::problems`] for a workflow that is the only one.
    fn problems(file: &str, text: &str, required: &[String], outside: &[String], merge_queue: bool) -> anyhow::Result<Judged> {
        let mut posters = Posters::default();
        add_posters(file, text, required, &mut posters)?;
        super::problems(file, text, required, outside, merge_queue, &posters)
    }

    fn check(text: &str) -> Vec<String> {
        problems("w.yml", text, &["ci".to_owned()], &[], true).expect("a workflow that can be read").problems
    }

    fn check_outside(text: &str, outside: &[&str]) -> Vec<String> {
        let outside: Vec<String> = outside.iter().map(|s| (*s).to_owned()).collect();
        problems("w.yml", text, &["ci".to_owned()], &outside, true).expect("a workflow that can be read").problems
    }

    fn check_required(text: &str, required: &[&str]) -> Vec<String> {
        let required: Vec<String> = required.iter().map(|s| (*s).to_owned()).collect();
        problems("w.yml", text, &required, &[], true).expect("a workflow that can be read").problems
    }

    fn has(found: &[String], part: &str) {
        assert!(found.iter().any(|p| p.contains(part)), "no {part:?} in: {found:?}");
    }

    /// The checks of `judged` that it is told to need: `(job, other, whether it may be added to needs:)`.
    fn told(judged: &Judged) -> Vec<(String, String, bool)> {
        let word = |line: &str, after: &str| {
            line.split_once(after).map(|(_, rest)| rest.split([' ', ':']).next().unwrap_or_default().to_owned()).expect("a job")
        };
        let lines = judged.problems.iter().filter(|line| line.contains("doesn't need "));
        lines.map(|line| (word(line, ": job "), word(line, "doesn't need "), line.contains("Add it to needs:"))).collect()
    }

    /// #118: two required checks that stand alone were each told to need the other.
    #[test]
    fn a_job_whose_failure_turns_another_required_check_red_need_not_be_needed() {
        let on = "on: [pull_request, merge_group]\njobs:\n";
        let alone = format!("{on}  fmt:\n    runs-on: x\n  clippy:\n    runs-on: x\n");
        assert_eq!(check_required(&alone, &["fmt", "clippy"]), Vec::<String>::new());
        // With only one required, the other is still named.
        assert_eq!(told(&judged(&alone, &["fmt"], true)), [("fmt".into(), "clippy".into(), true)]);
        // A required job that needs another sees its failure, so a third needs neither.
        let gate = format!("{alone}  test:\n    runs-on: x\n  ci:\n    if: always()\n    needs: [test, clippy]\n    runs-on: x\n");
        assert_eq!(check_required(&gate, &["fmt", "ci"]), Vec::<String>::new());
        // Unless it isn't required.
        assert_eq!(told(&judged(&gate, &["fmt"], true)).len(), 3);
        // Through a job that isn't required, a failure may get lost.
        let far = format!(
            "{on}  a:\n    runs-on: x\n  b:\n    needs: a\n    runs-on: x\n  ci:\n    if: always()\n    needs: b\n    runs-on: x\n"
        );
        assert_eq!(told(&judged(&far, &["ci"], true)), [("ci".into(), "a".into(), true)]);
        // A job whose check can't turn red has that as its own problem.
        for (field, says) in [("continue-on-error: true", "wouldn't fail the run"), ("if: github.actor == 'x'", "can skip it")] {
            let found = check_required(&alone.replace("  clippy:\n", &format!("  clippy:\n    {field}\n")), &["fmt", "clippy"]);
            assert!(found.len() == 1 && found[0].contains("job clippy posts") && found[0].contains(says), "{found:?}");
        }
        // Each check of a matrix must be required, also one that may be left out.
        let matrix = |values: &str| format!("{on}  fmt:\n    runs-on: x\n  t:\n    strategy:\n      matrix:\n{values}    runs-on: x\n");
        let two = matrix("        v: [1, 2]\n");
        assert_eq!(told(&judged(&two, &["fmt", "t (1)", "t (2)"], true)), []);
        assert_eq!(told(&judged(&two, &["fmt", "t (1)"], true)), [("fmt".into(), "t".into(), true)]);
        let open = matrix("        v: [1, 2]\n        exclude:\n          - v: ${{ github.actor && 2 }}\n");
        assert_eq!(told(&judged(&open, &["fmt", "t (1)"], true)).len(), 1);
        // Two jobs with one check: which of them counts isn't written, and only one can need the other.
        let same = format!("{on}  a:\n    name: ci\n    runs-on: x\n  b:\n    name: ci\n    runs-on: x\n");
        assert_eq!(told(&judged(&same, &["ci"], true)), [("a".into(), "b".into(), true), ("b".into(), "a".into(), false)]);
    }

    /// #118: in every workflow of four jobs with any `needs:` and any of them required, a job is named exactly when its
    /// failure reaches no required check, and following each line never makes a cycle.
    #[test]
    fn following_every_line_never_makes_a_cycle() {
        const N: usize = 4;
        // `reach[a]`: the jobs that `a` needs, themselves or through others.
        let closure = |needs: [u8; N]| {
            let mut reach = needs;
            for _ in 0..N {
                for a in 0..N {
                    reach[a] = (0..N).filter(|b| reach[a] >> b & 1 == 1).fold(reach[a], |all, b| all | reach[b]);
                }
            }
            reach
        };
        let cyclic = |needs: [u8; N]| closure(needs).iter().enumerate().any(|(a, reach)| reach >> a & 1 == 1);
        let (mut workflows, mut refused) = (0, 0);
        for code in 0..1_u32 << (N * N) {
            let needs: [u8; N] = std::array::from_fn(|a| u8::try_from(code >> (a * N) & 15).expect("four bits"));
            if cyclic(needs) {
                continue;
            }
            workflows += 1;
            let mut text = "on: [pull_request, merge_group]\njobs:\n".to_owned();
            for (a, needs) in needs.iter().enumerate() {
                let list: Vec<String> = (0..N).filter(|b| needs >> b & 1 == 1).map(|b| format!("j{b}")).collect();
                let needs = if list.is_empty() { String::new() } else { format!("    if: always()\n    needs: [{}]\n", list.join(", ")) };
                text.push_str(&format!("  j{a}:\n{needs}    runs-on: x\n"));
            }
            for required in 1_u8..1 << N {
                let is_required = |a: usize| required >> a & 1 == 1;
                let names: Vec<String> = (0..N).filter(|a| is_required(*a)).map(|a| format!("j{a}")).collect();
                let judged = judged(&text, &names.iter().map(String::as_str).collect::<Vec<_>>(), true);
                let told = told(&judged);
                assert_eq!(told.len(), judged.problems.len(), "{:?}", judged.problems);
                let mut after = needs;
                for b in 0..N {
                    let reaches = is_required(b) || (0..N).any(|a| is_required(a) && needs[a] >> b & 1 == 1);
                    for a in (0..N).filter(|a| is_required(*a) && *a != b) {
                        let line = told.iter().find(|(job, other, _)| (job, other) == (&format!("j{a}"), &format!("j{b}")));
                        assert_eq!(line.is_none(), reaches, "j{a}, j{b}, {names:?}: {told:?}\n{text}");
                        match line {
                            Some((_, _, true)) => after[a] |= 1 << b,
                            Some(_) => refused += 1,
                            None => {}
                        }
                    }
                }
                assert!(!cyclic(after), "{names:?}: {told:?}\n{text}");
            }
        }
        // The number of acyclic graphs on four nodes.
        assert!(workflows == 543 && refused > 0, "{workflows}, {refused}");
    }

    /// A job whose checks aren't known counts against a required check only when what is written of its name allows it.
    #[test]
    fn a_job_may_post_only_what_its_name_allows() {
        let long = format!("t {}...", "x".repeat(95));
        let matrix = "\n    strategy:\n      matrix: ${{ fromJSON(vars.M) }}\n    runs-on: x";
        let called = "\n    uses: o/r/.github/workflows/w.yml@v1";
        let called_matrix = "\n    strategy:\n      matrix:\n        v: [1, 2]\n    uses: o/r/.github/workflows/w.yml@v1";
        let empty = "\n    strategy:\n      matrix:\n        n: ['', nightly]\n    runs-on: x";
        let plain = "\n    runs-on: x";
        let long_plain = format!("t {}", "x".repeat(120));
        let wide_name = format!("t {}", "\u{1f980}".repeat(60));
        let wide = format!("t {}...", "\u{1f980}".repeat(48));
        for (name, kind, check, want) in [
            ("${{ matrix.n }}", matrix, "fmt", true),
            ("a ${{ matrix.n }} b", matrix, "a x b", true),
            ("a ${{ matrix.n }} b", matrix, "a x", false),
            ("a ${{ matrix.n }}/${{ matrix.o }} b", matrix, "a x/y b", true),
            ("a ${{ matrix.n }}/${{ matrix.o }} b", matrix, "a x y b", false),
            ("t", matrix, "t", true),
            ("t", matrix, "t (1)", true),
            ("t", matrix, "tt", false),
            ("t", matrix, long.as_str(), true),
            ("t ${{ matrix.n }} b", matrix, long.as_str(), true),
            ("u ${{ matrix.n }} b", matrix, long.as_str(), false),
            ("t", called, "t / fmt", true),
            ("t", called, "t (1)", false),
            ("${{ matrix.n }} c", called, "x c / fmt", true),
            ("${{ matrix.n }} c", called, "x / fmt", false),
            // An expression can be empty, and whether GitHub then trims the name isn't documented.
            ("fmt ${{ matrix.n }}", empty, "fmt", true),
            ("${{ matrix.n }} fmt", empty, "fmt", true),
            ("fmt ${{ matrix.n }}", matrix, "fmt", true),
            ("${{ matrix.n }} fmt ${{ matrix.o }}", matrix, "fmt", true),
            ("fmt ${{ matrix.n }} all", matrix, "fmt all", true),
            ("fmt ${{ matrix.n }}", matrix, "fmts", false),
            ("fmt ${{ matrix.n }}", matrix, "lint", false),
            ("a${{ matrix.n }}b${{ matrix.o }}bc", matrix, "abbc", true),
            ("a${{ matrix.n }}b${{ matrix.o }}bc", matrix, "abc", false),
            // The jobs of a called workflow, with a matrix of the caller, of a call in it, or of both.
            ("build", called_matrix, "build (1) / fmt", true),
            ("build", called_matrix, "build (1) / inner (2) / fmt", true),
            ("build", called_matrix, "build / fmt", true),
            ("build", called_matrix, "build (1)", false),
            ("build", called_matrix, "builds (1) / fmt", false),
            ("build", called, "build / inner (2) / fmt", true),
            ("build", called, "build (1) / fmt", false),
            ("build ${{ matrix.v }}", called_matrix, "build / fmt", true),
            ("build ${{ matrix.v }}", called_matrix, "Build 1 / inner / fmt", true),
            ("build ${{ matrix.v }}", called_matrix, "fmt", false),
            // Case and spaces, which GitHub's documentation says nothing of.
            ("fmt", plain, "Fmt", true),
            ("fmt", plain, "fmt ", true),
            ("' fmt'", plain, "fmt", true),
            ("fmt  all", plain, "fmt all", true),
            ("fmt all", plain, "fmtall", false),
            ("fmt", plain, "lint", false),
            ("FMT ${{ matrix.n }}", matrix, "fmt 1", true),
            ("T", called, "t / fmt", true),
            ("' '", plain, "j", true),
            ("' '", plain, "fmt", false),
            // A `}}` in a text of an expression doesn't end it.
            ("\"${{ format('{0}}}', 'x') }}\"", plain, "x}", true),
            // Names that GitHub cuts.
            (wide_name.as_str(), matrix, wide.as_str(), true),
            (long_plain.as_str(), plain, long.as_str(), true),
            (long_plain.as_str(), plain, wide.as_str(), false),
        ] {
            let text = format!("on: pull_request\njobs:\n  j:\n    name: {name}{kind}\n");
            let mut posters = Posters::default();
            add_posters("w.yml", &text, &[check.to_owned()], &mut posters).expect("read");
            let count = &posters.0[check];
            assert_eq!((count.surely, count.maybe), (0, usize::from(want)), "{name}{kind}: {check}");
        }
    }

    /// GitHub's runner reads a bare number as a double, and prints that with 15 digits: `NumberToken` in actions/runner.
    #[test]
    fn a_name_that_is_a_bare_number_is_posted_as_github_prints_it() {
        let read = |name: &str, more: &str, required: &str| {
            let text = format!("on: pull_request\njobs:\n  j:\n    name: {name}\n{more}    runs-on: x\n");
            let required = [required.to_owned()];
            let mut posters = Posters::default();
            add_posters("w.yml", &text, &required, &mut posters).expect("read");
            let judged = super::problems("w.yml", &text, &required, &[], false, &posters).expect("read");
            let count = &posters.0[&required[0]];
            (judged.posted.contains(&required[0]), judged.unknown.join(""), count.surely, count.maybe)
        };
        for (name, posted) in [
            ("123", "123"),
            ("1.10", "1.1"),
            ("1.0", "1"),
            ("010", "10"),
            ("+1", "1"),
            ("1e3", "1000"),
            ("0x10", "16"),
            ("0.0001", "0.0001"),
            ("100000000000000", "100000000000000"),
            // Texts.
            ("'1.10'", "1.10"),
            ("'1000000000000000'", "1000000000000000"),
            ("1.20.1", "1.20.1"),
        ] {
            assert_eq!(read(name, "", posted), (true, String::new(), 1, 0), "{name}");
        }
        assert!(!read("1.10", "", "1.10").0);
        let matrix = "    strategy:\n      matrix:\n        n: [1]\n";
        assert_eq!(read("1.10", matrix, "1.1 (1)"), (true, String::new(), 1, 0));
        for (name, written, github) in [
            ("1000000000000000", "1000000000000000", "1E+15"),
            ("0.00001", "0.00001", "1E-05"),
            ("1.2345678901234567", "1.2345678901234567", "1.23456789012346"),
            ("99999999999999999999", "99999999999999999999", "1E+20"),
            ("0x80000000", "2147483648", "-2147483648"),
            (".inf", "inf", "Infinity"),
            (".nan", "NaN", "NaN"),
            ("-0.0", "-0", "-0"),
        ] {
            let why = format!("w.yml job j (its name is the number {name}, which GitHub may print another way)");
            for required in [written, github] {
                assert_eq!(read(name, "", required), (false, why.clone(), 0, 1), "{name}: {required}");
            }
            assert_eq!(read(name, matrix, &format!("{github} (1)")), (false, why.clone(), 0, 1), "{name}");
            assert_eq!(read(name, "", "ci"), (false, why, 0, 0), "{name}");
        }
    }

    /// GitHub skips a matrix job before it expands the matrix, and posts its name as written.
    #[test]
    fn a_matrix_job_that_can_be_skipped_may_post_its_name_unexpanded() {
        for (cond, name, check, want) in [
            ("", "fmt", "fmt", 0),
            ("    if: always()\n", "fmt", "fmt", 0),
            ("    if: github.actor == 'x'\n", "fmt", "fmt", 1),
            ("    if: github.actor == 'x'\n", "Fmt", "fmt", 1),
            ("    if: github.actor == 'x'\n", "fmt", "lint", 0),
            ("    if: github.actor == 'x'\n", "t ${{matrix.n}}", "t ${{ matrix.n }}", 1),
        ] {
            let text = format!(
                "on: pull_request\njobs:\n  j:\n    name: {name}\n{cond}    strategy:\n      matrix:\n        n: [1, 2]\n    runs-on: x\n"
            );
            let mut posters = Posters::default();
            add_posters("w.yml", &text, &[check.to_owned()], &mut posters).expect("read");
            let count = &posters.0[check];
            assert_eq!((count.surely, count.maybe), (0, want), "{cond}{name}: {check}");
        }
    }

    /// #119: a job whose checks only GitHub knows was said to post the check it is written with the name of.
    #[test]
    fn a_job_whose_checks_are_not_known_has_no_problem_told_as_a_fact() {
        let build = "  build:\n    name: Build\n    strategy:\n      matrix: ${{ fromJSON(vars.MATRIX) }}\n    runs-on: x\n";
        let text = format!("on: [pull_request, merge_group]\njobs:\n{build}  fmt:\n    runs-on: x\n");
        let j = judged(&text, &["Build"], true);
        assert_eq!((j.problems.len(), j.unsure.len(), j.posted.len(), j.unknown.len()), (0, 0, 0, 1), "{:?}", j.problems);
        assert!(j.doubts.len() == 1 && j.doubts[0].0 == "Build", "{:?}", j.doubts);
        has(&[j.doubts[0].1.clone()], "can't tell whether job build posts the required check Build");
        // Nor is a trigger that filters.
        let filtered = format!("on:\n  pull_request:\n    paths: [src/**]\n  merge_group:\njobs:\n{build}");
        let j = judged(&filtered, &["Build"], true);
        assert_eq!((j.problems.len(), j.doubts.len()), (0, 1), "{:?}", j.problems);
        // Without a problem there is no doubt either.
        let j = judged(&format!("on: [pull_request, merge_group]\njobs:\n{build}"), &["Build"], true);
        assert_eq!((j.problems.len(), j.doubts.len(), j.unknown.len()), (0, 0, 1), "{:?}", j.problems);
        // Whether another required job must need it can't be told.
        let j = judged(&text, &["Build", "fmt"], true);
        assert_eq!((j.problems.len(), j.unsure.len()), (0, 1), "{:?} {:?}", j.problems, j.unsure);
        has(&j.unsure, "can't tell whether a failure of job build turns a required check red");
        // One that isn't written with the name of a required check is still named.
        assert_eq!(told(&judged(&text, &["fmt"], true)), [("fmt".into(), "build".into(), true)]);
    }

    /// #123: GitHub writes the expressions in a skipped matrix job's name with spaces.
    #[test]
    fn a_skipped_matrix_job_is_known_by_the_name_github_gives_it() {
        let text = |name: &str| {
            format!(
                "on: [pull_request, merge_group]\njobs:\n  test:\n    name: {name}\n    if: github.actor == 'x'\n    strategy:\n      matrix:\n        shard: [1, 2]\n        os: [a]\n    runs-on: x\n"
            )
        };
        let github = "t (${{ matrix.shard }}, ${{ matrix.os }})";
        for name in ["t (${{matrix.shard}}, ${{matrix.os}})", "t (${{  matrix.shard}}, ${{ matrix.os }})", github] {
            for required in [github, name] {
                let found = check_required(&text(name), &[required]);
                assert!(found.len() == 1 && found[0].contains("can skip it, and a skipped check counts as passing"), "{name}: {found:?}");
            }
            // The line for one of its shards names the check that comes instead.
            has(&check_required(&text(name), &["t (1, a)"]), &format!("only {github}: the check never comes"));
        }
        for (name, want) in [
            ("ci", Some("ci")),
            ("${{matrix.a}}${{ matrix.b }}", Some("${{ matrix.a }}${{ matrix.b }}")),
            ("${{matrix.a.b}}", None),
            ("${{matrix.a || 'x'}}", None),
            ("${{matrix.a", None),
        ] {
            assert_eq!(as_github_writes(name).as_deref(), want, "{name}");
        }
    }

    const GOOD: &str = "\
on:
  pull_request:
  merge_group:
jobs:
  test:
    if: github.event_name == 'pull_request'
    runs-on: x
  ci:
    if: always()
    needs: [test]
    runs-on: x
";

    #[test]
    fn a_required_check_that_always_reports_passes() {
        for text in [
            GOOD,
            // No needs: no `if:` at all.
            "on: [pull_request, merge_group]\njobs:\n  ci:\n    runs-on: x\n",
            // A scalar trigger, and `${{ always() }}`.
            "on: pull_request\njobs:\n  ci:\n    runs-on: x\n",
            // Types kept, with one more; merge_group's types are not judged.
            "on:\n  pull_request:\n    types: [opened, synchronize, reopened, labeled]\n  merge_group:\n    types: [checks_requested]\njobs:\n  x:\n    runs-on: x\n  ci:\n    if: ${{ always() }}\n    needs: x\n    runs-on: x\n",
            // `!cancelled()`, written both ways.
            "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  ci:\n    if: '!cancelled()'\n    needs: test\n    runs-on: x\n",
            "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  ci:\n    if: ${{ !cancelled() }}\n    needs: [test]\n    runs-on: x\n",
            // A workflow that posts no required check is left alone, filtered or not.
            "on:\n  pull_request:\n    paths: [docs/**]\njobs:\n  docs:\n    runs-on: x\n",
        ] {
            // The scalar-trigger case has no merge_group, so it is judged below instead.
            if text.contains("on: pull_request\n") {
                continue;
            }
            assert_eq!(check(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn triggers_that_filter_or_are_missing_are_named() {
        for (text, part) in [
            ("on:\n  pull_request:\njobs:\n  ci:\n    runs-on: x\n", "doesn't run on merge_group"),
            ("on: pull_request\njobs:\n  ci:\n    runs-on: x\n", "doesn't run on merge_group"),
            ("on:\n  merge_group:\njobs:\n  ci:\n    runs-on: x\n", "doesn't run on pull_request"),
            (
                "on:\n  pull_request:\n    paths:\n      - src/**\n  merge_group:\njobs:\n  ci:\n    runs-on: x\n",
                "filters pull_request by paths",
            ),
            (
                "on:\n  pull_request:\n  merge_group:\n    paths-ignore: [docs/**]\njobs:\n  ci:\n    runs-on: x\n",
                "filters merge_group by paths-ignore",
            ),
            (
                "on:\n  pull_request:\n    types: [opened, reopened]\n  merge_group:\njobs:\n  ci:\n    runs-on: x\n",
                "types leave out synchronize",
            ),
            // A block list of types is read, not taken for none.
            (
                "on:\n  pull_request:\n    types:\n      - opened\n      - synchronize\n  merge_group:\njobs:\n  ci:\n    runs-on: x\n",
                "types leave out reopened",
            ),
            // A job posts the check by its `name:`, not only by its id.
            ("on:\n  pull_request:\njobs:\n  verdict:\n    name: ci\n    runs-on: x\n", "doesn't run on merge_group"),
        ] {
            has(&check(text), part);
        }
        // Types written as a block list, all kept, pass.
        let text = "on:\n  pull_request:\n    types:\n      - opened\n      - synchronize\n      - reopened\n  merge_group:\njobs:\n  ci:\n    runs-on: x\n";
        assert_eq!(check(text), Vec::<String>::new(), "{text}");
    }

    #[test]
    fn an_if_that_can_skip_a_required_job_is_named() {
        for (text, part) in [
            // Needs jobs, and no `if:` at all.
            (
                "on:\n  pull_request:\n  merge_group:\njobs:\n  test:\n    runs-on: x\n  ci:\n    needs: test\n    runs-on: x\n",
                "a failed need would skip it",
            ),
            (
                "on:\n  pull_request:\n  merge_group:\njobs:\n  test:\n    runs-on: x\n  ci:\n    needs: test\n    runs-on: x\n",
                "its if: is missing",
            ),
            // `always()` narrowed by something else.
            (
                "on:\n  pull_request:\n  merge_group:\njobs:\n  a:\n    runs-on: x\n  ci:\n    if: always() && github.event_name == 'push'\n    needs: [a]\n    runs-on: x\n",
                "its if: is always() && github.event_name == 'push'",
            ),
            // No needs, but an `if:`.
            ("on:\n  pull_request:\n  merge_group:\njobs:\n  ci:\n    if: github.event_name == 'push'\n    runs-on: x\n", "can skip it"),
            // Job keys at a deeper indentation are read.
            (
                "on:\n  pull_request:\n  merge_group:\njobs:\n  test:\n      runs-on: x\n  ci:\n      if: success()\n      needs: [test]\n      runs-on: x\n",
                "its if: is success()",
            ),
            // A job written as a flow mapping is read.
            ("on:\n  pull_request:\n  merge_group:\njobs:\n  ci: {runs-on: x, if: \"github.event_name == 'push'\"}\n", "can skip it"),
            // A boolean `if:` is not `always()`.
            (
                "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  ci:\n    if: true\n    needs: [test]\n    runs-on: x\n",
                "its if: is true",
            ),
        ] {
            has(&check(text), part);
        }
    }

    #[test]
    fn continue_on_error_is_named_unless_it_is_false() {
        for (text, part) in [
            (
                "on:\n  pull_request:\n  merge_group:\njobs:\n  ci:\n    continue-on-error: true\n    runs-on: x\n",
                "continue-on-error: true",
            ),
            (
                "on:\n  pull_request:\n  merge_group:\njobs:\n  ci:\n    continue-on-error: 'true'\n    runs-on: x\n",
                "continue-on-error: true",
            ),
            (
                "on:\n  pull_request:\n  merge_group:\njobs:\n  ci:\n    continue-on-error: ${{ github.event_name == 'push' }}\n    runs-on: x\n",
                "continue-on-error:",
            ),
        ] {
            has(&check(text), part);
        }
        // `false` arrives as a boolean, and quoted it arrives as the string "false": both pass.
        for value in ["false", "'false'", "\"false\""] {
            let text = format!("on: [pull_request, merge_group]\njobs:\n  ci:\n    continue-on-error: {value}\n    runs-on: x\n");
            assert_eq!(check(&text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn a_required_job_needs_every_other_job() {
        let missing = "on:\n  pull_request:\n  merge_group:\njobs:\n  test:\n    runs-on: x\n  lint:\n    runs-on: x\n  ci:\n    if: always()\n    needs: [test]\n    runs-on: x\n";
        has(&check(missing), "doesn't need lint");
        // Left out, with its `--outside`, it passes.
        assert_eq!(check_outside(missing, &["lint"]), Vec::<String>::new());
        // An `--outside` naming a job there isn't one is itself a problem.
        has(&check_outside(missing, &["ghost"]), "doesn't have");
        has(&check_outside(missing, &["lint", "ghost"]), "--outside w.yml:ghost");
        // Naming a job in `needs:` that there isn't is a problem too.
        let ghost = "on: [pull_request, merge_group]\njobs:\n  ci:\n    if: always()\n    needs: [ghost]\n    runs-on: x\n";
        has(&check(ghost), "needs ghost");
        has(&check(ghost), "isn't a job");
        // A job needing itself reports nothing.
        let selfish = "on: [pull_request, merge_group]\njobs:\n  ci:\n    if: always()\n    needs: [ci]\n    runs-on: x\n";
        has(&check(selfish), "needs itself");
    }

    #[test]
    fn needs_is_read_as_a_scalar_a_flow_list_and_a_block_list() {
        for needs in ["needs: test", "needs: [test]", "needs:\n      - test"] {
            let text = format!(
                "on:\n  pull_request:\n  merge_group:\njobs:\n  test:\n    runs-on: x\n  ci:\n    if: always()\n    {needs}\n    runs-on: x\n"
            );
            assert_eq!(check(&text), Vec::<String>::new(), "{text}");
        }
        // A block list that leaves a job out is judged, not taken for unreadable.
        let text = "on:\n  pull_request:\n  merge_group:\njobs:\n  test:\n    runs-on: x\n  lint:\n    runs-on: x\n  ci:\n    if: always()\n    needs:\n      - test\n    runs-on: x\n";
        has(&check(text), "doesn't need lint");
    }

    #[test]
    fn quoted_keys_anchors_and_merges_are_read() {
        // Quoted keys, at every level judged.
        let quoted = "\"on\":\n  pull_request:\n  merge_group:\n\"jobs\":\n  \"test\":\n    runs-on: x\n  \"ci\":\n    \"if\": always()\n    \"needs\": [\"test\"]\n    runs-on: x\n";
        assert_eq!(check(quoted), Vec::<String>::new(), "{quoted}");
        // An anchor on the very `if:` the required job uses, aliased from another job.
        let anchored = "on:\n  pull_request:\n  merge_group:\njobs:\n  test:\n    if: &cond success()\n    runs-on: x\n  ci:\n    if: *cond\n    needs: [test]\n    runs-on: x\n";
        has(&check(anchored), "its if: is success()");
        let anchored_ok = anchored.replace("success()", "always()");
        assert_eq!(check(&anchored_ok), Vec::<String>::new(), "{anchored_ok}");
        // A merge key brings the merged job's `if:` and `needs:` with it.
        let merged = "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  ci:\n    <<: &base\n      if: success()\n      needs: [test]\n    runs-on: x\n";
        has(&check(merged), "its if: is success()");
        let merged_ok = merged.replace("success()", "always()");
        assert_eq!(check(&merged_ok), Vec::<String>::new(), "{merged_ok}");
    }

    #[test]
    fn the_triggers_key_may_be_a_boolean_true() {
        // YAML 1.1 reads a plain `on:` as the boolean true; saphyr is YAML 1.2 and reads it as
        // the string "on". Both spellings of the key are the triggers.
        let text = "true:\n  pull_request:\n  merge_group:\njobs:\n  ci:\n    runs-on: x\n";
        assert_eq!(check(text), Vec::<String>::new(), "{text}");
        let text = "true:\n  pull_request:\njobs:\n  ci:\n    runs-on: x\n";
        has(&check(text), "doesn't run on merge_group");
    }

    #[test]
    fn a_workflow_like_this_repositories_ci_reports_no_problem() {
        // This repository's own `ci` shape, with a merge_group trigger added: `ci` needs every
        // other job, under `if: always()`.
        let text = "\
on:
  push:
    branches: [main]
  pull_request:
  merge_group:
jobs:
  scope:
    runs-on: x
  rust:
    needs: scope
    runs-on: x
  policy:
    needs: scope
    runs-on: x
  ci:
    if: always()
    needs: [scope, rust, policy]
    runs-on: x
";
        assert_eq!(check(text), Vec::<String>::new(), "{text}");
        has(&check(&text.replace(", policy]", "]")), "doesn't need policy");
    }

    #[test]
    fn the_required_names_are_the_checks_to_judge() {
        let text = "on:\n  pull_request:\njobs:\n  gate:\n    runs-on: x\n";
        // By default `gate` posts no required check here.
        assert_eq!(check(text), Vec::<String>::new(), "{text}");
        has(&check_required(text, &["ci", "gate"]), "doesn't run on merge_group");
        has(&check_required(text, &["gate"]), "the required check gate");
        // A name given twice judges the job once.
        let found = check_required(text, &["gate", "gate"]);
        assert_eq!(found.iter().filter(|p| p.contains("doesn't run on")).count(), 1, "{found:?}");
    }

    #[test]
    fn the_required_checks_posted_are_named() {
        let text = "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  verdict:\n    name: ci\n    if: always()\n    needs: test\n    runs-on: x\n";
        let required = ["ci".to_owned(), "tset".to_owned(), "test".to_owned()];
        let judged = problems("w.yml", text, &required, &["test".to_owned()], true).expect("a workflow that can be read");
        // `test` by its id, `ci` by its name; `verdict` is not a check here, and `tset` no job's.
        assert_eq!(judged.posted, ["ci".to_owned(), "test".to_owned()].into_iter().collect::<BTreeSet<_>>());
        assert_eq!(judged.unknown, Vec::<String>::new());
        let judged = problems("w.yml", text, &["tset".to_owned()], &[], true).expect("a workflow that can be read");
        assert!(judged.posted.is_empty() && judged.problems.is_empty(), "{:?}", judged.problems);
    }

    #[test]
    fn a_job_whose_check_name_is_not_written_is_unknown() {
        for (job, why) in [
            ("    name: ${{ matrix.os }} / test\n", "its name is an expression"),
            ("    name: test ${{ inputs.x }}\n", "its name is an expression"),
            ("    strategy: ${{ fromJSON(needs.x.outputs.s) }}\n", "its matrix can't be expanded here: its strategy is an expression"),
            (
                "    strategy:\n      matrix: ${{ fromJSON(needs.x.outputs.m) }}\n",
                "its matrix can't be expanded here: the matrix is an expression",
            ),
            ("    name: ${{ inputs.x }}\n    strategy:\n      matrix:\n        os: [a]\n", "`inputs.x`, which isn't one matrix value"),
            ("    uses: ./.github/workflows/called.yml\n", "calls a reusable workflow"),
            ("    uses: other/repo/.github/workflows/w.yml@v1\n", "calls a reusable workflow"),
        ] {
            let text = format!("on: [pull_request, merge_group]\njobs:\n  test:\n{job}    runs-on: x\n");
            let judged = problems("w.yml", &text, &["ci".to_owned()], &[], true).expect("a workflow that can be read");
            assert_eq!(judged.unknown.len(), 1, "{text}");
            assert!(judged.unknown[0].starts_with("w.yml job test (") && judged.unknown[0].contains(why), "{:?}", judged.unknown);
        }
        // A strategy without a matrix, a matrix that can be expanded, and a plain name.
        for job in
            ["    strategy:\n      fail-fast: false\n", "    strategy:\n      matrix:\n        os: [Linux]\n", "    name: Test\n", ""]
        {
            let text = format!("on: [pull_request, merge_group]\njobs:\n  test:\n{job}    runs-on: x\n");
            let judged = problems("w.yml", &text, &["ci".to_owned()], &[], true).expect("a workflow that can be read");
            assert_eq!(judged.unknown, Vec::<String>::new(), "{text}");
        }
    }

    /// The checks job `test`, written as `job`, posts, or why only GitHub knows them.
    fn checks(job: &str) -> Result<Vec<String>, String> {
        let text = format!("on: [pull_request, merge_group]\njobs:\n  test:\n{job}    runs-on: x\n");
        let docs = Yaml::load_from_str(&text).expect("YAML");
        let top = entries_of("w.yml", &docs[0], "the workflow").expect("a mapping");
        let jobs = entries_of("w.yml", field(&top, "jobs").expect("jobs"), "jobs").expect("jobs");
        let fields = entries_of("w.yml", jobs[0].1, "job test").expect("a job");
        let check = field(&fields, "name").map_or_else(|| "test".to_owned(), |name| scalar_text("w.yml", name, "").unwrap().unwrap());
        let written = load_as_written(&text);
        let written = written.as_ref().map_err(Clone::clone).and_then(|docs| written_jobs(docs));
        let job = Job {
            id: "test".to_owned(),
            check,
            checks: None,
            every: Vec::new(),
            unexpanded: Vec::new(),
            needs: Vec::new(),
            why: String::new(),
            odd_name: None,
            tolerated: None,
            worst: None,
            fields,
        };
        checks_of(&job, matrix_of("w.yml", &job, Some(&written))).map(|posts| posts.checks)
    }

    fn matrix(matrix: &str) -> Result<Vec<String>, String> {
        checks(&format!("    strategy:\n      matrix:\n{matrix}"))
    }

    #[expect(clippy::unnecessary_wraps, reason = "the comparisons are against a Result")]
    fn names(names: &[&str]) -> Result<Vec<String>, String> {
        Ok(names.iter().map(|n| (*n).to_owned()).collect())
    }

    #[test]
    fn a_matrix_names_each_job_by_its_values() {
        // The default name: the id or `name:`, with the values of each list in order.
        assert_eq!(matrix("        os: [Linux]\n"), names(&["test (Linux)"]));
        assert_eq!(matrix("        os: [a, b]\n        v: [1, 2]\n"), names(&["test (a, 1)", "test (a, 2)", "test (b, 1)", "test (b, 2)"]));
        assert_eq!(checks("    name: Test\n    strategy:\n      matrix:\n        os: [a]\n"), names(&["Test (a)"]));
        // A name with `${{ matrix.<key> }}`, without regard to the key's case, gets nothing after it.
        assert_eq!(
            checks("    name: ${{ matrix.os }} / test\n    strategy:\n      matrix:\n        os: [Linux]\n"),
            names(&["Linux / test"])
        );
        assert_eq!(
            checks("    name: ${{matrix.OS}}-${{ matrix.v }}\n    strategy:\n      matrix:\n        os: [a, b]\n        v: [1]\n"),
            names(&["a-1", "b-1"])
        );
        // The same name twice is one check.
        assert_eq!(
            checks("    name: t ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [a]\n        v: [1, 2]\n"),
            names(&["t a"])
        );
        // A strategy without a matrix leaves the name alone; so does a matrix whose only value is empty.
        assert_eq!(checks("    strategy:\n      fail-fast: false\n"), names(&["test"]));
        assert_eq!(matrix("        os: ['']\n"), names(&["test"]));
        assert_eq!(matrix("        os: ['', a]\n"), names(&["test", "test (a)"]));
    }

    #[test]
    fn a_matrix_value_is_named_as_github_reads_it() {
        // Plain values by YAML 1.2's core schema, as GitHub reads them; quoted ones as written.
        assert_eq!(
            matrix("        v: [14, +7, 007, 0x10, 0o17, true, FALSE, '3.10', \"-0\", 18.x, 0X1F, ubuntu-24.04]\n"),
            names(&[
                "test (14)",
                "test (7)",
                "test (7)",
                "test (16)",
                "test (15)",
                "test (true)",
                "test (false)",
                "test (3.10)",
                "test (-0)",
                "test (18.x)",
                "test (0X1F)",
                "test (ubuntu-24.04)"
            ])
            .map(|mut all| {
                all.dedup();
                all
            })
        );
        // Values GitHub prints another way, or that aren't one value, can't be named.
        for (values, why) in [
            ("[-0]", "the number -0"),
            ("[-0.0]", "the number -0.0"),
            ("[1e15]", "the number 1e15"),
            ("[0.00001]", "the number 0.00001"),
            ("[.inf]", "the number .inf"),
            ("[-.INF]", "the number -.INF"),
            ("[.nan]", "the number .nan"),
            ("[1234567890123456]", "the number 1234567890123456"),
            ("[1.234567890123456]", "the number 1.234567890123456"),
            ("[0x80000000]", "the number 0x80000000"),
            ("[{v: [-0]}]", "the number -0"),
            ("[{v: '${{ inputs.x }}'}]", "is an expression"),
            ("[{v: 1, V: 2}]", "twice"),
            ("[[[[[[[[[[a]]]]]]]]]]", "nested more than 8 deep"),
            ("[!!str x]", "has a tag"),
            ("['${{ inputs.x }}']", "is an expression"),
            ("${{ fromJSON(inputs.x) }}", "its os is an expression"),
            ("a", "its os isn't a list"),
            ("[]", "its os has no values"),
        ] {
            let found = matrix(&format!("        os: {values}\n"));
            assert!(
                found.as_ref().is_err_and(|e| e.starts_with("its matrix can't be expanded here: ") && e.contains(why)),
                "{values}: {found:?}"
            );
        }
    }

    #[test]
    fn include_and_exclude_are_applied_as_github_applies_them() {
        // GitHub's own example: an entry adds to each job it doesn't overwrite a list's value of,
        // and one that fits none is a job of its own. Values an entry adds aren't in the name.
        let fruit = "        fruit: [apple, pear]\n        animal: [cat, dog]\n        include:\n          - color: green\n          - color: pink\n            animal: cat\n          - fruit: apple\n            shape: circle\n          - fruit: banana\n          - fruit: banana\n            animal: cat\n";
        assert_eq!(
            matrix(fruit),
            names(&[
                "test (apple, cat)",
                "test (apple, dog)",
                "test (pear, cat)",
                "test (pear, dog)",
                "test (banana)",
                "test (banana, cat)"
            ])
        );
        // An entry of its own is named by all its values, those of the lists first.
        assert_eq!(
            matrix("        os: [a]\n        include:\n          - npm: 6\n            os: b\n"),
            names(&["test (a)", "test (b, 6)"])
        );
        // Only include entries: one job each.
        assert_eq!(
            matrix("        include:\n          - site: production\n          - site: staging\n            dc: b\n"),
            names(&["test (production)", "test (staging, b)"])
        );
        // A partial exclude, and an include that adds an excluded job back.
        let excluded = "        os: [a, b]\n        v: [1, 2]\n        exclude:\n          - os: a\n";
        assert_eq!(matrix(excluded), names(&["test (b, 1)", "test (b, 2)"]));
        assert_eq!(
            matrix(&format!("{excluded}        include:\n          - os: a\n            v: 1\n")),
            names(&["test (b, 1)", "test (b, 2)", "test (a, 1)"])
        );
        // Strings compare without case: `Linux` takes the entry, and no job is added.
        assert_eq!(matrix("        os: [Linux]\n        include:\n          - os: linux\n            x: 1\n"), names(&["test (Linux)"]));
        // A value an entry adds can be put in the name; a later entry's value wins.
        let added = "    name: ${{ matrix.os }} ${{ matrix.npm }}\n    strategy:\n      matrix:\n        os: [a, b]\n        include:\n          - npm: 6\n          - os: b\n            npm: 7\n";
        assert_eq!(checks(added), names(&["a 6", "b 7"]));
    }

    #[test]
    fn a_matrix_that_cannot_be_expanded_exactly_is_unknown() {
        for (job, why) in [
            // A value only some jobs have, put in the name.
            (
                "    name: ${{ matrix.npm }}\n    strategy:\n      matrix:\n        os: [a, b]\n        include:\n          - os: a\n            npm: 6\n",
                "matrix.npm",
            ),
            // Other expressions in the name.
            ("    name: ${{ matrix['os'] }}\n    strategy:\n      matrix:\n        os: [a]\n", "isn't one matrix value"),
            ("    name: ${{ github.ref }} ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [a]\n", "isn't one matrix value"),
            ("    name: ${{ matrix.os\n    strategy:\n      matrix:\n        os: [a]\n", "without `}}`"),
            ("    name: ' ${{ matrix.os }}'\n    strategy:\n      matrix:\n        os: [a]\n", "which GitHub may change"),
            // Text compared with a number that isn't kept exactly, or that differs only in the case of other letters.
            ("    strategy:\n      matrix:\n        os: [1]\n        exclude:\n          - os: '1234567890123456'\n", "with a number"),
            ("    strategy:\n      matrix:\n        os: [[a]]\n        exclude:\n          - os: {a: b}\n", "a list with a mapping"),
            ("    name: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [{a: b}]\n", "null, a list or a mapping"),
            ("    name: ${{ matrix.os.c }}\n    strategy:\n      matrix:\n        os: [{a: b}]\n", "matrix.os.c, which one"),
            ("    strategy:\n      matrix:\n        os: [\u{1df40}]\n        include:\n          - os: \u{1df41}\n", "without case"),
            // What GitHub itself refuses.
            ("    strategy:\n      matrix:\n        os: [a]\n        exclude:\n          - v: 1\n", "isn't one of its lists"),
            ("    strategy:\n      matrix:\n        os: [a]\n        include:\n          - {}\n", "an include entry is empty"),
            ("    strategy:\n      matrix:\n        os: [a]\n        OS: [b]\n", "twice"),
            ("    strategy:\n      matrix:\n        include: []\n", "it has no values"),
            ("    strategy:\n      matrix:\n        1: [a]\n", "isn't a name"),
            // A merge key, which GitHub doesn't read as one.
            ("    strategy:\n      matrix:\n        <<: {os: [a]}\n", "merge key"),
            ("    strategy:\n      <<: {matrix: {os: [a]}}\n", "merge key"),
            // A call of a reusable workflow, with a matrix or without.
            ("    uses: ./.github/workflows/c.yml\n    strategy:\n      matrix:\n        os: [a]\n", "reusable workflow"),
        ] {
            let found = checks(job);
            assert!(found.as_ref().is_err_and(|e| e.contains(why)), "{job}: {found:?}");
        }
        // A name put together that GitHub may cut; 100 characters is kept.
        let long = format!("    name: a${{{{ matrix.os }}}}\n    strategy:\n      matrix:\n        os: ['{}']\n", "x".repeat(100));
        assert!(checks(&long).is_err_and(|e| e.contains("longer than 100")));
        assert_eq!(matrix(&format!("        os: ['{}']\n", "x".repeat(93))).map(|n| n[0].len()), Ok(100));
        let long = format!("    name: ${{{{ matrix.os }}}}\n    strategy:\n      matrix:\n        os: ['{}']\n", "x".repeat(100));
        assert_eq!(checks(&long).map(|n| n[0].len()), Ok(100));
    }

    /// #102: a name has every value in a list or a mapping, in the order written, as `MatrixBuilder` and
    /// `Traverse` of GitHub's runner go through them.
    #[test]
    fn a_matrix_of_mappings_and_lists_is_named_by_every_value_in_them() {
        for (values, expected) in [
            ("[{version: 14}, {version: 20, env: x}]", &["test (14)", "test (20, x)"][..]),
            ("[{b: 1, a: {z: [2, 3], y: ''}, c: ~}]", &["test (1, 2, 3)"]),
            ("[[a, b], [c]]", &["test (a, b)", "test (c)"]),
            ("[{}, [], ~]", &["test"]),
        ] {
            assert_eq!(matrix(&format!("        os: {values}\n")), names(expected), "{values}");
        }
        // An include entry of its own too.
        assert_eq!(matrix("        include:\n          - {node: {v: 1, w: [2]}, os: a}\n"), names(&["test (1, 2, a)"]));
        // fd's and bat's way to name them.
        let job = "    name: ${{ matrix.job.target }} (${{ matrix.Job.OS }})\n    strategy:\n      matrix:\n        job:\n          - { target: t1, os: o1, use-cross: true }\n          - { target: t2, os: o2             }\n";
        assert_eq!(checks(job), names(&["t1 (o1)", "t2 (o2)"]));
    }

    /// `include` and `exclude` match each value in them, and one a combination doesn't have is null.
    #[test]
    fn include_and_exclude_match_mappings_value_by_value() {
        let node = "        node: [{v: 14}, {v: 20, env: x}]\n";
        for (entry, expected) in [
            ("exclude:\n          - node: {V: 14}", &["test (20, x)"][..]),
            ("exclude:\n          - node: {v: 20, env: y}", &["test (14)", "test (20, x)"]),
            ("exclude:\n          - node: {env: ~}", &["test (20, x)"]),
            // Nothing in it to compare, so it matches each.
            ("exclude:\n          - {node: {}}\n        include:\n          - node: 1", &["test (1)"]),
            // A mapping equals no other value, and has no key in it that text has.
            ("exclude:\n          - node: 14", &["test (14)", "test (20, x)"]),
            ("include:\n          - {node: {v: 14}, more: 1}", &["test (14)", "test (20, x)"]),
            ("include:\n          - {node: {v: 16}, more: 1}", &["test (14)", "test (20, x)", "test (16, 1)"]),
        ] {
            assert_eq!(matrix(&format!("{node}        {entry}\n")), names(expected), "{entry}");
        }
        let lists = "        a: [[1, 2], [1], x]\n        exclude:\n          - a: ";
        assert_eq!(matrix(&format!("{lists}[1]\n")), names(&["test (x)"]));
        assert_eq!(matrix(&format!("{lists}[1, 2]\n")), names(&["test (1)", "test (x)"]));
    }

    /// `AbstractEqual` of GitHub's runner: values of different types compare as numbers.
    #[test]
    fn values_of_different_types_compare_as_numbers() {
        for (value, entry, equal) in [
            ("1", "'1'", true),
            ("'1'", "1", true),
            ("1", "' 01.0 '", true),
            ("16", "'0x10'", true),
            ("8", "'0o10'", true),
            ("1000", "'1e3'", true),
            ("0", "''", true),
            ("0", "'-0'", true),
            ("1", "true", true),
            ("true", "'1'", true),
            ("true", "'true'", false),
            ("false", "''", true),
            ("~", "0", true),
            ("~", "''", true),
            ("~", "false", true),
            ("~", "~", true),
            ("~", "x", false),
            ("1", "x", false),
            ("1", "'1x'", false),
            ("1", "Infinity", false),
            ("'3.10'", "3.1", true),
            ("'3.10'", "'3.1'", false),
            ("é", "1", false),
        ] {
            // The second value keeps a job when the first is left out.
            let found = matrix(&format!("        v: [{value}]\n        w: [k, l]\n        exclude:\n          - {{v: {entry}, w: k}}\n"));
            assert_eq!(found.as_ref().map(Vec::len), Ok(if equal { 1 } else { 2 }), "{value} == {entry}: {found:?}");
        }
    }

    #[test]
    fn text_outside_ascii_compares_without_case_as_github_compares_it() {
        for (a, b, equal) in [
            ("é", "é", Some(true)),
            ("éA", "éa", Some(true)),
            ("é", "è", Some(false)),
            ("é", "e", Some(false)),
            ("é", "éé", Some(false)),
            ("日本", "日光", Some(false)),
            ("éa", "Éb", Some(false)),
            ("é", "É", Some(true)),
            ("k", "\u{212a}", Some(true)),
            ("s", "ſ", Some(true)),
            ("ß", "ẞ", Some(true)),
            ("ß", "ss", Some(false)),
            ("ϴ", "ϑ", Some(true)),
            ("ς", "Σ", Some(true)),
            ("ǆ", "ǅ", Some(true)),
            ("ᾀ", "ᾈ", Some(true)),
            ("\u{390}", "\u{1fd3}", Some(true)),
            ("\u{10428}", "\u{10400}", Some(true)),
            // Neither the dotless nor the dotted one is an ASCII one.
            ("i", "ı", Some(false)),
            ("I", "ı", Some(false)),
            ("i", "İ", Some(false)),
            ("I", "İ", Some(false)),
            ("ı", "ı", Some(true)),
            // New in Unicode 18, which GitHub doesn't pair yet.
            ("\u{1df40}", "\u{1df41}", None),
            ("ß", "\u{1df95}", None),
            ("\u{1df40}a", "\u{1df41}b", Some(false)),
            ("\u{1df40}", "\u{1df40}", Some(true)),
        ] {
            assert_eq!(equal_without_case(a, b), equal, "{a} {b}");
            assert_eq!(equal_without_case(b, a), equal, "{b} {a}");
        }
        // In a matrix: the job that `exclude` names in the other case is left out, and `include` finds its job.
        assert_eq!(matrix("        v: [é, x]\n        exclude:\n          - v: É\n"), names(&["test (x)"]));
        assert_eq!(matrix("        v: [é]\n        include:\n          - {v: É, w: 1}\n"), names(&["test (é)"]));
        assert_eq!(matrix("        v: [i, x]\n        exclude:\n          - v: ı\n"), names(&["test (i)", "test (x)"]));
    }

    /// The pairs come from Rust's tables of letters. When a new Rust brings more, this fails: measure those on
    /// GitHub (a matrix with one, and the other in its `exclude`), and add what it doesn't pair to `new_letter`.
    #[test]
    fn every_pair_of_letters_that_differ_in_case_was_measured_on_github() {
        let mut classes: BTreeMap<String, Vec<char>> = BTreeMap::new();
        for c in (0..=0x0010_ffff).filter_map(char::from_u32).filter(|c| c.to_lowercase().ne([*c]) || c.to_uppercase().ne([*c])) {
            classes.entry(c.to_lowercase().flat_map(char::to_uppercase).collect()).or_default().push(c);
        }
        let (mut measured, mut new) = (0, 0);
        for class in classes.values().filter(|class| class.iter().any(|c| !c.is_ascii())) {
            for (i, a) in class.iter().enumerate() {
                for b in &class[i + 1..] {
                    *(if new_letter(*a) || new_letter(*b) { &mut new } else { &mut measured }) += 1;
                }
            }
        }
        // Those with `ı` are among the first, and were measured not to be equal.
        assert_eq!((measured, new), (1524, 22));
    }

    #[test]
    fn numbers_are_printed_as_dotnets_g15_prints_them() {
        for (text, printed) in [
            ("3.10", "3.1"),
            ("1e3", "1000"),
            ("1.5E+2", "150"),
            ("-12.50", "-12.5"),
            (".5", "0.5"),
            ("+5.", "5"),
            ("0.0001", "0.0001"),
            ("100e-6", "0.0001"),
            ("0e999999999999999999999", "0"),
            ("-0.0", "-0"),
            ("123456789012345", "123456789012345"),
            ("0.0001000000000000001", ""),
            ("1.0000000000000000000", "1"),
            ("1e14", "100000000000000"),
            ("1e15", ""),
            ("1e-5", ""),
            ("1234567890.123456", ""),
            ("1e99999999999999999999", ""),
        ] {
            let expected = if printed.is_empty() { Number::Unsure } else { Number::Is(printed.to_owned()) };
            assert_eq!(number(text), expected, "{text}");
            // A double says the same of its digits.
            if !printed.is_empty() {
                assert_eq!(text.parse::<f64>().expect("a number"), printed.parse::<f64>().expect("a number"), "{text}");
            }
        }
        for text in ["", "-", ".", "e5", "1e", "1e+", "1.2.3", "1_000", "--1", "0x", "0o8", "18.x", "Infinity", "nan"] {
            assert_eq!(number(text), Number::No, "{text}");
        }
    }

    /// `JobNameBuilder` of GitHub's runner cuts a name of more than 100 UTF-16 units.
    #[test]
    fn a_long_default_name_is_cut_as_github_cuts_it() {
        let named = |value: &str| matrix(&format!("        os: ['{value}']\n"));
        assert_eq!(named(&"x".repeat(93)), names(&[&format!("test ({})", "x".repeat(93))]));
        assert_eq!(named(&"x".repeat(94)), names(&[&format!("test ({}...", "x".repeat(91))]));
        assert_eq!(named(&"x".repeat(5000)), names(&[&format!("test ({}...", "x".repeat(91))]));
        // An accent is one unit, an emoji two; a cut between those two can't be written.
        assert_eq!(named(&"é".repeat(94)), names(&[&format!("test ({}...", "é".repeat(91))]));
        assert_eq!(named(&format!("x{}", "😀".repeat(50))), names(&[&format!("test (x{}...", "😀".repeat(45))]));
        assert!(named(&"😀".repeat(50)).is_err_and(|e| e.contains("inside a character")));
        // Values past the cut change nothing, and two jobs can come to one name.
        assert_eq!(
            matrix(&format!("        os: ['{}']\n        v: [1, 2]\n", "x".repeat(94))),
            names(&[&format!("test ({}...", "x".repeat(91))])
        );
    }

    /// The matrix of rustls: whatever `github.event_name` is, only the two systems it names can be left out.
    const OPEN: &str = "        rust: [stable, beta]\n        os: [ubuntu, windows, macos]\n        exclude:\n          - os: windows\n            rust: beta\n          - os: ${{ github.event_name == 'merge_group' && 'windows' }}\n          - os: ${{ github.event_name == 'merge_group' && 'macos' }}\n";

    #[test]
    fn an_expression_in_exclude_leaves_open_only_the_jobs_it_can_match() {
        let text = |matrix: &str, more: &str| {
            format!("on: [pull_request, merge_group]\njobs:\n  test:\n{more}    strategy:\n      matrix:\n{matrix}    runs-on: x\n")
        };
        for (required, posted, unknown) in [
            ("test (stable, ubuntu)", true, 0),
            ("test (beta, ubuntu)", true, 0),
            ("test (stable, windows)", false, 1),
            ("test (beta, macos)", false, 1),
            // Left out for sure, and never a job.
            ("test (beta, windows)", false, 0),
            ("test", false, 0),
        ] {
            let j = judged(&text(OPEN, ""), &[required], true);
            assert_eq!((j.posted.contains(required), j.unknown.len()), (posted, unknown), "{required}: {:?}", j.unknown);
            assert!(j.problems.is_empty() && j.unsure.is_empty(), "{:?} {:?}", j.problems, j.unsure);
        }
        // A name that a sure job posts as well is posted.
        let same = judged(&text(OPEN, "    name: t ${{ matrix.rust }}\n"), &["t stable", "t beta"], true);
        assert!(same.posted.len() == 2 && same.unknown.is_empty(), "{:?}", same.unknown);
        // An include entry that fits only a job left open may be a job of its own.
        let own = format!("{OPEN}        include:\n          - {{os: macos, more: 1}}\n          - {{os: ubuntu, more: 1}}\n");
        for (required, unknown) in [("test (macos, 1)", 1), ("test (ubuntu, 1)", 0)] {
            let j = judged(&text(&own, ""), &[required], true);
            assert!(j.posted.is_empty() && j.unknown.len() == unknown, "{required}: {:?}", j.unknown);
        }
    }

    #[test]
    fn an_expression_in_exclude_is_what_its_text_can_be() {
        for (expression, kept) in [
            ("${{ a && 'x' }}", &["test (y)", "test (1)"][..]),
            ("${{ a && b || 'x' }}", &[]),
            ("${{ a && 'x' || 'y' }}", &["test (1)"]),
            ("${{ (a || b) && c['&&'] && 'X' }}", &["test (y)", "test (1)"]),
            ("${{ a && '1' }}", &["test (x)", "test (y)"]),
            ("${{ a && 'it''s' }}", &["test (x)", "test (y)", "test (1)"]),
            // Anything: another value than a text, or a text around the expression.
            ("${{ a }}", &[]),
            ("${{ a && b == 'x' }}", &[]),
            ("${{ 'x' == 'y' }}", &[]),
            ("${{ (a && 'x') }}", &[]),
            ("${{ a) && 'x' }}", &[]),
            ("a${{ a && 'x' }}", &[]),
            ("${{ a }}${{ a && 'x' }}", &[]),
        ] {
            let found = matrix(&format!("        os: [x, y, 1, 0, '', ~]\n        exclude:\n          - os: \"{expression}\"\n"));
            if kept.is_empty() {
                assert!(found.as_ref().is_err_and(|e| e.contains("may leave out each job")), "{expression}: {found:?}");
            } else {
                // `0`, the empty text and null equal a falsy value, so they are open too.
                assert_eq!(found, names(kept), "{expression}");
            }
        }
        // Another value of the entry that doesn't fit settles it, whatever the expression is.
        let found = matrix("        os: [x, y]\n        v: [1, 2]\n        exclude:\n          - os: ${{ inputs.os }}\n            v: 2\n");
        assert_eq!(found, names(&["test (x, 1)", "test (y, 1)"]));
        // In a list, GitHub puts the items of one that is a list in its place, so nothing of the list is
        // settled; one that can only be a text moves nothing.
        let lists = "        a: [[p, q, b], [x]]\n        exclude:\n          - a: ";
        let found = matrix(&format!("{lists}[\"${{{{ fromJSON(vars.SKIP) }}}}\", b]\n"));
        assert!(found.as_ref().is_err_and(|e| e.contains("may leave out each job")), "{found:?}");
        assert_eq!(matrix(&format!("{lists}[\"${{{{ c && 'p' }}}}\", b]\n")), names(&["test (p, q, b)", "test (x)"]));
        // In an include entry, in a key, or for a whole entry or list it isn't read.
        for rest in [
            "include:\n          - os: ${{ a && 'x' }}",
            "exclude:\n          - ${{ a }}",
            "exclude: ${{ a }}",
            "exclude:\n          - ${{ a }}: x",
        ] {
            let found = matrix(&format!("        os: [x, y]\n        {rest}\n"));
            assert!(found.as_ref().is_err_and(|e| e.contains("expression")), "{rest}: {found:?}");
        }
    }

    /// A job left open is never told to be lenient, and never hides that it may be.
    #[test]
    fn continue_on_error_of_a_job_left_open_is_not_told() {
        let matrix = |ok: &str| {
            format!(
                "        os: [a, b]\n        exclude:\n          - os: ${{{{ github.event_name == 'push' && 'b' }}}}\n        include:\n          - {{os: a, ok: false}}\n          - {{os: b, ok: {ok}}}\n"
            )
        };
        for (ok, unsure) in [("true", 1), ("false", 0)] {
            let text = lenient(&matrix(ok), "${{ matrix.ok }}");
            let j = judged(&text, &["test (a)"], true);
            assert!(j.posted.contains("test (a)") && j.problems.is_empty() && j.unsure.is_empty(), "{:?} {:?}", j.problems, j.unsure);
            // Both by one name, and as a job that another needs.
            let one = lenient(
                &matrix(ok).replace("os: [a, b]", "os: [a, b]\n        n: [t]").replace("ok: ", "n: t, ok: "),
                "${{ matrix.ok }}\n    name: ${{ matrix.n }}",
            );
            let needed = format!("{text}  ci:\n    if: always()\n    needs: [test]\n    runs-on: x\n");
            for (text, required) in [(&one, "t"), (&needed, "ci")] {
                let j = judged(text, &[required], true);
                assert!(j.posted.contains(required), "{required}");
                assert_eq!((j.problems.len(), j.unsure.len()), (0, unsure), "{ok} {required}: {:?} {:?}", j.problems, j.unsure);
            }
        }
        // A key of a mapping.
        for (ok, problems) in [("false", 0), ("true", 1)] {
            let j = judged(
                &lenient(&format!("        job: [{{os: a, ok: {ok}}}]\n"), "${{ matrix.job.ok }}"),
                &[&format!("test (a, {ok})")],
                true,
            );
            assert_eq!((j.posted.len(), j.problems.len(), j.unsure.len()), (1, problems, 0), "{:?} {:?}", j.problems, j.unsure);
        }
    }

    #[test]
    fn a_matrix_is_limited_as_github_limits_it() {
        let values = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        // 256 jobs, GitHub's limit, are named; one more is not.
        assert_eq!(matrix(&format!("        a: [{}]\n        b: [{}]\n", values(16), values(16))).map(|n| n.len()), Ok(256));
        let over = matrix(&format!("        a: [{}]\n        b: [{}]\n", values(16), values(17)));
        assert!(over.as_ref().is_err_and(|e| e.contains("more than 256 jobs")), "{over:?}");
        let over = matrix(&format!("        a: [{}]\n        include:\n          - a: 300\n", values(256)));
        assert!(over.as_ref().is_err_and(|e| e.contains("more than 256 jobs")), "{over:?}");
        // A product that would overflow is refused before anything is built.
        let huge = (0..20).map(|i| format!("        k{i}: [{}]\n", values(1000))).collect::<Vec<_>>().concat();
        assert!(matrix(&huge).is_err_and(|e| e.contains("more than 256 jobs")));
        // Entries past the limit are not read.
        let entries = (0..257).map(|i| format!("          - a: {i}\n")).collect::<Vec<_>>().concat();
        let over = matrix(&format!("        a: [1]\n        exclude:\n{entries}"));
        assert!(over.as_ref().is_err_and(|e| e.contains("more than 256 include or exclude")), "{over:?}");
        // Many lists of one value each: the steps are bounded too.
        let wide = (0..2000).map(|i| format!("        k{i}: [a]\n")).collect::<Vec<_>>().concat();
        let entries = (0..200)
            .map(|_| format!("          - {}\n", (0..2000).map(|i| format!("k{i}: a")).collect::<Vec<_>>().join("\n            ")))
            .collect::<Vec<_>>()
            .concat();
        let over = matrix(&format!("{wide}        include:\n{entries}"));
        assert!(over.as_ref().is_err_and(|e| e.contains("steps to expand")), "{over:?}");
        // So are many values in one: 256 jobs named by 2,000 each.
        let deep = format!("        a: [{}]\n        b: [[{}]]\n", values(256), values(2000));
        assert!(matrix(&deep).is_err_and(|e| e.contains("steps to expand")));
    }

    #[test]
    fn a_matrix_job_is_judged_for_each_required_check_it_posts() {
        // The workflow of #94: `Linux / test` is posted, and its `if:` can skip it.
        let text = "on: [pull_request, merge_group]\njobs:\n  test:\n    name: ${{ matrix.os }} / test\n    if: github.event_name == 'pull_request'\n    strategy:\n      matrix:\n        os: [Linux, macOS]\n    runs-on: x\n";
        let required = ["Linux / test".to_owned(), "macOS / test".to_owned()];
        let judged = problems("w.yml", text, &required, &[], true).expect("a workflow that can be read");
        assert_eq!(judged.posted, required.iter().cloned().collect::<BTreeSet<_>>());
        assert_eq!(judged.unknown, Vec::<String>::new());
        has(
            &judged.problems,
            "job test posts the required check Linux / test, but its if: (github.event_name == 'pull_request') can skip it",
        );
        has(&judged.problems, "job test posts the required check macOS / test, but its if:");
        has(&judged.problems, "a skipped matrix job posts no Linux / test, only ${{ matrix.os }} / test: the check never comes");
        // The name as written is the check GitHub posts when it skips the job.
        has(&check_required(text, &["${{ matrix.os }} / test"]), "can skip it, and a skipped check counts as passing");
        // Without the `if:` there is nothing to say, and the name as written is no check.
        let fixed = text.replace("    if: github.event_name == 'pull_request'\n", "");
        assert_eq!(check_required(&fixed, &["Linux / test"]), Vec::<String>::new());
        let judged = problems("w.yml", &fixed, &["${{ matrix.os }} / test".to_owned()], &[], true).expect("a workflow that can be read");
        assert!(judged.posted.is_empty() && judged.problems.is_empty(), "{:?}", judged.problems);
    }

    #[test]
    fn a_matrix_job_that_can_be_skipped_posts_its_name_as_written() {
        // `gate` always reports `ci`, but the matrix job `ci` posts a skipped `ci` beside it.
        let text = |skip: &str| {
            format!(
                "on: [pull_request, merge_group]\njobs:\n  p:\n    runs-on: x\n  ci:\n{skip}    strategy:\n      matrix:\n        os: [a]\n    runs-on: x\n  gate:\n    name: ci\n    if: always()\n    needs: [p, ci]\n    runs-on: x\n"
            )
        };
        for skip in ["    if: github.ref == 'x'\n", "    needs: p\n", "    if: success()\n    needs: p\n"] {
            let found = check_required(&text(skip), &["ci"]);
            assert!(
                found.iter().any(|p| p.contains("job ci posts the required check ci") && p.contains("counts as passing")),
                "{skip}: {found:?}"
            );
        }
        for runs in ["", "    if: always()\n    needs: p\n"] {
            assert_eq!(check_required(&text(runs), &["ci"]), Vec::<String>::new(), "{runs}");
        }
    }

    const JOBS_OLD: &str = "\
on:
  pull_request:
env:
  A: 1
jobs:
  static:
    runs-on: x
    steps:
      - run: a
  lint:
    runs-on: x
    steps:
      - run: b
  test:
    runs-on: x
    steps:
      - run: c
  semver:
    needs: static
    runs-on: x
  ci:
    needs: [static, lint, test, semver]
    runs-on: x
";

    fn touched(old: &str, new: &str) -> Option<BTreeSet<String>> {
        jobs_touched(old, new)
    }

    #[expect(clippy::unnecessary_wraps, reason = "the comparisons are against an Option")]
    fn set(names: &[&str]) -> Option<BTreeSet<String>> {
        Some(names.iter().map(|n| (*n).to_owned()).collect())
    }

    #[test]
    fn an_edit_touches_its_job_and_the_jobs_that_need_it() {
        assert_eq!(touched(JOBS_OLD, JOBS_OLD), set(&[]));
        let edit = |from: &str, to: &str| JOBS_OLD.replacen(from, to, 1);
        assert_eq!(touched(JOBS_OLD, &edit("  static:\n", "  static:\n    timeout-minutes: 5\n")), set(&["ci", "semver", "static"]));
        assert_eq!(touched(JOBS_OLD, &edit("  semver:\n", "  semver:\n    timeout-minutes: 5\n")), set(&["ci", "semver"]));
        assert_eq!(touched(JOBS_OLD, &edit("  ci:\n", "  ci:\n    timeout-minutes: 5\n")), set(&["ci"]));
        // A `needs:` rewritten as a block list, with an edit to `lint`: `semver` and `ci` follow.
        let both = edit("  lint:\n", "  lint:\n    timeout-minutes: 5\n").replacen("needs: static", "needs:\n      - static", 1);
        assert_eq!(touched(JOBS_OLD, &both), set(&["ci", "lint", "semver"]));
        // A renamed job is touched under both names, and what needed the old name follows it.
        assert_eq!(touched(JOBS_OLD, &edit("  test:\n", "  tests:\n")), set(&["ci", "test", "tests"]));
        // An added job touches itself; a removed one touches itself and what needed it.
        assert_eq!(touched(JOBS_OLD, &format!("{JOBS_OLD}  extra:\n    runs-on: x\n")), set(&["extra"]));
        let removed = JOBS_OLD.replacen("  lint:\n    runs-on: x\n    steps:\n      - run: b\n", "", 1);
        assert_eq!(touched(JOBS_OLD, &removed), set(&["ci", "lint"]));
    }

    #[test]
    fn an_edit_outside_the_jobs_touches_every_job() {
        assert_eq!(touched(JOBS_OLD, &JOBS_OLD.replacen("  A: 1", "  A: 2", 1)), None);
        assert_eq!(touched(JOBS_OLD, &JOBS_OLD.replacen("pull_request:", "push:", 1)), None);
        assert_eq!(touched(JOBS_OLD, &JOBS_OLD.replacen("on:\n", "name: w\non:\n", 1)), None);
    }

    #[test]
    fn a_comment_or_quoting_only_edit_touches_nothing() {
        // Comments are not part of the parsed workflow, and neither is how a key is quoted.
        let commented = JOBS_OLD.replacen("  static:\n", "  # builds nothing\n  \"static\": # the static job\n", 1);
        assert_eq!(touched(JOBS_OLD, &commented), set(&[]));
        // The order jobs are written in is not either.
        let lint = "  lint:\n    runs-on: x\n    steps:\n      - run: b\n";
        let test = "  test:\n    runs-on: x\n    steps:\n      - run: c\n";
        let swapped = JOBS_OLD.replacen(lint, "@@TEST@@", 1).replacen(test, lint, 1).replacen("@@TEST@@", test, 1);
        assert_eq!(touched(JOBS_OLD, &swapped), set(&[]));
        // An anchor resolved to the value it names is the same edit as writing the value.
        let anchored = JOBS_OLD.replacen("  static:\n", "  static:\n    timeout-minutes: &t 5\n", 1);
        let plain = JOBS_OLD.replacen("  static:\n", "  static:\n    timeout-minutes: 5\n", 1);
        assert_eq!(touched(JOBS_OLD, &anchored), set(&["ci", "semver", "static"]));
        assert_eq!(touched(&plain, &anchored), set(&[]));
    }

    #[test]
    fn a_workflow_that_cannot_be_read_touches_every_job() {
        for new in [
            "",
            "on: [pull_request\njobs:\n  ci:\n    runs-on: x\n",
            "on: [pull_request]\n---\non: [push]\n",
            "just words\n",
            &JOBS_OLD.replacen("jobs:\n", "jobs: nope\n", 1),
            &JOBS_OLD.replacen("  ci:\n    needs: [static, lint, test, semver]\n    runs-on: x\n", "  ci: nope\n", 1),
            &JOBS_OLD.replacen("- run: a", "- run: *nope", 1),
        ] {
            assert_eq!(touched(JOBS_OLD, new), None, "{new:?}");
            assert_eq!(touched(new, JOBS_OLD), None, "{new:?}");
        }
    }

    #[test]
    fn what_cannot_be_read_is_refused() {
        for text in [
            // Not YAML at all, in two ways.
            "on: [pull_request\njobs:\n  ci:\n    runs-on: x\n",
            "on:\n\tpull_request:\njobs:\n  ci:\n    runs-on: x\n",
            // Nothing, and two documents.
            "",
            "on: [pull_request]\n---\non: [merge_group]\n",
            // A document that is not a workflow's mapping.
            "just words\n",
            "on: [pull_request, merge_group]\njobs: nope\n",
            // A job that is not a mapping.
            "on: [pull_request, merge_group]\njobs:\n  ci: nope\n",
            // A `needs:` entry that is not a name.
            "on: [pull_request, merge_group]\njobs:\n  ci:\n    if: always()\n    needs: [{x: y}]\n    runs-on: x\n",
            // An empty `needs:`.
            "on: [pull_request, merge_group]\njobs:\n  ci:\n    if: always()\n    needs:\n    runs-on: x\n",
            // An alias to nothing, in a judged field.
            "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n  ci:\n    if: *nope\n    needs: [test]\n    runs-on: x\n",
            // The same key twice.
            "on:\n  pull_request:\n  pull_request:\njobs:\n  ci:\n    runs-on: x\n",
        ] {
            assert!(problems("w.yml", text, &["ci".to_owned()], &[], true).is_err(), "read as fine: {text:?}");
        }
    }

    #[test]
    fn a_jobs_env_and_what_blocks_it_are_read_from_the_job() {
        let text = "on: push\nenv:\n  TOP: 1\njobs:\n  test:\n    runs-on: x\n    env:\n      PBT_SEED: \"42\"\n      RELEASE: ${{ steps.x.outputs.y }}\n      COUNT: 3\n    steps:\n      - run: cargo nextest run\n        env:\n          STEP_ONLY: x\n  svc:\n    runs-on: x\n    services:\n      pg:\n        image: pg\n  feat:\n    runs-on: x\n    steps:\n      - run: cargo test --all-features\n";
        let job_found = job_info("w.yml", text, "test").unwrap().expect("the job");
        assert_eq!(job_found.blocked, None);
        assert_eq!(
            job_found.env,
            [("PBT_SEED".into(), "42".into()), ("RELEASE".into(), "${{ steps.x.outputs.y }}".into()), ("COUNT".into(), "3".into())],
            "job-level only, as written"
        );
        assert_eq!(
            job_info("w.yml", text, "svc").unwrap().expect("the job").blocked.as_deref(),
            Some("it needs services, a container or a matrix")
        );
        assert_eq!(job_info("w.yml", text, "feat").unwrap().expect("the job").blocked.as_deref(), Some("it builds with features"));
        assert!(job_info("w.yml", text, "ghost").unwrap().is_none());
        assert!(job_info("w.yml", "on: [pull_request\n", "test").is_err());
    }

    /// #128: what a step runs with is its own lines, its job's and the workflow's, and no other step's or job's.
    #[test]
    fn how_a_step_runs_changes_with_its_command_or_environment_only() {
        let text = "on: push\nenv:\n  TOP: 1\njobs:\n  test:\n    runs-on: x\n    env:\n      SEED: 1\n    steps:\n      - uses: setup@v1\n      - run: scripts/a.sh\n        env:\n          MODE: lax\n  other:\n    runs-on: y\n";
        let how = |text: &str, step: Option<&str>| how_it_runs("w.yml", text, "test", step).expect("readable").expect("the job");
        let step = Some("Run scripts/a.sh");
        let before = how(text, step);
        for (from, to) in [
            ("MODE: lax", "MODE: strict"),
            ("SEED: 1", "SEED: 2"),
            ("TOP: 1", "TOP: 2"),
            ("a.sh", "a.sh --all"),
            ("runs-on: x", "runs-on: z"),
            ("    steps:", "    defaults: {run: {shell: sh}}\n    steps:"),
            ("      - run: scripts/a.sh\n", "      - run: scripts/a.sh\n        if: always()\n"),
        ] {
            assert_eq!(text.matches(from).count(), 1, "{from}");
            assert_ne!(how(&text.replace(from, to), step), before, "{to}");
        }
        for (from, to) in [("setup@v1", "setup@v2"), ("runs-on: y", "runs-on: z"), ("on: push", "# why\non: [push]")] {
            assert_eq!(how(&text.replace(from, to), step), before, "{to}");
        }
        // Which step it was isn't known, so any of them counts.
        assert_ne!(how(&text.replace("setup@v1", "setup@v2"), None), how(text, None));
        assert_eq!(how_it_runs("w.yml", text, "ghost", step).expect("readable"), None);
        for bad in ["", "on: [push\n", "jobs:\n  test:\n    steps: 1\n", "jobs:\n  test:\n    env: *nope\n"] {
            assert!(how_it_runs("w.yml", bad, "test", step).is_err(), "{bad:?}");
        }
    }

    fn judged(text: &str, required: &[&str], merge_queue: bool) -> Judged {
        let required: Vec<String> = required.iter().map(|s| (*s).to_owned()).collect();
        problems("w.yml", text, &required, &[], merge_queue).expect("a workflow that can be read")
    }

    /// rust-build's `dispatch.test.sh`: a run of some jobs must not post the check that a pull request needs.
    #[test]
    fn a_dispatched_run_must_not_post_a_required_check() {
        let of = |on: &str, jobs: &str, required: &str| {
            let text = format!("on: {on}\njobs:\n{jobs}");
            dispatched("w.yml", &text, &[required.to_owned()]).expect("a workflow that can be read")
        };
        let ci = "  ci:\n    runs-on: x\n";
        for on in [
            "workflow_dispatch",
            "[pull_request, repository_dispatch]",
            "{pull_request: , workflow_dispatch: {inputs: {job: {type: string}}}}",
            "{repository_dispatch: {types: [ci]}}",
        ] {
            let found = of(on, ci, "ci");
            assert!(found.unsure.is_empty() && found.problems.len() == 1, "{on}: {found:?}");
            has(&found.problems, "its job ci posts the required check ci");
        }
        let clean = |found: Dispatched| found.problems.is_empty() && found.unsure.is_empty();
        // No dispatch starts these: a called workflow is judged by the names of its caller.
        assert!(clean(of("[pull_request, merge_group, push, workflow_call, schedule]", ci, "ci")));
        assert!(clean(of("workflow_dispatch", ci, "other")));
        // GitHub posts the check of a skipped job too, so an `if:` doesn't help.
        let skipped = "  ci:\n    if: github.event_name != 'workflow_dispatch'\n    runs-on: x\n";
        assert_eq!(of("workflow_dispatch", skipped, "ci").problems.len(), 1);
        // By its name, not its id, and by those of a matrix.
        let named = "  a:\n    name: ci\n    runs-on: x\n  ci:\n    name: b\n    runs-on: x\n";
        let found = of("workflow_dispatch", named, "ci");
        assert!(found.problems.len() == 1 && found.problems[0].contains("its job a posts"), "{found:?}");
        let matrix = "  t:\n    strategy: {matrix: {os: [a, b]}}\n    runs-on: x\n";
        assert_eq!(of("workflow_dispatch", matrix, "t (b)").problems.len(), 1);
        assert!(clean(of("workflow_dispatch", matrix, "t (c)")));
        // The caller's checks are `dispatch / <job>`, so `ci` is safe, and one of those can't be told.
        let calls = "  dispatch:\n    uses: ./.github/workflows/ci.yml\n";
        assert!(clean(of("workflow_dispatch", calls, "ci")));
        // What only GitHub knows is never a pass.
        let open = "  t:\n    name: ${{ inputs.name }}\n    runs-on: x\n";
        for (jobs, required) in [(calls, "dispatch / ci"), (open, "ci"), ("  CI:\n    runs-on: x\n", "ci")] {
            let found = of("workflow_dispatch", jobs, required);
            assert!(found.problems.is_empty() && found.unsure.len() == 1, "{required}: {found:?}");
        }
        assert!(dispatched("w.yml", "on: {workflow_dispatch: *gone}\njobs: {}", &[]).is_err());
    }

    /// #95: only a merge queue needs `merge_group`, and the workflow can't say whether there is one.
    #[test]
    fn a_missing_merge_group_is_a_problem_only_with_a_merge_queue() {
        for on in ["on: pull_request\n", "on: [pull_request, push]\n", "on:\n  pull_request:\n"] {
            let text = format!("{on}jobs:\n  ci:\n    runs-on: x\n");
            let without = judged(&text, &["ci"], false);
            assert!(without.problems.is_empty() && without.no_merge_group, "{on}: {:?}", without.problems);
            let with = judged(&text, &["ci"], true);
            assert!(!with.no_merge_group && with.problems.len() == 1, "{on}: {:?}", with.problems);
            has(&with.problems, "doesn't run on merge_group: in a merge queue the check never comes");
            // A workflow without a required check has nothing left out.
            assert!(!judged(&text, &["other"], false).no_merge_group, "{on}");
        }
        let both = judged("on: [pull_request, merge_group]\njobs:\n  ci:\n    runs-on: x\n", &["ci"], false);
        assert!(both.problems.is_empty() && !both.no_merge_group);
        // Without the option, all else is still judged: `pull_request`, and a merge_group that is written.
        for (text, says) in [
            ("on: push\njobs:\n  ci:\n    runs-on: x\n", "doesn't run on pull_request: the check never comes"),
            ("jobs:\n  ci:\n    runs-on: x\n", "doesn't run on pull_request"),
            ("on:\n  pull_request:\n    paths: [a]\njobs:\n  ci:\n    runs-on: x\n", "filters pull_request by paths"),
            ("on:\n  pull_request:\n  merge_group:\n    paths: [a]\njobs:\n  ci:\n    runs-on: x\n", "filters merge_group by paths"),
        ] {
            has(&judged(text, &["ci"], false).problems, says);
        }
        let other = "on:\n  pull_request:\n  merge_group: 1\njobs:\n  ci:\n    runs-on: x\n";
        assert!(problems("w.yml", other, &["ci".to_owned()], &[], false).is_err());
    }

    fn lenient(matrix: &str, value: &str) -> String {
        format!(
            "on: [pull_request, merge_group]\njobs:\n  test:\n    continue-on-error: {value}\n    strategy:\n      matrix:\n{matrix}    runs-on: x\n"
        )
    }

    /// #104: each job of a matrix is judged by its own `continue-on-error`.
    #[test]
    fn continue_on_error_from_a_matrix_is_judged_job_by_job() {
        // GitHub's own example: the stable versions may not fail, the experimental one may.
        let own = "        node: [18, 20]\n        experimental: [false]\n        include:\n          - node: 22\n            experimental: true\n";
        // The value comes with an include entry that adds to a combination; the other has none.
        let added = "        node: [18, 20, 22]\n        include:\n          - {node: 20, experimental: true}\n          - {node: 18, experimental: false}\n";
        // A later include entry wins over an earlier one.
        let later =
            "        node: [18, 20]\n        include:\n          - experimental: true\n          - {node: 18, experimental: false}\n";
        for (matrix, required, says) in [
            (own, "test (18, false)", ""),
            (own, "test (20, false)", ""),
            (own, "test (22, true)", "yes"),
            (added, "test (18)", ""),
            (added, "test (20)", "yes"),
            (added, "test (22)", "and its matrix gives it no experimental"),
            (later, "test (18)", ""),
            (later, "test (20)", "yes"),
            ("        experimental: ['false']\n", "test (false)", "which is the text \"false\" for it"),
            ("        experimental: ['true']\n", "test (true)", "which is the text \"true\" for it"),
            ("        experimental: [0]\n", "test (0)", "which is the number 0 for it"),
            ("        other: [a]\n", "test (a)", "and its matrix gives it no experimental"),
            ("        EXPERIMENTAL: [False]\n", "test (false)", ""),
        ] {
            for value in ["${{ matrix.experimental }}", "'${{matrix.Experimental}}'"] {
                let j = judged(&lenient(matrix, value), &[required], true);
                assert!(j.posted.contains(required), "{required}: {matrix}");
                match says {
                    "" => assert!(j.problems.is_empty() && j.unsure.is_empty(), "{required}: {:?} {:?}", j.problems, j.unsure),
                    "yes" => {
                        assert!(j.unsure.is_empty() && j.problems.len() == 1, "{required}: {:?} {:?}", j.problems, j.unsure);
                        has(&j.problems, "its failure wouldn't fail the run");
                    }
                    why => {
                        assert!(j.problems.is_empty() && j.unsure.len() == 1, "{required}: {:?} {:?}", j.problems, j.unsure);
                        assert!(
                            j.unsure[0].starts_with("w.yml: can't tell whether") && j.unsure[0].to_lowercase().contains(why),
                            "{:?}",
                            j.unsure
                        );
                    }
                }
            }
        }
    }

    /// Jobs that post one name are judged together: one that may fail is enough, in either order.
    #[test]
    fn continue_on_error_of_jobs_with_one_name_is_the_worst_of_them() {
        for (values, problem, unsure) in [
            ("[false, true]", 1, 0),
            ("[true, false]", 1, 0),
            ("[false, 'x']", 0, 1),
            ("['x', false]", 0, 1),
            ("['x', true]", 1, 0),
            ("[true, 'x']", 1, 0),
        ] {
            let text = lenient(&format!("        os: [a]\n        ok: {values}\n"), "${{ matrix.ok }}\n    name: ${{ matrix.os }}");
            let j = judged(&text, &["a"], true);
            assert_eq!((j.problems.len(), j.unsure.len()), (problem, unsure), "{values}: {:?} {:?}", j.problems, j.unsure);
        }
    }

    /// What isn't one value of a matrix that is written can't be told, and an expression without the matrix may be true.
    #[test]
    fn continue_on_error_that_the_matrix_does_not_settle_is_never_a_pass() {
        let matrix = "        x: [false]\n";
        for value in [
            "${{ !matrix.x }}",
            "${{ matrix.x || false }}",
            "${{ matrix['x'] }}",
            "${{ MATRIX.x }}",
            "${{ matrix.x }}${{ matrix.x }}",
            " ${{ matrix.x }}",
            "${{ matrix.x }}\\n",
        ] {
            let j = judged(&lenient(matrix, &format!("\"{value}\"")), &["test (false)"], true);
            assert_eq!((j.problems.len(), j.unsure.len()), (0, 1), "{value}: {:?} {:?}", j.problems, j.unsure);
        }
        for value in ["true", "${{ github.event_name == 'push' }}", "matrix.x", ""] {
            let j = judged(&lenient(matrix, value), &["test (false)"], true);
            assert_eq!((j.problems.len(), j.unsure.len()), (1, 0), "{value}: {:?} {:?}", j.problems, j.unsure);
        }
        // No matrix at all, and one only GitHub expands, beside a job that does post the name.
        let none = "on: [pull_request, merge_group]\njobs:\n  ci:\n    continue-on-error: ${{ matrix.x }}\n    runs-on: x\n";
        assert_eq!(judged(none, &["ci"], true).unsure.len(), 1);
        let hidden = "on: [pull_request, merge_group]\njobs:\n  a:\n    name: ci\n    continue-on-error: ${{ matrix.x }}\n    strategy:\n      matrix: ${{ fromJSON('{}') }}\n    runs-on: x\n  ci:\n    if: always()\n    needs: a\n    runs-on: x\n";
        let j = judged(hidden, &["ci"], true);
        // Once as a job that may post it, once as a job that `ci` needs.
        assert!(j.posted.contains("ci") && j.unsure.len() == 1 && j.doubts.len() == 1, "{:?} {:?}", j.unsure, j.doubts);
        // The check of the job when GitHub skips it, before the matrix: judged by all of its jobs.
        let skipped = lenient("        x: [false, true]\n", "${{ matrix.x }}\n    if: github.actor == 'a'");
        has(&judged(&skipped, &["test"], true).problems, "wouldn't fail the run");
    }

    fn needing(job: &str) -> String {
        format!(
            "on: [pull_request, merge_group]\njobs:\n  test:\n    runs-on: x\n{job}  ci:\n    if: always()\n    needs: [test]\n    runs-on: x\n"
        )
    }

    /// #106: the result of a needed job with `continue-on-error` is `success` when it failed.
    #[test]
    fn continue_on_error_of_a_needed_job_is_judged() {
        let matrix = |values: &str, name: &str| {
            format!("    continue-on-error: ${{{{ matrix.x }}}}\n{name}    strategy:\n      matrix:\n        x: {values}\n")
        };
        // GitHub alone knows the name, which doesn't matter for a needed job.
        let hidden = "    name: t ${{ github.actor }} ${{ matrix.x }}\n";
        for (job, problem, unsure) in [
            ("    continue-on-error: true\n".to_owned(), 1, 0),
            ("    continue-on-error: ${{ github.event_name == 'push' }}\n".to_owned(), 1, 0),
            ("    continue-on-error: false\n".to_owned(), 0, 0),
            ("    continue-on-error: 'false'\n".to_owned(), 0, 0),
            ("    steps:\n      - run: a\n        continue-on-error: true\n".to_owned(), 0, 0),
            (matrix("[false]", ""), 0, 0),
            (matrix("[false, true]", ""), 1, 0),
            (matrix("[true, false]", hidden), 1, 0),
            (matrix("[false]", hidden), 0, 0),
            (matrix("['x', false]", ""), 0, 1),
            (matrix("${{ fromJSON('[]') }}", ""), 0, 1),
        ] {
            let text = needing(&job);
            let j = judged(&text, &["ci"], true);
            assert_eq!((j.problems.len(), j.unsure.len()), (problem, unsure), "{job}: {:?} {:?}", j.problems, j.unsure);
            assert!(j.lenient_steps.is_empty(), "{job}: {:?}", j.lenient_steps);
            for line in j.problems.iter().chain(&j.unsure) {
                assert!(line.contains("job ci") && line.contains("needs") && line.contains("--outside w.yml:test"), "{line}");
            }
            // The way to say that it is meant.
            let said = problems("w.yml", &text, &["ci".to_owned()], &["test".to_owned()], true).expect("read");
            assert!(said.problems.is_empty() && said.unsure.is_empty(), "{job}: {:?} {:?}", said.problems, said.unsure);
        }
        // Only for a job that is needed by one with a required check.
        assert_eq!(judged(&needing("    continue-on-error: true\n"), &["other"], true).problems, Vec::<String>::new());
        // `--outside` says nothing of the required job's own.
        let own = "on: [pull_request, merge_group]\njobs:\n  ci:\n    continue-on-error: true\n    runs-on: x\n";
        has(&check_outside(own, &["ci"]), "wouldn't fail the run");
    }

    /// #106: a step that may fail is named, but is no problem.
    #[test]
    fn a_lenient_step_of_a_required_job_is_named() {
        let text = "on: [pull_request, merge_group]\njobs:\n  ci:\n    runs-on: x\n    strategy:\n      matrix:\n        v: [1, 2]\n    steps:\n      - run: a\n      - {name: report, id: r, run: b, continue-on-error: true}\n      - {id: c, run: c, continue-on-error: \"${{ github.actor == 'a' }}\"}\n      - {run: d, continue-on-error: false}\n      - {run: e, continue-on-error: 'true'}\n";
        let j = judged(text, &["ci (1)", "ci (2)"], true);
        assert!(j.problems.is_empty() && j.unsure.is_empty(), "{:?} {:?}", j.problems, j.unsure);
        // Once for each step, not for each check of the matrix.
        assert_eq!(j.lenient_steps.len(), 3, "{:?}", j.lenient_steps);
        for (line, part) in j.lenient_steps.iter().zip([
            "step 2 of job ci (report) has continue-on-error: true, so its failure doesn't fail the job",
            "step 3 of job ci (c) has continue-on-error: ${{ github.actor == 'a' }}, so its failure may not fail the job",
            "step 5 of job ci has continue-on-error: true,",
        ]) {
            assert!(line.starts_with("not checked: w.yml: ") && line.contains(part), "{line}");
        }
        assert_eq!(judged(text, &["other"], true).lenient_steps, Vec::<String>::new());
        for steps in ["x", "[x]", "[{run: a, continue-on-error: [true]}]"] {
            let text = format!("on: [pull_request]\njobs:\n  ci:\n    runs-on: x\n    steps: {steps}\n");
            assert!(problems("w.yml", &text, &["ci".to_owned()], &[], false).is_err(), "{steps}");
        }
    }
}
