//! What to rerun to find the merge that broke main: from the failed jobs' logs and the merges
//! since the last green commit. Pure: no git, no files.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use anyhow::ensure;

use crate::compile::{self, Compile};

/// A merge on main, as `git log --first-parent` lists it.
pub(crate) struct Commit {
    pub(crate) sha: String,
    pub(crate) subject: String,
    /// Whether it added a failed test, and how it passed on its pull request.
    pub(crate) notes: Vec<String>,
}

/// The log of one failed job.
pub(crate) struct Log {
    pub(crate) job: String,
    /// Where it came from, for the error that names it.
    pub(crate) file: String,
    pub(crate) text: String,
}

/// The logs of each job name, in the order the names first come. Jobs share a name when one start of it runs them all, as
/// the halves of a matrix can.
pub(crate) fn by_job(logs: &[Log]) -> Vec<(&str, Vec<&Log>)> {
    let mut jobs: Vec<(&str, Vec<&Log>)> = Vec::new();
    for log in logs {
        match jobs.iter_mut().find(|(job, _)| *job == log.job) {
            Some((_, same)) => same.push(log),
            None => jobs.push((&log.job, vec![log])),
        }
    }
    jobs
}

#[derive(PartialEq, Eq, Hash)]
struct Failure {
    binary: String,
    name: String,
}

/// What a nextest Summary line counts.
struct Summary {
    ran: usize,
    planned: usize,
    failed: usize,
}

/// One `cargo nextest run` in a log.
#[derive(Default)]
struct Run {
    /// `None` if the log stops before it.
    summary: Option<Summary>,
    /// The failed tests nextest lists after the Summary.
    failed: Vec<Failure>,
}

impl Run {
    fn is_complete(&self) -> bool {
        self.summary.as_ref().is_some_and(|s| s.ran == s.planned && s.ran > 0)
    }
}

/// The line without carriage returns and ANSI codes (`gh run view` shows them as `^[[`), and without what GitHub puts in
/// front of it: `job<TAB>step<TAB>` from `gh run view --log`, a byte order mark, and the timestamp.
pub(crate) fn body(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    // `gh run view` shows the escape character as `^[`.
    let line = line.replace('\r', "").replace("^[[", "\x1b[");
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // A CSI sequence ends at the first byte from `@` to `~`.
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else {
            plain.push(c);
        }
    }
    let mut rest = plain.as_str();
    let mut tabs = rest.splitn(3, '\t');
    if let (Some(_), Some(_), Some(after)) = (tabs.next(), tabs.next(), tabs.next())
        && is_stamped(after.trim_start_matches('\u{feff}'))
    {
        rest = after;
    }
    let rest = rest.trim_start_matches('\u{feff}');
    match rest.split_once(' ') {
        Some((stamp, after)) if is_stamped(rest) && stamp.ends_with('Z') => after.to_owned(),
        _ => rest.to_owned(),
    }
}

/// Starts with `2026-12-13T01:02:32.6547597Z `.
fn is_stamped(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() > 20
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && s.split_once(' ').is_some_and(|(stamp, _)| stamp.len() < 40 && stamp.contains('T') && stamp.ends_with('Z'))
}

/// What a nextest status line says about one test: the test and whether it passed. nextest
/// right-aligns the status in 12 columns and indents what a test prints by 4, which tells the two
/// apart. A status that isn't known to be a pass is a failure.
fn status_line(line: &str) -> Option<(Failure, bool)> {
    let (column, rest) = line.split_once(" [")?;
    let status = column.trim_start();
    let width = column.chars().count();
    if status.is_empty() || width < 12 || (width > 12 && status != column) {
        return None;
    }
    let (time, rest) = rest.split_once("] ")?;
    if time.len() < 9 || !time.bytes().all(|b| b" .>s0123456789".contains(&b)) {
        return None;
    }
    // `(1/7)`, which `--show-progress none` leaves out.
    let test = rest.strip_prefix('(').and_then(|r| r.split_once(") ")).map_or(rest, |(_, test)| test);
    let (binary, name) = test.split_once(' ')?;
    let passed = matches!(status, "PASS" | "SLOW" | "LEAK" | "SLOW + LEAK" | "SLOW+TMPASS" | "TIMEOUT-PASS" | "SKIP")
        || status.starts_with("FLAKY ");
    Some((Failure { binary: binary.to_owned(), name: name.trim().to_owned() }, passed))
}

/// Reads `[   0.1s] 3/8 tests run: 1 passed (1 slow), 1 failed, 1 timed out, 0 skipped`. `None` if
/// there is anything else in it.
fn summary(text: &str) -> Option<Summary> {
    let (tests, counts) = text.split_once("] ")?.1.split_once(" run: ")?;
    let tests = tests.split(' ').next()?;
    let (ran, planned) = tests.split_once('/').unwrap_or((tests, tests));
    let mut failed = 0;
    let mut depth = 0;
    let outside_parentheses = |c: &char| {
        depth += i32::from(*c == '(') - i32::from(*c == ')');
        depth == 0 && *c != ')'
    };
    for part in counts.chars().filter(outside_parentheses).collect::<String>().split(',') {
        let (n, label) = part.trim().split_once(' ')?;
        let n: usize = n.parse().ok()?;
        match label {
            "failed" | "exec failed" | "timed out" => failed += n,
            "passed" | "skipped" => {}
            _ => return None,
        }
    }
    Some(Summary { ran: ran.parse().ok()?, planned: planned.parse().ok()?, failed })
}

/// The nextest runs in a log, and whether `cargo test` failed outside them (doctests, most often).
/// Each run must list as many failed tests as its Summary counts.
fn runs(text: &str) -> Result<(Vec<Run>, bool), String> {
    let mut runs: Vec<Run> = Vec::new();
    let mut cargo_test_failed = false;
    for line in text.lines().map(body) {
        if line.starts_with(" Nextest run ID ") {
            runs.push(Run::default());
        } else if let Some(rest) = line.strip_prefix("     Summary [") {
            let summary = Some(summary(rest).ok_or_else(|| format!("can't read `{}`", line.trim()))?);
            match runs.last_mut() {
                Some(run) if run.summary.is_none() => run.summary = summary,
                _ => runs.push(Run { summary, failed: Vec::new() }),
            }
        } else if let Some((test, passed)) = status_line(&line) {
            match runs.last_mut() {
                Some(run) if run.summary.is_some() && !passed && !run.failed.contains(&test) => run.failed.push(test),
                Some(_) => {}
                None => runs.push(Run::default()),
            }
        } else if line.starts_with("test result: FAILED") && runs.last().is_none_or(|run| run.summary.is_some()) {
            // Before the Summary it would be a nextest test's own output, under `--no-capture`.
            cargo_test_failed = true;
        }
    }
    for run in &runs {
        if let Some(s) = &run.summary
            && s.failed != run.failed.len()
        {
            return Err(format!("a Summary line counts {} failed tests but {} are listed after it", s.failed, run.failed.len()));
        }
    }
    Ok((runs, cargo_test_failed))
}

