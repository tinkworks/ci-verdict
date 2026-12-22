//! Which crates have Kani harnesses, found in a checkout or in a commit's tree: a file under a crate's `src/` with a
//! `cfg(…kani…)` or `cfg_attr(…kani…)`, a path into the crate `kani` or an import of it, or a use of a macro of this
//! repository that holds one of these. Links are followed, as the compiler does.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::blobs::Entry;

const TOPS: [&str; 2] = ["crates", "apps"];
/// How much of a condition is looked at, in characters: far more than any has, and it keeps the work in line with the text.
const LONGEST: usize = 2000;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Where `name` stands in `text` as a word of its own.
fn words<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(name).map(|(at, _)| at).filter(move |&at| {
        let (before, after) = (text[..at].chars().next_back(), text[at + name.len()..].chars().next());
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// Whether `line` holds `cfg(` or `cfg_attr(` and later the word `kani`, as `grep -E 'cfg(_attr)?\(.*\bkani\b'` sees it. A
/// comment counts like any other line: a line that may be a harness is one.
fn line_has_kani(line: &str) -> bool {
    let start = ["cfg(", "cfg_attr("].iter().filter_map(|open| line.find(open).map(|at| at + open.len())).min();
    start.is_some_and(|start| words(&line[start..], "kani").next().is_some())
}

/// Whether a file with this text may hold a Kani harness: it has a line that [`line_has_kani`] accepts, a condition over
/// several lines that names `kani`, the path `kani::proof` (also `kani::proof_for_contract`), or an import that gives the crate or what is in
/// it another name (`use kani::*;`, `use kani as k;`). A harness that no macro makes has one of these.
fn has_kani(text: &str) -> bool {
    if !text.contains("kani") {
        return false;
    }
    let condition = |open: &str| {
        text.match_indices(open).any(|(at, _)| {
            let rest = &text[at + open.len()..];
            let mut depth = 1_usize;
            let end = rest.char_indices().take(LONGEST).find(|&(_, c)| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth == 0
            });
            let end = end.map(|(end, _)| end).or_else(|| rest.char_indices().nth(LONGEST).map(|(end, _)| end));
            words(&rest[..end.unwrap_or(rest.len())], "kani").next().is_some()
        })
    };
    let named = |at: usize| {
        let after = text[at + "kani".len()..].trim_start();
        let path = after.strip_prefix("::").map(str::trim_start);
        if path.is_some_and(|path| path.starts_with("proof")) {
            return true;
        }
        let before = text[..at].rsplit('\n').next().unwrap_or_default().trim_start();
        let import = ["use", "extern"].iter().any(|word| words(before, word).next().is_some());
        // An import over several lines has it at the start of one. There `kani::any()` is a call, and `kani,` a field.
        let first = before.trim_start_matches(':').is_empty();
        let from = path.is_some_and(|path| import || (first && path.starts_with(['{', '*'])));
        let another = (import && after.starts_with([';', ',', '}'])) || ((import || first) && first_word(after) == "as");
        (from || another) && !before.starts_with("//")
    };
    text.lines().any(line_has_kani) || words(text, "kani").any(named) || condition("cfg(") || condition("cfg_attr(")
}

/// The word that `text` starts with, after blanks.
fn first_word(text: &str) -> &str {
    let text = text.trim_start();
    &text[..text.find(|c| !is_word(c)).unwrap_or(text.len())]
}

/// A macro that may make a harness.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Macro {
    /// From `macro_rules!`, used as `name!`.
    Rules(String),
    /// A procedural one, which can be an attribute or in a `derive`.
    Procedural(String),
}

impl Macro {
    /// Whether `text` uses it, or gives it another name.
    fn is_used(&self, text: &str) -> bool {
        match self {
            Self::Procedural(name) => words(text, name).next().is_some(),
            Self::Rules(name) => words(text, name).any(|at| {
                let after = text[at + name.len()..].trim_start();
                (after.starts_with('!') && !after.starts_with("!=")) || first_word(after) == "as"
            }),
        }
    }
}

