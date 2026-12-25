//! Which crates have Kani harnesses, found in a checkout or in a commit's tree: a file under a crate's `src/` with a
//! `cfg(…kani…)` or `cfg_attr(…kani…)` line, a `kani::proof` attribute, or an import from the `kani` crate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::blobs::{Entry, is_lfs_pointer};

/// The crates with Kani harnesses, by folder name.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Harnesses {
    pub(crate) names: Vec<String>,
    /// Those of `names` whose folder, or its `src/`, is a link: git names a change to their files by another path.
    pub(crate) linked: Vec<String>,
    /// Those of `names` that are there only because a submodule in them isn't checked out, so their files aren't known.
    pub(crate) absent: Vec<String>,
}

impl Harnesses {
    fn new(names: Vec<String>, links: &BTreeSet<String>) -> Self {
        let linked = names.iter().filter(|name| links.contains(*name)).cloned().collect();
        Self { names, linked, absent: Vec::new() }
    }
}

/// Whether `line` marks a Kani harness. It does when it holds `cfg(` or `cfg_attr(` and later a word `kani`, as
/// `grep -E 'cfg(_attr)?\(.*\bkani\b'` sees it, so `#[cfg(kani)]`, `#[cfg_attr(kani, kani::proof)]` and their nested
/// forms count; when it holds the path `kani::proof` (also `kani::proof_for_contract`), whatever the condition around
/// it; and when it imports from the crate or renames it, as `use kani::{any, proof};`, `use kani as k;` and
/// `extern crate kani;` do, since a harness can then be written as `#[proof]` or `#[k::proof]`. The `use` may be on an
/// earlier line, so `kani::{`, `kani::*` and a line that ends an item with `kani as k` count without one. A word
/// character is a letter, a digit or `_`, so `kani_verifier` and `kant` are not one, and a comment counts like any other
/// line: a line that may be a harness is one.
fn line_has_kani(line: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let starts_word = |i: usize| line[..i].chars().next_back().is_none_or(|c| !word(c));
    let ends_word = |i: usize| line[i..].chars().next().is_none_or(|c| !word(c));
    let opened = ["cfg(", "cfg_attr("].iter().filter_map(|open| line.find(open).map(|at| at + open.len())).min();
    // Looked for once, so that a long line costs no more than its length.
    let whole = |name: &str| line.match_indices(name).map(|(i, _)| i).find(|&i| starts_word(i) && ends_word(i + name.len()));
    let import = ["use", "extern"].into_iter().filter_map(whole).min();
    line.match_indices("kani").filter(|(i, _)| starts_word(*i) && ends_word(i + 4)).any(|(i, _)| {
        let rest = &line[i + 4..];
        let next = rest.trim_start();
        let member = next.strip_prefix("::").map(str::trim_start);
        let renamed = next.strip_prefix("as").filter(|name| name.starts_with(char::is_whitespace));
        let named = member.is_some() || renamed.is_some() || next.starts_with(';');
        // In a group, what follows the new name ends the item.
        let item = renamed.map(|name| name.trim_start().trim_start_matches(word).trim_start());
        opened.is_some_and(|start| start <= i)
            || member.is_some_and(|name| name.starts_with("proof") || name.starts_with(['{', '*']))
            || item.is_some_and(|end| end.is_empty() || end.starts_with([',', '}', ';']))
            || (named && import.is_some_and(|start| start < i))
    })
}

/// Whether the file `name` with this text may have a harness: a line [`line_has_kani`] accepts, or a Rust file that is a
/// Git LFS pointer, as its text isn't known.
fn text_has_kani(name: &str, text: &str) -> bool {
    let is_rust = Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
    text.lines().any(line_has_kani) || (is_rust && is_lfs_pointer(text))
}

