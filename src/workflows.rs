//! Whether a required check always reports: on a pull request and, when asked, on a merge queue
//! entry, whatever the jobs it needs did, and with every other job of the workflow feeding it. Pure:
//! it takes the text of a workflow and answers with one line per problem, or refuses text it cannot
//! judge.
//!
//! The parser is saphyr's, with its defaults kept: aliases are resolved by cloning the anchored
//! node (past a budget of nodes, so a crafted workflow cannot expand without bound), and a mapping
//! with the same key twice is an error. What it leaves as a `BadValue` -- an alias to nothing, a
//! scalar that didn't parse under its tag -- is refused here wherever a judged field holds one.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::bail;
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
/// repository has a queue. Without it, the answer says that this was left out.
pub(crate) fn problems(file: &str, text: &str, required: &[String], outside: &[String], merge_queue: bool) -> anyhow::Result<Judged> {
    let docs = Yaml::load_from_str(text).map_err(|e| anyhow::anyhow!("{file}: can't be read as YAML: {e}"))?;
    if docs.len() != 1 {
        bail!("{file}: can't be read as one workflow: it has {} YAML documents", docs.len());
    }
    let doc = &docs[0];
    if doc.is_badvalue() {
        bail!("{file}: can't be read as YAML: it is empty, or an alias to nothing");
    }
    let top = entries_of(file, doc, "the workflow")?;

    let (mut jobs, mut unknown): (Vec<Job<'_>>, Vec<String>) = (Vec::new(), Vec::new());
    if let Some(jobs_node) = field(&top, "jobs")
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
            jobs.push(Job { id, check, checks: None, tolerated: None, worst: None, fields });
        }
    }
    // A matrix's values are read again as written, and only when a job has a strategy.
    let raw = if jobs.iter().any(|job| field(&job.fields, "strategy").is_some_and(|node| !is_null(node))) {
        Some(load_as_written(text))
    } else {
        None
    };
    let written = raw.as_ref().map(|docs| docs.as_ref().map_err(Clone::clone).and_then(|docs| written_jobs(docs)));
    for job in &mut jobs {
        let matrix = matrix_of(file, job, written.as_ref());
        if let (Ok(Some(matrix)), Some(key)) = (&matrix, tolerance_key(job)) {
            job.worst = matrix.combos.iter().map(|combo| tolerated_for(key, matrix, combo)).max();
        }
        match checks_of(job, matrix) {
            Ok((checks, tolerated)) => (job.checks, job.tolerated) = (Some(checks), tolerated),
            Err(why) => {
                unknown.push(format!("{file} job {} ({why})", job.id));
                job.checks = None;
            }
        }
    }
    let job_ids: BTreeSet<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
    let outside_set: BTreeSet<&str> = outside.iter().map(String::as_str).collect();

    let mut required_names: Vec<&str> = Vec::new();
    for name in required {
        if !required_names.contains(&name.as_str()) {
            required_names.push(name);
        }
    }

    let (mut found, mut unsure): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut lenient_steps: Vec<String> = Vec::new();
    let mut posting: Option<&str> = None;
    let mut posted: BTreeSet<String> = BTreeSet::new();
    for job in &jobs {
        // A job whose checks only GitHub knows is still judged by the name it is written with, but
        // never counts as posting it.
        let checks: &[String] = job.checks.as_deref().unwrap_or(std::slice::from_ref(&job.check));
        // GitHub skips a matrix job before it expands the matrix: the one check it then posts, as
        // skipped, has the name as written.
        let skipped = (job.checks.is_some() && !checks.contains(&job.check) && can_skip(file, job)?).then_some(&job.check);
        let mut judged = false;
        for check in checks.iter().chain(skipped) {
            if !required_names.contains(&check.as_str()) {
                continue;
            }
            // The steps are the same for each check of a matrix job.
            if !std::mem::replace(&mut judged, true) {
                lenient_steps.extend(lenient_steps_of(file, job, check)?);
            }
            posting.get_or_insert(check.as_str());
            if job.checks.is_some() {
                posted.insert(check.clone());
            }
            found.extend(job_problems(file, job, check, &jobs, &job_ids, &outside_set, &mut unsure)?);
        }
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for job in outside {
        if seen.insert(job.as_str()) && !job_ids.contains(job.as_str()) {
            found.push(outside_problem(file, job));
        }
    }

    let mut no_merge_group = false;
    if let Some(check) = posting {
        let events = events_of(file, &top)?;
        no_merge_group = !merge_queue && !events.iter().any(|(name, _)| name == "merge_group");
        found.extend(trigger_problems(file, &events, check, merge_queue)?);
    }
    Ok(Judged { problems: found, posted, unknown, unsure, no_merge_group, lenient_steps })
}

