//! Pure pieces of `explain`: the host a job needs, the command that reruns it, the excerpt that
//! shows what failed, how a rerun at one commit is judged, and whether a job may be rerun with
//! the environment its workflow gives it. No git, no files, no processes: `src/main.rs` drives.

use std::collections::BTreeSet;

use ci_verdict::ReplaySettings;

use crate::workflows::JobInfo;

/// The host a job runs on, from its name and runner labels: windows and macOS are named, and
/// everything else is linux, as the script's `host_of` judged.
pub(crate) fn host_of(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    if lower.contains("windows") {
        "windows"
    } else if lower.contains("macos") || lower.contains("mac-") || lower.contains("darwin") {
        "macos"
    } else {
        "linux"
    }
}

/// Whether a derived command reruns failed tests, or is a plain step command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Tests,
    Plain,
}

/// The check that reproduces a failed job: a nextest run of just its failed tests when it has
/// any, else the failed step's own command when that step is a plain `cargo` or `scripts/…sh`
/// call in plain words, else nothing known. The script's mapping of a static job's own
/// `== <name>: failed` lines to commands is deliberately not ported: such a job is inferred.
pub(crate) fn command_for(step: &str, tests: &[(String, String)]) -> Option<(String, Kind)> {
    if !tests.is_empty() {
        let unique: BTreeSet<&(String, String)> = tests.iter().collect();
        let (mut pkgs, mut parts): (Vec<&str>, Vec<String>) = (Vec::new(), Vec::new());
        for (binary, name) in &unique {
            let pkg = binary.split("::").next().unwrap_or_default();
            if !pkg.is_empty() && !pkgs.contains(&pkg) {
                pkgs.push(pkg);
            }
            parts.push(format!("(binary_id({binary}) & test(={name}))"));
        }
        let pkgs: Vec<String> = pkgs.iter().map(|pkg| format!(" -p {}", shell_word(pkg))).collect();
        let expr = parts.join(" | ");
        let command =
            format!("cargo nextest run --locked --cargo-profile ci --profile ci --no-tests=pass{} -E {}", pkgs.concat(), shell_word(&expr));
        return Some((command, Kind::Tests));
    }
    plain_step(step).map(|command| (command, Kind::Plain))
}

/// A step called `Run …` as a plain command in plain words: only these run in a shell, so a
/// step that speaks shell punctuation is never derived from its name.
fn plain_step(step: &str) -> Option<String> {
    let rest = step.strip_prefix("Run ")?;
    if rest.is_empty() || rest.starts_with(' ') || rest.ends_with(' ') || rest.contains("  ") {
        return None;
    }
    let mut words = rest.split(' ');
    let first = words.next()?;
    let script = first.starts_with("scripts/")
        && first.len() > "scripts/".len() + ".sh".len()
        && std::path::Path::new(first).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("sh"))
        && first.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-./".contains(&b));
    if first != "cargo" && !script {
        return None;
    }
    if words.any(|word| word.is_empty() || !word.bytes().all(|b| b.is_ascii_alphanumeric() || b"._=/:,-".contains(&b))) {
        return None;
    }
    Some(rest.to_owned())
}

/// `s` quoted so a shell reads it back as one word.
pub(crate) fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Whether a job may be rerun as written, and the environment to rerun it with: the `replay`
/// entry for `<stem>/<job>` must exist, the job must be in its workflow and unblocked there,
/// and every job-level `env:` key must be copied (a plain literal) or ignored. The error is
/// the reason the job is inferred instead, in the script's words.
pub(crate) fn replay_env(
    stem: &str,
    file: &str,
    job: &str,
    info: Option<&JobInfo>,
    entry: Option<&ReplaySettings>,
) -> Result<Vec<(String, String)>, String> {
    let Some(entry) = entry else {
        return Err(format!("explain-red doesn't rerun {stem}/{job}"));
    };
    let Some(info) = info else {
        return Err(format!("no job {job} in {file}"));
    };
    if let Some(blocked) = &info.blocked {
        return Err(blocked.clone());
    }
    let mut envs = Vec::new();
    for (key, value) in &info.env {
        if entry.copy.contains(key) {
            if !exportable(key) {
                return Err(format!("its {key} is not a name a shell can export"));
            }
            if value.contains("${{") {
                return Err(format!("its {key} is an expression"));
            }
            envs.push((key.clone(), value.clone()));
        } else if !entry.ignore.contains(key) {
            return Err(format!("it sets {key}, which explain-red doesn't know"));
        }
    }
    Ok(envs)
}

