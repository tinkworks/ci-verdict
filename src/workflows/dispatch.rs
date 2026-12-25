//! Which `repository_dispatch` events the workflows take, and which jobs each can be asked for, read from the workflows
//! instead of a table kept by hand. The payload has two fields: `jobs`, comma-separated job names or `all`, and `ref`.
//! A job is picked by its `if:`, or a step's, in one of two shapes:
//!
//! - `contains(format(',{0},', github.event.client_payload.jobs), ',lint,')`: the name `lint`;
//! - the same with `format(',{0},', matrix.id)` at the end: the matrix's value for each of its jobs.
//!
//! A name that no workflow knows would start a run that skips every job, so it is refused. Where a workflow uses `jobs`
//! in another way, its names can't be told, and the answer says so.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, bail, ensure};
use saphyr::{Scalar, Yaml};

use super::{Event, Job, Matrix, entries_of, events_of, field, jobs_of, load_as_written, matrix_key, matrix_of};
use super::{name_list, one_workflow, plain, put_in, scalar_text, written_jobs};

const PAYLOAD: &str = "client_payload";
const LOCAL: &str = "./.github/workflows/";

/// The jobs an event can be asked for.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Takes {
    /// The names, in the order of the workflow. Empty when it runs whole.
    names: Vec<String>,
    /// A condition that picks a job without looking for `all`.
    not_all: bool,
    /// Why there may be other names.
    open: Option<String>,
}

impl Takes {
    /// Whether nothing in the workflow looks at the jobs asked for.
    fn whole(&self) -> bool {
        self.names.is_empty() && self.open.is_none()
    }
}

/// The events the workflows take.
#[derive(Debug, Default)]
pub(crate) struct Table {
    events: BTreeMap<String, Takes>,
    /// Those that a payload of `jobs` and `ref` is not enough for, and why.
    others: BTreeMap<String, String>,
}

impl Table {
    /// The table of the workflows `files`, each a file name and its text.
    pub(crate) fn read(files: &BTreeMap<&str, &str>) -> anyhow::Result<Self> {
        let mut table = Self::default();
        for (file, text) in files {
            let docs = one_workflow(file, text)?;
            let top = entries_of(file, &docs[0], "the workflow")?;
            let events = events_of(file, &top)?;
            let types = match events.iter().find(|(name, _)| name == "repository_dispatch") {
                // Without types it takes every event, and has no name of its own.
                None | Some((_, Event::Bare)) => continue,
                Some((_, Event::Other)) => bail!("{file}: the repository_dispatch trigger isn't a mapping, so it can't be read"),
                Some((_, Event::Fields(fields))) => match field(fields, "types") {
                    None => continue,
                    Some(types) => name_list(file, types, "its repository_dispatch types", false)?,
                },
            };
            let mut reader = Reader { files, seen: BTreeSet::new(), fields: BTreeSet::new(), takes: Takes::default() };
            reader.workflow(file, &BTreeSet::new())?;
            let extra: Vec<&str> = reader.fields.iter().map(String::as_str).filter(|name| !matches!(*name, "jobs" | "ref")).collect();
            let why = if !extra.is_empty() {
                Some(format!("{file} reads more of its payload than jobs and ref: {}", extra.join(", ")))
            } else if !reader.fields.contains("ref") {
                Some(format!("{file} doesn't read {PAYLOAD}.ref, so it would run at another commit than the one asked for"))
            } else {
                None
            };
            for event in types {
                if let Some(why) = &why {
                    table.others.insert(event, why.clone());
                    continue;
                }
                let takes = table.events.entry(event).or_default();
                for name in &reader.takes.names {
                    add(&mut takes.names, name);
                }
                takes.not_all |= reader.takes.not_all;
                takes.open = takes.open.take().or_else(|| reader.takes.open.clone());
            }
        }
        // One event starts every workflow that takes it, so one that can't be asked this way settles it.
        table.events.retain(|event, _| !table.others.contains_key(event));
        Ok(table)
    }

    /// One line for each event: its name, and the jobs it can be asked for.
    pub(crate) fn lines(&self) -> Vec<String> {
        let line = |(event, takes): (&String, &Takes)| {
            let mut jobs = takes.names.clone();
            if !takes.not_all {
                jobs.push("all".to_owned());
            }
            let more = takes.open.as_ref().map_or_default(|why| format!(" (can't tell for sure: {why})"));
            format!("{event} {}{more}", jobs.join(","))
        };
        self.events.iter().map(line).collect()
    }