/// Every crate with a Kani harness under `crates/*/src` then `apps/*/src` in `root`, sorted by
/// path within each, by folder name and each once. A crate folder without a `src/` has none, and
/// a repository with no such folders has none either; a file that isn't UTF-8 or can't be read
/// holds none, but a folder that can't be read is an error. `absent` are the submodules that aren't checked out: a crate
/// whose folder or `src/` is one, or has one under its `src/`, may have a harness, so it counts as one that has; with
/// `crates` or `apps` itself as one there are no names to give, which is an error.
pub(crate) fn harness_crates(root: &Path, absent: &[String]) -> anyhow::Result<Harnesses> {
    let mut unknown = Vec::new();
    let is_link = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
    let (mut names, mut links): (Vec<String>, BTreeSet<String>) = (Vec::new(), BTreeSet::new());
    for top in ["crates", "apps"] {
        let dir = root.join(top);
        anyhow::ensure!(
            !absent.iter().any(|path| path == top),
            "{top} is a submodule that isn't checked out, so its crates with Kani harnesses can't be told: check it out"
        );
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => Some(entries),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        let hidden: BTreeSet<PathBuf> =
            absent.iter().filter_map(|path| crate_of(path, top)).map(|name| dir.join(name).join("src")).collect();
        let mut srcs: Vec<PathBuf> = Vec::new();
        for entry in entries.into_iter().flatten() {
            // An entry that can't be read says nothing about the folders around it.
            let Ok(entry) = entry else { continue };
            let src = entry.path().join("src");
            if src.is_dir() {
                if is_link(&dir) || is_link(&entry.path()) || is_link(&src) {
                    links.insert(entry.file_name().to_string_lossy().into_owned());
                }
                srcs.push(src);
            }
        }
        srcs.extend(hidden.iter().cloned());
        srcs.sort();
        srcs.dedup();
        for src in srcs {
            let seen = src.is_dir() && has_harness(&src)?;
            if !seen && !hidden.contains(&src) {
                continue;
            }
            let Some(name) = src.parent().and_then(|crate_dir| crate_dir.file_name()).map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            if !names.contains(&name) {
                if !seen {
                    unknown.push(name.clone());
                }
                names.push(name);
            }
        }
    }
    Ok(Harnesses { absent: unknown, ..Harnesses::new(names, &links) })
}

/// The crate under `top` whose harnesses a submodule at `path` can hold: `path` is its folder, its `src/` or under that.
fn crate_of<'a>(path: &'a str, top: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(top)?.strip_prefix('/')?;
    let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
    (tail.is_empty() || tail == "src" || tail.starts_with("src/")).then_some(name)
}

/// Whether any file under `src` has a harness, as [`text_has_kani`] sees it.
fn has_harness(src: &Path) -> anyhow::Result<bool> {
    let mut stack = vec![src.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))?;
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                // A file that can't be read or isn't UTF-8 holds no harness this scan can see.
                let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
                if text_has_kani(&entry.file_name().to_string_lossy(), &text) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Whether `path` is where a crate's folder is, `crates/<name>` or `apps/<name>`, or its `src`; and that name.
fn crate_or_src(path: &str) -> Option<(&str, bool)> {
    let rest = path.strip_prefix("crates/").or_else(|| path.strip_prefix("apps/"))?;
    match rest.split_once('/') {
        None => Some((rest, false)),
        Some((name, "src")) => Some((name, true)),
        Some(_) => None,
    }
}

/// `entries` with each link in the place of a crate's folder, or of its `src/`, replaced by the files it leads to, under
/// the link's name, as the checkout has them; and the names of those crates. A link to a file is no crate and is left out.
/// `target` gives the files of the folder that the link at a path leads to, only those under its `src` when asked so, or
/// `None` when it is a file.
fn through_links(
    entries: Vec<Entry>,
    mut target: impl FnMut(&str, bool) -> anyhow::Result<Option<Vec<Entry>>>,
) -> anyhow::Result<(Vec<Entry>, BTreeSet<String>)> {
    let (mut found, mut links, mut left) = (Vec::new(), BTreeSet::new(), entries);
    // What a crate's link leads to can have a link as its `src`, and what that leads to lies deeper than either place.
    while let Some(entry) = left.pop() {
        let Some((name, is_src)) = crate_or_src(&entry.path).filter(|_| entry.mode == "120000") else {
            found.push(entry);
            continue;
        };
        let unreadable =
            || format!("{} is a link whose Kani harnesses can't be read from the commit: check out --head and leave it out", entry.path);
        anyhow::ensure!(entry.exact, "{}", unreadable());
        let Some(files) = target(&entry.path, !is_src).with_context(unreadable)? else { continue };
        links.insert(name.to_owned());
        left.extend(files.into_iter().map(|file| Entry { path: format!("{}/{}", entry.path, file.path), ..file }));
    }
    Ok((found, links))
}