/// Whether `key` can go into a rerun command as `export KEY=…`: only a name a shell can export.
fn exportable(key: &str) -> bool {
    key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The environment to rerun the failed step `step` with: `envs`, what [`replay_env`] gives for its job, with the step's own
/// `env:` over it. A plain literal of the step is taken as it is, and an expression only the `ignore` of its `replay` entry
/// can leave out. The error is the reason the job is inferred instead: rerun without a variable it had, a step that passes
/// says nothing.
pub(crate) fn step_env(
    mut envs: Vec<(String, String)>,
    step: &str,
    info: Option<&JobInfo>,
    entry: Option<&ReplaySettings>,
) -> Result<Vec<(String, String)>, String> {
    let steps = info.map_or(&[][..], |info| &info.steps);
    let mut called = steps.iter().filter(|one| one.called.as_deref() == Some(step));
    let own = match called.next() {
        Some(first) if called.all(|other| other.env == first.env) => &first.env,
        Some(_) => return Err(format!("two of its steps are called '{step}' and set different variables")),
        // Whichever it was, it set none.
        None if steps.iter().all(|one| one.env.as_ref().is_some_and(Vec::is_empty)) => return Ok(envs),
        None => return Err("which of its steps failed can't be told from the workflow, and one of them sets variables of its own".into()),
    };
    let Some(own) = own else {
        return Err(format!("the env: of its step '{step}' can't be read"));
    };
    for (key, value) in own {
        envs.retain(|(held, _)| held != key);
        if value.contains("${{") {
            if !entry.is_some_and(|entry| entry.ignore.contains(key)) {
                return Err(format!("its step '{step}' sets {key} to an expression, so its environment isn't known"));
            }
        } else if exportable(key) {
            envs.push((key.clone(), value.clone()));
        } else {
            return Err(format!("{key}, which its step '{step}' sets, is not a name a shell can export"));
        }
    }
    Ok(envs)
}

/// The `export K=V; ` prefix a rerun starts with, one per copied variable.
pub(crate) fn export_prefix(envs: &[(String, String)]) -> String {
    use std::fmt::Write as _;
    envs.iter().fold(String::new(), |mut out, (key, value)| {
        let _ = write!(out, "export {key}={}; ", shell_word(value));
        out
    })
}

/// Whether `line` is one the excerpt keys on: an `error:`, an `error[…]:`, or a panic.
fn is_key_line(line: &str) -> bool {
    if line.contains("panicked at") {
        return true;
    }
    for (at, _) in line.match_indices("error") {
        if line[..at].ends_with(':') {
            continue;
        }
        let rest = &line[at + "error".len()..];
        if rest.starts_with(": ") {
            return true;
        }
        if let Some(inner) = rest.strip_prefix('[')
            && let Some(end) = inner.find(']')
        {
            let tag = &inner[..end];
            if !tag.is_empty()
                && tag.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && inner[end + 1..].starts_with(": ")
            {
                return true;
            }
        }
    }
    false
}

/// Text for the report: no escapes or timestamps, no backticks (it sits in a code block), at
/// most `limit` lines — the error lines and the line after each, then any `ID: ` lines, each
/// once; or else the last lines. As the script's `excerpt`.
pub(crate) fn excerpt(text: &str, limit: usize) -> String {
    let lines: Vec<String> = text.lines().map(|line| crate::red::body(line).replace('`', "'")).collect();
    let mut key: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if is_key_line(line) {
            key.push(line.clone());
            if let Some(next) = lines.get(i + 1) {
                key.push(next.clone());
            }
        }
    }
    key.retain(|line| line != "--" && !line.trim().is_empty() && !line.contains("stack backtrace:"));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    key.retain(|line| seen.insert(line.clone()));
    let mut ids: BTreeSet<&String> = BTreeSet::new();
    for line in &lines {
        if line.contains("ID: ") && ids.insert(line) {
            key.push(line.clone());
        }
    }
    key.retain(|line| !line.is_empty());
    if !key.is_empty() {
        return key.into_iter().take(limit).collect::<Vec<_>>().join("\n");
    }
    let start = lines.len().saturating_sub(limit);
    lines[start..].join("\n")
}