    /// Refuses jobs that `event` can't be asked for. The answer is what can't be told of them, if anything.
    pub(crate) fn check(&self, event: &str, jobs: &str) -> anyhow::Result<Option<String>> {
        if let Some(why) = self.others.get(event) {
            bail!("the event {event} can't be sent with jobs and a ref: {why}");
        }
        let Some(takes) = self.events.get(event) else {
            let known: Vec<&str> = self.events.keys().map(String::as_str).collect();
            ensure!(!known.is_empty(), "no workflow takes a repository_dispatch event with jobs and a ref");
            bail!("no workflow takes the event {event}: use {}", known.join(", "));
        };
        let asked: Vec<&str> = jobs.split(',').collect();
        ensure!(asked.iter().all(|name| is_name(name)), "jobs: names separated by commas, without spaces, or all");
        if asked == ["all"] {
            ensure!(!takes.not_all, "{event} has a job that all doesn't run: use {}", takes.names.join(","));
            return Ok(takes.open.as_ref().map(|why| format!("can't tell whether {event} runs every job for all: {why}")));
        }
        ensure!(!asked.contains(&"all"), "jobs: all goes alone");
        ensure!(!takes.whole(), "{event} runs whole: jobs must be all");
        let strange: Vec<&str> = asked.into_iter().filter(|name| !takes.names.iter().any(|known| known == name)).collect();
        match &takes.open {
            _ if strange.is_empty() => Ok(None),
            Some(why) => Ok(Some(format!("can't tell whether {event} has {}: {why}", strange.join(", ")))),
            None => bail!("{event} can't be asked for {}: use {} or all", strange.join(", "), takes.names.join(",")),
        }
    }
}

/// Whether `name` can be asked for: a job id, as GitHub takes it.
fn is_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn add(names: &mut Vec<String>, name: &str) {
    if !names.iter().any(|known| known == name) {
        names.push(name.to_owned());
    }
}

/// Reads one workflow that takes an event, and the workflows of this repository that it calls, which see the same event.
struct Reader<'a> {
    files: &'a BTreeMap<&'a str, &'a str>,
    /// Each workflow read, with the inputs that held the jobs asked for.
    seen: BTreeSet<(String, BTreeSet<String>)>,
    /// The fields of the payload that are read, in lower case, as GitHub's expressions don't look at case.
    fields: BTreeSet<String>,
    takes: Takes,
}