/// The name of the step that starts here, and the lines of its header. A step can print a group called `Run ...` too, but
/// not with the `shell:` GitHub adds to a script.
fn step_header(lines: &[String]) -> Option<(&str, usize)> {
    let name = lines.first()?.strip_prefix("##[group]Run ")?;
    let end = 1 + lines[1..].iter().position(|l| l == "##[endgroup]" || l.starts_with("##[group]"))?;
    let action = name.split(' ').next().is_some_and(|word| word.contains('@') || word.starts_with("./"));
    (lines[end] == "##[endgroup]" && (action || lines[..end].iter().any(|l| l.starts_with("shell: ")))).then_some((name, end + 1))
}

/// What each step that reported an error said. There can be several: a step that may fail, the one that failed the job,
/// and a cleanup that ran after it.
fn failed_steps(text: &str) -> Vec<String> {
    let lines: Vec<String> = text.lines().map(body).collect();
    let mut steps = vec![("The log".to_owned(), 0)];
    let mut starts = Vec::new();
    for i in 0..lines.len() {
        if let Some((name, header)) = step_header(&lines[i..]) {
            starts.push(i);
            // The header holds the step's script, which can mention an error.
            steps.push((format!("`Run {}`", quoted_line(name).replace('`', "'")), i + header));
        }
    }
    starts.push(lines.len());
    steps.iter().zip(starts).filter_map(|((name, start), end)| said(name, lines.get(*start..end)?)).collect()
}

/// The first errors of a step, each with the place it points to, or else its last lines. `None` if it didn't fail.
fn said(step: &str, lines: &[String]) -> Option<String> {
    const ERROR: &str = "##[error]";
    let end = lines.iter().rposition(|l| l.starts_with(ERROR))?;
    let mut errors: Vec<&str> = Vec::new();
    let mut count = 0;
    for (i, line) in lines[..=end].iter().enumerate() {
        let error = match line.strip_prefix(ERROR) {
            Some(text) if text.trim().is_empty() || text.starts_with("Process completed with exit code") => continue,
            Some(text) => text,
            None if line.starts_with("error:") || line.starts_with("error[") => line,
            None => continue,
        };
        let place = lines.get(i + 1).filter(|l| ["--> ", "╭▸ ", "┌─ "].iter().any(|arrow| l.trim_start().starts_with(arrow)));
        if count < 5 && (place.is_some() || !errors.contains(&error)) {
            count += 1;
            errors.push(error);
            errors.extend(place.map(String::as_str));
        }
    }
    let (verb, shown) = if errors.is_empty() {
        let mut last: Vec<&str> = lines[..end].iter().map(String::as_str).collect();
        last.retain(|l| !l.trim().is_empty() && !l.starts_with(ERROR));
        ("ends with", last.split_off(last.len().saturating_sub(10)))
    } else {
        ("says", errors)
    };
    if shown.is_empty() {
        return None;
    }
    // Indented, not fenced: a line can't end the block.
    let shown: Vec<String> = shown.into_iter().map(|l| format!("    {}", quoted_line(l))).collect();
    Some(format!("{step} {verb}:\n\n{}", shown.join("\n")))
}

/// At most 200 characters of a log's line, which can't give the GitHub runner a command.
fn quoted_line(line: &str) -> String {
    let mut short: String = line.chars().take(200).collect();
    if short.len() < line.len() {
        short.push('…');
    }
    let text = crate::escaped(&short.replace('\t', "    "));
    let words = text.trim_start();
    if words.starts_with("::") { format!("{}\\{words}", &text[..text.len() - words.len()]) } else { text }
}

/// Quoted so that a shell reads it back as one word.
fn quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./:=@%+,-".contains(&b)) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A nextest filter that selects exactly this test.
fn filter(f: &Failure) -> String {
    let escape = |s: &str| s.replace('\\', "\\\\").replace(')', "\\)").replace(',', "\\,");
    format!("binary_id(={}) & test(={})", escape(&f.binary), escape(&f.name))
}

pub(crate) fn short(sha: &str) -> &str {
    &sha[..7.min(sha.len())]
}

/// What one log says.
struct Findings {
    /// As paragraphs.
    notes: Vec<String>,
    /// The filter of each failed test.
    tests: Vec<String>,
    /// Something else may have failed, so the whole job has to run again.
    whole_job: bool,
}

/// What one log says failed. A run that stopped early can hide a failure: nextest doesn't list a test that was waiting for
/// its retry.
fn findings(text: &str) -> Result<Findings, String> {
    let (runs, cargo_test_failed) = runs(text)?;
    let mut notes = Vec::new();
    if cargo_test_failed {
        notes.push("`cargo test` seems to have failed in this log, perhaps a doctest. Its tests aren't listed here.".to_owned());
    } else if runs.is_empty() {
        notes.push("No test result was found in this log: the job failed before or outside the tests.".to_owned());
    }
    for run in runs.iter().filter(|run| !run.is_complete()) {
        notes.push(match &run.summary {
            Some(s) => format!("In a nextest run in this log, {} of {} tests ran.", s.ran, s.planned),
            None => "A nextest run in this log stops before its Summary, so failures may be missing from it.".to_owned(),
        });
    }
    let mut seen = HashSet::new();
    let failed = runs.iter().flat_map(|run| &run.failed).filter(|test| seen.insert(*test));
    let tests: Vec<String> = failed.map(filter).collect();
    if tests.is_empty() && notes.is_empty() {
        notes.push("The tests passed in this log, so the job failed outside them.".to_owned());
    }
    if tests.is_empty() {
        notes.extend(failed_steps(text));
    }
    let whole_job = tests.is_empty() || cargo_test_failed || runs.iter().any(|run| !run.is_complete());
    Ok(Findings { notes, tests, whole_job })
}