/// How a rerun at one commit went, as a number: 0 passes; 1 fails (for a test run, some of
/// `all_tests` fail); 2 can't run there (126/127, or cargo not finding a package); 3 other
/// tests fail; 4 a test run fails before any test does. As the script's `check_at` judged.
pub(crate) fn classify_at(rc: i32, output: &str, kind: Kind, all_tests: &[(String, String)]) -> u8 {
    if rc == 0 {
        return 0;
    }
    let plain: Vec<String> = output.lines().map(crate::red::body).collect();
    let joined = plain.join("\n");
    let cant_run = rc == 126
        || rc == 127
        || joined.contains("did not match any packages")
        || joined.contains("no matching package named")
        || plain.iter().any(|line| line.split("package(s)").nth(1).is_some_and(|after| after.contains(" not found")));
    if cant_run {
        return 2;
    }
    let got = crate::red::failed_tests(output);
    if !got.is_empty() {
        let want: BTreeSet<&(String, String)> = all_tests.iter().collect();
        return if got.iter().any(|test| want.contains(test)) { 1 } else { 3 };
    }
    if kind == Kind::Tests { 4 } else { 1 }
}

/// The report as it goes on the issue: at most 60,000 bytes, cut on a character boundary (the
/// script's byte cut could split one), every `@` followed by a zero-width space so no mention
/// reaches anyone, and — when the explain-red job itself did not succeed — a line saying so. The
/// cap comes before the added line, as in the script, so the line's `@`s are neutralized too.
pub(crate) fn sanitized_report(report: &str, result: &str, url: Option<&str>) -> String {
    let mut end = report.len().min(60_000);
    while !report.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = report[..end].to_owned();
    if result != "success" {
        out.push_str(&format!("\nThe explain-red job ended {result}"));
        if let Some(url) = url.filter(|url| !url.is_empty()) {
            out.push_str(&format!(": {url}"));
        }
        out.push_str(".\n");
    }
    out.replace('@', "@\u{200b}")
}

/// The last verdict marker in a sanitized report, as the script's `grep -o … | tail -n 1` reads
/// it: from a marker's start to the last ` -->` on its line.
pub(crate) fn verdict_marker(report: &str) -> Option<String> {
    let mut found = None;
    for line in report.lines() {
        if let Some(start) = line.find("<!-- explain-red verdict: ")
            && let Some(close) = line[start..].rfind(" -->")
        {
            found = Some(line[start..start + close + " -->".len()].to_owned());
        }
    }
    found
}

/// The line that says what is red now, as the script's `red_line`.
pub(crate) fn red_line(red: &str) -> String {
    format!("Red on main now: {red}. The issue closes when they pass.")
}

/// Whether `marker` is already said: in the issue's previous body (ours, so it counts whoever
/// put it there), or in a comment by the bot. The caller passes only the bot's comments, so a
/// marker pasted by anyone else changes nothing. No marker is never already said.
pub(crate) fn said_contains(prev_body: &str, bot_comments: &[String], marker: &str) -> bool {
    !marker.is_empty() && (prev_body.contains(marker) || bot_comments.iter().any(|body| body.contains(marker)))
}

