//! Which checks a set of changed paths needs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::globs::{Globs, Search};

/// What a config says, before it is checked. [`Config::new`] takes it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Settings {
    /// Paths that need every check. `*` stops at `/`, and `**` doesn't.
    #[serde(default)]
    pub full: Vec<String>,
    /// Paths known to need no check beyond the ones that always run.
    #[serde(default)]
    pub nothing: Vec<String>,
    /// Refuse a file that no pattern covers, where otherwise every check would run. [`Config::plan`] doesn't refuse
    /// anything: ask [`Config::covers`].
    #[serde(default)]
    pub strict: bool,
    /// Jobs that read workflow files themselves, so a change to a workflow is always an input of theirs.
    /// [`Config::plan`] and [`Config::plan_with_contents`] ignore it: the command uses it when it scopes a
    /// workflow change to the jobs whose blocks it touches.
    #[serde(default)]
    pub workflow_readers: Vec<String>,
    /// Jobs the `explain` command may rerun, and the job-level `env:` their workflow may set.
    /// [`Config::plan`] and [`Config::plan_with_contents`] ignore it.
    #[serde(default)]
    pub replay: Vec<ReplaySettings>,
    /// The checks by name. Empty until [`Config::new`] refuses a config with none, so a config
    /// naming only a `replay` table can still be read and validated on its own.
    #[serde(default)]
    pub check: BTreeMap<String, CheckSettings>,
}

/// One job `explain` may rerun: `<workflow-file-stem>/<job-id>`, such as `ci/test`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaySettings {
    /// `<workflow-file-stem>/<job-id>`, such as `ci/test`.
    pub job: String,
    /// Job-level `env:` keys copied into the rerun, when their value is a plain literal.
    #[serde(default)]
    pub copy: Vec<String>,
    /// Job-level `env:` keys the rerun may leave out.
    #[serde(default)]
    pub ignore: Vec<String>,
}

/// When a check runs: always, or for the paths and crates it names, or for what a changed file contains.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CheckSettings {
    /// For every change. Then `paths`, `crates`, `contains` and `kani` must be empty.
    #[serde(default)]
    pub always: bool,
    /// A `kani` check: it runs for every crate with Kani harnesses when one of `paths` changed, and only for a
    /// harness crate when a file under its `src/` changed. Then `always`, `crates` and `contains` must be empty;
    /// `paths` may be empty too, and then only the second rule runs it. At most one check may set it, so a crate
    /// gaining its first harness can never lose the check. [`Config::plan_with_contents_and_kani`] takes the
    /// harness crates; [`Config::plan`] has no checkout to find them in, so it runs this check whenever a `paths`
    /// change or a `crates/…/src/…` or `apps/…/src/…` change could need it.
    #[serde(default)]
    pub kani: bool,
    /// When one of these paths changed.
    #[serde(default)]
    pub paths: Vec<String>,
    /// When one of these crates of the workspace changed, or one that they build from.
    #[serde(default)]
    pub crates: Vec<String>,
    /// Also when a changed file's contents hold one of these substrings (literal, not a pattern). This is an
    /// additional, independent trigger: it is not gated by `paths`, so a check such as loom's is
    /// `paths = ["Cargo.lock"]` with `contains = ["cfg(loom)", "[target.'cfg(loom)'.dev-dependencies]"]` --
    /// the lockfile runs it, and so does any changed file holding a needle. `contains` covers no path, for
    /// `strict` or [`Config::covers`], and stops no file from running everything. [`Config::plan`] cannot
    /// see contents, so a `contains` check runs there; [`Config::plan_with_contents`] runs it only when a
    /// changed file holds a needle, or when one can't be read.
    #[serde(default)]
    pub contains: Vec<String>,
    /// Jobs whose evidence can stand in for this check when it was planned and skipped: see
    /// [`judge_with_evidence`](crate::judge_with_evidence). [`Config::plan`] ignores it, as it can't tell whether the change
    /// itself wrote this: only [`Config::accept_evidence`] puts it in a plan.
    #[serde(default)]
    pub satisfied_by: Vec<String>,
}

impl Settings {
    /// Reads them from TOML, as in a `ci-verdict.toml`.
    pub fn parse(text: &str) -> Result<Self, Error> {
        toml::from_str(text).map_err(|e| Error(e.to_string()))
    }

    /// Refuses a `replay` entry with an empty or repeated `job`, and settings of more than
    /// 1000 entries or 64 kB of entries, `replay` entries counted. Unlike
    /// [`Config::new`] this asks for no checks, so it can judge the `replay` table of a config
    /// on its own, as `explain` does.
    pub fn validate(&self) -> Result<(), Error> {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for entry in &self.replay {
            if entry.job.is_empty() {
                return Err(Error("a `replay` entry has an empty `job`".into()));
            }
            if !seen.insert(entry.job.as_str()) {
                return Err(Error(format!("`replay` job `{}` is given twice", entry.job)));
            }
        }
        let (mut count, mut size) = (0_usize, 0_usize);
        let mut add = |text: &String| {
            count += 1;
            size += text.len();
        };
        for text in &self.full {
            add(text);
        }
        for text in &self.nothing {
            add(text);
        }
        for (name, check) in &self.check {
            add(name);
            for text in check.paths.iter().chain(&check.crates).chain(&check.contains).chain(&check.satisfied_by) {
                add(text);
            }
        }
        for text in &self.workflow_readers {
            add(text);
        }
        for entry in &self.replay {
            add(&entry.job);
            for text in entry.copy.iter().chain(&entry.ignore) {
                add(text);
            }
        }
        if count > MAX_ENTRIES {
            return Err(Error(format!("more than {MAX_ENTRIES} checks, patterns, crates and replay entries")));
        }
        if size > MAX_CONFIG {
            return Err(Error(format!("the patterns and names have more than {MAX_CONFIG} bytes")));
        }
        Ok(())
    }
}

/// Names and patterns of a whole config, in bytes. A large one takes long to compile.
const MAX_CONFIG: usize = 64 * 1024;
/// Patterns and checks in a config.
const MAX_ENTRIES: usize = 1000;
/// What a command may spend looking at paths, in steps of [`Search`]: this many, and [`STEPS_PER_BYTE`] for each byte
/// of the paths, at most [`MAX_STEPS`].
const BASE_STEPS: usize = 10_000_000;
/// A config of 1,000 patterns that each start with `**/` takes about 3,400 a byte.
const STEPS_PER_BYTE: usize = 4096;
/// At most about half a second on an Apple M3 Max (2026-12-22), so that a runner half as fast still answers in about one.
const MAX_STEPS: usize = 128_000_000;
/// How much of a path a reason shows, in characters.
const MAX_SHOWN: usize = 200;