/// The checks a job posts, and what a `continue-on-error:` from its matrix is for each.
type Posts = (Vec<String>, Option<BTreeMap<String, Tolerated>>);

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
    if let Some(matrix) = matrix? {
        let names = matrix_names(&job.check, &matrix)?;
        let tolerated = tolerance_key(job).map(|key| tolerated_by(key, &names, &matrix));
        let mut checks: Vec<String> = Vec::new();
        for name in names {
            if !checks.contains(&name) {
                checks.push(name);
            }
        }
        return Ok((checks, tolerated));
    }
    if job.check.contains("${{") {
        return Err("its name is an expression".to_owned());
    }
    Ok((vec![job.check.clone()], None))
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
    for (combo, name) in matrix.combos.iter().zip(names) {
        let one = tolerated_for(key, matrix, combo);
        let worst = out.entry(name.clone()).or_insert(Tolerated::No);
        if one > *worst {
            *worst = one;
        }
    }
    out
}

/// What `continue-on-error: ${{ matrix.<key> }}` is for the job `combo` of `matrix`. GitHub takes only
/// a boolean there, so any other value, a missing one or text such as `'false'` isn't told.
fn tolerated_for(key: &str, matrix: &Matrix, combo: &Combo) -> Tolerated {
    match matrix.value(combo, &key.to_ascii_lowercase()) {
        Some(Value::Bool(false)) => Tolerated::No,
        Some(Value::Bool(true)) => Tolerated::Yes,
        Some(Value::Str(text)) => Tolerated::Unsure(format!("which is the text {text:?} for it, not true or false")),
        Some(Value::Int(i)) => Tolerated::Unsure(format!("which is the number {i} for it, not true or false")),
        None => Tolerated::Unsure(format!("and its matrix gives it no {key}")),
    }
}

/// The expression `text` is, when it is one `${{ }}` and nothing else, no space around it either.
fn whole_expression(text: &str) -> Option<&str> {
    text.strip_prefix("${{")?.strip_suffix("}}").map(str::trim)
}

