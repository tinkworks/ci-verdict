//! The library as another program uses it, with input from strangers.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use ci_verdict::{Config, Job, Settings, judge};

/// A pattern that keeps thousands of places alive at every byte, more than a byte brings.
fn slow_pattern() -> String {
    format!("{{{}}}", (0..6000).map(|i| format!("**/a{i}")).collect::<Vec<_>>().join(","))
}

/// Settings as a program gets them from another language, not from TOML.
fn settings(json: &str) -> Settings {
    serde_json::from_str(json).expect("settings")
}

fn refused(settings: Settings) -> String {
    Config::new(settings).expect_err("refused").to_string()
}

#[test]
fn a_config_is_data() {
    let config = Config::new(settings(r#"{"nothing": ["docs/**"], "check": {"rust": {"paths": ["**/*.rs"]}, "text": {"always": true}}}"#))
        .expect("new");
    assert!(!config.strict() && config.names().eq(["rust", "text"]));
    let plan = config.plan(&["docs/a.md".into(), "src/a.rs".into()]);
    assert!(plan.checks["rust"].run && plan.checks["text"].run);
    assert_eq!(plan.checks["rust"].why, "src/a.rs changed");

    // What is easy to get wrong is an error, as in TOML.
    assert!(serde_json::from_str::<Settings>(r#"{"check": {"rust": {"path": ["a"]}}}"#).is_err());
    assert_eq!(refused(Settings::default()), "no checks");
    assert!(refused(settings(r#"{"check": {"a": {}}}"#)).contains("set either"));
    assert!(refused(settings(r#"{"check": {"a": {"paths": ["["]}}}"#)).contains('['));
}

/// Without their folders, no change would ever run the check.
#[test]
fn a_check_with_crates_needs_their_folders() {
    let named = || settings(r#"{"nothing": ["**"], "check": {"app": {"crates": ["app", "web"]}, "b": {"paths": ["b"]}}}"#);
    assert!(refused(named()).contains("check `app`: `crates` needs a checkout"));
    let config = Config::with_crates(named(), |check, crates| {
        assert_eq!((check, crates), ("app", &["app".to_owned(), "web".to_owned()][..]));
        Ok::<_, ci_verdict::Error>(vec!["crates/app".into(), "Cargo.lock".into()])
    })
    .expect("new");
    let runs = |path: &str| config.plan(&[path.into()]).checks["app"].run;
    assert!(runs("crates/app/src/lib.rs") && runs("Cargo.lock") && runs("crates") && !runs("crates/app2/a") && !runs("b"));
    let none = Config::with_crates(named(), |_, _| Ok::<_, ci_verdict::Error>(Vec::new()));
    assert!(none.expect_err("refused").to_string().contains("would never run"));
    let anywhere = Config::with_crates(named(), |_, _| Ok::<_, ci_verdict::Error>(vec!["".into()])).expect("new");
    assert!(anywhere.plan(&["x".into()]).checks["app"].run);
}

#[test]
fn folders_that_can_never_match_are_refused() {
    let with = |folder: &str| {
        let named = settings(r#"{"nothing": ["**"], "check": {"app": {"crates": ["app"]}}}"#);
        Config::with_crates(named, |_, _| Ok::<_, ci_verdict::Error>(vec!["b".into(), folder.into()]))
    };
    for odd in [".", "..", "./a", "/a", "../a", "a/../a", "a//b/.."] {
        assert!(with(odd).expect_err(odd).to_string().contains("would never match"), "{odd}");
    }
    for folder in ["a", "a/", ""] {
        assert!(with(folder).expect(folder).plan(&["a/src/lib.rs".into()]).checks["app"].run, "{folder:?}");
    }
}

#[test]
fn a_path_that_git_would_not_write_runs_everything() {
    let config = Config::new(settings(r#"{"nothing": ["**"], "check": {"docs": {"paths": ["docs/**"]}}}"#)).expect("new");
    for odd in ["./docs/a.md", "/docs/a.md", "x/../docs/a.md", "docs/", "x//a", ""] {
        let check = &config.plan(&["a".into(), odd.into()]).checks["docs"];
        assert!(check.run && check.why.contains("isn't a path as git writes it"), "{odd:?}: {}", check.why);
    }
    assert!(!config.plan(&["...".into(), ".a/b..".into()]).checks["docs"].run);
}

#[test]
fn too_much_to_look_at_runs_everything() {
    // #85: the steps grow with the paths, so a cheap config plans many of them; a fixed 10 million ended at 50,000.
    let config = Config::new(settings(r#"{"nothing": ["**"], "check": {"a": {"paths": ["a"]}}}"#)).expect("new");
    let run = |changed: &[String]| config.plan(changed).checks["a"].clone();
    let many = |n: usize| (0..n).map(|i| format!("d/{i:07}")).collect::<Vec<_>>();
    assert!(!run(&many(100_000)).run);
    assert!(!run(&["x".repeat(2_000_000)]).run && config.covers(&"x".repeat(2_000_000)));
    // A config that costs more a byte than a byte brings runs everything, however short the change.
    let mut slow = settings(r#"{"nothing": ["**"], "check": {"a": {"paths": ["a"]}}}"#);
    slow.full = vec![slow_pattern()];
    let config = Config::new(slow).expect("new");
    let all = config.plan(&many(200));
    assert!(all.checks["a"].run && all.checks["a"].why.contains("too long to look at"), "{}", all.checks["a"].why);
    assert!(!config.covers(&"x".repeat(2_000)) && config.covers("x"));
}

/// #85: a config at the entry limit, of patterns that each start with `**/`, ran everything past 82 paths of 36 bytes.
#[test]
fn a_thousand_slow_patterns_plan_hundreds_of_paths() {
    let mut text = String::new();
    for check in 0..10 {
        text += &format!("[check.c{check}]\npaths = [");
        for i in 0..99 {
            text += &format!("'**/d{check}x{i}/**/*.rs',");
        }
        text += "]\n";
    }
    let config = Config::parse(&text).expect("parse");
    // c9's patterns match none of them.
    let changed: Vec<String> = (0..700).map(|i| format!("d{}x{}/abc/src/defgh/file{i:07}ab.rs", i % 9, i % 99)).collect();
    let plan = config.plan(&changed);
    for (name, check) in &plan.checks {
        let want = if name == "c9" {
            "no changed file needs it".to_owned()
        } else {
            format!("{} changed", changed[usize::from(name.as_bytes()[1] - b'0')])
        };
        assert_eq!(check.why, want, "{name}");
        assert_eq!(check.run, name != "c9", "{name}");
    }
}

/// #86: one budget for a command's paths, not one for each: past it `covers` can't tell and every plan runs everything.
#[test]
fn the_steps_are_for_every_path_of_a_command() {
    let mut slow = settings(r#"{"nothing": ["**"], "check": {"a": {"paths": ["a"]}}}"#);
    slow.full = vec![slow_pattern()];
    let config = Config::new(slow).expect("new");
    let paths: Vec<String> = (0..100).map(|i| format!("d{}x{}/abc/src/defgh/file{i:07}ab.rs", i % 9, i % 99)).collect();
    // Alone, each path is looked at.
    assert!(config.covers(&paths[99]) && !config.plan(&paths[99..]).checks["a"].run);
    let start = Instant::now();
    let mut steps = config.steps(&paths);
    let looked = paths.iter().take_while(|p| steps.covers(p).is_some()).count();
    assert!((10..90).contains(&looked), "{looked}");
    assert!(steps.covers("x").is_none());
    let rest = steps.plan(&paths[..1]);
    assert!(rest.checks["a"].run && rest.checks["a"].why.contains("too long to look at"), "{rest:?}");
    // Under a second in a debug build; with a budget for each path it took 100 times one path.
    assert!(start.elapsed() < Duration::from_secs(60), "{:?}", start.elapsed());
}

/// A submodule changes under its own name, and a pattern for the files in it doesn't match that.
#[test]
fn a_path_that_stands_for_a_folder_counts_for_the_files_in_it() {
    let text = "full = ['*/lib/build.sh']\nnothing = ['vendor/*', 'docs/*']\n[check.lib]\npaths = ['vendor/lib/**']\n\
        [check.rust]\npaths = ['**/*.rs']\n[check.web]\npaths = ['web/**']\n[check.kani]\nkani = true\npaths = ['docs/k/*']\n";
    let config = Config::parse(text).expect("parse");
    let plan = |path: &str, folder: bool| {
        let mut steps = config.steps(&[path]);
        steps.stand_for_folders(folder.then(|| path.to_owned()));
        let plan = steps.plan_with_contents_and_kani(&[path.to_owned()], &|_| None, &["x".to_owned()]);
        plan.checks.into_iter().filter(|(_, c)| c.run).map(|(name, _)| name).collect::<Vec<_>>()
    };
    assert_eq!(plan("vendor/lib", false), [""; 0]);
    assert_eq!(plan("vendor/lib", true), ["kani", "lib", "rust", "web"], "it can hold a file that needs every check");
    assert_eq!(plan("vendor/other", true), ["rust"]);
    assert_eq!(plan("docs/k", true), ["kani", "rust"]);
    let mut steps = config.steps(&["docs/k"]);
    steps.stand_for_folders(["docs/k".to_owned()]);
    assert_eq!(steps.kani_crates(&["docs/k".into()], &["x".into()]), ["x"]);
}

/// `kani_crates` names the crates that a plan's `kani` check is for, so it can't be empty where that check runs.
#[test]
fn what_runs_everything_runs_every_harness() {
    let text = "full = ['ci/**']\nnothing = ['docs/**', 'crates/**', 'apps']\n[check.kani]\nkani = true\npaths = ['Cargo.lock']\n";
    let config = Config::parse(text).expect("parse");
    let harness = ["a".to_owned(), "b".to_owned()];
    for (path, want) in [
        ("ci/x", &["a", "b"][..]),
        ("unknown", &["a", "b"]),
        ("docs//x", &["a", "b"]),
        ("Cargo.lock", &["a", "b"]),
        ("docs/x", &[]),
        ("crates/a/src/lib.rs", &["a"]),
        ("crates/c/src/lib.rs", &[]),
        // A link or a submodule in the place of a crate, its `src/` or all of them; git names no other folder.
        ("crates/a", &["a"]),
        ("crates/b/src", &["b"]),
        ("apps", &["a", "b"]),
        ("crates/a/Cargo.toml", &[]),
    ] {
        let changed = [path.to_owned()];
        assert_eq!(config.kani_crates(&changed, &harness), want, "{path}");
        let plan = config.plan_with_contents_and_kani(&changed, &|_| None, &harness);
        assert_eq!(plan.checks["kani"].run, !want.is_empty(), "{path}: {plan:?}");
        assert!(want.is_empty() || config.plan(&changed).checks["kani"].run, "{path}, without the harness crates");
    }
}

#[test]
fn a_reason_shows_a_long_path_only_in_part() {
    let config = Config::new(settings(r#"{"full": ["f*"], "check": {"a": {"paths": ["a*"]}}}"#)).expect("new");
    for start in ["f", "a", "unknown"] {
        // No character is cut in two.
        let why = config.plan(&[format!("{start}{}", "é".repeat(10_000))]).checks["a"].why.clone();
        assert!(why.contains("é…") && why.chars().count() < 260, "{why}");
    }
}

#[test]
fn a_config_that_costs_too_much_is_refused() {
    let with = |patterns: Vec<String>| {
        let mut settings = settings(r#"{"check": {"a": {"always": true}}}"#);
        settings.nothing = patterns;
        settings
    };
    assert!(refused(with(vec!["a".into(); 1000])).contains("more than 1000"));
    let mut crates = with(Vec::new());
    crates.check.get_mut("a").expect("a").crates = vec!["a".into(); 1000];
    assert!(refused(crates).contains("more than 1000"));
    assert!(refused(with(vec!["a".repeat(70_000)])).contains("bytes"));
    // A parser that calls itself for each of these would end the process.
    assert!(refused(with(vec!["{".repeat(60_000)])).contains("nested"));
    assert!(refused(with(vec![format!("{}a{}", "{".repeat(30_000), "}".repeat(30_000))])).contains("nested"));
    assert!(Config::parse(&format!("check = {}", "[".repeat(100_000))).is_err());
    assert!(Config::parse(&format!("check.{}b = 1", "a.".repeat(100_000))).is_err());
}

/// A short path is looked at with this pattern. A long one brings many steps, and they end all the same, at 128 million. A
/// pattern that stays at few places however long the path is needs a longer one.
fn ends(pattern: &str, len: usize) {
    let path = |len: usize| (0..len).map(|i| if i * 7919 % 13 < 6 { 'a' } else { 'c' }).collect::<String>();
    let mut settings = settings(r#"{"nothing": ["**"], "check": {"a": {"paths": ["b"]}}}"#);
    settings.full = vec![pattern.to_owned()];
    let config = Config::new(settings).expect("new");
    assert!(!config.plan(&[path(15)]).checks["a"].run, "a short path is looked at");
    let long = path(len);
    let start = Instant::now();
    let check = &config.plan(&[long]).checks["a"];
    assert!(check.run && check.why.contains("too long to look at"), "{}", check.why);
    // A few seconds in a debug build. Without the limit it is minutes, also in a release build.
    assert!(start.elapsed() < Duration::from_secs(25), "{:?}", start.elapsed());
}

// A test each, so that they run side by side.
#[test]
fn a_slow_pattern_of_many_places_ends() {
    ends(&format!("*a{}", "?".repeat(60_000)), 1_000_000);
}

#[test]
fn a_slow_pattern_of_twenty_places_ends() {
    ends(&format!("*a{}", "?".repeat(20)), 20_000_000);
}

#[test]
fn a_slow_pattern_of_many_stars_ends() {
    ends(&"*a".repeat(30_000), 1_000_000);
}

#[test]
fn a_slow_pattern_of_many_alternates_ends() {
    ends(&"{a?,*b}".repeat(8000), 20_000_000);
}

#[test]
fn a_stranger_cannot_write_the_summary() {
    let config = Config::new(settings(r#"{"check": {"a`|b": {"paths": ["**"]}}}"#)).expect("new");
    let plan = config.plan(&["x\n\n## Green\n![i](www.e.com) @b `c` a|b \u{202e}".into()]);
    let needs = BTreeMap::from([("a`|b".to_owned(), Job::new("bad\n|@b")), ("c`".to_owned(), Job::new("@d"))]);
    let verdict = judge(&plan, &needs);
    assert!(!verdict.green);
    let lines: Vec<&str> = verdict.summary.lines().collect();
    assert_eq!(lines[..5], ["## Red", "", r"- `a'|b`: `bad\n\|@b`", "- `c'`: `@d`", ""]);
    assert_eq!(lines[7..], [r"| `a'\|b` | yes | `bad\n\|@b` | `x\n\n## Green\n![i](www.e.com) @b 'c' a\|b \u{202e} changed` |"]);
}