/// What a pattern is for.
#[derive(Clone, Copy, Debug)]
enum Use {
    Full,
    Nothing,
    /// The check with this place in the list.
    Check(usize),
}

/// Paths from the top of the repository, each with all that is below it.
#[derive(Debug, Default)]
struct Folders(BTreeSet<PathBuf>);

impl Folders {
    fn have(&self, path: &str) -> bool {
        // A submodule changes under its own name, not that of a folder in it.
        self.0.iter().any(|f| Path::new(path).starts_with(f) || f.starts_with(path))
    }
}

/// The rules that say which checks a path needs.
#[derive(Debug)]
pub struct Config {
    globs: Globs,
    /// For each pattern.
    uses: Vec<Use>,
    /// For each check that names crates, by its place in the list.
    folders: Vec<(usize, Folders)>,
    strict: bool,
    /// Whether each always runs.
    checks: BTreeMap<String, bool>,
    /// The substrings each check also looks for, by its place in the list.
    contains: Vec<Vec<String>>,
    /// The place of the `kani` check, if there is one.
    kani: Option<usize>,
    /// The jobs whose evidence each check accepts, for those that do.
    satisfied_by: BTreeMap<String, Vec<String>>,
    replay: Vec<ReplaySettings>,
}

/// What each check has to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Plan {
    /// Every check of the config, by name.
    pub checks: BTreeMap<String, Check>,
}

/// What a check has to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Check {
    /// Whether it has to run.
    pub run: bool,
    /// Why, for people. It can hold a path from the change.
    pub why: String,
    /// The jobs whose evidence can stand in for it. Empty unless [`Config::accept_evidence`] was asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub satisfied_by: Vec<String>,
}

impl Check {
    fn new(run: bool, why: String) -> Self {
        Self { run, why, satisfied_by: Vec::new() }
    }
}

impl Config {
    /// Checks the settings. A check that names crates is an error here: which folders they are is only known with a
    /// checkout, see [`Config::with_crates`].
    pub fn new(settings: Settings) -> Result<Self, Error> {
        Self::with_crates(settings, |check, _| {
            Err(Error(format!("check `{check}`: `crates` needs a checkout to find their folders in, and there is none")))
        })
    }

    /// [`Config::new`] on TOML.
    pub fn parse(text: &str) -> Result<Self, Error> {
        Self::new(Settings::parse(text)?)
    }

    /// [`Config::new`], and `find` says for each check that names crates which folders and files it needs, from the top of
    /// the repository. It is given the name of the check and the crates. An empty path is all of the repository. No path at all is an error, and
    /// so is one that can't match, such as `./a` or `/a`.
    pub fn with_crates<E: From<Error>>(
        settings: Settings,
        mut find: impl FnMut(&str, &[String]) -> Result<Vec<PathBuf>, E>,
    ) -> Result<Self, E> {
        limit(&settings)?;
        no_negation(&settings.full, "`full`")?;
        no_negation(&settings.nothing, "`nothing`")?;
        let patterns = |list: &[String], to: Use| list.iter().map(|p| (p.clone(), to)).collect::<Vec<_>>();
        let mut all = patterns(&settings.full, Use::Full);
        all.extend(patterns(&settings.nothing, Use::Nothing));
        let (mut checks, mut folders, mut contains, mut kani) = (BTreeMap::new(), Vec::new(), Vec::new(), None);
        let mut satisfied_by = BTreeMap::new();
        for (place, (name, c)) in settings.check.into_iter().enumerate() {
            if c.always == (!c.paths.is_empty() || !c.crates.is_empty() || !c.contains.is_empty() || c.kani) {
                return Err(Error(format!("check `{name}`: set either `paths`, `crates` and/or `contains`, or `always = true`")).into());
            }
            no_negation(&c.paths, &format!("check `{name}`: `paths`"))?;
            if c.kani {
                if !c.crates.is_empty() || !c.contains.is_empty() {
                    return Err(Error(format!("check `{name}`: `kani` uses `paths`, so it can't also set `crates` or `contains`")).into());
                }
                if kani.is_some() {
                    return Err(Error(format!("check `{name}`: `kani = true` is set twice; at most one check may have it")).into());
                }
                kani = Some(place);
            }
            // An empty substring is in every text, so it would run the check for any change that has a file.
            if c.contains.iter().any(String::is_empty) {
                return Err(Error(format!("check `{name}`: `contains` has an empty substring, which is in every file")).into());
            }
            if c.satisfied_by.iter().any(|job| job.is_empty() || *job == name) {
                return Err(Error(format!("check `{name}`: `satisfied_by` names jobs other than the check's own, by their ids")).into());
            }
            if !c.satisfied_by.is_empty() {
                satisfied_by.insert(name.clone(), c.satisfied_by);
            }
            contains.push(c.contains.clone());
            if !c.crates.is_empty() {
                let found = find(&name, &c.crates)?;
                if found.is_empty() {
                    return Err(Error(format!("check `{name}`: no folders for its crates, so it would never run")).into());
                }
                if let Some(odd) = found.iter().find(|f| f.components().any(|c| !matches!(c, Component::Normal(_)))) {
                    let odd = odd.display();
                    return Err(Error(format!("check `{name}`: `{odd}` isn't a path from the top, so it would never match")).into());
                }
                folders.push((place, Folders(found.into_iter().collect())));
            }
            all.extend(patterns(&c.paths, Use::Check(place)));
            checks.insert(name, c.always);
        }
        let globs = Globs::new(all.iter().map(|(pattern, _)| pattern))?;
        Ok(Self {
            globs,
            uses: all.into_iter().map(|(_, to)| to).collect(),
            folders,
            strict: settings.strict,
            checks,
            contains,
            kani,
            satisfied_by,
            replay: settings.replay,
        })
    }

    /// The jobs `explain` may rerun, as the config named them.
    pub fn replay(&self) -> &[ReplaySettings] {
        &self.replay
    }