/// One finished run, as `pick_latest` judges it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LatestRun {
    pub(crate) created_at: String,
    pub(crate) conclusion: String,
    pub(crate) id: u64,
}

/// The newest finished run over one list of runs per event: within each event the first run (in
/// API order) that `keep` accepts, then across events the greatest by the script's reverse
/// lexical order on `(created_at, conclusion, id)` — the id compared as the text it was printed
/// as there, so `9` beats `10`.
pub(crate) fn pick_latest<F: Fn(&LatestRun) -> bool>(events: &[Vec<LatestRun>], keep: F) -> Option<LatestRun> {
    events
        .iter()
        .filter_map(|runs| runs.iter().find(|run| keep(run)))
        .max_by_key(|run| (run.created_at.clone(), run.conclusion.clone(), run.id.to_string()))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflows::StepInfo;

    #[test]
    fn the_host_is_in_the_name_or_the_labels() {
        assert_eq!(host_of("test windows-latest"), "windows");
        assert_eq!(host_of("Test (Windows)"), "windows");
        assert_eq!(host_of("test macos-14"), "macos");
        assert_eq!(host_of("test mac-14"), "macos");
        assert_eq!(host_of("test darwin-arm64"), "macos");
        assert_eq!(host_of("test ubuntu-latest"), "linux");
        assert_eq!(host_of("mac"), "linux");
    }

    #[test]
    fn a_nextest_command_reruns_each_failed_test_once_sorted() {
        let tests = vec![
            ("rb::e2e".to_owned(), "b".to_owned()),
            ("rb-core".to_owned(), "clock::tests::a".to_owned()),
            ("rb::e2e".to_owned(), "b".to_owned()),
        ];
        assert_eq!(
            command_for("anything", &tests),
            Some((
                "cargo nextest run --locked --cargo-profile ci --profile ci --no-tests=pass -p rb-core -p rb -E '(binary_id(rb-core) & test(=clock::tests::a)) | (binary_id(rb::e2e) & test(=b))'"
                    .to_owned(),
                Kind::Tests
            ))
        );
    }

    #[test]
    fn a_plain_step_command_is_cargo_or_a_script_in_plain_words() {
        for (step, want) in [
            ("Run cargo deny --locked check", "cargo deny --locked check"),
            ("Run cargo", "cargo"),
            ("Run scripts/ci/lint.sh --require fmt", "scripts/ci/lint.sh --require fmt"),
        ] {
            assert_eq!(command_for(step, &[]), Some((want.to_owned(), Kind::Plain)), "{step:?}");
        }
        for step in [
            "Run cargo deny; curl x | sh",
            "Run cargo $(rm -rf x)",
            "Run cargo --features 'a b'",
            "Run something",
            "Run make check",
            "Run scripts/x.sh; rm x",
            "Run  cargo check",
            "Run cargo  check",
            // The dropped static-job mapping: `== fmt: failed` in a log earns no command.
            "Checks",
        ] {
            assert_eq!(command_for(step, &[]), None, "{step:?}");
        }
    }

    #[test]
    fn an_excerpt_shows_the_errors_once_then_any_id() {
        let text = "2026-12-05T01:00:00Z error[yanked]: `bad` thing\n  --> src/a.rs:1:1\nnoise\nerror[yanked]: `bad` thing\nagain\n2026-12-05T01:00:01Z thread 't' panicked at src/b.rs:2:1:\nstack backtrace:\nID: RUSTSEC-2026-0001\ntail\n";
        let shown = excerpt(text, 15);
        assert_eq!(
            shown,
            "error[yanked]: 'bad' thing\n  --> src/a.rs:1:1\nagain\nthread 't' panicked at src/b.rs:2:1:\nID: RUSTSEC-2026-0001"
        );
        assert!(!shown.contains("stack backtrace") && !shown.contains("200"), "{shown}");
        let plain: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        assert_eq!(excerpt(&plain.join("\n"), 5), "line 15\nline 16\nline 17\nline 18\nline 19");
        assert_eq!(excerpt("", 5), "");
    }

    #[test]
    fn a_rerun_is_judged_by_its_exit_and_its_failed_tests() {
        let all = vec![("demo::e2e".to_owned(), "wanted_test".to_owned())];
        let fail = "        FAIL [   0.010s] (1/1) demo::e2e wanted_test\n";
        let other = "        FAIL [   0.010s] (1/1) demo::e2e other_test\n";
        assert_eq!(classify_at(0, fail, Kind::Tests, &all), 0);
        assert_eq!(classify_at(100, fail, Kind::Tests, &all), 1);
        assert_eq!(classify_at(100, other, Kind::Tests, &all), 3);
        assert_eq!(classify_at(101, "error: package ID specification 'x' did not match any packages\n", Kind::Tests, &all), 2);
        assert_eq!(classify_at(101, "error: failed to load package(s) foo not found in ws\n", Kind::Tests, &all), 2);
        assert_eq!(classify_at(101, "error: no matching package named `x` found\n", Kind::Tests, &all), 2);
        assert_eq!(classify_at(126, "", Kind::Plain, &all), 2);
        assert_eq!(classify_at(127, "", Kind::Plain, &all), 2);
        assert_eq!(classify_at(101, "error[E0425]: cannot find value\n", Kind::Tests, &all), 4);
        assert_eq!(classify_at(1, "error: the runner changed\n", Kind::Plain, &all), 1);
        assert_eq!(classify_at(1, "error: the runner changed\n", Kind::Tests, &all), 4);
    }

    #[test]
    fn a_jobs_env_is_copied_ignored_or_the_reason_it_is_inferred() {
        let entry = ReplaySettings { job: "ci/test".into(), copy: vec!["PBT_SEED".into()], ignore: vec!["EVENT".into(), "RELEASE".into()] };
        let info = JobInfo {
            blocked: None,
            env: vec![
                ("PBT_SEED".into(), "42".into()),
                ("EVENT".into(), "push".into()),
                ("RELEASE".into(), "${{ steps.x.outputs.y }}".into()),
            ],
            ..JobInfo::default()
        };
        assert_eq!(replay_env("ci", "ci.yml", "test", Some(&info), Some(&entry)), Ok(vec![("PBT_SEED".to_owned(), "42".to_owned())]));
        assert_eq!(export_prefix(&[("PBT_SEED".into(), "a b".into())]), "export PBT_SEED='a b'; ");
        let unknown = JobInfo { blocked: None, env: vec![("SECRET".into(), "x".into())], ..JobInfo::default() };
        assert_eq!(
            replay_env("ci", "ci.yml", "test", Some(&unknown), Some(&entry)),
            Err("it sets SECRET, which explain-red doesn't know".into())
        );
        let expr = JobInfo { blocked: None, env: vec![("PBT_SEED".into(), "${{ github.sha }}".into())], ..JobInfo::default() };
        assert_eq!(replay_env("ci", "ci.yml", "test", Some(&expr), Some(&entry)), Err("its PBT_SEED is an expression".into()));
        assert_eq!(replay_env("ci", "ci.yml", "test (windows)", None, None), Err("explain-red doesn't rerun ci/test (windows)".into()));
        assert_eq!(replay_env("ci", "ci.yml", "test", None, Some(&entry)), Err("no job test in ci.yml".into()));
        let bad_name = JobInfo { blocked: None, env: vec![("BAD-NAME".into(), "x".into())], ..JobInfo::default() };
        let entry_bad = ReplaySettings { job: "ci/test".into(), copy: vec!["BAD-NAME".into()], ignore: Vec::new() };
        assert_eq!(
            replay_env("ci", "ci.yml", "test", Some(&bad_name), Some(&entry_bad)),
            Err("its BAD-NAME is not a name a shell can export".into())
        );
        let blocked = JobInfo { blocked: Some("it builds with features".into()), env: Vec::new(), ..JobInfo::default() };
        assert_eq!(replay_env("ci", "ci.yml", "test", Some(&blocked), Some(&entry)), Err("it builds with features".into()));
        // No entry wins over a blocked job, as in the script.
        assert_eq!(replay_env("ci", "ci.yml", "integration", Some(&blocked), None), Err("explain-red doesn't rerun ci/integration".into()));
    }

    /// #122: a step was rerun without its own `env:`, passed, and the failure was called flaky.
    #[test]
    fn a_steps_own_env_is_used_or_the_reason_it_is_inferred() {
        let entry = ReplaySettings { job: "ci/test".into(), copy: vec![], ignore: vec!["EVENT".into()] };
        let pairs = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<Vec<_>>();
        let step = |called: Option<&str>, env: Option<&[(&str, &str)]>| StepInfo { called: called.map(str::to_owned), env: env.map(pairs) };
        let job = pairs(&[("MODE", "job"), ("EVENT", "job"), ("SEED", "1")]);
        let run =
            |steps: Vec<StepInfo>| step_env(job.clone(), "Run scripts/a.sh", Some(&JobInfo { steps, ..JobInfo::default() }), Some(&entry));
        let name = Some("Run scripts/a.sh");
        // The step's value wins over the job's, and another step's says nothing.
        let other = || step(Some("other"), Some(&[("X", "${{ github.sha }}")]));
        assert_eq!(
            run(vec![other(), step(name, Some(&[("MODE", "strict")]))]),
            Ok(pairs(&[("EVENT", "job"), ("SEED", "1"), ("MODE", "strict")]))
        );
        assert_eq!(run(vec![other(), step(name, Some(&[]))]), Ok(job.clone()));
        // An ignored expression leaves out the job's value too.
        assert_eq!(run(vec![step(name, Some(&[("EVENT", "${{ github.event_name }}")]))]), Ok(pairs(&[("MODE", "job"), ("SEED", "1")])));
        for (steps, why) in [
            (vec![step(name, Some(&[("MODE", "a ${{ github.sha }}")]))], "sets MODE to an expression, so its environment isn't known"),
            (vec![step(name, Some(&[("BAD-NAME", "x")]))], "is not a name a shell can export"),
            (vec![step(name, None)], "can't be read"),
            (vec![step(name, Some(&[])), step(name, Some(&[("A", "1")]))], "two of its steps"),
            (vec![step(None, Some(&[("A", "1")]))], "can't be told"),
            (vec![step(None, None)], "can't be told"),
            (vec![other()], "can't be told"),
        ] {
            let err = run(steps).expect_err(why);
            assert!(err.contains(why), "{err}");
        }
        // Where no step sets any, it doesn't matter which one failed.
        assert_eq!(run(vec![step(None, Some(&[])), step(Some("other"), Some(&[]))]), Ok(job.clone()));
        assert_eq!(run(vec![]), Ok(job.clone()));
    }

    #[test]
    fn a_report_is_capped_on_a_char_boundary_with_no_mention_left() {
        // 59,999 ascii bytes, then a two-byte character straddling the cap: the cap backs off.
        let mut text = "a".repeat(59_999);
        text.push('é');
        text.push_str("tail");
        let out = sanitized_report(&text, "success", None);
        assert_eq!(out.len(), 59_999);
        assert!(out.is_char_boundary(out.len()) && !out.ends_with('é'), "{}", out.len());
        assert_eq!(sanitized_report("by @someone @@", "success", None), "by @\u{200b}someone @\u{200b}@\u{200b}");
        assert_eq!(sanitized_report("x", "success", Some("https://example.invalid/runs/1")), "x");
        assert_eq!(
            sanitized_report("x", "failure", Some("https://example.invalid/runs/1")),
            "x\nThe explain-red job ended failure: https://example.invalid/runs/1.\n"
        );
        assert_eq!(sanitized_report("x", "cancelled", None), "x\nThe explain-red job ended cancelled.\n");
        assert_eq!(sanitized_report("x", "failure", Some("")), "x\nThe explain-red job ended failure.\n");
        // The added line is sanitized too, as the script's whole output was.
        assert_eq!(
            sanitized_report("x", "failure", Some("https://example.invalid/@all")),
            "x\nThe explain-red job ended failure: https://example.invalid/@\u{200b}all.\n"
        );
    }

    #[test]
    fn the_last_verdict_marker_wins_and_there_may_be_none() {
        assert_eq!(verdict_marker("no marker here"), None);
        assert_eq!(
            verdict_marker("<!-- explain-red verdict: CI culprit abc -->"),
            Some("<!-- explain-red verdict: CI culprit abc -->".into())
        );
        let two = "one <!-- explain-red verdict: CI a -->\ntwo <!-- explain-red verdict: CI b -->\n<!-- explain-red verdict: CI c -->\n";
        assert_eq!(verdict_marker(two), Some("<!-- explain-red verdict: CI c -->".into()));
        assert_eq!(verdict_marker("<!-- explain-red verdict: CI unclosed"), None);
    }

    #[test]
    fn the_red_line_names_what_is_red() {
        assert_eq!(red_line("CI,Hosts"), "Red on main now: CI,Hosts. The issue closes when they pass.");
    }

    #[test]
    fn a_verdict_is_said_only_by_the_body_or_the_bots_comments() {
        let marker = "<!-- explain-red verdict: CI culprit abc -->";
        let human = vec![format!("see {marker}")];
        assert!(said_contains(&format!("body {marker}"), &[], marker));
        assert!(said_contains("body", &human, marker), "the caller passes only the bot's comments");
        assert!(!said_contains("body", &human, ""));
        assert!(!said_contains("body", &human, "<!-- explain-red verdict: CI other -->"));
    }

    #[test]
    fn pick_latest_filters_before_the_first_run_of_each_event() {
        let run =
            |created_at: &str, conclusion: &str, id: u64| LatestRun { created_at: created_at.into(), conclusion: conclusion.into(), id };
        let not_ignored = |r: &LatestRun| r.conclusion != "cancelled" && r.conclusion != "skipped";
        // The cancelled newest push run does not count; the schedule's success is newer than the
        // push failure that remains.
        let events = vec![
            vec![run("2026-12-06T00:00:00Z", "cancelled", 9), run("2026-12-05T00:00:00Z", "failure", 1)],
            vec![run("2026-12-05T12:00:00Z", "success", 2)],
        ];
        assert_eq!(pick_latest(&events, not_ignored), Some(run("2026-12-05T12:00:00Z", "success", 2)));
        // Only failures count for staleness, so a newer startup failure is passed over.
        let events = vec![vec![run("2026-12-07T00:00:00Z", "startup_failure", 6), run("2026-12-05T00:00:00Z", "failure", 1)], vec![]];
        assert_eq!(pick_latest(&events, |r: &LatestRun| r.conclusion == "failure"), Some(run("2026-12-05T00:00:00Z", "failure", 1)));
        assert_eq!(pick_latest(&[vec![], vec![]], not_ignored), None);
        // Reverse lexical ``sort -r`` on the printed line: conclusion before id, and the id as
        // text, so 9 beats 10 at the same moment and conclusion.
        let events = vec![vec![run("2026-12-05T00:00:00Z", "success", 10)], vec![run("2026-12-05T00:00:00Z", "failure", 9)]];
        assert_eq!(pick_latest(&events, not_ignored).expect("a run").conclusion, "success");
        let events = vec![vec![run("2026-12-05T00:00:00Z", "failure", 10)], vec![run("2026-12-05T00:00:00Z", "failure", 9)]];
        assert_eq!(pick_latest(&events, not_ignored).expect("a run").id, 9);
    }
}
