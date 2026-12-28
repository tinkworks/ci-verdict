//! `ci-verdict pin <version> <release commit> <dist>`: the commit that a release's tag names. It is the release commit's
//! child that changes only `binary.json`, which gets the version and the SHA-256s of the built archives. No git and no
//! GitHub here: `src/fetch.rs` reads and writes with the git data API, so nothing is pushed to a branch, and the Release
//! workflow makes the tag.

use std::path::Path;

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};

/// `binary.json`, its keys in the order they are written. A key it doesn't know is an error: it would be lost.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    releases: String,
    version: String,
    sha256: Sums,
}

/// The checksum of each archive that a release has.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Sums {
    #[serde(rename = "x86_64-unknown-linux-musl")]
    x86_64_linux: String,
    #[serde(rename = "aarch64-unknown-linux-musl")]
    aarch64_linux: String,
    #[serde(rename = "aarch64-apple-darwin")]
    aarch64_mac: String,
}

/// What GitHub says a ref or an annotated tag is on.
#[derive(Deserialize)]
pub(crate) struct Object {
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

/// One of the refs that `git/matching-refs` finds, which start with the name asked for.
#[derive(Deserialize)]
pub(crate) struct Ref {
    #[serde(rename = "ref")]
    name: String,
    object: Object,
}

/// An annotated tag's own object.
#[derive(Deserialize)]
pub(crate) struct TagObject {
    tag: String,
    object: Object,
}

#[derive(Deserialize)]
pub(crate) struct Commit {
    pub(crate) sha: String,
    pub(crate) tree: Id,
    parents: Vec<Id>,
}

#[derive(Deserialize)]
pub(crate) struct Id {
    pub(crate) sha: String,
}

/// The root of a commit's files.
#[derive(Deserialize)]
pub(crate) struct Tree {
    truncated: bool,
    tree: Vec<Entry>,
}

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

/// What the tag of a version is on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Tagged {
    Commit(String),
    /// An annotated tag's object, which `peel` turns into the commit.
    Tag(String),
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A full commit or object id, as git writes it.
pub(crate) fn is_sha(text: &str) -> bool {
    is_hex(text, 40)
}

/// The checksum of the archive for `target`, from its `.sha256` file in `dist`.
fn checksum(version: &str, dist: &Path, target: &str) -> anyhow::Result<String> {
    let archive = format!("ci-verdict-{target}-v{version}.tar.gz");
    let path = dist.join(format!("{archive}.sha256"));
    let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    match text.split_whitespace().collect::<Vec<_>>()[..] {
        [hash, file] if is_hex(hash, 64) && file == archive => Ok(hash.to_owned()),
        _ => bail!("{} is not a checksum of {archive}", path.display()),
    }
}

/// `binary.json` as `old`, but for the version and the checksums of the archives in `dist`.
pub(crate) fn render(version: &str, dist: &Path, old: &str) -> anyhow::Result<String> {
    let old: Pin = serde_json::from_str(old).context("the release commit's binary.json")?;
    let sum = |target| checksum(version, dist, target);
    let sha256 = Sums {
        x86_64_linux: sum("x86_64-unknown-linux-musl")?,
        aarch64_linux: sum("aarch64-unknown-linux-musl")?,
        aarch64_mac: sum("aarch64-apple-darwin")?,
    };
    let mut text = serde_json::to_string_pretty(&Pin { releases: old.releases, version: version.to_owned(), sha256 })?;
    text.push('\n');
    Ok(text)
}

/// What exactly the tag `v<version>` is on, or nothing when `refs` doesn't have it.
pub(crate) fn tagged(version: &str, refs: Vec<Ref>) -> anyhow::Result<Option<Tagged>> {
    let name = format!("refs/tags/v{version}");
    let Some(Object { kind, sha }) = refs.into_iter().find(|r| r.name == name).map(|r| r.object) else { return Ok(None) };
    match kind.as_str() {
        "commit" if is_sha(&sha) => Ok(Some(Tagged::Commit(sha))),
        "tag" if is_sha(&sha) => Ok(Some(Tagged::Tag(sha))),
        _ => bail!("the tag v{version} is on {kind} {sha}, not on a commit or a tag object"),
    }
}

/// The commit that the annotated tag `v<version>` is on, never another tag object.
pub(crate) fn peel(version: &str, tag: TagObject) -> anyhow::Result<String> {
    ensure!(tag.tag == format!("v{version}"), "the tag object of v{version} is of {}", tag.tag);
    let Object { kind, sha } = tag.object;
    ensure!(kind == "commit" && is_sha(&sha), "the tag v{version} is on {kind} {sha}, not on a commit");
    Ok(sha)
}

/// Whether the commit that a tag is on already may be the one this release gives it: the child of `release` whose files are
/// that commit's, but for a `binary.json` that says `rendered`.
pub(crate) fn reusable(tagged: &Commit, release: &Commit, trees: (Tree, Tree), pinned: &str, rendered: &str) -> anyhow::Result<()> {
    let parents: Vec<&str> = tagged.parents.iter().map(|parent| parent.sha.as_str()).collect();
    ensure!(parents == [release.sha.as_str()], "its parents are [{}], not the release commit {}", parents.join(", "), release.sha);
    let (tagged, release) = (without_pin(trees.0)?, without_pin(trees.1)?);
    ensure!(tagged == release, "it changes more than the release commit's binary.json");
    ensure!(pinned == rendered, "its binary.json doesn't pin these archives");
    Ok(())
}

/// The files at a commit's root but for what `binary.json` says, in an order of their own.
fn without_pin(tree: Tree) -> anyhow::Result<Vec<Entry>> {
    ensure!(!tree.truncated, "GitHub didn't list all of a commit's files");
    let mut entries = tree.tree;
    let pin = entries.iter_mut().find(|entry| entry.path == "binary.json").context("a commit has no binary.json")?;
    pin.sha.clear();
    entries.sort();
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = r#"{"releases": "https://example.invalid", "version": "1.2.2",
        "sha256": {"aarch64-apple-darwin": "", "x86_64-unknown-linux-musl": "", "aarch64-unknown-linux-musl": ""}}"#;