/// The macros that `text` defines with `macro_rules!` and whose definition `counts`.
fn rules(text: &str, counts: impl Fn(&str) -> bool) -> Vec<Macro> {
    let defined = text.match_indices("macro_rules!").map(|(at, open)| (at, &text[at + open.len()..]));
    let counted = defined.filter(|(at, rest)| counts(&rest[..definition_end(text, *at, rest)]));
    counted.map(|(_, rest)| Macro::Rules(first_word(rest).to_owned())).filter(|m| *m != Macro::Rules(String::new())).collect()
}

/// Where the definition ends whose text after `macro_rules!`, which is at `at` of `text`, is `rest`: at the end of its first
/// line, or at a closing bracket that starts a line no further in than the definition. A bracket in a string can only be
/// taken for its end there, and otherwise it only makes the definition longer.
fn definition_end(text: &str, at: usize, rest: &str) -> usize {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let own = indent(text[..at].rsplit('\n').next().unwrap_or_default()).min(at);
    let (mut depth, mut end) = (0_i64, 0);
    for (n, line) in rest.split_inclusive('\n').enumerate() {
        end += line.len();
        for c in line.chars() {
            match c {
                '{' | '(' | '[' => depth += 1,
                '}' | ')' | ']' => depth -= 1,
                _ => {}
            }
        }
        let closes = line.trim_start().starts_with(['}', ')', ']']) && indent(line) <= own;
        if depth <= 0 && (closes || (n == 0 && line.contains(['}', ')', ']']))) {
            return end;
        }
    }
    rest.len()
}

/// The procedural macros that `text` defines.
fn procedural(text: &str) -> Vec<Macro> {
    let defined = text.match_indices("#[proc_macro").map(|(at, open)| &text[at + open.len()..]);
    let names = defined.map(|rest| match rest.strip_prefix("_derive(") {
        Some(derive) => first_word(derive),
        None => words(rest, "fn").next().map_or("", |at| first_word(&rest[at + 2..])),
    });
    names.filter(|name| !name.is_empty()).map(|name| Macro::Procedural(name.to_owned())).collect()
}

/// A crate's folder name, and what is under its `src/`.
struct Crate<F> {
    name: String,
    files: Vec<F>,
    /// Whether something there can't be looked at.
    unsure: bool,
}

/// The names of the crates with a harness, each once. `text` gives a file's text, or `None` for one that isn't UTF-8, which
/// the compiler refuses.
fn with_harness<F>(crates: &[Crate<F>], mut text: impl FnMut(&F) -> anyhow::Result<Option<String>>) -> anyhow::Result<Vec<String>> {
    let mut has: Vec<bool> = crates.iter().map(|c| c.unsure).collect();
    let mut made: Vec<Vec<Macro>> = vec![Vec::new(); crates.len()];
    let mut known: BTreeSet<Macro> = BTreeSet::new();
    for (place, one) in crates.iter().enumerate() {
        for file in &one.files {
            let Some(text) = text(file)? else { continue };
            made[place].extend(procedural(&text));
            if has_kani(&text) {
                has[place] = true;
                known.extend(rules(&text, has_kani));
            }
        }
        if has[place] {
            // What makes the code can be anywhere in the crate.
            known.extend(made[place].iter().cloned());
        }
    }
    // A macro can use another one, so until there is no new one.
    let mut fresh = known.clone();
    while !fresh.is_empty() {
        let mut next = BTreeSet::new();
        for (place, one) in crates.iter().enumerate() {
            for file in &one.files {
                let Some(text) = text(file)? else { continue };
                let uses = |text: &str| fresh.iter().any(|m| m.is_used(text));
                if uses(&text) {
                    has[place] = true;
                    next.extend(rules(&text, uses));
                    next.extend(made[place].iter().cloned());
                }
            }
        }
        fresh = next.difference(&known).cloned().collect();
        known.extend(next);
    }
    let mut names: Vec<String> = Vec::new();
    for (one, _) in crates.iter().zip(has).filter(|(_, has)| *has) {
        if !names.contains(&one.name) {
            names.push(one.name.clone());
        }
    }
    Ok(names)
}