    /// The names of the checks, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.checks.keys().map(String::as_str)
    }

    /// Whether a file that no pattern covers is to be refused.
    pub fn strict(&self) -> bool {
        self.strict
    }

    /// Whether the config has a `kani` check.
    pub fn has_kani(&self) -> bool {
        self.kani.is_some()
    }

    /// Every check runs, without looking at any path.
    pub fn all(&self, why: &str) -> Plan {
        Plan { checks: self.checks.keys().map(|name| (name.clone(), Check::new(true, why.into()))).collect() }
    }

    /// Lets the jobs that `satisfied_by` names stand in for the checks of `plan`. Only for a change that is known to leave
    /// the config as it is: one that writes its own `satisfied_by` could wave itself through.
    pub fn accept_evidence(&self, plan: &mut Plan) {
        for (name, jobs) in &self.satisfied_by {
            if let Some(check) = plan.checks.get_mut(name) {
                check.satisfied_by.clone_from(jobs);
            }
        }
    }

    /// Only the checks that always run, each with `why` -- for a change that, once what is not an input of
    /// the job being asked is set aside, leaves nothing for the other checks.
    pub fn only_always(&self, why: &str) -> Plan {
        Plan { checks: self.checks.iter().map(|(name, always)| (name.clone(), Check::new(*always, why.into()))).collect() }
    }

    /// Whether a pattern covers `path`. A check that always runs has none, and none covers a path that takes too many steps.
    /// For many paths, ask [`Steps::covers`]: each call here has steps of its own.
    pub fn covers(&self, path: &str) -> bool {
        self.steps(std::slice::from_ref(&path)).covers(path).unwrap_or(false)
    }

    /// The steps for looking at `paths`, for all the plans and [`Steps::covers`] of one command together: 10 million, and
    /// 4096 for each byte of the paths, at most 128 million. Past them every plan runs everything.
    pub fn steps<P: AsRef<str>>(&self, paths: &[P]) -> Steps<'_> {
        let mut steps = Steps { config: self, search: self.globs.search(0), granted: 0 };
        steps.grant(BASE_STEPS);
        steps.more(paths);
        steps
    }

    /// Which checks the change of these paths needs. They are from the top of the repository, with `/`, and both names of a
    /// renamed file are in the list.
    ///
    /// In doubt everything runs: without any path, for a path that nothing covers or that git wouldn't write like this, such as
    /// `./a`, and for a change that takes too many steps to look at. Each byte of a path takes one for each place in the
    /// patterns that it can still be at. A backslash is part of a name, as it is for git.
    ///
    /// Paths alone can't tell whether a changed file contains a check's `contains` substrings, so such a check
    /// runs here: [`Config::plan_with_contents`] is the one that can leave it out.
    pub fn plan(&self, changed: &[String]) -> Plan {
        self.steps(changed).plan(changed)
    }

    /// [`Config::plan`], with the contents of the changed files: `read` gives a changed path's text, or
    /// `None` when it is unknown, unreadable, too large to give or only a Git LFS pointer. A `contains` check then runs when a
    /// changed file's text holds one of its substrings, and also when any changed file's text is unknown --
    /// unknown never proves absence. A file read as `Some("")`, such as a deleted one, holds nothing.
    ///
    /// A `kani` check has no file contents to look for: without the harness crates, which only a checkout
    /// knows, it runs whenever one of its `paths` changed or a `crates/…/src/…` or `apps/…/src/…` file
    /// changed, or a folder on the way there as a path of its own (`crates/m`, a submodule), since each could need it.
    pub fn plan_with_contents(&self, changed: &[String], read: &dyn Fn(&str) -> Option<String>) -> Plan {
        self.steps(changed).plan_with_contents(changed, read)
    }

    /// [`Config::plan_with_contents`], with the crates that have Kani harnesses, in the order to run them
    /// in. The `kani` check then runs for every one of them when one of its `paths` changed, and only for
    /// its own crate when a file under a harness crate's `src/` changed, or the crate's folder or its `src` as a path of its
    /// own, as git names a submodule. With no harness crates it only
    /// runs where everything does. Everything else is as in [`Config::plan_with_contents`].
    pub fn plan_with_contents_and_kani(
        &self,
        changed: &[String],
        read: &dyn Fn(&str) -> Option<String>,
        harness_crates: &[String],
    ) -> Plan {
        self.steps(changed).plan_with_contents_and_kani(changed, read, harness_crates)
    }

    /// The crates with Kani harnesses that `changed` needs, each once: every one of `harness_crates`, in that order, when a
    /// path matches the `kani` check's `paths` or when [`Config::plan`] would run everything, whatever the reason; else
    /// each harness crate with a changed file under its `src/`, or whose folder or `src` is itself a path, as git names a
    /// submodule that moved, in the order of the paths. So where the `kani` check of
    /// [`Config::plan_with_contents_and_kani`] runs for the same paths and harness crates, this names at least one, if there
    /// is any. Without a `kani` check, only its `paths` are missing.
    pub fn kani_crates(&self, changed: &[String], harness_crates: &[String]) -> Vec<String> {
        self.steps(changed).kani_crates(changed, harness_crates)
    }

    /// What the `kani` check does for a change whose first trigger path is `trigger`, with harness
    /// crates `harness` known, or unknown when it is `None`.
    fn kani_outcome(trigger: Option<&str>, changed: &[String], harness: Option<&[String]>) -> (bool, String) {
        match harness {
            Some(crates) => match trigger {
                Some(path) if crates.is_empty() => (false, format!("{} changed, but no crate has Kani harnesses", shown(path))),
                Some(path) => (true, format!("{} changed, so every crate with Kani harnesses runs: {}", shown(path), crates.join(" "))),
                None => match changed.iter().find(|path| !own_kani_crates(std::slice::from_ref(*path), crates).is_empty()) {
                    Some(path) => {
                        let own = own_kani_crates(changed, crates).join(" ");
                        (true, format!("{} changed, in a crate with Kani harnesses: {own}", shown(path)))
                    }
                    None => (false, "no changed file needs it".into()),
                },
            },
            None => match trigger {
                Some(path) => (
                    true,
                    format!("{} changed, but whether Kani harnesses are needed isn't known without a checkout, so it runs", shown(path)),
                ),
                None => match changed.iter().find(|path| kani_place(path).is_some()) {
                    Some(path) => (
                        true,
                        format!(
                            "{} changed, but whether it is in a crate with Kani harnesses isn't known without a checkout, so it runs",
                            shown(path)
                        ),
                    ),
                    None => (false, "no changed file needs it".into()),
                },
            },
        }
    }

    /// The first of these paths that needs each check, by its place in the list, or why everything runs. A plan and the
    /// list of Kani crates both ask here, so that they agree.
    fn look<'p>(&self, search: &mut Search<'_>, changed: &'p [String]) -> Result<Vec<Option<&'p String>>, String> {
        if changed.is_empty() {
            return Err("no changed files found, so everything runs".into());
        }
        let mut unknown = None;
        let mut first = vec![None; self.checks.len()];
        for path in changed {
            if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
                return Err(format!("{} isn't a path as git writes it, so everything runs", shown(path)));
            }
            let Some(found) = search.find(path) else {
                return Err("the change takes too long to look at, so everything runs".into());
            };
            let mut known = !found.is_empty();
            for &pattern in found {
                match self.uses[pattern] {
                    Use::Full => return Err(format!("{} needs every check", shown(path))),
                    Use::Nothing => {}
                    Use::Check(place) => _ = first[place].get_or_insert(path),
                }
            }
            for (place, folders) in &self.folders {
                if folders.have(path) {
                    known = true;
                    first[*place].get_or_insert(path);
                }
            }
            if !known {
                unknown.get_or_insert(path);
            }
        }
        match unknown {
            Some(path) => Err(format!("nothing in the config covers {}, so everything runs", shown(path))),
            None => Ok(first),
        }
    }

    fn plan_inner(
        &self,
        search: &mut Search<'_>,
        changed: &[String],
        read: &dyn Fn(&str) -> Option<String>,
        harness: Option<&[String]>,
    ) -> Plan {
        let first = match self.look(search, changed) {
            Ok(first) => first,
            Err(why) => return self.all(&why),
        };
        // What a changed file contains, for the checks that haven't run yet. The reader is called per
        // check and file and its text dropped straight away, so a caller handing over file contents
        // bounds the memory here by one file, however many files changed.
        let mut holds: Vec<Option<String>> = vec![None; self.checks.len()];
        for (place, needles) in self.contains.iter().enumerate() {
            if needles.is_empty() || first[place].is_some() || self.checks.values().nth(place) == Some(&true) {
                continue;
            }
            let (mut found, mut unreadable): (Option<(&String, &String)>, Option<&String>) = (None, None);
            'files: for path in changed {
                match read(path) {
                    None => {
                        let _ = unreadable.get_or_insert(path);
                    }
                    Some(text) if !text.is_empty() => {
                        for needle in needles {
                            if text.contains(needle.as_str()) {
                                found = Some((path, needle));
                                break 'files;
                            }
                        }
                    }
                    Some(_) => {}
                }
            }
            holds[place] = match found {
                Some((path, needle)) => Some(format!("{} contains `{}`", shown(path), shown(needle))),
                None => unreadable.map(|path| {
                    format!(
                        "can't read {}, so it runs: whether a changed file contains `{}`, which paths alone can't tell",
                        shown(path),
                        shown(&needles[0])
                    )
                }),
            };
        }
        let mut checks = BTreeMap::new();
        for (place, (((name, always), first), held)) in self.checks.iter().zip(first).zip(holds).enumerate() {
            let (run, why) = match first {
                _ if *always => (true, "always runs".into()),
                _ if self.kani == Some(place) => Self::kani_outcome(first.map(String::as_str), changed, harness),
                Some(path) => (true, format!("{} changed", shown(path))),
                None => match held {
                    Some(why) => (true, why),
                    None => (false, "no changed file needs it".into()),
                },
            };
            checks.insert(name.clone(), Check::new(run, why));
        }
        Plan { checks }
    }
}