    fn id(digit: char) -> String {
        digit.to_string().repeat(40)
    }

    fn commit(sha: char, parents: &[char]) -> Commit {
        let parents = parents.iter().map(|p| Id { sha: id(*p) }).collect();
        Commit { sha: id(sha), tree: Id { sha: id('0') }, parents }
    }

    /// A root with a `binary.json` and a `src` of these ids.
    fn tree(pin: char, src: char) -> Tree {
        let entry =
            |path: &str, mode: &str, kind: &str, sha| Entry { path: path.into(), mode: mode.into(), kind: kind.into(), sha: id(sha) };
        Tree { truncated: false, tree: vec![entry("binary.json", "100644", "blob", pin), entry("src", "040000", "tree", src)] }
    }

    #[test]
    fn a_tag_is_found_by_its_whole_name() {
        let refs = |name: &str, kind: &str, sha: String| vec![Ref { name: name.into(), object: Object { kind: kind.into(), sha } }];
        assert_eq!(tagged("1.2.3", vec![]).expect("no tag"), None);
        assert_eq!(tagged("1.2.3", refs("refs/tags/v1.2.30", "commit", id('a'))).expect("another tag"), None);
        assert_eq!(tagged("1.2.3", refs("refs/tags/v1.2.3", "commit", id('a'))).expect("light"), Some(Tagged::Commit(id('a'))));
        assert_eq!(tagged("1.2.3", refs("refs/tags/v1.2.3", "tag", id('a'))).expect("annotated"), Some(Tagged::Tag(id('a'))));
        assert!(tagged("1.2.3", refs("refs/tags/v1.2.3", "tree", id('a'))).is_err());
        assert!(tagged("1.2.3", refs("refs/tags/v1.2.3", "commit", "aa".into())).is_err());
    }

    #[test]
    fn an_annotated_tag_gives_only_its_own_commit() {
        let tag = |tag: &str, kind: &str| TagObject { tag: tag.into(), object: Object { kind: kind.into(), sha: id('a') } };
        assert_eq!(peel("1.2.3", tag("v1.2.3", "commit")).expect("its commit"), id('a'));
        assert!(peel("1.2.3", tag("v1.2.4", "commit")).is_err());
        assert!(peel("1.2.3", tag("v1.2.3", "tag")).is_err());
    }

    #[test]
    fn only_the_pinning_commit_of_this_release_is_reused() {
        let release = commit('c', &['b']);
        let ok = |tagged: Commit, trees, pinned| reusable(&tagged, &release, trees, pinned, "new");
        ok(commit('d', &['c']), (tree('1', '5'), tree('2', '5')), "new").expect("the pinning commit");
        for (tagged, trees, pinned) in [
            (commit('d', &['b']), (tree('1', '5'), tree('2', '5')), "new"),
            (commit('d', &['c', 'b']), (tree('1', '5'), tree('2', '5')), "new"),
            (commit('d', &[]), (tree('1', '5'), tree('2', '5')), "new"),
            (commit('d', &['c']), (tree('1', '6'), tree('2', '5')), "new"),
            (commit('d', &['c']), (tree('1', '5'), tree('2', '5')), "other"),
            (commit('d', &['c']), (Tree { truncated: true, ..tree('1', '5') }, tree('2', '5')), "new"),
            (commit('d', &['c']), (Tree { truncated: false, tree: vec![] }, tree('2', '5')), "new"),
        ] {
            assert!(ok(tagged, trees, pinned).is_err());
        }
        // A binary.json that became a link or a program is a change too.
        let mut linked = tree('1', '5');
        linked.tree[0].mode = "120000".into();
        assert!(ok(commit('d', &['c']), (linked, tree('2', '5')), "new").is_err());
    }

    #[test]
    fn an_unknown_key_is_refused_before_any_archive_is_read() {
        let old = OLD.replacen('{', r#"{"more": 1, "#, 1);
        let error = format!("{:#}", render("1.2.3", Path::new("/nowhere"), &old).expect_err("a key would be lost"));
        assert!(error.contains("unknown field `more`"), "{error}");
        let error = format!("{:#}", render("1.2.3", Path::new("/nowhere"), OLD).expect_err("no archive"));
        assert!(error.contains("ci-verdict-x86_64-unknown-linux-musl-v1.2.3.tar.gz.sha256"), "{error}");
    }
}