/// Every crate with a Kani harness under `crates/*/src` then `apps/*/src` in `root`, sorted by
/// path within each, by folder name and each once. A crate folder without a `src/` has none, and
/// a repository with no such folders has none either; a file that isn't UTF-8 holds none, but a file or
/// a folder that can't be read is an error. A crate with a link to a folder outside `root` counts as one.
pub(crate) fn harness_crates(root: &Path) -> anyhow::Result<Vec<String>> {
    let root = root.canonicalize().with_context(|| format!("read {}", root.display()))?;
    let mut crates = Vec::new();
    for top in TOPS {
        let dir = root.join(top);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        let mut folders: Vec<PathBuf> = Vec::new();
        for entry in entries {
            folders.push(entry.with_context(|| format!("read {}", dir.display()))?.path());
        }
        folders.sort();
        for folder in folders.iter().filter(|f| f.join("src").is_dir()) {
            let name = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let (files, unsure) = files_below(&folder.join("src"), &root)?;
            crates.push(Crate { name, files, unsure });
        }
    }
    with_harness(&crates, |file| match std::fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", file.display())),
    })
}

/// The files under `src`, through links too, and whether one leads to a folder outside `root`, which isn't read.
fn files_below(src: &Path, root: &Path) -> anyhow::Result<(Vec<PathBuf>, bool)> {
    let (mut files, mut unsure) = (Vec::new(), false);
    let mut seen = BTreeSet::new();
    let mut todo = vec![src.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry.with_context(|| format!("read {}", dir.display()))?;
            let path = entry.path();
            let kind = entry.file_type().with_context(|| format!("read {}", path.display()))?;
            if kind.is_dir() {
                todo.push(path);
            } else if kind.is_file() {
                files.push(path);
            } else if kind.is_symlink() {
                // One that leads nowhere holds nothing for the compiler either.
                let Ok(real) = path.canonicalize() else { continue };
                if real.is_file() {
                    files.push(real);
                } else if real.is_dir() && !real.starts_with(root) {
                    unsure = true;
                } else if real.is_dir() && seen.insert(real.clone()) {
                    todo.push(real);
                }
            }
        }
    }
    Ok((files, unsure))
}

/// Whether [`harness_crates_in_tree`] has to follow a link in these entries of `crates/` and `apps/`, and so needs those of
/// all the commit: one in place of either, of a crate or of its `src/`, or below that.
pub(crate) fn has_link(entries: &[Entry]) -> bool {
    entries.iter().filter(|e| e.is_link()).any(|e| e.path.split('/').nth(2).is_none_or(|part| part == "src"))
}

/// What a path in a commit leads to.
enum Place {
    File(String),
    Folder(String),
    Nothing,
    /// In a submodule or outside the repository.
    Unknown,
}

struct Tree<'a>(BTreeMap<&'a str, &'a Entry>);

impl<'a> Tree<'a> {
    /// Every entry under `folder`; an empty one is the top.
    fn below(&self, folder: &str) -> impl Iterator<Item = (&'a str, &'a Entry)> {
        let start = if folder.is_empty() { String::new() } else { format!("{folder}/") };
        self.0
            .range::<str, _>((Bound::Included(start.as_str()), Bound::Unbounded))
            .map(|(path, entry)| (*path, *entry))
            .take_while(move |(path, _)| path.starts_with(&start))
    }