/// The functions behind the failed tests in a log, without their modules. Empty for a log `report` refuses.
pub(crate) fn failed_functions(text: &str) -> Vec<String> {
    let runs = runs(text).map_or_default(|(runs, _)| runs);
    let mut names: Vec<String> = runs
        .iter()
        .flat_map(|run| &run.failed)
        .filter_map(|test| test.name.rsplit("::").next())
        .filter(|name| !name.is_empty() && name.chars().all(in_name))
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Every test a log shows not passing, as `(binary, test)`, from its live and final status
/// lines alike: a test may appear twice, and a retried one may appear as a failure first.
/// The caller sorts and dedupes, as `explain` does.
pub(crate) fn failed_tests(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines().map(body) {
        // A Summary line has a status-shaped column too, and says nothing about one test.
        if line.trim_start().starts_with("Summary [") {
            continue;
        }
        if let Some((test, passed)) = status_line(&line)
            && !passed
        {
            out.push((test.binary, test.name));
        }
    }
    out
}

pub(crate) fn in_name(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

/// The name of the function that a line of Rust defines.
fn defined(line: &str) -> Option<&str> {
    let (before, after) = line.split_once("fn ")?;
    let mut last = "";
    let mut qualifies = |word| {
        // `extern "C"`. Any other quote starts a string.
        let abi = std::mem::replace(&mut last, word) == "extern" && word.starts_with('"');
        abi || matches!(word, "pub" | "async" | "const" | "unsafe" | "extern") || word.starts_with("pub(") || word.starts_with("#[")
    };
    if !(before.is_empty() || before.ends_with(char::is_whitespace)) || !before.split_whitespace().all(&mut qualifies) {
        return None;
    }
    let after = after.trim_start();
    let (name, rest) = after.split_at(after.find(|c| !in_name(c))?);
    (!name.is_empty() && rest.trim_start().starts_with(['(', '<'])).then_some(name)
}

/// The commits that changed how often a function is defined, and by how much, newest first.
pub(crate) type Changes = HashMap<String, Vec<(String, i32)>>;

/// The changes to the functions in `names`, from `git log -p --format='commit %H'`. A function that only moved has none.
pub(crate) fn changes(log: &str, names: &HashSet<String>) -> Changes {
    changes_by(log, names, defined)
}

/// How many lines each commit adds and removes that `find` reads a name from, newest first, for the commits that do either.
pub(crate) type Moves = HashMap<String, Vec<(String, u32, u32)>>;

/// The lines added and removed, apart, for the names that `find` reads from the text of a line. Unlike `changes_by`, a commit
/// that removes one definition of a name and adds another keeps both.
pub(crate) fn moves_by<'a>(log: &'a str, names: &HashSet<String>, find: impl Fn(&'a str) -> Option<&'a str>) -> Moves {
    let mut moves = Moves::new();
    let mut sha = "";
    for line in log.lines() {
        if let Some(next) = line.strip_prefix("commit ") {
            sha = next;
            continue;
        }
        let (added, text) = match line.split_at_checked(1) {
            Some(("+", text)) => (true, text),
            Some(("-", text)) => (false, text),
            _ => continue,
        };
        let Some(name) = find(text).filter(|name| names.contains(*name)) else { continue };
        let of_name = moves.entry(name.to_owned()).or_default();
        if of_name.last().is_none_or(|(last, ..)| last != sha) {
            of_name.push((sha.to_owned(), 0, 0));
        }
        if let Some((_, a, r)) = of_name.last_mut() {
            *(if added { a } else { r }) += 1;
        }
    }
    moves
}

/// `text` as a code span of Markdown, for text from strangers, such as the title of a commit. A code span is not parsed, so it
/// forms no link, image, mention, issue reference, autolink or e-mail link, which backslashes don't prevent: GitHub links what is
/// left after they are taken out. The span is closed by a run of backticks as long as its own, and the text has none that long.
/// Control characters and what isn't ASCII letters or digits, spaces or punctuation are written out, so it is one line.
pub(crate) fn inert(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii_graphic() || c == ' ' || (!c.is_ascii() && c.is_alphanumeric()) {
            shown.push(c);
        } else {
            shown.extend(c.escape_default());
        }
    }
    let longest = shown.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    // One space inside each end is dropped by Markdown, and is needed where the text starts or ends with a backtick or a space.
    let pad = if shown.is_empty() || shown.starts_with(['`', ' ']) || shown.ends_with(['`', ' ']) { " " } else { "" };
    format!("{fence}{pad}{shown}{pad}{fence}")
}

/// The same for the names that `find` reads from the text of a line.
pub(crate) fn changes_by<'a>(log: &'a str, names: &HashSet<String>, find: impl Fn(&'a str) -> Option<&'a str>) -> Changes {
    let mut changes = Changes::new();
    let mut sha = "";
    for line in log.lines() {
        // Every line of a patch starts with a space, a sign or a word of git's own, so none can look like this.
        if let Some(next) = line.strip_prefix("commit ") {
            sha = next;
            continue;
        }
        let (sign, text) = match line.split_at_checked(1) {
            Some(("+", text)) => (1, text),
            Some(("-", text)) => (-1, text),
            _ => continue,
        };
        let Some(name) = find(text).filter(|name| names.contains(*name)) else { continue };
        let of_name = changes.entry(name.to_owned()).or_default();
        match of_name.last_mut() {
            Some((last, n)) if last == sha => *n += sign,
            _ => of_name.push((sha.to_owned(), sign)),
        }
    }
    for of_name in changes.values_mut() {
        of_name.retain(|(_, n)| *n != 0);
    }
    changes
}

/// Which of `names` the commit `sha` added.
pub(crate) fn added<'a>(changes: &Changes, names: &'a [String], sha: &str) -> Vec<&'a str> {
    let adds = |name: &&String| changes.get(*name).is_some_and(|c| c.iter().any(|(by, n)| by == sha && *n > 0));
    names.iter().filter(adds).map(String::as_str).collect()
}

/// The same, without a function that changed more than once: there may be several of that name.
pub(crate) fn added_only<'a>(changes: &Changes, names: &'a [String], sha: &str) -> Vec<&'a str> {
    added(changes, names, sha).into_iter().filter(|name| changes.get(*name).is_some_and(|c| c.len() == 1)).collect()
}

/// `fn a`, `fn b` and how many more.
pub(crate) fn functions(names: &[&str]) -> String {
    let mut list: Vec<String> = names.iter().take(3).map(|name| format!("`fn {name}`")).collect();
    if names.len() > list.len() {
        list.push(format!("{} more", names.len() - list.len()));
    }
    list.join(", ")
}

/// What the logs of the jobs with one name say, as Markdown, and the commands to run, each once: one for each failed test,
/// and one for the whole job if a log needs it. Each log is read by itself, so that the tests of one can't hide that
/// another failed outside them.
fn joined(logs: &[&Log], job: &str) -> anyhow::Result<(String, Vec<String>)> {
    let mut said: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    let mut tests: Vec<String> = Vec::new();
    let mut whole_job = false;
    for log in logs {
        ensure!(!log.text.trim().is_empty(), "{}: the log is empty", log.file);
        let found = findings(&log.text).map_err(|e| anyhow::anyhow!("{}: {e}", log.file))?;
        whole_job |= found.whole_job;
        tests.extend(found.tests);
        match said.iter_mut().find(|(_, notes)| *notes == found.notes) {
            Some((files, _)) => files.push(inert(&log.file)),
            None => said.push((vec![inert(&log.file)], found.notes)),
        }
    }
    let mut text = String::new();
    if logs.len() > 1 {
        let _ = writeln!(text, "\n{} failed jobs have this name. Their logs are joined here.", logs.len());
    }
    for (files, notes) in said.iter().filter(|(_, notes)| !notes.is_empty()) {
        if logs.len() > 1 {
            let _ = writeln!(text, "\nFrom {}:", files.join(", "));
        }
        for note in notes {
            let _ = writeln!(text, "\n{note}");
        }
    }
    let mut seen = HashSet::new();
    let mut commands: Vec<String> =
        tests.iter().filter(|test| seen.insert(*test)).map(|test| format!("{job} -f test={}", quote(test))).collect();
    if whole_job {
        commands.push(job.to_owned());
    }
    Ok((text, commands))
}

