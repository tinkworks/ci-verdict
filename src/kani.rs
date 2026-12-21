//! Which crates have Kani harnesses, found in a checkout or in a commit's tree: a file under a crate's `src/` with a
//! `cfg(…kani…)` or `cfg_attr(…kani…)` line, or a `kani::proof` attribute.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::blobs::Entry;

/// Whether `line` marks a Kani harness. It does when it holds `cfg(` or `cfg_attr(` and later a word `kani`, as
/// `grep -E 'cfg(_attr)?\(.*\bkani\b'` sees it, so `#[cfg(kani)]`, `#[cfg_attr(kani, kani::proof)]` and their nested
/// forms count; and when it holds the path `kani::proof` (also `kani::proof_for_contract`), whatever the condition
/// around it. A word character is a letter, a digit or `_`, so `kani_verifier` and `kant` are not one, and a comment
/// counts like any other line: a line that may be a harness is one.
fn line_has_kani(line: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let starts_word = |text: &str, i: usize| text[..i].chars().next_back().is_none_or(|c| !word(c));
    if line.match_indices("kani::proof").any(|(i, _)| starts_word(line, i)) {
        return true;
    }
    let Some(start) = ["cfg(", "cfg_attr("].iter().filter_map(|open| line.find(open).map(|at| at + open.len())).min() else {
        return false;
    };
    let rest = &line[start..];
    rest.match_indices("kani").any(|(i, _)| starts_word(rest, i) && rest[i + 4..].chars().next().is_none_or(|c| !word(c)))
}

/// Every crate with a Kani harness under `crates/*/src` then `apps/*/src` in `root`, sorted by
/// path within each, by folder name and each once. A crate folder without a `src/` has none, and
/// a repository with no such folders has none either; a file that isn't UTF-8 or can't be read
/// holds none, but a folder that can't be read is an error.
pub(crate) fn harness_crates(root: &Path) -> anyhow::Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    for top in ["crates", "apps"] {
        let dir = root.join(top);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        let mut srcs: Vec<PathBuf> = Vec::new();
        for entry in entries {
            // An entry that can't be read says nothing about the folders around it.
            let Ok(entry) = entry else { continue };
            let src = entry.path().join("src");
            if src.is_dir() {
                srcs.push(src);
            }
        }
        srcs.sort();
        for src in srcs {
            if !has_harness(&src)? {
                continue;
            }
            let Some(name) = src.parent().and_then(|crate_dir| crate_dir.file_name()).map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Ok(names)
}

/// Whether any file under `src` has a line [`line_has_kani`] accepts.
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
                if text.lines().any(line_has_kani) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// [`harness_crates`] for a commit, from its entries under `crates/` and `apps/` (`git ls-tree -r`), with `text`
/// giving a blob's text, or `None` for one that isn't UTF-8. A crate folder, or its `src/`, that is a link or a
/// submodule, and a submodule under `src/`, is an error: the checkout would look into it, and the tree can't.
pub(crate) fn harness_crates_in_tree(
    entries: &[Entry],
    mut text: impl FnMut(&str) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    for top in ["crates", "apps"] {
        // Each crate's files under its `src/`, by folder name.
        let mut srcs: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
        for entry in entries {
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
                if text(&file.oid)?.is_some_and(|text| text.lines().any(line_has_kani)) {
                    names.push(name.to_owned());
                    break;
                }
            }
        }
    }
    Ok(names)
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
        assert_eq!(harness_crates_in_tree(&entries, text).expect("scan"), ["b", "z"]);
        // What the checkout would look into and the tree can't is an error, never "no harness".
        for (mode, path) in [("160000", "crates/sub"), ("120000", "crates/a/src"), ("160000", "apps/a/src/vendored"), ("120000", "crates")]
        {
            let err = harness_crates_in_tree(&[entry(mode, "h", path)], text).expect_err(path).to_string();
            assert!(err.contains(path) && err.contains("link or a submodule"), "{err}");
        }
        assert!(harness_crates_in_tree(&[entry("100644", "h", "crates/a/src/lib.rs")], |_| anyhow::bail!("git")).is_err());
    }

    // The scan itself is exercised over fixture repositories in `tests/cli.rs`, where
    // `CARGO_TARGET_TMPDIR` is available; a binary's unit tests are not given it.
}