    /// Follows the links in `path`, with `text` giving a link's target.
    fn find(&self, path: &str, text: &mut impl FnMut(&str) -> anyhow::Result<Option<String>>) -> anyhow::Result<Place> {
        let mut todo: Vec<String> = path.rsplit('/').map(str::to_owned).collect();
        let mut at: Vec<String> = Vec::new();
        let mut links = 0;
        while let Some(part) = todo.pop() {
            match part.as_str() {
                ".." if at.pop().is_none() => return Ok(Place::Unknown),
                "" | "." | ".." => continue,
                _ => at.push(part),
            }
            let here = at.join("/");
            match self.0.get(here.as_str()) {
                Some(link) if link.is_link() => {
                    links += 1;
                    if links > 40 {
                        return Ok(Place::Nothing);
                    }
                    let Some(target) = text(&link.oid)?.filter(|target| !target.starts_with('/')) else { return Ok(Place::Unknown) };
                    at.pop();
                    todo.extend(target.rsplit('/').map(str::to_owned));
                }
                Some(entry) if entry.is_file() => {
                    return Ok(if todo.is_empty() { Place::File(entry.oid.clone()) } else { Place::Nothing });
                }
                Some(_) => return Ok(Place::Unknown),
                None if self.below(&here).next().is_none() => return Ok(Place::Nothing),
                None => {}
            }
        }
        Ok(Place::Folder(at.join("/")))
    }
}

