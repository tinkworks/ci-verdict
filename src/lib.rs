//! Decides which CI checks a change needs, and whether they all passed.
//!
//! This is the library behind the `ci-verdict` command. It takes a config, the changed paths and the results as data, and
//! returns its answer: it doesn't read files, run git, print or exit. Turn the default features off to leave out what only
//! the command needs.
//!
//! ```
//! use std::collections::BTreeMap;
//! use ci_verdict::{Config, Job, judge};
//!
//! let config = Config::parse("nothing = ['docs/**']\n[check.rust]\npaths = ['**/*.rs']\n[check.spelling]\nalways = true")?;
//! let plan = config.plan(&["docs/a.md".to_owned()]);
//! assert!(!plan.checks["rust"].run && plan.checks["spelling"].run);
//!
//! // A path that nothing covers runs every check. So does a change without any path.
//! assert_eq!(config.plan(&["new.bin".to_owned()]).checks["rust"].why, "nothing in the config covers new.bin, so everything runs");
//!
//! let jobs = BTreeMap::from([("rust".to_owned(), Job::new("skipped")), ("spelling".to_owned(), Job::new("success"))]);
//! assert!(judge(&plan, &jobs).green);
//! # Ok::<(), ci_verdict::Error>(())
//! ```
//!
//! # Input from strangers
//!
//! The paths, and the config too, can come from a pull request. Nothing in them can end the process, and there are limits:
//! [`Config::new`] refuses a config of more than 64 kB or 1000 entries, and [`Config::plan`] runs every check for a change that
//! takes more than 10 million steps and 4096 for each byte of its paths, at most 128 million ([`Steps`] shares them among
//! the plans of one command). On an Apple M3 Max the config is at most about 40 ms of CPU (2026-12-13), and 128 million
//! steps at most about 0.5 s (2026-12-22). Neither keeps a cache, so memory stays at tens of megabytes.
//! A check's `contains` substrings and the `replay` entries count towards the config limits, and [`Config::plan_with_contents`]
//! searches the text its `read` gives, so a caller reading files should bound what it gives. A `kani` check is judged by
//! [`Config::plan_with_contents_and_kani`] from the harness crates a caller found; without them [`Config::plan`] runs it
//! whenever a change could need a harness.
//! Before parsing TOML, limit its size.
//!
//! [`Check::why`] holds a path from the change, cut if it is long. It can hold a newline or markup, so escape it before you
//! print it. [`Verdict::summary`] is Markdown, and what comes from the config or a path is escaped in it.

#![warn(missing_docs)]
#![warn(clippy::print_stdout, clippy::print_stderr, clippy::exit)]

mod globs;
mod plan;
mod result;

pub use plan::{Check, CheckSettings, Config, Plan, ReplaySettings, Settings, Steps};
pub use result::{Evidence, Job, Verdict, judge, judge_with_evidence};

/// Why a config can't be used.
///
/// Its text can quote any part of the config, control characters too, so escape it before you print it.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}