impl Reader<'_> {
    /// Reads the workflow `file`. `inputs` are those of its inputs that hold the jobs asked for.
    fn workflow(&mut self, file: &str, inputs: &BTreeSet<String>) -> anyhow::Result<()> {
        if !self.seen.insert((file.to_owned(), inputs.clone())) {
            return Ok(());
        }
        let text = self.files.get(file).with_context(|| format!("{file}: a job calls it, and there is no such workflow"))?;
        let docs = one_workflow(file, text)?;
        let top = entries_of(file, &docs[0], "the workflow")?;
        scalars(&docs[0], &mut |text| payload_fields(text, &mut self.fields));
        for (key, value) in &top {
            // A name or a group that shows the jobs picks none, and the jobs are read below.
            let key = scalar_text(file, key, "a key").ok().flatten().unwrap_or_default();
            if !matches!(key.as_str(), "jobs" | "on" | "true" | "name" | "run-name" | "concurrency") && mentions(value, inputs) {
                self.open(format!("{file} uses them in its {key}:"));
            }
        }
        let (jobs, _) = jobs_of(file, text, &top, &[])?;
        let raw = load_as_written(text);
        let written = raw.as_ref().map_err(Clone::clone).and_then(|docs| written_jobs(docs));
        for job in &jobs {
            let matrix = matrix_of(file, job, Some(&written)).ok().flatten();
            self.job(file, job, matrix.as_ref(), inputs)?;
        }
        Ok(())
    }

    fn job(&mut self, file: &str, job: &Job<'_>, matrix: Option<&Matrix>, inputs: &BTreeSet<String>) -> anyhow::Result<()> {
        let what = format!("{file} job {}", job.id);
        let called = match field(&job.fields, "uses") {
            None => None,
            Some(node) => scalar_text(file, node, &format!("job {}'s uses", job.id))?,
        };
        let called = called.as_deref().and_then(|uses| uses.strip_prefix(LOCAL));
        for (key, value) in &job.fields {
            let key = scalar_text(file, key, "a key")?.unwrap_or_default();
            match key.as_str() {
                "name" | "concurrency" => {}
                "if" => self.condition(&what, value, matrix, inputs),
                // They are the called workflow's inputs, which it is read with below.
                "with" if called.is_some() => {}
                "steps" => match plain(value) {
                    Yaml::Sequence(steps) => {
                        for step in steps {
                            self.step(file, &what, step, matrix, inputs)?;
                        }
                    }
                    _ => bail!("{what}: its steps aren't a list, so they can't be read"),
                },
                _ if mentions(value, inputs) => self.open(format!("{what} uses them in its {key}:")),
                _ => {}
            }
        }
        if let Some(called) = called {
            let mut passed = BTreeSet::new();
            if let Some(with) = field(&job.fields, "with") {
                for (key, value) in entries_of(file, with, &format!("job {}'s with", job.id))? {
                    if mentions(value, inputs) {
                        passed.extend(scalar_text(file, key, "an input")?.map(|key| key.to_ascii_lowercase()));
                    }
                }
            }
            self.workflow(called, &passed)?;
        }
        Ok(())
    }

    fn step(&mut self, file: &str, what: &str, step: &Yaml<'_>, matrix: Option<&Matrix>, inputs: &BTreeSet<String>) -> anyhow::Result<()> {
        for (key, value) in entries_of(file, step, "a step")? {
            match scalar_text(file, key, "a key")?.unwrap_or_default().as_str() {
                "name" => {}
                "if" => self.condition(what, value, matrix, inputs),
                key if mentions(value, inputs) => self.open(format!("{what} uses them in a step's {key}:")),
                _ => {}
            }
        }
        Ok(())
    }

    /// Adds the names that the `if:` `node` looks for, when it looks at the jobs asked for.
    fn condition(&mut self, what: &str, node: &Yaml<'_>, matrix: Option<&Matrix>, inputs: &BTreeSet<String>) {
        if !mentions(node, inputs) {
            return;
        }
        let Yaml::Value(Scalar::String(text)) = plain(node) else {
            return self.open(format!("{what} has an if: that can't be read"));
        };
        let Some((names, all)) = names_in(text, matrix, inputs) else {
            return self.open(format!("{what} picks them by an if: that isn't read here"));
        };
        for name in &names {
            add(&mut self.takes.names, name);
        }
        self.takes.not_all |= !all;
    }

    fn open(&mut self, why: String) {
        self.takes.open.get_or_insert(why);
    }
}

/// The names that the condition `text` looks for among the jobs asked for, and whether it looks for `all` too. `None` when
/// it isn't read here: one of its `contains(` has neither shape, it looks for a name only in something else or needs it there
/// too, or being asked for may be what skips the job.
fn names_in(text: &str, matrix: Option<&Matrix>, inputs: &BTreeSet<String>) -> Option<(Vec<String>, bool)> {
    // What is between quotes is every second piece.
    let pieces: Vec<&str> = text.split('\'').collect();
    let code = pieces.iter().step_by(2).copied().collect::<Vec<_>>().join("''").to_ascii_lowercase();
    let negated = |rest: &str| rest.trim_start().starts_with("contains") || rest.trim_start().starts_with('(');
    if code.split('!').skip(1).any(negated) || code.contains("false") {
        return None;
    }
    let (mut names, mut all, mut found) = (Vec::new(), false, 0);
    // What is looked for, and where in `text`: among the jobs asked for, and in something else, where it is never found.
    let (mut here, mut elsewhere) = (Vec::new(), Vec::new());
    let place = |i: usize| pieces[..i].iter().map(|piece| piece.len() + 1).sum::<usize>();
    for (i, quoted) in pieces.iter().enumerate().skip(1).step_by(2) {
        let (before, after) = (pieces[i - 1].trim_end(), pieces.get(i + 1)?.trim_start());
        if *quoted == "all" {
            if before.ends_with("!=") || after.starts_with("!=") {
                return None;
            }
            // The one in `jobs || 'all'` only stands in for jobs that aren't given.
            let compared = if before.ends_with("==") {
                let left = pieces[..i].join("'");
                Some(operand_before(left.trim_end().trim_end_matches('=')).map(str::to_owned))
            } else if after.starts_with("==") {
                let right = pieces[i + 1..].join("'");
                Some(operand_after(right.trim_start().trim_start_matches('=')).map(str::to_owned))
            } else {
                None
            };
            if let Some(operand) = compared {
                // `inputs.jobs == 'all'` is false for this event unless the input holds the jobs asked for.
                if asks(&operand?, inputs) {
                    here.push(("all", place(i)));
                    all = true;
                } else {
                    elsewhere.push(("all", place(i)));
                }
            }
            continue;
        }
        let Some(inner) = quoted.strip_prefix(',').and_then(|rest| rest.strip_suffix(',')) else {
            continue;
        };
        let from_matrix = if inner == "{0}" {
            after.strip_prefix(',')?.split_once(')').map(|(argument, _)| argument.trim()).filter(|key| matrix_key(key).is_some())
        } else {
            None
        };
        if from_matrix.is_none() && !is_name(inner) {
            continue;
        }
        found += 1;
        // As with `==`: what is searched must hold the jobs asked for.
        let left = pieces[..i].join("'");
        let start = left.to_ascii_lowercase().rfind("contains(")?;
        let looked_for = (from_matrix.unwrap_or(inner), place(i));
        if !asks(&left[start..], inputs) {
            elsewhere.push(looked_for);
            continue;
        }
        here.push(looked_for);
        if let Some(key) = from_matrix {
            let (matrix, template) = (matrix?, format!("${{{{ {key} }}}}"));
            for (combo, sure) in &matrix.combos {
                names.push(put_in(&template, matrix, combo).ok().filter(|name| *sure && is_name(name))?);
            }
        } else if inner == "all" {
            all = true;
        } else {
            names.push(inner.to_owned());
        }
    }
    // One in something else takes nothing away where the same name among the jobs asked for is enough without it.
    let enough = |(name, at): &(&str, usize)| here.iter().any(|(other, place)| other == name && alternatives(&pieces, *at, *place));
    if !elsewhere.iter().all(enough) {
        return None;
    }
    // Without a name it has to be only `jobs == 'all'`: any other text it compares may be a job.
    let only_all = all && pieces.iter().skip(1).step_by(2).all(|quoted| *quoted == "all");
    ((found > 0 || only_all) && found == code.matches("contains(").count()).then_some((names, all))
}