/// The steps that one command may spend looking at paths, from [`Config::steps`]. They are for all its plans and
/// [`Steps::covers`] together, so neither a config nor many paths can make each path cost the whole budget again; once
/// they ran out, every plan runs everything.
pub struct Steps<'a> {
    config: &'a Config,
    search: Search<'a>,
    granted: usize,
}

impl std::fmt::Debug for Steps<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Steps").field("granted", &self.granted).finish_non_exhaustive()
    }
}

impl Steps<'_> {
    /// Steps for more paths than those [`Config::steps`] was given, such as every file of the repository, within the
    /// same limit.
    pub fn more<P: AsRef<str>>(&mut self, paths: &[P]) {
        for path in paths {
            self.grant(path.as_ref().len().saturating_add(1).saturating_mul(STEPS_PER_BYTE));
        }
    }

    fn grant(&mut self, steps: usize) {
        let steps = steps.min(MAX_STEPS.saturating_sub(self.granted));
        self.granted = self.granted.saturating_add(steps);
        self.search.grant(steps);
    }

    /// [`Config::covers`], or `None` once the steps ran out.
    pub fn covers(&mut self, path: &str) -> Option<bool> {
        let found = !self.search.find(path)?.is_empty();
        Some(found || self.config.folders.iter().any(|(_, folders)| folders.have(path)))
    }

    /// [`Config::plan`].
    pub fn plan(&mut self, changed: &[String]) -> Plan {
        self.plan_with_contents(changed, &|_| None)
    }

    /// [`Config::plan_with_contents`].
    pub fn plan_with_contents(&mut self, changed: &[String], read: &dyn Fn(&str) -> Option<String>) -> Plan {
        self.config.plan_inner(&mut self.search, changed, read, None)
    }

    /// [`Config::plan_with_contents_and_kani`].
    pub fn plan_with_contents_and_kani(
        &mut self,
        changed: &[String],
        read: &dyn Fn(&str) -> Option<String>,
        harness_crates: &[String],
    ) -> Plan {
        self.config.plan_inner(&mut self.search, changed, read, Some(harness_crates))
    }

    /// [`Config::kani_crates`].
    pub fn kani_crates(&mut self, changed: &[String], harness_crates: &[String]) -> Vec<String> {
        match self.config.look(&mut self.search, changed) {
            Ok(first) if self.config.kani.is_none_or(|place| first[place].is_none()) => own_kani_crates(changed, harness_crates),
            _ => {
                let mut every = Vec::new();
                for name in harness_crates {
                    push_unique(&mut every, name);
                }
                every
            }
        }
    }
}

/// Refuses a pattern that starts with `!`. In GitHub's `paths:` and in `.gitignore` it takes files away; here it would be
/// a name that starts with `!`, so it would match nothing, and the files it was meant to keep would skip their checks.
fn no_negation(patterns: &[String], whose: &str) -> Result<(), Error> {
    match patterns.iter().find(|p| p.starts_with('!')) {
        Some(p) => Err(Error(format!(
            "{whose} has `{p}`, which starts with `!`: a pattern adds a check and never takes one away, so nothing here \
             excludes files. For a name that starts with `!`, write `\\!`"
        ))),
        None => Ok(()),
    }
}

/// Where a changed path can touch a Kani harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KaniPlace<'a> {
    /// In the `src/` of this crate, or in all of it.
    Crate(&'a str),
    /// In any crate: the path is `crates` or `apps` itself.
    Any,
}

/// Where `path` can touch a harness: `crates/<crate>/src/…` or `apps/<crate>/src/…`, and each folder on the way there. Git
/// names a changed folder only when it is a submodule or a link, and then not the files in it.
fn kani_place(path: &str) -> Option<KaniPlace<'_>> {
    let (top, rest) = path.split_once('/').unwrap_or((path, ""));
    if !["crates", "apps"].contains(&top) {
        return None;
    }
    let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
    match (name, tail) {
        ("", "") => Some(KaniPlace::Any),
        ("", _) => None,
        (_, "" | "src") => Some(KaniPlace::Crate(name)),
        _ => tail.starts_with("src/").then_some(KaniPlace::Crate(name)),
    }
}

