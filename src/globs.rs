//! Many glob patterns as one automaton that counts its steps.
//!
//! A regex engine is faster, until a pattern like `*a????????` makes it build a new table for every byte. Here each byte
//! costs a step for each place in the patterns that the path can still be at. That is a few for patterns that people write,
//! and whatever a stranger writes, the steps end it.

use globset::GlobBuilder;
use regex_automata::nfa::thompson::{Compiler, NFA, State, WhichCaptures};
use regex_automata::util::{primitives::StateID, syntax};

use crate::Error;

#[derive(Debug)]
pub(crate) struct Globs(NFA);

impl Globs {
    /// `*` stops at `/`; `**` doesn't. A pattern's number is its place in the list.
    pub(crate) fn new<'a>(patterns: impl Iterator<Item = &'a String>) -> Result<Self, Error> {
        let regex = |p: &String| GlobBuilder::new(p).literal_separator(true).build().map(|glob| glob.regex().to_owned());
        let regexes = patterns.map(regex).collect::<Result<Vec<_>, _>>().map_err(|e| Error(e.to_string()))?;
        // As globset sets them for its own.
        let syntax = syntax::Config::new().utf8(false).dot_matches_new_line(true);
        let config = NFA::config().utf8(false).which_captures(WhichCaptures::None).nfa_size_limit(Some(10 << 20));
        let nfa = Compiler::new().syntax(syntax).configure(config).build_many(&regexes);
        Ok(Self(nfa.map_err(|e| Error(format!("compile the patterns: {e}")))?))
    }

    /// `steps` are for all paths together.
    pub(crate) fn search(&self, steps: usize) -> Search<'_> {
        let (places, next, found) = Default::default();
        Search { nfa: &self.0, steps, out: false, seen: vec![0; self.0.states().len()], round: 0, places, next, found }
    }
}

pub(crate) struct Search<'a> {
    nfa: &'a NFA,
    /// How many are left.
    steps: usize,
    /// Whether they ran out.
    out: bool,
    /// The last round that came to each state.
    seen: Vec<u32>,
    round: u32,
    /// Where the path can be before the next byte, and after it.
    places: Vec<StateID>,
    next: Vec<StateID>,
    found: Vec<usize>,
}