/// Whether an `||` joins the places `a` and `b` of the text that `pieces` is split from at its quotes, so that one of them is
/// enough: it stands between them, in the innermost parentheses that hold both.
fn alternatives(pieces: &[&str], a: usize, b: usize) -> bool {
    let (mut depth, mut outermost, mut joined, mut at) = (0_i64, 0, false, 0);
    for (i, piece) in pieces.iter().enumerate() {
        for (offset, byte) in piece.bytes().enumerate().filter(|_| i % 2 == 0) {
            if !(a.min(b)..a.max(b)).contains(&(at + offset)) {
                continue;
            }
            match byte {
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'|' if depth == outermost => joined = true,
                _ => {}
            }
            if depth < outermost {
                (outermost, joined) = (depth, false);
            }
        }
        at += piece.len() + 1;
    }
    joined
}

/// What the end of `text` is one operand of: a name with dots, or what is between parentheses. `None` for anything else, also
/// where a parenthesis between quotes hides which one that is.
fn operand_before(text: &str) -> Option<&str> {
    let text = text.trim_end();
    if !text.ends_with(')') {
        let start = text.rfind(|c: char| !in_operand(c)).map_or(0, |at| at + text[at..].chars().next().map_or(1, char::len_utf8));
        return Some(&text[start..]).filter(|name| !name.is_empty());
    }
    let mut open = 0_usize;
    for (at, c) in text.char_indices().rev() {
        match c {
            ')' => open += 1,
            '(' => open -= 1,
            _ => {}
        }
        if open == 0 {
            return Some(&text[at..]);
        }
    }
    None
}

/// The same for the start of `text`.
fn operand_after(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if !text.starts_with('(') {
        return Some(&text[..text.find(|c: char| !in_operand(c)).unwrap_or(text.len())]).filter(|name| !name.is_empty());
    }
    let mut open = 0_usize;
    for (at, c) in text.char_indices() {
        match c {
            '(' => open += 1,
            ')' => open -= 1,
            _ => {}
        }
        if open == 0 {
            return Some(&text[..=at]);
        }
    }
    None
}