/// [`harness_crates`] for a commit, from its entries under `crates/` and `apps/` (`git ls-tree -r`), with `target`
/// following a link as [`through_links`] says, and `text` giving a blob's text, or `None` for one that isn't UTF-8.
/// A crate folder, or its `src/`, that is a submodule or a link git can't follow in the commit, `crates` or `apps` as a
/// link, and a submodule under `src/`, is an error: the checkout would look into it, and the tree can't.
pub(crate) fn harness_crates_in_tree(
    entries: Vec<Entry>,
    target: impl FnMut(&str, bool) -> anyhow::Result<Option<Vec<Entry>>>,
    mut text: impl FnMut(&str) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Harnesses> {
    let (entries, links) = through_links(entries, target)?;
    let mut names: Vec<String> = Vec::new();
    for top in ["crates", "apps"] {
        // Each crate's files under its `src/`, by folder name.
        let mut srcs: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
        for entry in &entries {
            anyhow::ensure!(
                entry.path != top || entry.is_file(),
                "{top} is a link or a submodule, whose Kani harnesses can't be read from the commit: check out --head and leave it out"
            );
            let Some((name, rest)) =
                entry.path.strip_prefix(top).and_then(|p| p.strip_prefix('/')).map(|p| p.split_once('/').unwrap_or((p, "")))
            else {
                continue;
            };
            let in_src = rest.strip_prefix("src").filter(|tail| tail.is_empty() || tail.starts_with('/'));
            let unreadable = match in_src {
                _ if rest.is_empty() => !entry.is_file(),
                Some("") => !entry.is_file(),
                Some(_) => entry.mode == "160000",
                None => false,
            };
            anyhow::ensure!(
                !unreadable,
                "{} is a link or a submodule, whose Kani harnesses can't be read from the commit: check out --head and leave it out",
                entry.path
            );
            if in_src.is_some_and(|tail| !tail.is_empty()) && entry.is_file() {
                srcs.entry(name).or_default().push(entry);
            }
        }
        for (name, files) in srcs {
            if names.iter().any(|n| n == name) {
                continue;
            }
            for file in files {
                if text(&file.oid)?.is_some_and(|text| text_has_kani(&file.path, &text)) {
                    names.push(name.to_owned());
                    break;
                }
            }
        }
    }
    Ok(Harnesses::new(names, &links))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_a_harness_as_grep_sees_it() {
        for line in [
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
            "use kani::proof;",
            "    use kani::{any, proof};",
            "use ::kani::*;",
            "use kani as k;",
            "extern crate kani as k;",
            "pub(crate) use kani :: proof;",
            // Lines of an import that began on an earlier one, `use {`.
            "    kani::{any, proof},",
            "    ::kani::*,",
            "    std::fmt, kani :: {",
            "    kani as k,",
            "    kani as k}; // the end",
            "    kani as k",
            "#[macro_use] extern crate kani;",
            "#[kani :: proof]",
        ] {
            assert!(line_has_kani(line), "{line}");
        }
        for line in [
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
            "kani_macros::proof",
            "// proved with kani, as the rest",
            "let x: u8 = kani::any();",
            "// kani as the rest",
            "kani as k + 1",
            "my_kani::{proof}",
            "kani_macros::*,",
            "let x = kani::any::<u8>() * 2;",
            "// extern, not kani",
            "let reuse = kani::any();",
            "use_kani::proof",
            "use kani_macros::*;",
            "#[proof]",
            "cfg_attr(",
        ] {
            assert!(!line_has_kani(line), "{line}");
        }
        // `cfg(` and `kani` on different lines is not one line's match.
        assert!(!line_has_kani("cfg(") && !line_has_kani("kani)"));
    }

    fn entry(mode: &str, oid: &str, path: &str) -> Entry {
        Entry { mode: mode.into(), oid: oid.into(), path: path.into(), exact: true }
    }

    #[test]
    fn a_tree_has_the_harness_crates_a_checkout_would_have() {
        let text = |oid: &str| Ok(Some(if oid == "h" { "#[cfg_attr(kani, kani::proof)]\n" } else { "fn x() {}\n" }.to_owned()));
        let entries = [
            entry("100644", "h", "apps/b/src/lib.rs"),
            entry("100644", "h", "apps/z/src/deep/lib.rs"),
            entry("100644", "h", "crates/b/src/lib.rs"),
            entry("100644", "x", "crates/a/src/lib.rs"),
            entry("100644", "h", "crates/a/Cargo.toml"),
            entry("100644", "h", "crates/srcs/srcfile.rs"),
            entry("120000", "h", "crates/c/src/link.rs"),
            entry("100644", "h", "docs/a/src/lib.rs"),
        ];
        let none = |path: &str, _| -> anyhow::Result<Option<Vec<Entry>>> { anyhow::bail!("{path} was followed") };
        let found = harness_crates_in_tree(entries.to_vec(), none, text).expect("scan");
        assert_eq!((found.names, found.linked), (vec!["b".to_owned(), "z".to_owned()], vec![]));
        // What the checkout would look into and the tree can't is an error, never "no harness".
        for (mode, path) in [("160000", "crates/sub"), ("120000", "crates/a/src"), ("160000", "apps/a/src/vendored"), ("120000", "crates")]
        {
            let err = harness_crates_in_tree(vec![entry(mode, "h", path)], none, text).expect_err(path).to_string();
            assert!(err.contains(path) && err.contains("can't be read from the commit"), "{err}");
        }
        let unreadable = |_: &str| anyhow::bail!("git");
        assert!(harness_crates_in_tree(vec![entry("100644", "h", "crates/a/src/lib.rs")], none, unreadable).is_err());
    }

    #[test]
    fn a_link_in_the_place_of_a_crate_is_followed() {
        let text = |oid: &str| Ok(Some(if oid == "h" { "use kani::proof;\n" } else { "fn x() {}\n" }.to_owned()));
        let target = |path: &str, only_src: bool| {
            Ok(match (path, only_src) {
                ("crates/file", true) => None,
                ("crates/plain", true) => Some(vec![entry("100644", "x", "src/lib.rs")]),
                ("crates/proved", true) => Some(vec![entry("100644", "h", "src/deep/lib.rs")]),
                ("crates/twice", true) => Some(vec![entry("120000", "l", "src")]),
                ("crates/twice/src" | "apps/own/src", false) => Some(vec![entry("100644", "h", "lib.rs")]),
                ("crates/module", true) => Some(vec![entry("160000", "m", "src")]),
                _ => anyhow::bail!("{path}, {only_src}"),
            })
        };
        let links = |paths: &[&str]| -> Vec<Entry> { paths.iter().map(|path| entry("120000", "l", path)).collect() };
        let mut entries = links(&["crates/file", "crates/plain", "crates/proved", "crates/twice", "apps/own/src"]);
        entries.push(entry("100644", "h", "crates/own/src/lib.rs"));
        entries.push(entry("100644", "h", "crates/real/src/lib.rs"));
        let found = harness_crates_in_tree(entries, target, text).expect("scan");
        assert_eq!(found.names, ["own", "proved", "real", "twice"]);
        assert_eq!(found.linked, ["own", "proved", "twice"]);
        for path in ["crates/module", "crates/gone"] {
            let err = harness_crates_in_tree(links(&[path]), target, text).expect_err(path).to_string();
            assert!(err.contains(path) && err.contains("can't be read from the commit"), "{err}");
        }
    }

    #[test]
    fn a_submodule_holds_the_harnesses_of_the_crate_it_is_in() {
        for (path, want) in [
            ("crates/m", Some("m")),
            ("crates/m/src", Some("m")),
            ("crates/m/src/deep/vendored", Some("m")),
            ("crates/m/srcs", None),
            ("crates/m/vendored", None),
            ("crates", None),
            ("apps/m", None),
            ("cratesx/m", None),
        ] {
            assert_eq!(crate_of(path, "crates"), want, "{path}");
        }
    }

    #[test]
    fn a_rust_file_in_git_lfs_may_have_a_harness() {
        let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:0\nsize 1\n";
        assert!(text_has_kani("lib.rs", pointer) && !text_has_kani("logo.png", pointer) && !text_has_kani("lib.rs", "fn x() {}\n"));
    }

    // The scan itself is exercised over fixture repositories in `tests/cli.rs`, where
    // `CARGO_TARGET_TMPDIR` is available; a binary's unit tests are not given it.
}