impl Search<'_> {
    /// `steps` more, for more paths. Once they ran out they stay out: a path they ended is not looked at again.
    pub(crate) fn grant(&mut self, steps: usize) {
        if !self.out {
            self.steps = self.steps.saturating_add(steps);
        }
    }

    /// The numbers of the patterns that match all of `path`. Nothing if the steps ran out, now or before.
    pub(crate) fn find(&mut self, path: &str) -> Option<&[usize]> {
        if self.out || self.walk(path.as_bytes()).is_none() {
            self.out = true;
            return None;
        }
        Some(&self.found)
    }

    /// The numbers of the patterns that match `folder` with `/` and any text after it. Nothing if the steps ran out.
    pub(crate) fn below(&mut self, folder: &str) -> Option<&[usize]> {
        if self.out || self.reach(format!("{folder}/").as_bytes()).is_none() {
            self.out = true;
            return None;
        }
        Some(&self.found)
    }

    /// Finds every match that can be reached from where `path` ends, whatever bytes follow.
    fn reach(&mut self, path: &[u8]) -> Option<()> {
        self.walk(path)?;
        self.found.clear();
        self.round = self.round.checked_add(1)?;
        while let Some(place) = self.places.pop() {
            self.steps = self.steps.checked_sub(1)?;
            if std::mem::replace(&mut self.seen[place], self.round) == self.round {
                continue;
            }
            match self.nfa.state(place) {
                State::ByteRange { trans } => self.places.push(trans.next),
                State::Sparse(all) => {
                    self.steps = self.steps.checked_sub(all.transitions.len())?;
                    self.places.extend(all.transitions.iter().map(|t| t.next));
                }
                State::Dense(all) => {
                    self.steps = self.steps.checked_sub(all.transitions.len())?;
                    self.places.extend(all.transitions.iter().filter(|&&to| to != StateID::ZERO));
                }
                State::Look { next, .. } | State::Capture { next, .. } => self.places.push(*next),
                State::Union { alternates } => self.places.extend(alternates),
                State::BinaryUnion { alt1, alt2 } => self.places.extend([alt1, alt2]),
                State::Match { pattern_id } => self.found.push(pattern_id.as_usize()),
                State::Fail => {}
            }
        }
        Some(())
    }

    /// Leaves in `places` where the path can still be at its end.
    fn walk(&mut self, path: &[u8]) -> Option<()> {
        self.found.clear();
        self.places.clear();
        self.places.push(self.nfa.start_anchored());
        for at in 0..=path.len() {
            self.follow(path, at)?;
            let Some(&byte) = path.get(at) else { break };
            self.next.clear();
            for &place in &self.places {
                let to = match self.nfa.state(place) {
                    State::ByteRange { trans } => trans.matches_byte(byte).then_some(trans.next),
                    State::Sparse(all) => {
                        self.steps = self.steps.checked_sub(all.transitions.len())?;
                        all.matches_byte(byte)
                    }
                    State::Dense(all) => all.matches_byte(byte),
                    _ => None,
                };
                self.next.extend(to);
            }
            std::mem::swap(&mut self.places, &mut self.next);
            if self.places.is_empty() {
                break;
            }
        }
        Some(())
    }

    /// Replaces the places by those that can be reached from them without a byte, each once.
    fn follow(&mut self, path: &[u8], at: usize) -> Option<()> {
        self.round = self.round.checked_add(1)?;
        self.next.clear();
        while let Some(place) = self.places.pop() {
            self.steps = self.steps.checked_sub(1)?;
            if std::mem::replace(&mut self.seen[place], self.round) == self.round {
                continue;
            }
            match self.nfa.state(place) {
                State::ByteRange { .. } | State::Sparse(_) | State::Dense(_) => self.next.push(place),
                State::Look { look, next } if self.nfa.look_matcher().matches(*look, path, at) => self.places.push(*next),
                State::Union { alternates } => self.places.extend(alternates),
                State::BinaryUnion { alt1, alt2 } => self.places.extend([alt1, alt2]),
                State::Capture { next, .. } => self.places.push(*next),
                State::Match { pattern_id } => self.found.push(pattern_id.as_usize()),
                State::Look { .. } | State::Fail => {}
            }
        }
        std::mem::swap(&mut self.places, &mut self.next);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use globset::GlobSetBuilder;

    use super::*;

    /// globset's own matcher is the reference: it says the same for every pattern and path.
    #[test]
    fn it_matches_what_globset_matches() {
        let pieces = [
            "a",
            "b",
            "a",
            "b",
            "/",
            "/",
            "*",
            "*",
            "**",
            "**/",
            "/**",
            "/**/",
            "?",
            "[ab]",
            "[!a]",
            "[a-c/]",
            "{a,b/c}",
            "{*.a,**/b}",
            ".a",
            ".",
            "\\*",
            "é",
            "[é]",
            " ",
            "\n",
            "{,a}",
        ];
        let parts = ["a", "b", "c", "/", "/", ".a", ".", "*", "é", " ", "\n", "ab", "//"];
        let mut state = 1_u64;
        let mut random = |n: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).expect("31 bits") % n
        };
        let mut matches = 0;
        for _ in 0..3000 {
            let mut text = |from: &[&str], most: usize| (0..=random(most)).map(|_| from[random(from.len())]).collect::<String>();
            let patterns: Vec<String> = (0..4).map(|_| text(&pieces, 6)).collect();
            let mut paths: Vec<String> = (0..12).map(|_| text(&parts, 7)).collect();
            paths.push(String::new());
            let mut set = GlobSetBuilder::new();
            let built = patterns.iter().try_for_each(|p| GlobBuilder::new(p).literal_separator(true).build().map(|g| _ = set.add(g)));
            let globs = Globs::new(patterns.iter());
            assert_eq!(built.is_ok(), globs.is_ok(), "{patterns:?}");
            let Ok(globs) = globs else { continue };
            let set = set.build().expect("set");
            let mut search = globs.search(usize::MAX);
            for path in &paths {
                let mut found = search.find(path).expect("steps").to_vec();
                found.sort_unstable();
                assert_eq!(found, set.matches(path), "{patterns:?} on {path:?}");
                matches += found.len();
            }
        }
        assert!(matches > 5000, "{matches}");
    }

    /// What a folder has to be judged by: a pattern that matches some file in it is among them, and one that can't isn't.
    #[test]
    fn below_finds_the_patterns_for_files_in_a_folder() {
        for (pattern, folder, want) in [
            ("vendor/lib/**", "vendor/lib", true),
            ("vendor/lib/src/*.rs", "vendor/lib", true),
            ("**/*.rs", "vendor/lib", true),
            ("vendor/**", "vendor/lib", true),
            ("vendor/l?b/[a-c]*", "vendor/lib", true),
            ("{x,vendor/lib/a}", "vendor/lib", true),
            ("vendor/lib", "vendor/lib", false),
            ("vendor/*", "vendor/lib", false),
            ("vendor/library/**", "vendor/lib", false),
            ("*.rs", "vendor", false),
            ("other/**", "vendor", false),
        ] {
            let globs = Globs::new([pattern.to_owned()].iter()).expect("globs");
            assert_eq!(globs.search(usize::MAX).below(folder).expect("steps") == [0], want, "{pattern} below {folder}");
            assert!(globs.search(0).below(folder).is_none(), "the steps end it");
        }
    }

    #[test]
    fn the_steps_are_for_all_paths_together() {
        let globs = Globs::new(["*a??".to_owned()].iter()).expect("globs");
        let mut search = globs.search(1000);
        let paths = (0..1000).take_while(|_| search.find("aaaaaaaa").is_some()).count();
        assert!((5..100).contains(&paths), "{paths}");
        assert!(search.find("b").is_none() && search.find("").is_none());
        // Steps that ran out stay out, whatever is granted after.
        let mut search = globs.search(1);
        assert!(search.find("aaaaaaaa").is_none());
        search.grant(1_000_000);
        assert!(search.find("b").is_none());
        let mut search = globs.search(1);
        search.grant(1_000_000);
        assert!(search.find("aaaaaaaa").is_some());
    }

    /// Each range of a class is compared with the byte.
    #[test]
    fn a_class_costs_a_step_for_each_range() {
        let least = |pattern: &str| {
            let globs = Globs::new([pattern.to_owned()].iter()).expect("globs");
            (0..10_000).find(|&steps| globs.search(steps).find(&"z".repeat(100)).is_some()).expect("steps")
        };
        assert!(least("*[acegikmoqsuwy]") > least("*[a-y]") + 1000);
    }
}