fn in_operand(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// Whether anything written under `node` looks at the jobs asked for: the payload's, or one of `inputs`.
fn mentions(node: &Yaml<'_>, inputs: &BTreeSet<String>) -> bool {
    let mut found = false;
    scalars(node, &mut |text| found |= asks(text, inputs));
    found
}

/// The same for one text.
fn asks(text: &str, inputs: &BTreeSet<String>) -> bool {
    let (mut payload, mut given) = (BTreeSet::new(), BTreeSet::new());
    payload_fields(text, &mut payload);
    fields_after(text, "inputs", &mut given);
    // All of the payload has the jobs too.
    payload.contains("jobs")
        || payload.contains(ALL_OF_IT)
        || given.iter().any(|name| inputs.contains(name))
        || (!inputs.is_empty() && given.contains(ALL_OF_IT))
}

/// Stands for every field, where an object isn't followed by the name of one.
const ALL_OF_IT: &str = "all of it";

fn payload_fields(text: &str, fields: &mut BTreeSet<String>) {
    fields_after(text, PAYLOAD, fields);
}

/// The fields of `object` that the expressions in `text` read, in lower case.
fn fields_after(text: &str, object: &str, fields: &mut BTreeSet<String>) {
    let text = text.to_ascii_lowercase();
    let in_name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    for (at, _) in text.match_indices(object) {
        let rest = &text[at + object.len()..];
        if text[..at].ends_with(in_name) || rest.starts_with(in_name) {
            continue;
        }
        let name: String = rest.strip_prefix('.').unwrap_or_default().chars().take_while(|c| in_name(*c)).collect();
        fields.insert(if name.is_empty() { ALL_OF_IT.to_owned() } else { name });
    }
}

/// Calls `each` with every text under `node`, keys too.
fn scalars(node: &Yaml<'_>, each: &mut impl FnMut(&str)) {
    match plain(node) {
        Yaml::Value(Scalar::String(text)) => each(text),
        Yaml::Sequence(items) => items.iter().for_each(|item| scalars(item, each)),
        Yaml::Mapping(entries) => entries.iter().for_each(|(key, value)| {
            scalars(key, each);
            scalars(value, each);
        }),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job or step condition as rust-build's workflows write it.
    fn picks(name: &str) -> String {
        let asked = "inputs.jobs || github.event.client_payload.jobs || 'all'";
        format!("contains(format(',{{0}},', {asked}), {name}) || ({asked}) == 'all'")
    }

    const CHECKOUT: &str = "steps: [{uses: actions/checkout@v6, with: {ref: '${{ inputs.ref || github.event.client_payload.ref }}'}}]";

    fn takes(event: &str, jobs: &str) -> String {
        format!("on:\n  repository_dispatch:\n    types: [{event}]\njobs:\n{jobs}")
    }

    fn table(files: &[(&str, &str)]) -> Table {
        Table::read(&files.iter().copied().collect()).expect("a table")
    }

    fn refused(table: &Table, event: &str, jobs: &str) -> String {
        table.check(event, jobs).expect_err("refused").to_string()
    }

    #[test]
    fn the_names_are_those_the_conditions_look_for() {
        let web = takes(
            "web",
            &format!(
                "  web:\n    if: {}\n    {CHECKOUT}\n  e2e:\n    if: github.event_name != 'pull_request' && ({})\n    {CHECKOUT}\n  always:\n    {CHECKOUT}\n",
                picks("',web,'"),
                picks("',e2e,'")
            ),
        );
        let table = table(&[("web.yml", &web), ("other.yml", "on: push\njobs: {a: {steps: []}}")]);
        assert_eq!(table.lines(), ["web web,e2e,all"]);
        for jobs in ["web", "e2e,web", "all"] {
            assert_eq!(table.check("web", jobs).expect(jobs), None);
        }
        // Each would start a run that skips what was asked for.
        assert_eq!(refused(&table, "web", "wbe,web"), "web can't be asked for wbe: use web,e2e or all");
        assert_eq!(refused(&table, "web", "always"), "web can't be asked for always: use web,e2e or all");
        assert_eq!(refused(&table, "web", "all,web"), "jobs: all goes alone");
        for jobs in ["", "web,", "web, e2e", "web\n"] {
            assert_eq!(refused(&table, "web", jobs), "jobs: names separated by commas, without spaces, or all", "{jobs:?}");
        }
        assert_eq!(refused(&table, "wbe", "all"), "no workflow takes the event wbe: use web");
    }

    /// From the review of #135: on this event `inputs.jobs` is empty, so `all` would skip the job.
    #[test]
    fn all_counts_only_where_the_jobs_asked_for_are_compared_with_it() {
        let named = "contains(format(',{0},', github.event.client_payload.jobs), ',a,')";
        let of = |all: &str| {
            let ci = takes("ci", &format!("  a:\n    if: \"{named} || {all}\"\n    {CHECKOUT}\n"));
            table(&[("ci.yml", &ci)]).check("ci", "all").expect("sent")
        };
        for all in [
            "github.event.client_payload.jobs == 'all'",
            "'all' == github.event.client_payload.jobs",
            "(inputs.jobs || github.event.client_payload.jobs || 'all') == 'all'",
            "'all' == (inputs.jobs || github.event.client_payload.jobs)",
        ] {
            assert_eq!(of(all), None, "{all}");
        }
        for all in [
            "inputs.jobs == 'all'",
            "'all' == inputs.jobs",
            "(inputs.jobs || 'all') == 'all'",
            "'all' == (inputs.jobs)",
            "matrix.scope == 'all'",
            "github.event.client_payload.jobs == 'all' && inputs.jobs == 'all'",
            // The parenthesis between quotes hides where the operand starts.
            "(github.event.client_payload.ref || ')') == 'all'",
        ] {
            let doubt = of(all).unwrap_or_else(|| panic!("{all}: no doubt"));
            assert!(doubt.starts_with("can't tell whether ci runs every job for all"), "{all}: {doubt}");
        }
    }

    /// From the review of #140: the same for `contains(`, and for a job's name.
    #[test]
    fn a_name_counts_only_where_the_jobs_asked_for_are_searched() {
        let named = "contains(format(',{0},', github.event.client_payload.jobs), ',a,')";
        let of = |more: &str| table(&[("ci.yml", &takes("ci", &format!("  a:\n    if: \"{named} || {more}\"\n    {CHECKOUT}\n")))]);
        for asked in ["github.event.client_payload.jobs", "inputs.jobs || github.event.client_payload.jobs || 'all'"] {
            let read = of(&format!("Contains(format(',{{0}},', {asked}), ',all,') || contains(format(',{{0}},', {asked}), ',b,')"));
            assert_eq!(read.lines(), ["ci a,b,all"], "{asked}");
            assert_eq!(read.check("ci", "all").expect(asked), None);
        }
        for (more, jobs) in [
            ("contains(format(',{0},', inputs.jobs), ',all,')", "all"),
            ("contains(format(',{0},', inputs.jobs || 'all'), ',all,')", "all"),
            ("contains(format(',{0},', inputs.jobs), ',b,')", "b"),
        ] {
            let doubt = of(more).check("ci", jobs).expect("sent").unwrap_or_else(|| panic!("{more}: no doubt"));
            assert!(doubt.starts_with("can't tell whether ci "), "{more}: {doubt}");
        }
        // A name that comes from the matrix.
        let step = |asked: &str| {
            let of_id = "contains(format(',{0},', ASKED), format(',{0},', matrix.id))".replace("ASKED", asked);
            let also = "github.event.client_payload.jobs == 'all'";
            table(&[(
                "ci.yml",
                &takes("ci", &format!("  a:\n    strategy: {{matrix: {{id: [x, y]}}}}\n    if: \"{of_id} || {also}\"\n    {CHECKOUT}\n")),
            )])
        };
        assert_eq!(step("github.event.client_payload.jobs").check("ci", "x").expect("sent"), None);
        assert!(step("inputs.jobs").check("ci", "x").expect("sent").is_some());
    }

    /// From the review of #141: a workflow with both triggers may look in each place on its own. The one that is empty here
    /// takes nothing away, unless the job needs it too.
    #[test]
    fn a_name_that_is_also_looked_for_elsewhere_is_still_read() {
        let given = "contains(format(',{0},', inputs.jobs), ',a,')";
        let asked = "contains(format(',{0},', github.event.client_payload.jobs), ',a,')";
        let all = "github.event.client_payload.jobs == 'all'";
        let of = |condition: &str| table(&[("ci.yml", &takes("ci", &format!("  a:\n    if: \"{condition}\"\n    {CHECKOUT}\n")))]);
        for condition in [
            format!("{given} || {asked} || {all}"),
            format!("{asked} || {all} || {given}"),
            format!("{given} || inputs.jobs == 'all' || {asked} || {all}"),
            format!("github.event_name != 'push' && (({given}) || {asked} || {all})"),
            format!("(github.ref == ')' && {given}) || ({asked} || {all})"),
        ] {
            let read = of(&condition);
            assert_eq!(read.lines(), ["ci a,all"], "{condition}");
            assert_eq!(read.check("ci", "a").expect("sent"), None, "{condition}");
            assert_eq!(read.check("ci", "all").expect("sent"), None, "{condition}");
            assert!(read.check("ci", "typo").is_err(), "{condition}");
        }
        for condition in [
            format!("{asked} && {given} || {all}"),
            format!("({asked} || {all}) && ({given} || inputs.jobs == 'all')"),
            format!("{asked} && ({given} || inputs.force) || {all}"),
            // The `||` between quotes, or inside the `contains(`, joins nothing.
            format!("{asked} && github.ref != '||' && {given} || {all}"),
            format!("{asked} && contains(format(',{{0}},', inputs.jobs || 'x'), ',a,') || {all}"),
        ] {
            let doubt = of(&condition).check("ci", "a").expect("sent");
            assert!(doubt.is_some(), "{condition}: no doubt");
        }
    }

    #[test]
    fn a_called_workflow_picks_by_the_input_it_is_given() {
        let caller = takes(
            "ci",
            "  dispatch:\n    uses: ./.github/workflows/ci.yml\n    with:\n      only: ${{ inputs.jobs || github.event.client_payload.jobs || 'all' }}\n      ref: ${{ github.event.client_payload.ref }}\n",
        );
        let ci = |input: &str| {
            format!(
                "on: {{workflow_call: }}\njobs:\n  lint:\n    if: contains(format(',{{0}},', inputs.{input}), ',lint,') || inputs.{input} == 'all'\n    steps: []\n"
            )
        };
        let read = table(&[("ci-dispatch.yml", &caller), ("ci.yml", &ci("only"))]);
        assert_eq!(read.lines(), ["ci lint,all"]);
        // An input that doesn't hold the jobs asked for picks nothing of them.
        let read = table(&[("ci-dispatch.yml", &caller), ("ci.yml", &ci("other"))]);
        assert_eq!(read.lines(), ["ci all"]);
        let missing = Table::read(&BTreeMap::from([("ci-dispatch.yml", caller.as_str())])).expect_err("no ci.yml");
        assert_eq!(missing.to_string(), "ci.yml: a job calls it, and there is no such workflow");
    }

    #[test]
    fn a_step_picks_by_the_matrix_value() {
        let hosts = |matrix: &str| {
            takes(
                "hosts",
                &format!(
                    "  test:\n    strategy: {{matrix: {matrix}}}\n    steps:\n      - uses: actions/checkout@v6\n        with: {{ref: '${{{{ github.event.client_payload.ref }}}}'}}\n      - if: {}\n        run: make\n",
                    picks("format(',{0},', matrix.id)")
                ),
            )
        };
        let read = table(&[("hosts.yml", &hosts("{id: [macos, windows]}"))]);
        assert_eq!(read.lines(), ["hosts macos,windows,all"]);
        assert_eq!(refused(&read, "hosts", "linux"), "hosts can't be asked for linux: use macos,windows or all");
        // The values come from a job that hasn't run.
        let read = table(&[("hosts.yml", &hosts("{id: '${{ fromJSON(needs.route.outputs.ids) }}'}"))]);
        assert_eq!(read.lines(), ["hosts all (can't tell for sure: hosts.yml job test picks them by an if: that isn't read here)"]);
        let doubt = read.check("hosts", "linux").expect("sent").expect("a doubt");
        assert_eq!(doubt, "can't tell whether hosts has linux: hosts.yml job test picks them by an if: that isn't read here");
    }

    #[test]
    fn a_workflow_that_never_looks_at_the_jobs_runs_whole() {
        let read = table(&[("stress.yml", &takes("stress", &format!("  stress:\n    {CHECKOUT}\n")))]);
        assert_eq!(read.lines(), ["stress all"]);
        assert_eq!(read.check("stress", "all").expect("sent"), None);
        assert_eq!(refused(&read, "stress", "stress"), "stress runs whole: jobs must be all");
    }

    #[test]
    fn a_use_of_the_jobs_that_is_not_read_leaves_the_names_open() {
        let job = |extra: &str| takes("ci", &format!("  a:\n    {extra}\n    {CHECKOUT}\n"));
        for extra in [
            "if: github.event.client_payload.jobs == 'a'",
            "if: contains(github.event.client_payload.jobs, 'a')",
            "if: contains(format(',{0},', github.event.client_payload.jobs), ',a,') || contains(github.event.client_payload.jobs, vars.X)",
            "if: github.event.client_payload.jobs != 'all'",
            // Asking for `a`, or for all, is what skips it.
            "if: \"!contains(format(',{0},', github.event.client_payload.jobs), ',a,') || github.event.client_payload.jobs == 'all'\"",
            "if: \"! (contains(format(',{0},', github.event.client_payload.jobs), ',a,'))\"",
            "if: contains(format(',{0},', github.event.client_payload.jobs), ',a,') == false",
            "env: {JOBS: '${{ github.event.client_payload.jobs }}'}",
            "env: {JOBS: '${{ GitHub.Event.Client_Payload.Jobs }}'}",
        ] {
            let read = table(&[("ci.yml", &job(extra))]);
            assert!(read.check("ci", "b").expect(extra).is_some(), "{extra}");
            // The job may not look for `all` either.
            let doubt = read.check("ci", "all").expect(extra).expect(extra);
            assert!(doubt.starts_with("can't tell whether ci runs every job for all: ci.yml job a "), "{extra}: {doubt}");
            assert!(read.lines()[0].starts_with("ci all (can't tell for sure: "), "{extra}");
        }
        // One that only shows them picks none.
        let read = table(&[("ci.yml", &job("name: a ${{ github.event.client_payload.jobs }}"))]);
        assert_eq!(read.lines(), ["ci all"]);
    }

    #[test]
    fn all_is_refused_where_a_job_does_not_look_for_it() {
        let ci = |jobs: &str, more: &str| {
            takes("ci", &format!("  a:\n    if: contains(format(',{{0}},', {jobs}), ',a,'){more}\n    {CHECKOUT}\n"))
        };
        let asked = "github.event.client_payload.jobs";
        // An `all` that stands in for jobs that aren't given is not looked for.
        for jobs in [asked, "github.event.client_payload.jobs || 'all'"] {
            let read = table(&[("ci.yml", &ci(jobs, ""))]);
            assert_eq!(read.lines(), ["ci a"], "{jobs}");
            assert_eq!(refused(&read, "ci", "all"), "ci has a job that all doesn't run: use a", "{jobs}");
        }
        for more in [
            " || github.event.client_payload.jobs == 'all'",
            " || 'all' == github.event.client_payload.jobs",
            " || contains(format(',{0},', github.event.client_payload.jobs), ',all,')",
            " && !cancelled() || github.event.client_payload.jobs == 'all'",
        ] {
            let read = table(&[("ci.yml", &ci(asked, more))]);
            assert_eq!(read.lines(), ["ci a,all"], "{more}");
            assert_eq!(read.check("ci", "all").expect(more), None);
        }
    }

    #[test]
    fn a_job_that_looks_only_for_all_adds_no_name() {
        let ci = takes("ci", &format!("  a:\n    if: github.event.client_payload.jobs == 'all'\n    {CHECKOUT}\n"));
        let read = table(&[("ci.yml", &ci)]);
        assert_eq!((read.lines(), read.check("ci", "all").expect("sent")), (vec!["ci all".to_owned()], None));
    }

    #[test]
    fn an_event_that_needs_another_payload_is_not_sent() {
        let run = |payload: &str| format!("  a:\n    steps: [{{run: 'x ${{{{ {payload} }}}}'}}]\n");
        let broker = takes("broker", &run("github.event.client_payload.op }} ${{ github.event.client_payload.ref"));
        let whole = takes("whole", &run("toJSON(github.event.client_payload)"));
        let deaf = takes("deaf", "  a:\n    steps: []\n");
        let read = table(&[("broker.yml", &broker), ("deaf.yml", &deaf), ("whole.yml", &whole)]);
        assert_eq!(read.lines(), Vec::<String>::new());
        for (event, why) in [
            ("broker", "broker.yml reads more of its payload than jobs and ref: op"),
            ("whole", "whole.yml reads more of its payload than jobs and ref: all of it"),
            // It would be green for main, and say nothing of the commit.
            ("deaf", "deaf.yml doesn't read client_payload.ref, so it would run at another commit than the one asked for"),
        ] {
            assert_eq!(refused(&read, event, "all"), format!("the event {event} can't be sent with jobs and a ref: {why}"));
        }
        assert_eq!(refused(&read, "ci", "all"), "no workflow takes a repository_dispatch event with jobs and a ref");
    }

    #[test]
    fn two_workflows_of_one_event_are_one_entry() {
        let one = |name: &str| takes("ci", &format!("  {name}:\n    if: {}\n    {CHECKOUT}\n", picks(&format!("',{name},'"))));
        let read = table(&[("a.yml", &one("a")), ("b.yml", &one("b"))]);
        assert_eq!(read.lines(), ["ci a,b,all"]);
        let deaf = takes("ci", "  c:\n    steps: []\n");
        let read = table(&[("a.yml", &one("a")), ("c.yml", &deaf)]);
        assert!(refused(&read, "ci", "a").contains("c.yml doesn't read client_payload.ref"));
    }
}