/// The Markdown for the failed `logs`, given the merges after `base`, newest first. Errors when it
/// can't tell what failed. `compile` has one entry for each of `by_job`.
pub(crate) fn report(workflow: &str, base: &str, commits: &[Commit], logs: &[Log], compile: &Compile) -> anyhow::Result<String> {
    ensure!(!commits.is_empty(), "no merges in the range");
    ensure!(!logs.is_empty(), "no logs");
    // Bisecting: the middle merge splits the range in two.
    let middle = &commits[commits.len() / 2].sha;
    let mut details = String::new();
    let mut on_base = String::new();
    let mut count = 0;
    for (at, (name, logs)) in by_job(logs).into_iter().enumerate() {
        ensure!(!name.is_empty(), "{}: the job name is empty", logs[0].file);
        let job = format!("gh workflow run {} -f job={} -f ref=", quote(workflow), quote(name));
        // Not the failed test alone: it may be newer than the base.
        let _ = writeln!(on_base, "{job}{base}");
        let (said, commands) = joined(&logs, &format!("{job}{middle}"))?;
        count += commands.len();
        let _ = writeln!(details, "\n### {name}");
        details += &said;
        for command in commands {
            let _ = writeln!(details, "\n```bash\n{command}\n```");
        }
        if let Some(errors) = compile.logs.get(at) {
            details += &compile::section(errors, commits, base, compile.logged_at.as_deref());
        }
    }
    let first = format!(
        "\nFirst ask whether a merge broke it at all: rerun what failed on the last green commit.\n\n\
         ```bash\n{on_base}```\n\n\
         If it fails there too, something outside the repository changed, such as a new advisory, or a merge changed the \
         workflow, which always comes from main.\n\n\
         Skip this after you have narrowed the range: its start is then only known to pass what you reran there.\n"
    );
    let mut out = String::from("## Main is red\n\n");
    if let [only] = commits {
        let _ = writeln!(out, "`{}` {} is the only merge in the range.", short(&only.sha), inert(&only.subject));
        if !only.notes.is_empty() {
            let _ = writeln!(out, "\n- {}", only.notes.join("\n- "));
        }
        out.push_str(&first);
        out.push_str("\nThen run the commands below on the merge. A failure confirms it. ");
        out.push_str("A pass means the failure is flaky, or its cause is outside the range.\n");
    } else {
        let _ = writeln!(out, "{} merges in the range, newest first:\n", commits.len());
        for c in commits {
            let _ = writeln!(out, "- `{}` {}", short(&c.sha), inert(&c.subject));
            for note in &c.notes {
                let _ = writeln!(out, "  - {note}");
            }
        }
        out.push_str(&first);
        // The lines of an error are those of the commit of the log, which a narrower range doesn't move.
        let has_places = compile.logs.iter().any(|errors| !errors.blames.is_empty());
        let at = compile.logged_at.as_ref().filter(|_| has_places).map_or(String::new(), |sha| format!(" --logged-at {sha}"));
        let _ = writeln!(
            out,
            "\nThe commands below test `{}`, the middle one. Then run `ci-verdict main` again with the same logs and half the range:\n\n\
             - it fails there: `--base {base} --head {middle}{at}`\n\
             - it passes there: `--base {middle} --head {}{at}`",
            short(middle),
            commits[0].sha
        );
        if count > 1 {
            out.push_str("\nFollow one at a time: each failure can have its own cause.\n");
        }
    }
    Ok(out + &details)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSI: &str = include_str!("../tests/fixtures/nextest-fail.ansi.txt");
    const PLAIN: &str = include_str!("../tests/fixtures/nextest-fail.plain.txt");
    const API: &str = include_str!("../tests/fixtures/nextest-fail.api.txt");
    const VIEW: &str = include_str!("../tests/fixtures/nextest-fail.view.txt");
    const RETRIES: &str = include_str!("../tests/fixtures/nextest-retries.ansi.txt");
    const PASS_API: &str = include_str!("../tests/fixtures/nextest-pass.api.txt");
    const PASS_VIEW: &str = include_str!("../tests/fixtures/nextest-pass.view.txt");
    const PASSES: &str = include_str!("../tests/fixtures/nextest-passes.ansi.txt");
    const TWO_RUNS: &str = include_str!("../tests/fixtures/nextest-two-runs.ansi.txt");
    const FLAKY_FAIL: &str = include_str!("../tests/fixtures/nextest-flaky-fail.ansi.txt");
    const NO_COUNTER: &str = include_str!("../tests/fixtures/nextest-no-counter.ansi.txt");
    const KILLED: &str = include_str!("../tests/fixtures/nextest-killed.ansi.txt");
    const STRESS: &str = include_str!("../tests/fixtures/nextest-stress.ansi.txt");
    const SETUP_FAILED: &str = include_str!("../tests/fixtures/nextest-setup-failed.ansi.txt");
    const NO_TESTS: &str = include_str!("../tests/fixtures/nextest-no-tests.ansi.txt");
    const RETRY_CANCELLED: &str = include_str!("../tests/fixtures/nextest-retry-cancelled.plain.txt");
    const AND_DOCTEST: &str = include_str!("../tests/fixtures/nextest-and-doctest.plain.txt");

    const BASE: &str = "ba5eba5eba5eba5eba5eba5eba5eba5eba5eba5e";

    fn commits(n: usize) -> Vec<Commit> {
        // Newest first, like git log.
        (0..n).rev().map(|i| Commit { sha: format!("{i:040x}"), subject: format!("merge {i}"), notes: Vec::new() }).collect()
    }

    /// The report of logs that have no compile errors to place.
    fn report(workflow: &str, base: &str, commits: &[Commit], logs: &[Log]) -> anyhow::Result<String> {
        super::report(workflow, base, commits, logs, &Compile::default())
    }

    fn log(job: &str, text: &str) -> Log {
        Log { job: job.into(), file: format!("{job}.log"), text: text.into() }
    }

    fn report_of(text: &str) -> anyhow::Result<String> {
        report("ci.yml", BASE, &commits(1), &[log("rust", text)])
    }

    /// The tests the report reruns, as `binary name`.
    fn names(text: &str) -> Vec<String> {
        let out = report_of(text).expect("readable");
        out.lines()
            .filter_map(|l| l.split_once(" -f test='binary_id(=")?.1.strip_suffix(")'"))
            .map(|filter| filter.replace(") & test(=", " "))
            .collect()
    }

    /// How many commands rerun something in the range.
    fn reruns(report: &str) -> usize {
        report.lines().filter(|l| l.starts_with("gh workflow run") && !l.contains(BASE)).count()
    }

    /// A report that reruns the whole job, and no test.
    fn job_only(text: &str) -> String {
        let out = report_of(text).expect("report");
        assert!(out.contains(&format!("```bash\ngh workflow run ci.yml -f job=rust -f ref={}\n```", commits(1)[0].sha)), "{out}");
        assert!(!out.contains("-f test="), "{out}");
        out
    }

    /// A run that prints `headers` as nextest does, live and after a Summary that counts `n`
    /// failures of 3 tests.
    fn synthetic(n: usize, headers: &[&str]) -> String {
        let mut out = String::from(" Nextest run ID 1 with nextest profile: ci\n    Starting 3 tests across 1 binary\n");
        for h in headers {
            out.push_str(&format!("{h}\n"));
        }
        out.push_str(&format!("     Summary [   0.100s] 3 tests run: {} passed, {n} failed, 0 skipped\n", 3 - n));
        for h in headers {
            out.push_str(&format!("{h}\n    some output\n"));
        }
        out
    }

    const FAIL_X: &str = "        FAIL [   0.008s] (1/3) a::b t::x";
    const FAIL_Y: &str = "        FAIL [   0.008s] (2/3) a::b t::y";

    #[test]
    fn every_form_of_the_log_gives_the_same_failures() {
        let want =
            ["fx::cli aborts", "fx::cli fails_plain", "fx::cli flaky", "fx::cli fails_second", "fx::cli m::nested_fail", "fx::cli slow"];
        for (form, text) in [("ansi", ANSI), ("plain", PLAIN), ("api", API), ("view", VIEW)] {
            assert_eq!(names(text), want, "{form}");
        }
    }

    #[test]
    fn a_flaky_test_that_passed_is_not_a_failure() {
        let found = names(RETRIES);
        assert_eq!(found.len(), 5, "{found:?}");
        assert!(!found.iter().any(|n| n.ends_with(" flaky")), "{found:?}");
    }

    #[test]
    fn real_logs_with_the_rarer_statuses_give_every_failure() {
        let want = ["fx::cli flaky", "fx::cli fails", "fx::cli leaks", "fx::cli fails_and_leaks", "fx::cli hangs"];
        assert_eq!(names(FLAKY_FAIL), want);
        // `--final-status-level all`: one failure among PASS, LEAK, SKIP and SLOW+TMPASS.
        assert_eq!(names(PASSES), ["fx::cli flaky"]);
        // `--show-progress none` leaves out the `(1/7)`.
        assert_eq!(names(NO_COUNTER), ["fx::cli fails"]);
    }

    /// Every status nextest 0.9.152 prints after its Summary, from `write_status_line_prefix`,
    /// `status_str`, `short_status_str` and `write_skip_line` in its displayer.
    #[test]
    fn only_a_status_known_to_be_a_pass_is_one() {
        for status in ["PASS", "SLOW", "LEAK", "SLOW + LEAK", "SLOW+TMPASS", "TIMEOUT-PASS", "FLAKY 2/3", "FLAKY 10/10", "SKIP"] {
            let out = job_only(&synthetic(0, &[&format!("{status:>12} [   0.008s] (1/3) a::b t::x")]));
            assert!(out.contains("The tests passed"), "{status}: {out}");
        }
        for status in [
            "FAIL",
            "FAIL + LEAK",
            "LEAK-FAIL",
            "XFAIL",
            "TIMEOUT",
            "ABORT",
            "ABORT SIG 42",
            "SIGSEGV",
            "TRY 2 FAIL",
            "TRY 2 FL+LK",
            "TRY 2 LKFAIL",
            "TRY 2 XFAIL",
            "TRY 2 TMT",
            "TRY 2 ABORT",
            "TRY 2 SIG 42",
            "TRY 10 LKFAIL",
            "FLKY-FL 2/2",
            "FLKY-FL 10/10",
            // Not one of nextest's.
            "Odd?",
        ] {
            let line = format!("{status:>12} [   0.008s] (1/3) a::b t::x");
            assert_eq!(names(&synthetic(1, &[&line])), ["a::b t::x"], "{status}");
            assert!(report_of(&synthetic(0, &[&line])).is_err(), "{status}: the Summary counts no failure");
        }
    }

    #[test]
    fn a_failure_in_the_second_run_is_found() {
        assert_eq!(names(TWO_RUNS), ["fx::cli fails", "fx::cli fails_and_leaks", "fx::cli leaks"]);
        let text = synthetic(0, &[]) + &synthetic(1, &[FAIL_X]);
        assert_eq!(names(&text), ["a::b t::x"]);
    }

    #[test]
    fn a_test_that_failed_in_two_runs_gets_one_command() {
        let text = synthetic(1, &[FAIL_X]) + &synthetic(2, &[FAIL_X, FAIL_Y]);
        assert_eq!(names(&text), ["a::b t::x", "a::b t::y"]);
        assert_eq!(names(&synthetic(1, &[FAIL_X, FAIL_X])), ["a::b t::x"], "nor does a line that is there twice");
    }

    #[test]
    fn one_run_cannot_make_up_for_the_count_of_another() {
        let lost = synthetic(2, &[FAIL_X]);
        let extra = synthetic(1, &[FAIL_X, FAIL_Y]);
        for text in [&lost, &extra, &(lost.clone() + &extra), &(extra.clone() + &lost)] {
            let err = report_of(text).expect_err("mismatch");
            assert!(format!("{err:#}").contains("rust.log"), "{err:#}");
        }
    }

    #[test]
    fn what_a_test_prints_is_not_nextests() {
        let mut text = synthetic(1, &[FAIL_X]);
        // nextest indents it by 4.
        for line in synthetic(1, &[FAIL_Y]).lines() {
            text.push_str(&format!("    {line}\n"));
        }
        text.push_str("    FAIL [   0.008s] (2/3) a::b t::forged\n");
        assert_eq!(names(&text), ["a::b t::x"]);
        // One that looks exactly like nextest's is caught by the count.
        text.push_str("        FAIL [   0.008s] (2/3) a::b t::forged\n");
        assert!(report_of(&text).is_err());
    }

    #[test]
    fn a_summary_that_cannot_be_read_is_an_error_naming_the_log() {
        for text in [STRESS, "     Summary [   0.100s] 3 tests run: 1 passed, 1 wobbly, 0 skipped\n", "     Summary [   0.100s] all well\n"]
        {
            let err = report_of(text).expect_err("unreadable");
            assert!(format!("{err:#}").contains("rust.log"), "{err:#}");
        }
    }

    #[test]
    fn without_nextest_the_job_failed_outside_the_tests() {
        let out = job_only("error[E0308]: mismatched types\nerror: could not compile `x`\n");
        assert!(out.contains("No test result"), "{out}");
    }

    #[test]
    fn a_log_that_stops_before_the_summary_says_failures_may_be_missing() {
        let started = " Nextest run ID 1 with nextest profile: ci\n";
        for text in [KILLED, started, FAIL_X, &(synthetic(0, &[]) + KILLED)] {
            let out = job_only(text);
            assert!(out.contains("before its Summary") && out.contains("may be missing"), "{out}");
            assert!(!out.contains("No test result") && !out.contains("The tests passed"), "{out}");
        }
        // What another run found is still there.
        let out = report_of(&(synthetic(1, &[FAIL_X]) + KILLED)).expect("report");
        assert!(out.contains("test(=t::x)") && out.contains("may be missing"), "{out}");
        assert_eq!(reruns(&out), 2, "the test and the job: {out}");
    }

    #[test]
    fn the_tests_passed_only_if_all_of_them_ran() {
        for text in [PASS_API, PASS_VIEW] {
            assert!(job_only(text).contains("The tests passed"));
        }
        let stopped = "     Summary [   0.100s] 3/8 tests run: 3 passed (1 slow, 1 leaky), 0 skipped\n";
        let passed = synthetic(0, &[]);
        for (text, ran) in [
            (SETUP_FAILED, "0 of 8"),
            (NO_TESTS, "0 of 0"),
            (stopped, "3 of 8"),
            (&(passed.clone() + NO_TESTS), "0 of 0"),
            (&(SETUP_FAILED.to_owned() + &passed), "0 of 8"),
        ] {
            let out = job_only(text);
            assert!(out.contains(&format!("{ran} tests ran")) && !out.contains("The tests passed"), "{ran}: {out}");
        }
    }

    /// `retried` failed once and was waiting for its retry when another test's failure stopped the
    /// run. nextest neither counts nor lists it.
    #[test]
    fn a_run_that_stopped_early_reruns_the_whole_job_too() {
        assert_eq!(names(RETRY_CANCELLED), ["fx::cli stops_the_run"]);
        let out = report_of(RETRY_CANCELLED).expect("report");
        assert!(out.contains("2 of 3 tests ran"), "{out}");
        assert_eq!(reruns(&out), 2, "the test and the job: {out}");
    }

    #[test]
    fn a_cargo_test_failure_reruns_the_whole_job() {
        // nextest fails, then a doctest does.
        assert_eq!(names(AND_DOCTEST), ["fx::cli stops_the_run"]);
        let doctest = AND_DOCTEST.split_once("   Doc-tests fx").expect("doctests").1;
        for (text, commands) in [(AND_DOCTEST, 2), (&(synthetic(0, &[]) + doctest), 1), (doctest, 1)] {
            let out = report_of(text).expect("report");
            assert!(out.contains("`cargo test` seems to have failed"), "{out}");
            assert!(!out.contains("The tests passed") && !out.contains("No test result"), "{out}");
            assert_eq!(reruns(&out), commands, "{out}");
        }
        // nextest indents what a test prints, and that says `test result: FAILED` too.
        assert!(!report_of(&AND_DOCTEST.replace(doctest, "")).expect("report").contains("`cargo test` seems to have failed"));
    }

    /// `--no-capture` shows what a test prints as it is, while the run goes.
    #[test]
    fn a_test_result_inside_a_nextest_run_is_not_cargo_tests() {
        let printed = "\ntest result: FAILED. 0 passed; 1 failed\n     Summary [";
        let flaky = synthetic(0, &[]).replace("\n     Summary [", printed);
        assert!(job_only(&flaky).contains("The tests passed"));
        let failed = synthetic(1, &[FAIL_X]).replace("\n     Summary [", printed);
        assert_eq!(reruns(&report_of(&failed).expect("report")), 1);
    }

    #[test]
    fn carriage_returns_change_nothing() {
        let terminal = format!("\r{}", PLAIN.replace('\n', "\r\n\r"));
        assert_eq!(names(&terminal), names(PLAIN));
    }

    #[test]
    fn one_command_per_failed_test_with_the_binary_and_the_name() {
        let out = report_of(ANSI).expect("report");
        let sha = &commits(1)[0].sha;
        assert!(
            out.contains(&format!("gh workflow run ci.yml -f job=rust -f ref={sha} -f test='binary_id(=fx::cli) & test(=m::nested_fail)'")),
            "{out}"
        );
        assert_eq!(reruns(&out), 6, "{out}");
        assert_eq!(out.matches("```bash").count(), 7, "and the last green commit: {out}");
    }

    /// A step as GitHub logs it, after one that passed and before the cleanup.
    fn step(output: &str, end: &str) -> String {
        let stamp = |l: &str| format!("2026-12-13T01:02:32.6547597Z {l}\n");
        let before = "##[group]Run cargo fmt --check\nshell: bash\n##[endgroup]\nerror: of another step\n";
        let text = format!(
            "{before}##[group]Run make check\nerror: of the script\nshell: bash\n##[endgroup]\n{output}\n{end}\nPost job cleanup.\nerror: of the cleanup"
        );
        text.lines().map(stamp).collect()
    }

    const EXIT: &str = "##[error]Process completed with exit code 1.";

    #[test]
    fn a_failure_outside_the_tests_shows_the_errors_of_the_failed_step() {
        let output = "\x1b[1m\x1b[91merror\x1b[0m: `ser` should be `set`\n   ╭▸ ./a.txt:22:64\n   │\nerror: `ser` should be `set`\n   \
                      ╭▸ ./a.txt:22:125\nerror[yanked]: detected yanked crate\n   ┌─ Cargo.lock:9:1\nerror[yanked]: detected yanked crate\n  --> Cargo.lock:12\nzizmor: ok";
        let want = "\n`Run make check` says:\n\n    error: `ser` should be `set`\n       ╭▸ ./a.txt:22:64\n    error: `ser` should be `set`\n       \
                    ╭▸ ./a.txt:22:125\n    error[yanked]: detected yanked crate\n       ┌─ Cargo.lock:9:1\n    error[yanked]: detected yanked crate\n      --> Cargo.lock:12\n\n```bash\n";
        let out = job_only(&step(output, EXIT));
        assert!(out.contains(want), "{out}\nwant {want}");
        // The form `gh run view --log` gives.
        let view = step(output, EXIT).lines().map(|l| format!("rust\tRun make check\t{l}\n")).collect::<Vec<_>>().concat();
        assert!(job_only(&view).contains(want), "{out}");
        // An action reports its error this way.
        let out = job_only(&step("Fetching", "##[error]Unable to find the artifact"));
        assert!(out.contains("\n\n    Unable to find the artifact\n\n"), "{out}");
    }

    #[test]
    fn without_an_error_line_the_failed_step_shows_its_end() {
        let output = (1..=20).map(|i| format!("FAIL: plan {i}\n\n")).collect::<Vec<_>>().concat();
        let out = job_only(&step(&output, EXIT));
        let want = (11..=20).map(|i| format!("    FAIL: plan {i}\n")).collect::<Vec<_>>().concat();
        assert!(out.contains(&format!("\n`Run make check` ends with:\n\n{want}\n```bash\n")), "{out}");
        // Which step failed isn't known, or it said nothing.
        for text in ["boom\n", &step("", EXIT)] {
            let out = job_only(text);
            assert!(!out.contains("make check") && !out.contains("    "), "{out}");
        }
    }

    #[test]
    fn every_step_that_reports_an_error_is_shown() {
        // A cleanup that runs `always()` reports an error of its own.
        let upload = "##[group]Run actions/upload@v4\nwith:\n##[endgroup]\n##[error]No files were found";
        let out = job_only(&step(&format!("error: the cause\n{EXIT}\n{upload}"), "done"));
        let want =
            "\n`Run make check` says:\n\n    error: the cause\n\n`Run actions/upload@v4` says:\n\n    No files were found\n\n```bash\n";
        assert!(out.contains(want), "{out}");
        assert!(!out.contains("of another step"), "{out}");
    }

    #[test]
    fn a_group_the_step_prints_is_not_a_step() {
        let out = job_only(&step("##[group]Run tests\nerror: inside\n##[endgroup]\nbye", EXIT));
        assert!(out.contains("\n`Run make check` says:\n\n    error: inside\n\n"), "{out}");
        // Nor one it never closes, whose end isn't the next step's.
        let next = "##[group]Run make clean\nshell: bash\n##[endgroup]";
        let out = job_only(&step(&format!("##[group]Run tests\nerror: inside\n{EXIT}\n{next}"), "cleaned"));
        assert!(out.contains("\n`Run make check` says:\n\n    error: inside\n\n"), "{out}");
    }

    #[test]
    fn an_error_without_text_is_none() {
        let out = job_only(&step("useful\n##[error]", EXIT));
        assert!(out.contains("\n`Run make check` ends with:\n\n    useful\n\n"), "{out}");
        assert!(!job_only("##[error]\n").contains("says"), "nothing to show");
        assert!(job_only("##[error]No space left\n").contains("\nThe log says:\n\n    No space left\n\n"), "before the first step");
    }

    #[test]
    fn the_errors_shown_are_few_short_and_no_command_for_the_runner() {
        let output = (1..=20).map(|i| format!("error: {i}\nerror: {i}\n")).collect::<Vec<_>>().concat();
        let out = job_only(&step(&output, EXIT));
        assert!(out.contains("    error: 1\n    error: 2\n    error: 3\n    error: 4\n    error: 5\n\n```bash"), "{out}");
        let out = job_only(&step(&format!("error: {}", "é".repeat(500)), EXIT));
        assert!(out.contains(&format!("    error: {}…\n", "é".repeat(193))), "{out}");
        let out = job_only(&step("  ::add-mask::x\n```\na ##[add-mask]y", EXIT));
        assert!(out.contains("      \\::add-mask::x\n    ```\n    a ##\\[add-mask]y\n"), "{out}");
        assert!(!out.lines().any(|l| l.trim_start().starts_with("::")) && !out.contains("##["), "{out}");
    }

    #[test]
    fn a_failed_test_is_shown_without_the_errors_around_it() {
        let out = report_of(&step(&synthetic(1, &[FAIL_X]).replace("    Starting", "error: x\n    Starting"), EXIT)).expect("report");
        assert!(out.contains("-f test=") && !out.contains("make check"), "{out}");
    }

    #[test]
    fn what_came_from_a_log_or_an_argument_is_quoted() {
        let header = r"        FAIL [   0.008s] (1/3) a::b it's $(x) `y` (z, \w)";
        let out = report("my flow.yml", BASE, &commits(1), &[log("a b;c", &synthetic(1, &[header]))]).expect("report");
        let want = format!(
            r"gh workflow run 'my flow.yml' -f job='a b;c' -f ref={} -f test='binary_id(=a::b) & test(=it'\''s $(x\) `y` (z\, \\w\))'",
            commits(1)[0].sha
        );
        assert!(out.contains(&want), "{out}\nwant {want}");
    }

    #[test]
    fn the_ref_is_the_middle_merge_and_both_next_ranges_are_given() {
        // Newest first; the index of the merge to test, by the number of merges.
        for (n, middle) in [(2, 1), (3, 1), (4, 2)] {
            let all = commits(n);
            let out = report("ci.yml", BASE, &all, &[log("rust", "boom\n")]).expect("report");
            let (head, middle) = (&all[0].sha, &all[middle].sha);
            assert!(out.contains(&format!("-f ref={middle}\n")), "{n}: {out}");
            // `git log base..head` is empty when both are the same.
            assert!(middle != BASE && middle != head, "{n}: {out}");
            assert!(out.contains(&format!("- it fails there: `--base {BASE} --head {middle}`\n")), "{n}: {out}");
            assert!(out.contains(&format!("- it passes there: `--base {middle} --head {head}`\n")), "{n}: {out}");
            for c in &all {
                assert!(out.contains(&format!("- `{}` `{}`\n", &c.sha[..7], c.subject)), "{n}: {out}");
            }
            assert!(!out.contains("only merge"), "{n}: {out}");
        }
    }

    #[test]
    fn a_patch_tells_which_commit_added_a_function() {
        let mut names = ["back", "gone", "moved", "new", "twice"].map(str::to_owned).to_vec();
        // Newest first, as git lists them.
        let patch = "commit c3\n\n--- a/x\n+++ b/fn new() {\n+fn new() {}\n+fn back() {}\n+fn twice() {}\n\
                     commit c2\n\n@@ -1 +1 @@ fn new() {\n-fn moved() {\n+    async fn moved() {\n-fn gone() {}\n-fn back() {}\n\
                     +commit c9\n+\0c9\n\
                     commit c1\n\n+fn newer() {}\n+fn  twice<T>()\n";
        let changes = changes(patch, &names.iter().cloned().collect());
        let by = |sha: &str| added(&changes, &names, sha).join(" ");
        assert_eq!([by("c3"), by("c2"), by("c1"), by("c9")], ["back new twice", "", "twice", ""]);
        assert_eq!(added_only(&changes, &names, "c3"), ["new"], "the others changed before");
        names.clear();
        assert_eq!(added(&changes, &names, "c3"), [""; 0]);
    }

    #[test]
    fn a_patch_tells_which_commit_changed_what_else_a_line_defines() {
        let names: HashSet<String> = ["Circle", "Arc", "Shape", "radius"].map(str::to_owned).into();
        let patch = "commit c2\n\n@@ -1 +1 @@\n+pub enum Shape {\n-    Arc(f64),\n+    Arc { r: f64 },\n\
                     commit c1\n\ndiff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n+    Circle(f64),\n+    pub radius: f64,\n";
        let items = changes_by(patch, &names, crate::compile::item);
        let members = changes_by(patch, &names, crate::compile::member);
        assert_eq!(items.get("Shape"), Some(&vec![("c2".to_owned(), 1)]));
        assert_eq!(members.get("Circle"), Some(&vec![("c1".to_owned(), 1)]));
        assert_eq!(members.get("radius"), Some(&vec![("c1".to_owned(), 1)]));
        assert_eq!(members.get("Arc"), Some(&vec![]), "a variant that changed its shape is still there");
        assert_eq!(items.get("Circle"), None);
    }

    #[test]
    fn only_code_defines_a_function() {
        for line in ["fn x() {", "    fn x<T>(", "pub(crate) async fn x ()", "#[test] fn x() {}", "pub unsafe extern \"C\" fn x()"] {
            assert_eq!(defined(line), Some("x"), "{line}");
        }
        for line in [
            "// fn x() was removed",
            "/// fn x()",
            "let s = \"fn x()\";",
            "\"pub fn x()\",",
            "\"#[test] fn x() {}\",",
            "\" fn x()",
            "my_fn x()",
            "see fn x()",
            "fn x",
            "fn x was",
            "fn (u8)",
            "`fn x()`",
        ] {
            assert_eq!(defined(line), None, "{line}");
        }
    }

    #[test]
    fn failed_tests_are_every_non_passing_status_line() {
        // The live line and the one after the Summary say the same thing twice.
        assert_eq!(failed_tests(&synthetic(1, &[FAIL_X])), [("a::b".into(), "t::x".into()), ("a::b".into(), "t::x".into())]);
        assert_eq!(failed_tests(&synthetic(0, &[])), Vec::<(String, String)>::new());
        // No Summary at all, as a log `gh` cuts short can be: the status line is enough.
        assert_eq!(failed_tests(FAIL_X), [("a::b".into(), "t::x".into())]);
    }

    #[test]
    fn a_failed_test_is_a_function() {
        let functions = |name: &str| failed_functions(&synthetic(1, &[&format!("        FAIL [   0.004s] (3/3) fx::cli {name}")]));
        assert_eq!(functions("a::b::works"), ["works"]);
        assert_eq!(functions("a::case 1"), [] as [&str; 0], "a custom harness can use any name");
    }

    #[test]
    fn the_last_green_commit_comes_first() {
        // The whole job, since a test or its binary may not exist there yet.
        for n in [1, 4] {
            let out = report("my flow.yml", BASE, &commits(n), &[log("rust", ANSI), log("a b", "x\n")]).expect("report");
            let want = format!(
                "\n```bash\ngh workflow run 'my flow.yml' -f job=rust -f ref={BASE}\ngh workflow run 'my flow.yml' -f job='a b' -f ref={BASE}\n```\n"
            );
            let (first, rest) = out.split_once(&want).unwrap_or_else(|| panic!("{n}: {out}"));
            assert!(first.contains("First") && !first.contains("gh workflow run"), "{n}: {out}");
            assert!(rest.contains("advisory") && rest.contains("changed the workflow") && rest.contains("Skip this after"), "{n}: {out}");
            assert!(!rest.contains(&format!("ref={BASE}")), "{n}: {out}");
        }
    }

    #[test]
    fn one_merge_cannot_be_narrowed() {
        for text in ["boom\n", ANSI] {
            let out = report_of(text).expect("report");
            assert!(out.contains("only merge") && out.contains(&format!("-f ref={}", commits(1)[0].sha)), "{out}");
            assert!(out.contains("confirms") && out.contains("flaky") && out.contains("outside the range"), "{out}");
            assert!(!out.contains("--base") && !out.contains("--head") && !out.contains("middle"), "{out}");
        }
    }

    #[test]
    fn several_failures_are_followed_one_at_a_time() {
        let of = |logs: &[Log]| report("ci.yml", BASE, &commits(3), logs).expect("report");
        let advice = "one at a time";
        assert!(of(&[log("rust", ANSI)]).contains(advice), "several tests");
        assert!(of(&[log("rust", "x"), log("policy", "x")]).contains(advice), "several jobs");
        assert!(!of(&[log("rust", "x")]).contains(advice), "one job");
        assert!(!of(&[log("rust", &synthetic(1, &[FAIL_X]))]).contains(advice), "one test");
    }

    #[test]
    fn jobs_come_in_the_order_given_and_each_is_listed_once() {
        let out = report("ci.yml", BASE, &commits(1), &[log("rust", ANSI), log("policy", "x")]).expect("report");
        assert!(out.find("job=rust").expect("rust") < out.find("job=policy").expect("policy"), "{out}");
    }

    #[test]
    fn jobs_with_one_name_get_one_entry_with_the_failures_of_all() {
        let of = |logs: &[Log]| report("ci.yml", BASE, &commits(3), logs).expect("report");
        let half = |file: &str, text: &str| Log { job: "rust".into(), file: file.into(), text: text.into() };
        let (x, y) = (synthetic(1, &[FAIL_X]), synthetic(1, &[FAIL_Y]));
        // Another job between them doesn't keep them apart.
        let out = of(&[half("job 1", &x), log("policy", "x"), half("job 2", &y)]);
        assert_eq!(out.matches("### rust\n").count(), 1, "{out}");
        assert_eq!(out.matches(&format!("-f job=rust -f ref={BASE}\n")).count(), 1, "{out}");
        assert!(out.contains("2 failed jobs have this name") && !out.contains("From"), "{out}");
        let rust = out.split_once("### rust\n").expect("rust").1.split_once("### policy").expect("policy comes second").0;
        assert!(rust.contains("test(=t::x)") && rust.contains("test(=t::y)") && reruns(rust) == 2, "{out}");
        // A test that failed in both is one command.
        assert_eq!(reruns(&of(&[half("job 1", &x), half("job 2", &x)])), 1);
        assert!(!of(&[half("job 1", &x)]).contains("have this name"));
    }

    #[test]
    fn a_job_that_failed_outside_the_tests_is_not_hidden_by_one_of_the_same_name() {
        let half = |file: &str, text: &str| Log { job: "rust".into(), file: file.into(), text: text.into() };
        let whole = format!("```bash\ngh workflow run ci.yml -f job=rust -f ref={}\n```", commits(1)[0].sha);
        let (tests, broken) = (synthetic(1, &[FAIL_X]), "error: boom\n##[error]Process completed with exit code 101.\n");
        for logs in [[half("job 1", &tests), half("job 2", broken)], [half("job 2", broken), half("job 1", &tests)]] {
            let out = report("ci.yml", BASE, &commits(1), &logs).expect("report");
            assert!(out.contains("test(=t::x)") && out.contains(&whole) && reruns(&out) == 2, "{out}");
            assert!(out.contains("\nFrom `job 2`:\n\nNo test result") && out.contains("    error: boom"), "{out}");
        }
        // When both say the same it is said once.
        let out = report("ci.yml", BASE, &commits(1), &[half("job 1", broken), half("job 2", broken)]).expect("report");
        assert!(out.contains("\nFrom `job 1`, `job 2`:\n") && out.matches("error: boom").count() == 1, "{out}");
        assert!(out.contains(&whole) && reruns(&out) == 1, "{out}");
        // One that can't be read is still an error, which names it.
        for bad in [" \n", "     Summary [   0.1s] 3 tests run: 2 passed, 1 failed, 0 skipped\n"] {
            let err = report("ci.yml", BASE, &commits(1), &[half("job 1", &tests), half("job 2", bad)]).expect_err("unreadable");
            assert!(err.to_string().starts_with("job 2: "), "{err}");
        }
    }

    #[test]
    fn what_cannot_be_reported_is_an_error() {
        let of = |commits: &[Commit], logs: &[Log]| report("ci.yml", BASE, commits, logs);
        assert!(of(&[], &[log("rust", "x")]).is_err(), "no merges");
        assert!(of(&commits(1), &[]).is_err(), "no logs");
        assert!(of(&commits(1), &[log("rust", "  \n")]).is_err(), "empty log");
        assert!(of(&commits(1), &[log("", "x")]).is_err(), "empty job");
    }

    #[test]
    fn a_title_from_a_stranger_is_one_code_span_and_the_moves_keep_both_signs() {
        // Whatever it holds is inside a span that nothing in it can close.
        for title in ["![x](https://e.example) @octocat #12 a@b.com ::error::x", "`", "a `` b ```` c", "``", " ", "", "x`"] {
            let out = inert(title);
            let fence: String = out.chars().take_while(|c| *c == '`').collect();
            assert!(!fence.is_empty() && out.ends_with(&fence), "{out}");
            let pad = out.len() - 2 * fence.len() - title.len();
            assert!(pad <= 2 && out[fence.len()..].starts_with(&" ".repeat(pad / 2)), "{out}");
            let inside = &out[fence.len() + pad / 2..out.len() - fence.len() - pad / 2];
            assert_eq!(inside, title, "nothing is changed that a code span shows as it is");
            assert!(inside.split(|c| c != '`').all(|run| run.len() < fence.len()), "{out}");
        }
        assert_eq!(inert("a\n\u{202e}é\u{1f600}"), "`a\\n\\u{202e}é\\u{1f600}`");
        let log = "commit aa\n-    pub fn old() {}\n+    pub fn old(x: u8) {}\ncommit bb\n+    pub fn old() {}\n";
        let names: HashSet<String> = ["old".to_owned()].into();
        let moves = moves_by(log, &names, defined);
        assert_eq!(moves["old"], [("aa".to_owned(), 1, 1), ("bb".to_owned(), 1, 0)]);
        assert_eq!(changes(log, &names)["old"], [("bb".to_owned(), 1)], "the net count loses the first");
    }
}