/// [`harness_crates`] for a commit, from its entries (`git ls-tree -r`; those under `crates/` and `apps/` are enough unless
/// [`has_link`]), with `text` giving a blob's text, or `None` for one that isn't UTF-8. What leads into a submodule or out
/// of the repository is an error: the checkout would look into it, and the tree can't.
pub(crate) fn harness_crates_in_tree(
    entries: &[Entry],
    mut text: impl FnMut(&str) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Vec<String>> {
    let tree = Tree(entries.iter().map(|e| (e.path.as_str(), e)).collect());
    let unknown = |path: &str| {
        anyhow::anyhow!(
            "{path} is a submodule or leads out of the commit, so its Kani harnesses can't be read from there: check out --head and \
             leave it out"
        )
    };
    let mut crates = Vec::new();
    for top in TOPS {
        let folder = match tree.find(top, &mut text)? {
            Place::Folder(folder) => folder,
            Place::Unknown => return Err(unknown(top)),
            Place::File(_) | Place::Nothing => continue,
        };
        let skip = if folder.is_empty() { 0 } else { folder.len() + 1 };
        let names: BTreeSet<&str> = tree.below(&folder).filter_map(|(path, _)| path[skip..].split('/').next()).collect();
        for name in names {
            let src = match tree.find(&format!("{top}/{name}/src"), &mut text)? {
                Place::Folder(src) => src,
                Place::Unknown => return Err(unknown(&format!("{top}/{name}"))),
                Place::File(_) | Place::Nothing => continue,
            };
            let mut files = Vec::new();
            let mut seen = BTreeSet::from([src.clone()]);
            let mut todo = vec![src];
            while let Some(dir) = todo.pop() {
                for (path, entry) in tree.below(&dir) {
                    if entry.is_file() {
                        files.push(entry.oid.clone());
                        continue;
                    }
                    match tree.find(path, &mut text)? {
                        Place::File(oid) => files.push(oid),
                        Place::Folder(folder) if seen.insert(folder.clone()) => todo.push(folder),
                        Place::Folder(_) | Place::Nothing => {}
                        Place::Unknown => return Err(unknown(path)),
                    }
                }
            }
            crates.push(Crate { name: name.to_owned(), files, unsure: false });
        }
    }
    with_harness(&crates, |oid| text(oid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_has_a_harness() {
        for text in [
            "#[cfg(kani)] mod proofs {}",
            "#[cfg(all(kani, feature = \"x\"))] mod proofs {}",
            "#[cfg(not(kani))] mod proofs {}",
            "cfg(kani)",
            "// a comment mentioning cfg(kani) counts, as it did for grep",
            "x cfg( test ) kani",
            "#[cfg_attr(kani, kani::proof)]",
            "#[cfg_attr(all(kani, feature = \"x\"), kani::proof_for_contract(f))]",
            "#[cfg_attr(not(test), cfg_attr(kani, kani::unwind(3)))]",
            "#[cfg_attr(feature = \"verify\", kani::proof)]",
            "    kani::proof",
            "#[kani::proof]",
            "#[::kani::proof]",
            "#[cfg_attr(kani)]",
            "use kani::proof;\n#[proof]\nfn x() {}\n",
            "use kani::{any, proof};",
            "use ::kani::*;",
            "use kani as k;\n#[k::proof]\nfn x() {}\n",
            "pub(crate) use {core::fmt, kani as k};",
            "extern crate kani as k;",
            "use {\n    kani as k,\n    core::fmt,\n};\n",
            "#[cfg(any(\n    test,\n    all(kani),\n))]\nmod proofs;\n",
            "#[cfg(all(\n    not(test),\n    kani\n))]\nmod proofs;\n",
        ] {
            assert!(has_kani(text), "{text}");
        }
        for text in [
            "#[cfg(kani_verifier)]",
            "#[cfg(kant)]",
            "#[cfg(_kani)]",
            "#[cfg(kani_)]",
            "kani cfg(test)",
            "#[cfg (kani)]",
            "cfg(",
            "fn main() {}",
            "#[cfg_attr(test, test)]",
            "#[cfg_attr(kani_verifier, x)]",
            "my_kani::proof",
            "cfg_attr(",
            "#[cfg(test)]\nmod tests {} // not kani",
            "// we use kani as a prover, and kani, too",
            "let tool = \"kani\";",
            "assert!(!has_harness(\"kani::any(); // no cfg\"));",
            "    let x: u8 =\n        kani::any();",
            "/// They use kani::any for each input.",
            "Outcome {\n    kani,\n}",
        ] {
            assert!(!has_kani(text), "{text}");
        }
    }

    /// The crates of these `(crate, text)` files that have a harness.
    fn found(files: &[(&str, &str)]) -> Vec<String> {
        let crates: Vec<_> = files.iter().map(|(name, text)| Crate { name: (*name).into(), files: vec![*text], unsure: false }).collect();
        with_harness(&crates, |text| Ok(Some((*text).to_owned()))).expect("scan")
    }

    #[test]
    fn a_harness_that_a_macro_makes_is_found_where_the_macro_is_used() {
        let rules = "#[macro_export]\nmacro_rules! prove {\n    ($n:ident) => {\n        #[kani::proof]\n        fn $n() {}\n    };\n}\n\n\
                     #[macro_export]\nmacro_rules! count {\n    () => { 1 };\n}\n";
        assert_eq!(found(&[("a", "m::prove!(x);\n"), ("b", "count!();\nif prove != 1 {}\n"), ("m", rules)]), ["a", "m"]);
        // Through another macro, one with another name, and one with a bracket in a string.
        let outer = "macro_rules! outer { ($n:ident) => { m::prove!($n); } }\nmacro_rules! other { () => {} }\n";
        assert_eq!(found(&[("a", "outer!(x);\n"), ("b", "other!();\n"), ("m", rules), ("o", outer)]), ["a", "m", "o"]);
        assert_eq!(found(&[("a", "use m::prove as p;\np!(x);\n"), ("m", rules)]), ["a", "m"]);
        let odd = "macro_rules! odd {\n    () => {\n        const C: &str = \"}}\";\n        mod x {\n        }\n        #[kani::proof]\n        fn y() {}\n    };\n}\n";
        assert_eq!(found(&[("a", "odd!();\n"), ("m", odd)]), ["a", "m"]);
        // Attributes and derives.
        let attribute =
            "#[proc_macro_attribute]\npub fn verified(a: TokenStream, b: TokenStream) -> TokenStream { quote!(#[kani::proof] #b) }\n";
        assert_eq!(found(&[("a", "#[verified]\nfn x() {}\n"), ("b", "fn unverified() {}\n"), ("m", attribute)]), ["a", "m"]);
        let derive = "#[proc_macro_derive(Proved)]\npub fn derive(a: TokenStream) -> TokenStream { quote!(#[kani::proof] fn x() {}) }\n";
        assert_eq!(found(&[("a", "#[derive(\n    Clone,\n    Proved,\n)]\nstruct X;\n"), ("m", derive)]), ["a", "m"]);
        assert_eq!(found(&[("a", "count!();\n"), ("m", "macro_rules! count { () => {} }\n#[cfg(kani)]\nmod proofs {}\n")]), ["m"]);
    }

    fn entry(mode: &str, oid: &str, path: &str) -> Entry {
        Entry { mode: mode.into(), oid: oid.into(), path: path.into(), exact: true }
    }

    /// The harness crates of a tree in which an object's name is its text, `h` a harness.
    fn in_tree(entries: &[(&str, &str, &str)]) -> anyhow::Result<Vec<String>> {
        let entries: Vec<Entry> = entries.iter().map(|(mode, oid, path)| entry(mode, oid, path)).collect();
        harness_crates_in_tree(&entries, |oid| Ok(Some(if oid == "h" { "#[cfg_attr(kani, kani::proof)]\n" } else { oid }.to_owned())))
    }

    #[test]
    fn a_tree_has_the_harness_crates_a_checkout_would_have() {
        let entries = [
            ("100644", "h", "apps/b/src/lib.rs"),
            ("100644", "h", "apps/z/src/deep/lib.rs"),
            ("100644", "h", "crates/b/src/lib.rs"),
            ("100644", "x", "crates/a/src/lib.rs"),
            ("100644", "h", "crates/a/Cargo.toml"),
            ("100644", "h", "crates/srcs/srcfile.rs"),
            ("100644", "h", "docs/a/src/lib.rs"),
        ];
        assert_eq!(in_tree(&entries).expect("scan"), ["b", "z"]);
        // What the checkout would look into and the tree can't is an error, never "no harness".
        for (mode, oid, path) in [
            ("160000", "x", "crates/sub"),
            ("160000", "x", "apps/a/src/vendored"),
            ("160000", "x", "crates"),
            ("120000", "/usr/src", "crates/a/src"),
            ("120000", "../../elsewhere", "crates/a"),
            ("120000", "../../../../elsewhere", "crates/a/src/x"),
        ] {
            let err = in_tree(&[(mode, oid, path)]).expect_err(path).to_string();
            assert!(err.contains(path.strip_suffix("/src").unwrap_or(path)) && err.contains("submodule or leads out"), "{err}");
        }
        assert!(harness_crates_in_tree(&[entry("100644", "h", "crates/a/src/lib.rs")], |_| anyhow::bail!("git")).is_err());
    }

    #[test]
    fn links_in_a_tree_are_followed() {
        let shared = ("100644", "h", "shared/x/src/lib.rs");
        for (name, link) in [
            ("a", ("120000", "../shared/x", "crates/a")),
            ("a", ("120000", "../../shared/x/src", "crates/a/src")),
            ("a", ("120000", "../../../shared/x/src/lib.rs", "crates/a/src/lib.rs")),
            ("a", ("120000", "../../../shared", "crates/a/src/below")),
            ("x", ("120000", "shared", "crates")),
        ] {
            assert!(has_link(&[entry(link.0, link.1, link.2)]));
            assert_eq!(in_tree(&[link, shared]).expect("scan"), [name], "{link:?}");
        }
        // #90: a file, nothing, and a circle are no crate, and no error.
        let file = ("100644", "x", "AGENTS.md");
        for target in ["../AGENTS.md", "../nowhere", "a", "../AGENTS.md/x", ".."] {
            assert_eq!(in_tree(&[("120000", target, "crates/a"), file, shared]).expect("scan"), [""; 0], "{target}");
        }
        let circle = [("120000", "..", "crates/a/src/up"), ("120000", ".", "crates/a/src/here"), ("100644", "h", "crates/a/src/z.rs")];
        assert_eq!(in_tree(&circle).expect("scan"), ["a"]);
        assert!(!has_link(&[entry("120000", "x", "crates/a/LICENSE"), entry("100644", "x", "crates/a/src/lib.rs")]));
    }

    // The scan itself is exercised over fixture repositories in `tests/cli.rs`, where
    // `CARGO_TARGET_TMPDIR` is available; a binary's unit tests are not given it.
}