/// Those of `harness_crates` that one of these paths can touch a harness of, each once, in the order of the paths.
fn own_kani_crates(changed: &[String], harness_crates: &[String]) -> Vec<String> {
    let mut own = Vec::new();
    for place in changed.iter().filter_map(|path| kani_place(path)) {
        for name in harness_crates.iter().filter(|name| place == KaniPlace::Any || place == KaniPlace::Crate(name)) {
            push_unique(&mut own, name);
        }
    }
    own
}

/// Adds `name` to `names` unless it is already there.
fn push_unique(names: &mut Vec<String>, name: &str) {
    if !names.iter().any(|held| held == name) {
        names.push(name.to_owned());
    }
}

/// Each check repeats the path, so a long one is cut.
fn shown(path: &str) -> String {
    match path.char_indices().nth(MAX_SHOWN) {
        Some((end, _)) => format!("{}…", &path[..end]),
        None => path.to_owned(),
    }
}

/// Refuses what would take long to compile.
fn limit(settings: &Settings) -> Result<(), Error> {
    if settings.check.is_empty() {
        return Err(Error("no checks".into()));
    }
    settings.validate()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "full = ['.github/**']\nnothing = ['docs/**', '*.md']\n\
        [check.rust]\npaths = ['**/*.rs', 'Cargo.lock']\n[check.deny]\npaths = ['Cargo.lock']\n[check.typos]\nalways = true\n";

    /// The checks that run, and the reason given for `rust`.
    fn plan(changed: &[&str]) -> (Vec<String>, String) {
        let changed: Vec<String> = changed.iter().map(|p| (*p).to_owned()).collect();
        let plan = Config::parse(CONFIG).unwrap().plan(&changed);
        let why = plan.checks["rust"].why.clone();
        (plan.checks.into_iter().filter(|(_, c)| c.run).map(|(name, _)| name).collect(), why)
    }

    #[test]
    fn a_check_runs_when_one_of_its_paths_changed() {
        assert_eq!(plan(&["src/a.rs"]), (vec!["rust".into(), "typos".into()], "src/a.rs changed".into()));
        assert_eq!(plan(&["README.md", "docs/a/b.md"]).0, ["typos"]);
        assert_eq!(plan(&["README.md", "Cargo.lock"]).0, ["deny", "rust", "typos"]);
        // `nothing` doesn't take a path from the check that names it.
        assert_eq!(plan(&["docs/example.rs"]).0, ["rust", "typos"]);
    }

    #[test]
    fn in_doubt_everything_runs() {
        let all = ["deny", "rust", "typos"];
        assert_eq!(plan(&[".github/workflows/ci.yml"]).0, all);
        assert_eq!(
            plan(&["README.md", "new/thing.bin"]),
            (all.map(str::to_owned).to_vec(), "nothing in the config covers new/thing.bin, so everything runs".into())
        );
        assert_eq!(plan(&[]).0, all);
    }

    #[test]
    fn a_path_is_covered_by_any_pattern_but_not_by_a_check_that_always_runs() {
        let config = Config::parse(CONFIG).unwrap();
        assert!([".github/workflows/ci.yml", "README.md", "docs/a/b", "a/b.rs", "Cargo.lock"].iter().all(|p| config.covers(p)));
        assert!(!config.covers("new/thing.bin") && !config.covers("docs"));
        assert!(!config.strict() && Config::parse(&format!("strict = true\n{CONFIG}")).unwrap().strict());
    }

    #[test]
    fn all_runs_every_check_and_says_why() {
        let plan = Config::parse(CONFIG).unwrap().all("--all was given");
        assert_eq!(plan.checks.keys().collect::<Vec<_>>(), ["deny", "rust", "typos"]);
        assert!(plan.checks.values().all(|c| c.run && c.why == "--all was given"));
    }

    #[test]
    fn a_pattern_that_starts_with_a_bang_is_refused() {
        // The issue's config: `!docs/api/**` would have matched nothing, and `docs/api/spec.yml` skipped every check.
        for (config, whose) in [
            ("nothing = ['docs/**', '!docs/api/**', '*.md']\n[check.api]\npaths = ['api/**']\n", "`nothing` has `!docs/api/**`"),
            ("full = ['!ci/**']\n[check.a]\npaths = ['a/**']\n", "`full` has `!ci/**`"),
            ("[check.api]\npaths = ['!docs/**', 'api/**']\n", "check `api`: `paths` has `!docs/**`"),
            ("[check.k]\nkani = true\npaths = ['!x']\n", "check `k`: `paths` has `!x`"),
        ] {
            let err = Config::parse(config).expect_err(config).to_string();
            assert!(err.contains(whose) && err.contains("never takes one away") && err.contains("`\\!`"), "{err}");
        }
        // A `!` later in a pattern, a `contains` needle and an escaped `!` are no negation.
        let config = Config::parse("nothing = ['\\!odd/**', 'a!b']\n[check.a]\npaths = ['a/**']\ncontains = ['!x']\n").expect("parse");
        for path in ["!odd/x", "a!b"] {
            assert!(config.covers(path), "{path}");
        }
        assert!(!config.covers("odd/x"));
    }

    #[test]
    fn a_check_that_could_never_run_is_refused() {
        for bad in [
            "",
            "[check.a]\n",
            "[check.a]\ncontains = []\n",
            "[check.a]\nalways = true\npaths = ['x']\n",
            "[check.a]\nalways = true\ncontains = ['x']\n",
            "[check.a]\ncontains = ['']\n",
            "[check.a]\npath = ['x']\n",
            "[check.a]\npaths = ['[']\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad:?}");
        }
        let refused = Config::parse("[check.a]\n").expect_err("an empty check");
        assert!(refused.to_string().contains("contains"), "{refused}");
        assert!(Config::parse("[check.a]\ncontains = ['x']\n").is_ok(), "a check with only `contains`");
    }

    const CONTAINS: &str = "[check.rust]\npaths = ['**/*.rs']\n[check.loom]\npaths = ['Cargo.lock']\ncontains = ['cfg(loom)']\n";

    #[test]
    fn contains_runs_the_check_when_a_changed_file_holds_a_needle() {
        let config = Config::parse(CONTAINS).unwrap();
        let read = |path: &str| match path {
            "src/a.rs" => Some("#[cfg(loom)]\nfn a() {}\n".to_owned()),
            "src/b.rs" => Some("fn b() {}\n".to_owned()),
            _ => Some(String::new()),
        };
        let held = config.plan_with_contents(&["src/a.rs".to_owned()], &read);
        assert!(held.checks["loom"].run && held.checks["loom"].why == "src/a.rs contains `cfg(loom)`", "{held:?}");
        let lacking = config.plan_with_contents(&["src/b.rs".to_owned()], &read);
        assert!(!lacking.checks["loom"].run && lacking.checks["loom"].why == "no changed file needs it", "{lacking:?}");
        // The paths trigger is independent: it runs the check even for a file proved empty.
        let locked = config.plan_with_contents(&["Cargo.lock".to_owned()], &read);
        assert!(locked.checks["loom"].run && locked.checks["loom"].why == "Cargo.lock changed", "{locked:?}");
    }

    #[test]
    fn contains_runs_when_the_text_is_unknown_and_not_when_a_file_is_gone() {
        let config = Config::parse(CONTAINS).unwrap();
        let unknown = config.plan_with_contents(&["src/b.rs".to_owned()], &|_| None);
        assert!(unknown.checks["loom"].run && unknown.checks["loom"].why.contains("can't read src/b.rs"), "{unknown:?}");
        let gone = config.plan_with_contents(&["src/b.rs".to_owned()], &|_| Some(String::new()));
        assert!(!gone.checks["loom"].run, "{gone:?}");
        // Without a reader, paths alone can't tell, so a `contains` check runs.
        let planned = config.plan(&["src/b.rs".to_owned()]);
        assert!(
            planned.checks["loom"].run
                && planned.checks["loom"].why.contains("whether a changed file contains `cfg(loom)`")
                && planned.checks["loom"].why.contains("which paths alone can't tell"),
            "{planned:?}"
        );
        // A needle found in a later file is named even though an earlier one couldn't be read.
        let read = |path: &str| (path == "src/a.rs").then(|| "#[cfg(loom)]\n".to_owned());
        let both = config.plan_with_contents(&["src/b.rs".to_owned(), "src/a.rs".to_owned()], &read);
        assert!(both.checks["loom"].run && both.checks["loom"].why == "src/a.rs contains `cfg(loom)`", "{both:?}");
    }

    #[test]
    fn contains_covers_nothing_for_strict() {
        let config = Config::parse("strict = true\n[check.loom]\ncontains = ['cfg(loom)']\n[check.typos]\nalways = true\n").unwrap();
        assert!(config.strict() && !config.covers("src/a.rs") && !config.covers("Cargo.lock"));
    }

    #[test]
    fn only_always_runs_only_the_always_checks_and_says_why() {
        let plan = Config::parse(CONFIG).unwrap().only_always("only src/a.rs changed, outside job a's block");
        assert!(plan.checks["typos"].run);
        assert!(!plan.checks["rust"].run);
        assert!(plan.checks.values().all(|c| c.why == "only src/a.rs changed, outside job a's block"), "{plan:?}");
    }

    #[test]
    fn replay_entries_are_validated_counted_and_ignored_by_plan() {
        let text = format!("{CONFIG}\n[[replay]]\njob = 'ci/test'\ncopy = ['PBT_SEED']\nignore = ['EVENT']\n");
        let config = Config::parse(&text).unwrap();
        assert_eq!(config.replay().len(), 1);
        assert_eq!(config.replay()[0].job, "ci/test");
        assert_eq!(config.replay()[0].copy, ["PBT_SEED"]);
        assert!(config.plan(&["README.md".to_owned()]).checks["typos"].run);
        for bad in [
            "[[replay]]\njob = ''\n",
            "[[replay]]\njob = 'ci/test'\n[[replay]]\njob = 'ci/test'\n",
            "[[replay]]\ncopy = ['X']\n",
            "[[replay]]\njob = 'ci/test'\nunknown = []\n",
        ] {
            assert!(Config::parse(&format!("{CONFIG}{bad}")).is_err(), "{bad:?}");
        }
        assert!(Settings::parse("[[replay]]\njob = ''\n").unwrap().validate().is_err());
        // `explain` judges the table on its own, with no checks to validate against crates.
        let alone = Settings::parse("[[replay]]\njob = 'ci/test'\n").unwrap();
        assert!(alone.validate().is_ok());
        assert!(Settings::parse("[[replay]]\njob = ''\n").unwrap().validate().is_err());
        // Replay entries count towards the entry limit, like checks and patterns.
        let many = (0..1001).fold(String::new(), |mut text, i| {
            text.push_str(&format!("[[replay]]\njob = 'ci/j{i}'\n"));
            text
        });
        let err = Config::parse(&format!("{CONFIG}{many}")).expect_err("too many entries");
        assert!(err.to_string().contains("more than 1000"), "{err}");
    }

    #[test]
    fn a_plan_accepts_evidence_only_when_asked_and_only_from_other_jobs() {
        let config = Config::parse("[check.rust]\npaths = ['*.rs']\nsatisfied_by = ['attest']\n[check.deny]\nalways = true\n").unwrap();
        let mut plan = config.plan(&["a.rs".to_owned()]);
        for plan in [&plan, &config.all("x"), &config.only_always("x")] {
            assert!(plan.checks.values().all(|check| check.satisfied_by.is_empty()), "{plan:?}");
            assert!(!serde_json::to_string(plan).unwrap().contains("satisfied_by"), "the output is as it was");
        }
        config.accept_evidence(&mut plan);
        assert_eq!((&*plan.checks["rust"].satisfied_by, plan.checks["deny"].satisfied_by.len()), (&["attest".to_owned()][..], 0));
        for bad in ["['']", "['rust']", "['attest', 'rust']"] {
            let err = Config::parse(&format!("[check.rust]\npaths = ['*.rs']\nsatisfied_by = {bad}\n")).expect_err(bad);
            assert!(err.to_string().contains("`satisfied_by` names jobs other than"), "{bad}: {err}");
        }
    }

    const KANI: &str = "nothing = ['docs/**']\n[check.rust]\npaths = ['**/*.rs', '**/Cargo.toml', 'Cargo.lock']\n\
        [check.kani]\nkani = true\npaths = ['ci/tools.txt', 'Cargo.lock']\n";

    /// The `kani` check of a plan with these harness crates.
    fn kani_plan(changed: &[&str], harness: &[&str]) -> Check {
        let config = Config::parse(KANI).unwrap();
        let changed: Vec<String> = changed.iter().map(|p| (*p).to_owned()).collect();
        let harness: Vec<String> = harness.iter().map(|p| (*p).to_owned()).collect();
        config.plan_with_contents_and_kani(&changed, &|_| None, &harness).checks["kani"].clone()
    }

    #[test]
    fn a_kani_check_is_validated() {
        assert!(Config::parse("[check.kani]\nkani = true\n").unwrap().has_kani(), "kani alone");
        assert!(Config::parse(KANI).unwrap().has_kani());
        assert!(!Config::parse(CONFIG).unwrap().has_kani());
        for (bad, want) in [
            ("[check.kani]\nkani = true\nalways = true\n", "set either"),
            ("[check.kani]\nkani = true\ncrates = ['x']\n", "`kani` uses `paths`"),
            ("[check.kani]\nkani = true\ncontains = ['x']\n", "`kani` uses `paths`"),
            ("[check.a]\nkani = true\n[check.b]\nkani = true\n", "at most one"),
            ("[check.kani]\nkani = false\n", "set either"),
        ] {
            let err = Config::parse(bad).expect_err(bad);
            assert!(err.to_string().contains(want), "{bad}: {err}");
        }
        let twice = Config::parse("[check.a]\nkani = true\n[check.b]\nkani = true\n").expect_err("twice");
        assert!(twice.to_string().contains("`b`"), "{twice}");
    }

    #[test]
    fn kani_runs_for_a_trigger_and_for_its_own_crate_only() {
        let both = ["proved", "two"];
        let triggered = kani_plan(&["Cargo.lock"], &both);
        assert!(triggered.run && triggered.why.contains("Cargo.lock changed") && triggered.why.contains("proved two"), "{triggered:?}");
        let triggered = kani_plan(&["ci/tools.txt"], &both);
        assert!(triggered.run && triggered.why.contains("ci/tools.txt changed"), "{triggered:?}");
        // No harness anywhere: a trigger runs nothing, and the stable check is false, not absent.
        let none = kani_plan(&["Cargo.lock"], &[]);
        assert!(!none.run && none.why.contains("no crate has Kani harnesses"), "{none:?}");
        // A file in a harness crate's `src/` runs only that crate.
        let own = kani_plan(&["crates/proved/src/lib.rs"], &both);
        assert!(own.run && own.why.contains("proved") && !own.why.contains("two"), "{own:?}");
        let own = kani_plan(&["apps/two/src/lib.rs"], &both);
        assert!(own.run && own.why.contains("two") && !own.why.contains("proved"), "{own:?}");
        for changed in [&["apps/none/src/lib.rs"][..], &["crates/proved/Cargo.toml"][..], &["docs/a.md"][..]] {
            let check = kani_plan(changed, &both);
            assert!(!check.run && check.why == "no changed file needs it", "{changed:?}: {check:?}");
        }
    }

    #[test]
    fn kani_without_harness_knowledge_runs_when_it_could() {
        let config = Config::parse(KANI).unwrap();
        for changed in [&["Cargo.lock"][..], &["crates/proved/src/lib.rs"][..]] {
            let changed: Vec<String> = changed.iter().map(|p| (*p).to_owned()).collect();
            for check in
                [config.plan(&changed).checks["kani"].clone(), config.plan_with_contents(&changed, &|_| None).checks["kani"].clone()]
            {
                assert!(check.run && check.why.contains("isn't known without a checkout"), "{changed:?}: {check:?}");
            }
        }
        // A covered path that no rule could need proves the absence.
        let docs = config.plan(&["docs/a.md".to_owned()]).checks["kani"].clone();
        assert!(!docs.run && docs.why == "no changed file needs it", "{docs:?}");
    }

    #[test]
    fn kani_in_doubt_everything_still_runs() {
        let empty = kani_plan(&[], &[]);
        assert!(empty.run && empty.why.contains("no changed files"), "{empty:?}");
        let config = Config::parse(&format!("full = ['.github/**']\n{KANI}")).unwrap();
        let full = config.plan_with_contents_and_kani(&[".github/workflows/ci.yml".to_owned()], &|_| None, &[]).checks["kani"].clone();
        assert!(full.run && full.why.contains("needs every check"), "{full:?}");
    }

    /// #120: git names a submodule that moved by its own folder, and no file in it.
    #[test]
    fn kani_runs_for_a_submodule_on_the_way_to_a_harness() {
        let both = ["proved", "two"];
        let harness: Vec<String> = both.iter().map(|s| (*s).to_owned()).collect();
        // Every path has a rule, or everything would run.
        let config = Config::parse("nothing = ['**']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n").unwrap();
        for (path, want) in [
            ("crates/proved", &["proved"][..]),
            ("crates/proved/src", &["proved"]),
            ("crates/proved/src/vendored", &["proved"]),
            ("apps/two", &["two"]),
            ("crates", &both),
            ("apps", &both),
            ("crates/none", &[]),
            ("crates/proved/tests", &[]),
            ("crates/proved/srcs", &[]),
            ("crates/proved2", &[]),
            ("vendor/crates/proved", &[]),
        ] {
            assert_eq!(config.kani_crates(&[path.to_owned()], &harness), want, "{path}");
            let check = config.plan_with_contents_and_kani(&[path.to_owned()], &|_| None, &harness).checks["kani"].clone();
            assert_eq!(check.run, !want.is_empty(), "{path}: {check:?}");
        }
        // Without the harness crates, any of these could need it.
        for (path, run) in [("crates/m", true), ("apps/m/src", true), ("crates", true), ("crates/m/Cargo.toml", false), ("vendor/m", false)]
        {
            let check = config.plan_with_contents(&[path.to_owned()], &|_| None).checks["kani"].clone();
            assert_eq!(check.why.contains("isn't known without a checkout"), run, "{path}: {check:?}");
        }
    }

    #[test]
    fn kani_crates_classifies_in_path_order_without_duplicates() {
        let config = Config::parse(KANI).unwrap();
        let harness: Vec<String> = ["proved", "two"].iter().map(|s| (*s).to_owned()).collect();
        let classify = |changed: &[&str]| {
            let changed: Vec<String> = changed.iter().map(|p| (*p).to_owned()).collect();
            config.kani_crates(&changed, &harness)
        };
        assert_eq!(classify(&["crates/proved/src/lib.rs"]), ["proved"]);
        assert_eq!(classify(&["apps/two/src/lib.rs", "crates/proved/src/lib.rs"]), ["two", "proved"]);
        assert_eq!(classify(&["ci/tools.txt"]), ["proved", "two"]);
        assert_eq!(classify(&["crates/proved/src/lib.rs", "ci/tools.txt", "Cargo.lock", "apps/two/src/lib.rs"]), ["proved", "two"]);
        assert_eq!(classify(&["apps/none/src/lib.rs", "crates/proved/Cargo.toml", "docs/a.md"]), Vec::<String>::new());
        // Every one, in their own order, also when a source file comes first.
        assert_eq!(classify(&["apps/two/src/lib.rs", "Cargo.lock"]), ["proved", "two"]);
        // Without a `kani` check, a change that runs everything still names them all.
        let plain = Config::parse(CONFIG).unwrap();
        let plain = |path: &str| plain.kani_crates(&[path.to_owned(), "crates/proved/src/lib.rs".to_owned()], &harness);
        assert_eq!((plain("Cargo.lock"), plain("ci/tools.txt")), (vec!["proved".into()], harness.clone()));
    }

    /// #97: a plan that runs everything ran the `kani` check, and the list of crates was empty.
    #[test]
    fn kani_crates_are_all_of_them_where_everything_runs() {
        let slow = format!("{{{}}}", (0..6000).map(|i| format!("**/a{i}")).collect::<Vec<_>>().join(","));
        let config = Config::parse(&format!("full = ['.github/**', 's/{slow}']\n{KANI}")).unwrap();
        let harness = ["proved".to_owned(), "two".to_owned()];
        let long = format!("s/{}", "x".repeat(2000));
        for changed in [&[][..], &[".github/dependabot.yml"], &["new/file"], &["docs/../a"], &[long.as_str()]] {
            let changed: Vec<String> = changed.iter().map(|p| (*p).to_owned()).collect();
            let why = config.plan_with_contents_and_kani(&changed, &|_| None, &harness).checks["rust"].why.clone();
            assert_eq!(config.kani_crates(&changed, &harness), harness, "{why}");
        }
    }

    /// The version before #97: only the `kani` check's `paths`, running out of steps and a crate's own files counted.
    fn kani_crates_before(config: &Config, search: &mut Search<'_>, changed: &[String], harness: &[String]) -> Vec<String> {
        let mut selected = Vec::new();
        for path in changed {
            if let Some(place) = config.kani {
                match search.find(path) {
                    None => return harness.to_vec(),
                    Some(found) if found.iter().any(|&p| matches!(config.uses[p], Use::Check(check) if check == place)) => {
                        return harness.to_vec();
                    }
                    Some(_) => {}
                }
            }
            if let ["crates" | "apps", name, "src", _, ..] = path.split('/').collect::<Vec<_>>()[..] {
                selected.extend(harness.iter().find(|held| *held == name).cloned());
            }
        }
        selected
    }

    /// On random configs, changes, harness crates and steps: where the `kani` check runs, a crate is named if there is one,
    /// and none is left out that the version before named.
    #[test]
    fn where_the_kani_check_runs_a_crate_is_named() {
        const PATTERNS: [&str; 9] =
            ["docs/**", "**/*.rs", "Cargo.lock", "crates/a/**", "apps/**", ".github/**", "ci/*", "**/src/**", "crates/*/*.toml"];
        const PATHS: [&str; 13] = [
            "docs/a.md",
            "crates/a",
            "crates",
            "crates/a/src/l.rs",
            "crates/b/src/deep/m.rs",
            "crates/b/Cargo.toml",
            "apps/c/src/l.rs",
            "apps/a/src/n.rs",
            "Cargo.lock",
            ".github/workflows/ci.yml",
            "ci/tools.txt",
            "new/file",
            "docs//odd",
        ];
        let mut state = 97_u64;
        let mut random = |n: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).expect("31 bits") % n
        };
        // Everything ran, a path of the check, a crate's own file, nothing.
        let (mut seen, mut ran_out) = ([0; 4], 0);
        for case in 0..20_000 {
            // Mostly every file has a rule, or everything would run nearly always.
            let ruled = random(4) > 0;
            let mut some =
                |of: &[&str], most: usize| -> Vec<String> { (0..random(most + 1)).map(|_| of[random(of.len())].to_owned()).collect() };
            let mut settings = Settings { full: some(&PATTERNS, 1), nothing: some(&PATTERNS, 5), ..Settings::default() };
            if ruled {
                settings.nothing.push("**".into());
            }
            let kani = CheckSettings { kani: true, paths: some(&PATTERNS, 1), ..CheckSettings::default() };
            settings.check.insert("kani".into(), kani);
            // Beside it one with folders, one that always runs, or none.
            match case % 3 {
                0 => _ = settings.check.insert("a".into(), CheckSettings { crates: vec!["b".into()], ..CheckSettings::default() }),
                1 => _ = settings.check.insert("z".into(), CheckSettings { always: true, ..CheckSettings::default() }),
                _ => {}
            }
            let mut changed = some(&PATHS, 3);
            changed.dedup();
            let harness: Vec<String> = ["a", "b", "c"].iter().filter(|_| random(3) > 0).map(|name| (*name).to_owned()).collect();
            let what = format!("{settings:?}\n{changed:?}\n{harness:?}");
            let config = Config::with_crates(settings, |_, _| Ok::<_, Error>(vec![PathBuf::from("crates/b")])).expect(&what);
            let steps = if random(4) == 0 { random(1000) } else { 1_000_000 };
            let new = || Steps { config: &config, search: config.globs.search(steps), granted: steps };

            let check = new().plan_with_contents_and_kani(&changed, &|_| None, &harness).checks["kani"].clone();
            let named = new().kani_crates(&changed, &harness);
            assert!(!check.run || harness.is_empty() || !named.is_empty(), "{}: {what}", check.why);
            assert!(check.run || named.is_empty(), "{named:?}, and {}: {what}", check.why);
            for name in kani_crates_before(&config, &mut config.globs.search(steps), &changed, &harness) {
                assert!(named.contains(&name), "{name} was named before, now {named:?}: {what}");
            }
            let every = ["everything runs", "needs every check"].iter().any(|why| check.why.contains(why));
            assert!(!every || named == harness, "{named:?}, though {}: {what}", check.why);
            ran_out += usize::from(check.why.contains("too long"));
            seen[if every { 0 } else { 1 + usize::from(!check.why.contains("every crate")) + usize::from(!check.run) }] += 1;
        }
        assert!(seen.iter().all(|n| *n > 500) && ran_out > 500, "{seen:?}, {ran_out}");
    }

    /// The README and [`Config::steps`] say so, here measured by what the paths took.
    #[test]
    fn a_command_ends_at_128_million_steps() {
        let slow = format!("{{{}}}", (0..6000).map(|i| format!("**/a{i}")).collect::<Vec<_>>().join(","));
        let config = Config::parse(&format!("full = ['{slow}']\n[check.a]\npaths = ['a']\n")).unwrap();
        let path = "x/".repeat(49) + "xx";
        let mut one = config.globs.search(usize::MAX);
        one.find(&path).expect("steps");
        let cost = usize::MAX - one.take_back();
        let paths = vec![path; 1000];
        let mut steps = config.steps(&paths);
        let looked = paths.iter().take_while(|path| steps.covers(path).is_some()).count();
        assert!((looked * cost..(looked + 1) * cost).contains(&128_000_000), "{looked} paths of {cost} steps");
    }
}