/// The key of `matrix.<key>`, when that is all `expression` is.
fn matrix_key(expression: &str) -> Option<&str> {
    expression.strip_prefix("matrix.").filter(|key| {
        key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

/// The most jobs GitHub makes of one matrix: more, and the run fails. It is also the most `include`
/// and `exclude` entries read here.
const MATRIX_JOBS: usize = 256;

/// The most characters GitHub keeps of a matrix job's name: it cuts a longer one.
const NAME_CHARS: usize = 100;

/// A value of a matrix as GitHub reads it.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Str(String),
    /// A whole number GitHub prints as these digits.
    Int(i64),
    Bool(bool),
}

impl Value {
    /// The value as GitHub writes it into a name.
    fn text(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Int(i) => i.to_string(),
            Value::Bool(b) => b.to_string(),
        }
    }

    /// Whether `self == other` in GitHub's expressions, which compare strings without case and
    /// convert values of different types to numbers. What this can't tell is an error.
    fn equals(&self, other: &Value) -> Result<bool, String> {
        match (self, other) {
            (Value::Str(a), Value::Str(b)) if a == b => Ok(true),
            (Value::Str(a), Value::Str(b)) if a.is_ascii() && b.is_ascii() => Ok(a.eq_ignore_ascii_case(b)),
            (Value::Str(a), Value::Str(b)) => Err(format!("it compares {a:?} with {b:?}, which GitHub compares without case")),
            (Value::Int(a), Value::Int(b)) => Ok(a == b),
            (Value::Bool(a), Value::Bool(b)) => Ok(a == b),
            (a, b) => Err(format!("it compares {} with {}, values of different types", a.text(), b.text())),
        }
    }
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
        let key = match matrix_value(k, &format!("a key of {what}"))? {
            Value::Str(key) if key.is_ascii() => key,
            other => return Err(format!("{what} has the key {}, which isn't a name in ASCII", other.text())),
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

/// A scalar as written, read as GitHub's YAML reads it: quoted, a string; plain, YAML 1.2's core
/// schema. A null, a fraction, a number GitHub wouldn't print as its digits, a tag, an expression
/// or a list or mapping is an error.
fn matrix_value(node: &Yaml<'_>, what: &str) -> Result<Value, String> {
    let Yaml::Representation(text, style, tag) = node else {
        return Err(format!("{what} is a list or a mapping"));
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
        "" | "~" | "null" | "Null" | "NULL" => return Err(format!("{what} is null")),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    match whole_number(text) {
        Whole::Is(i) => Ok(Value::Int(i)),
        Whole::No if !is_fraction(text) => Ok(Value::Str(text.clone().into_owned())),
        Whole::No | Whole::Unsure => Err(format!("{what} is the number {text}, which GitHub may print another way")),
    }
}

/// What a plain scalar is as a whole number of GitHub's YAML.
enum Whole {
    /// Not one.
    No,
    /// One GitHub prints as these digits.
    Is(i64),
    /// One GitHub prints as other than its digits (`-0`, more than 15 digits), or wraps (hex or
    /// octal past 32 bits).
    Unsure,
}

/// `text` as a whole number of GitHub's YAML: decimal with a sign, `0x` hex or `0o` octal.
fn whole_number(text: &str) -> Whole {
    let digits = |s: &str, radix: u32| !s.is_empty() && s.chars().all(|c| c.is_digit(radix));
    let small = |s: &str, radix: u32| match i64::from_str_radix(s, radix) {
        Ok(i) if i <= i64::from(i32::MAX) => Whole::Is(i),
        _ => Whole::Unsure,
    };
    if let Some(hex) = text.strip_prefix("0x").filter(|s| digits(s, 16)) {
        return small(hex, 16);
    }
    if let Some(octal) = text.strip_prefix("0o").filter(|s| digits(s, 8)) {
        return small(octal, 8);
    }
    let (negative, body) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if !digits(body, 10) {
        return Whole::No;
    }
    let body = body.trim_start_matches('0');
    if body.len() > 15 || (negative && body.is_empty()) {
        return Whole::Unsure;
    }
    match if body.is_empty() { Ok(0) } else { body.parse::<i64>() } {
        Ok(value) => Whole::Is(if negative { -value } else { value }),
        Err(_) => Whole::Unsure,
    }
}

/// Whether GitHub's YAML reads the plain `text` as a number that isn't whole: `.inf`, `.nan`, or
/// `[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?`.
fn is_fraction(text: &str) -> bool {
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") || matches!(text, ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let whole = digits(unsigned);
    let rest = &unsigned[whole..];
    let (fraction, rest) = match rest.strip_prefix('.') {
        Some(after) => {
            let n = digits(after);
            (n, &after[n..])
        }
        None => (0, rest),
    };
    if whole == 0 && fraction == 0 {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    rest.strip_prefix(['e', 'E'])
        .map(|exp| exp.strip_prefix(['-', '+']).unwrap_or(exp))
        .is_some_and(|exp| digits(exp) > 0 && digits(exp) == exp.len())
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

/// An `include` entry: the values that pick the combinations it adds to, as an index of a list
/// and a value, and every value it has, as written.
struct Include {
    filter: Filter,
    entries: Vec<(String, Value)>,
    /// Where each key of `entries` is, by the key in lower case.
    keys: BTreeMap<String, usize>,
}

/// Values that pick combinations of a matrix: the index of a list, and a value of it.
type Filter = Vec<(usize, Value)>;

impl Include {
    /// The value of `key`, in lower case: GitHub looks keys up without case.
    fn value(&self, key: &str) -> Option<&Value> {
        self.keys.get(key).map(|i| &self.entries[*i].1)
    }
}

/// The jobs a matrix makes.
struct Matrix {
    /// Each list, by key, with its values.
    vectors: Vec<(String, Vec<Value>)>,
    /// Where each list is, by its key in lower case.
    lists: BTreeMap<String, usize>,
    includes: Vec<Include>,
    combos: Vec<Combo>,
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
                    entry.entries.iter().partition(|(key, _)| self.list(&key.to_ascii_lowercase()).is_some());
                picked.into_iter().chain(added).map(|(_, value)| value).collect()
            }
        }
    }

    /// The index of the list `key`, in lower case: GitHub looks keys up without case.
    fn list(&self, key: &str) -> Option<usize> {
        self.lists.get(key).copied()
    }

    /// The value of `key`, in lower case, in `combo`.
    fn value(&self, combo: &Combo, key: &str) -> Option<&Value> {
        match combo {
            Combo::Of { values, added } => match self.list(key) {
                Some(list) => Some(&self.vectors[list].1[values[list]]),
                None => added.iter().rev().find_map(|entry| self.includes[*entry].value(key)),
            },
            Combo::Own(entry) => self.includes[*entry].value(key),
        }
    }
}

/// Whether the combination `values` of `vectors` has each value of `filter`.
fn picks(vectors: &[(String, Vec<Value>)], filter: &Filter, values: &[usize]) -> Result<bool, String> {
    for (list, want) in filter {
        if !vectors[*list].1[values[*list]].equals(want)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The jobs a matrix makes, as GitHub's runner builds them: every combination of its lists' values,
/// less those an `exclude` entry matches, each with the values of the `include` entries that match
/// it; then each `include` entry that matched none, as a job of its own.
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
                    values.push(matrix_value(item, &format!("a value of {key}"))?);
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
    let compared: usize = excludes.iter().map(Vec::len).chain(includes.iter().map(|entry| entry.filter.len())).sum();
    if product.saturating_mul(vectors.len().saturating_add(compared).saturating_add(includes.len())) > MATRIX_STEPS {
        return Err(format!("it takes more than {MATRIX_STEPS} steps to expand"));
    }

    let mut combos: Vec<Combo> = Vec::new();
    let mut used = vec![false; includes.len()];
    'combos: for index in 0..product {
        let mut values = Vec::with_capacity(vectors.len());
        let mut block = product;
        for (_, list) in &vectors {
            block /= list.len();
            values.push((index / block) % list.len());
        }
        for filter in &excludes {
            if picks(&vectors, filter, &values)? {
                continue 'combos;
            }
        }
        let mut added = Vec::new();
        for (i, (entry, used)) in includes.iter().zip(used.iter_mut()).enumerate() {
            if picks(&vectors, &entry.filter, &values)? {
                *used = true;
                added.push(i);
            }
        }
        combos.push(Combo::Of { values, added });
    }
    combos.extend(used.iter().enumerate().filter(|(_, used)| !**used).map(|(i, _)| Combo::Own(i)));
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
        let mut filter = Vec::new();
        for (key, node) in matrix_entries(item, "an exclude entry")? {
            let index = list(&key).ok_or_else(|| format!("an exclude entry names {key}, which isn't one of its lists"))?;
            filter.push((index, matrix_value(node, "a value of an exclude entry")?));
        }
        if filter.is_empty() {
            return Err("an exclude entry is empty".to_owned());
        }
        excludes.push(filter);
    }
    let mut includes = Vec::new();
    for item in include {
        let mut entry = Include { filter: Vec::new(), entries: Vec::new(), keys: BTreeMap::new() };
        for (key, node) in matrix_entries(item, "an include entry")? {
            let value = matrix_value(node, "a value of an include entry")?;
            if let Some(index) = list(&key) {
                entry.filter.push((index, value.clone()));
            }
            entry.keys.insert(key.to_ascii_lowercase(), entry.entries.len());
            entry.entries.push((key, value));
        }
        if entry.entries.is_empty() {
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
    for combo in &matrix.combos {
        let name = if check.contains("${{") {
            let name = put_in(check, matrix, combo)?;
            if name.is_empty() || name.trim() != name {
                return Err(format!("its name is {name:?} for one of its jobs, which GitHub may change"));
            }
            name
        } else {
            let values: Vec<String> = matrix.named(combo).iter().map(|value| value.text()).filter(|text| !text.is_empty()).collect();
            if values.is_empty() { check.to_owned() } else { format!("{check} ({})", values.join(", ")) }
        };
        if name.encode_utf16().count() > NAME_CHARS {
            return Err(format!("the name of one of its jobs is longer than {NAME_CHARS} characters, which GitHub cuts"));
        }
        names.push(name);
    }
    Ok(names)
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
        let value = matrix
            .value(combo, &key.to_ascii_lowercase())
            .ok_or_else(|| format!("its name has matrix.{key}, which one of its jobs doesn't have"))?;
        out.push_str(&value.text());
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
/// that is already clear from the job alone, and its job-level `env:` as written.
pub(crate) struct JobInfo {
    pub(crate) blocked: Option<String>,
    pub(crate) env: Vec<(String, String)>,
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
    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(node) = field(&fields, "env").filter(|node| !is_null(node)) {
        for (key_node, value) in entries_of(file, node, &format!("job {job}'s env"))? {
            let key = key_text(file, key_node, &format!("job {job}'s env"))?;
            let value = scalar_text(file, value, &format!("job {job}'s env {key}"))?.unwrap_or_default();
            env.push((key, value));
        }
    }
    Ok(Some(JobInfo { blocked, env }))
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

/// The problems with one job that posts the required check `check`: its `if:`, its `continue-on-error:`, and
/// the jobs it does or doesn't need. What can't be told goes to `unsure`.
fn job_problems(
    file: &str,
    job: &Job<'_>,
    check: &str,
    jobs: &[Job<'_>],
    job_ids: &BTreeSet<&str>,
    outside_set: &BTreeSet<&str>,
    unsure: &mut Vec<String>,
) -> anyhow::Result<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    let needs = match field(&job.fields, "needs") {
        None => Vec::new(),
        Some(node) => name_list(file, node, &format!("job {}'s needs", job.id), false)?,
    };
    let has_needs = !needs.is_empty();
    // A matrix job that is skipped posts one check, by its name as written, and none by this one.
    let skipped = if job.checks.is_some() && check != job.check {
        format!("and a skipped matrix job posts no {check}, only {}: the check never comes", job.check)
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
    for other in jobs {
        if other.id != job.id && !needs.contains(&other.id) && !outside_set.contains(other.id.as_str()) {
            found.push(format!(
                    "{file}: job {} posts the required check {} but doesn't need {}: its failure wouldn't turn the check red. Add it to needs:, or to --outside {file}:{} with a reason",
                    job.id, check, other.id, other.id
                ));
        }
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

/// The steps of `job`, which posts the required check `check`, that may fail without failing the job: each whose
/// `continue-on-error:` isn't `false`. Whether that is meant, the workflow doesn't say.
fn lenient_steps_of(file: &str, job: &Job<'_>, check: &str) -> anyhow::Result<Vec<String>> {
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
            "not checked: {file}: {what}{called} has continue-on-error: {shown}, so its failure {may} fail the job, which posts the required check {check}. Fine for a step that is only advice, or whose outcome a later step reads"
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
        let job = Job { id: "test".to_owned(), check, checks: None, tolerated: None, worst: None, fields };
        checks_of(&job, matrix_of("w.yml", &job, Some(&written))).map(|(checks, _)| checks)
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
            ("[3.10]", "the number 3.10"),
            ("[-0]", "the number -0"),
            ("[1e3]", "the number 1e3"),
            ("[.inf]", "the number .inf"),
            ("[1234567890123456]", "the number 1234567890123456"),
            ("[0x80000000]", "the number 0x80000000"),
            ("[~]", "is null"),
            ("[null]", "is null"),
            ("[!!str x]", "has a tag"),
            ("[{version: 14}]", "a list or a mapping"),
            ("[[a]]", "a list or a mapping"),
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
            // Values of different types, or text outside ASCII, compared.
            ("    strategy:\n      matrix:\n        os: [1]\n        exclude:\n          - os: '1'\n", "values of different types"),
            ("    strategy:\n      matrix:\n        os: [é]\n        include:\n          - os: É\n", "without case"),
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
        // A name GitHub cuts, put together or by default; 100 characters is kept.
        let long = format!("    name: a${{{{ matrix.os }}}}\n    strategy:\n      matrix:\n        os: ['{}']\n", "x".repeat(100));
        assert!(checks(&long).is_err_and(|e| e.contains("longer than 100")));
        assert!(matrix(&format!("        os: ['{}']\n", "x".repeat(94))).is_err_and(|e| e.contains("longer than 100")));
        assert_eq!(matrix(&format!("        os: ['{}']\n", "x".repeat(93))).map(|n| n[0].len()), Ok(100));
        let long = format!("    name: ${{{{ matrix.os }}}}\n    strategy:\n      matrix:\n        os: ['{}']\n", "x".repeat(100));
        assert_eq!(checks(&long).map(|n| n[0].len()), Ok(100));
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

    fn judged(text: &str, required: &[&str], merge_queue: bool) -> Judged {
        let required: Vec<String> = required.iter().map(|s| (*s).to_owned()).collect();
        problems("w.yml", text, &required, &[], merge_queue).expect("a workflow that can be read")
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
        assert!(j.posted.contains("ci") && j.unsure.len() == 2, "{:?}", j.unsure);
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
