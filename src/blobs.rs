//! The files of a commit, read from git's object store rather than the work tree: one `git cat-file --batch` for all of
//! them, and the names from `git diff --raw` and `git ls-tree`, as bytes, so a name that isn't UTF-8 is still read.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use anyhow::{Context, ensure};

/// What a tree says of a path: its mode and object, as git writes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) mode: String,
    pub(crate) oid: String,
    /// The name as git has it, lossily UTF-8, as `git diff` names it elsewhere.
    pub(crate) path: String,
    /// Whether the name was UTF-8, so `path` is the file's own name.
    pub(crate) exact: bool,
}

impl Entry {
    /// A regular file, executable or not; a link and a submodule are not.
    pub(crate) fn is_file(&self) -> bool {
        matches!(self.mode.as_str(), "100644" | "100755")
    }
}

/// The head side of `git diff --raw -z --no-abbrev`: for each changed path, its mode and object at the newer commit. A
/// path deleted there has mode `000000`.
pub(crate) fn parse_raw_diff(out: &[u8]) -> anyhow::Result<Vec<Entry>> {
    let mut fields = out.split(|&b| b == 0);
    let mut entries = Vec::new();
    while let Some(status) = fields.next() {
        if status.is_empty() {
            ensure!(fields.next().is_none(), "git diff --raw: an empty record");
            break;
        }
        let status = std::str::from_utf8(status).context("git diff --raw: a status that isn't UTF-8")?;
        // `:<old mode> <new mode> <old object> <new object> <status>`
        let parts: Vec<&str> = status.strip_prefix(':').context("git diff --raw: a record without `:`")?.split(' ').collect();
        let [_, mode, _, oid, _] = parts.as_slice() else {
            anyhow::bail!("git diff --raw: `{status}` has not five fields");
        };
        let path = fields.next().context("git diff --raw: a record without a path")?;
        entries.push(entry(mode, oid, path)?);
    }
    Ok(entries)
}

/// The entries of `git ls-tree -r -z`: `<mode> <type> <object>\t<path>` each.
pub(crate) fn parse_ls_tree(out: &[u8]) -> anyhow::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|&b| b == b'\t').context("git ls-tree: a record without a tab")?;
        let (head, path) = (&record[..tab], &record[tab + 1..]);
        let head = std::str::from_utf8(head).context("git ls-tree: a mode or object that isn't UTF-8")?;
        let [mode, _, oid] = head.split(' ').collect::<Vec<_>>()[..] else {
            anyhow::bail!("git ls-tree: `{head}` has not three fields");
        };
        entries.push(entry(mode, oid, path)?);
    }
    Ok(entries)
}

/// The submodules that `git ls-files -s -z` lists, `<mode> <object> <stage>\t<path>` each, by path.
pub(crate) fn submodules_in_index(out: &[u8]) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|&b| b == b'\t').context("git ls-files: a record without a tab")?;
        if record[..tab].starts_with(b"160000 ") {
            found.push(String::from_utf8_lossy(&record[tab + 1..]).into_owned());
        }
    }
    Ok(found)
}

fn entry(mode: &str, oid: &str, path: &[u8]) -> anyhow::Result<Entry> {
    ensure!(mode.len() == 6 && mode.bytes().all(|b| b.is_ascii_digit()), "git: `{mode}` isn't a mode");
    ensure!([40, 64].contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit()), "git: `{oid}` isn't an object id");
    ensure!(!path.is_empty(), "git: an empty path");
    let exact = std::str::from_utf8(path).is_ok();
    Ok(Entry { mode: mode.to_owned(), oid: oid.to_owned(), path: String::from_utf8_lossy(path).into_owned(), exact })
}

/// Whether `text` is what Git LFS commits in place of a file: a pointer, which says nothing about what the file contains.
/// Its first line names one of the versions that Git LFS reads, after any white space.
pub(crate) fn is_lfs_pointer(text: &str) -> bool {
    let versions = ["https://git-lfs.github.com/spec/", "https://hawser.github.com/spec/", "http://git-media.io/v/"];
    text.trim_start().strip_prefix("version ").is_some_and(|rest| versions.iter().any(|version| rest.starts_with(version)))
}

/// One `git cat-file`, asked for one object at a time.
pub(crate) struct Blobs {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Blobs {
    pub(crate) fn start(dir: &Path) -> anyhow::Result<Self> {
        Self::with(dir, &["--batch"])
    }

    /// For [`Blobs::target`] rather than [`Blobs::read`].
    pub(crate) fn links(dir: &Path) -> anyhow::Result<Self> {
        Self::with(dir, &["--batch-check", "--follow-symlinks"])
    }

    fn with(dir: &Path, how: &[&str]) -> anyhow::Result<Self> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .arg("cat-file")
            .args(how)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start git cat-file")?;
        let stdin = child.stdin.take().context("git cat-file: no stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("git cat-file: no stdout")?);
        Ok(Self { child, stdin: Some(stdin), stdout })
    }

    /// The first line of the answer about `object`.
    fn ask(&mut self, object: &str) -> anyhow::Result<String> {
        let stdin = self.stdin.as_mut().context("git cat-file: closed")?;
        writeln!(stdin, "{object}").and_then(|()| stdin.flush()).context("ask git cat-file")?;
        let mut header = String::new();
        self.stdout.read_line(&mut header).context("read git cat-file")?;
        Ok(header.strip_suffix('\n').context("git cat-file: no answer")?.to_owned())
    }

    /// Where the link at `path` in `tree` leads, through any further links: the id of a folder, or `None` for a file. It is
    /// an error if git finds neither in the tree, as for a link that leads outside it, nowhere or into a submodule.
    pub(crate) fn target(&mut self, tree: &str, path: &str) -> anyhow::Result<Option<String>> {
        // Git ends a question at a newline, and drops a carriage return before it.
        ensure!(!path.contains(['\n', '\r']), "a link with a line break in its name");
        let answer = self.ask(&format!("{tree}:{path}"))?;
        match answer.split(' ').collect::<Vec<_>>()[..] {
            [oid, "tree", _] if oid.bytes().all(|b| b.is_ascii_hexdigit()) => Ok(Some(oid.to_owned())),
            [oid, "blob", _] if oid.bytes().all(|b| b.is_ascii_hexdigit()) => Ok(None),
            _ => anyhow::bail!("git cat-file: `{answer}`"),
        }
    }

    /// The blob `oid`: `None` when it has more than `limit` bytes. Anything git doesn't give as a blob is an error.
    pub(crate) fn read(&mut self, oid: &str, limit: Option<u64>) -> anyhow::Result<Option<Vec<u8>>> {
        ensure!(oid.bytes().all(|b| b.is_ascii_hexdigit()), "`{oid}` isn't an object id");
        let header = self.ask(oid)?;
        let [got, kind, size] = header.split(' ').collect::<Vec<_>>()[..] else {
            anyhow::bail!("git cat-file: `{header}` for {oid}");
        };
        ensure!(got == oid && kind == "blob", "git cat-file: `{header}` for {oid}");
        let size: u64 = size.parse().with_context(|| format!("git cat-file: size `{size}`"))?;
        let mut bytes = Vec::new();
        let text = if limit.is_some_and(|limit| size > limit) {
            std::io::copy(&mut Read::by_ref(&mut self.stdout).take(size), &mut std::io::sink()).context("read git cat-file")?;
            None
        } else {
            Read::by_ref(&mut self.stdout).take(size).read_to_end(&mut bytes).context("read git cat-file")?;
            ensure!(u64::try_from(bytes.len()) == Ok(size), "git cat-file: {oid} ended early");
            Some(bytes)
        };
        let mut end = [0_u8];
        self.stdout.read_exact(&mut end).context("read git cat-file")?;
        ensure!(end == *b"\n", "git cat-file: {oid} doesn't end in a newline");
        Ok(text)
    }
}

impl Drop for Blobs {
    fn drop(&mut self) {
        // Closing its input isn't enough: after an answer that wasn't read to its end, it may still be writing.
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "8b7fa4a131ff60d76128e595ed7437d342389562";
    const Z: &str = "0000000000000000000000000000000000000000";

    #[test]
    fn a_raw_diff_names_the_head_side_of_each_path_as_bytes() {
        let out = format!(":000000 100644 {Z} {A} A\0src/\u{ff}.rs\0:100644 000000 {A} {Z} D\0gone\0");
        let mut out = out.into_bytes();
        // The name `src/\xff.rs`, which isn't UTF-8.
        let at = out.windows(2).position(|w| w == "\u{ff}".as_bytes()).expect("ÿ");
        out.splice(at..at + 2, [0xff]);
        let entries = parse_raw_diff(&out).expect("parse");
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_file() && !entries[0].exact && entries[0].path == "src/\u{fffd}.rs" && entries[0].oid == A);
        assert!(!entries[1].is_file() && entries[1].exact && entries[1].mode == "000000" && entries[1].path == "gone");
        for bad in [&b":100644 A\0x\0"[..], b"100644 100644 a b M\0x\0", format!(":000000 100644 {Z} {A} A\0").as_bytes()] {
            assert!(parse_raw_diff(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        assert_eq!(parse_raw_diff(b"").expect("empty"), []);
    }

    #[test]
    fn the_index_names_its_submodules() {
        let out = format!("100644 {A} 0\tcrates/a/src/lib.rs\0160000 {A} 0\tcrates/b c\0120000 {A} 0\tapps/c\0");
        assert_eq!(submodules_in_index(out.as_bytes()).expect("parse"), ["crates/b c"]);
        assert_eq!(submodules_in_index(b"").expect("empty"), Vec::<String>::new());
        assert!(submodules_in_index(b"160000 crates/b\0").is_err());
    }

    #[test]
    fn an_lfs_pointer_is_told_by_its_first_line() {
        for version in ["https://git-lfs.github.com/spec/v1", "https://hawser.github.com/spec/v1", "http://git-media.io/v/2"] {
            assert!(is_lfs_pointer(&format!("version {version}\noid sha256:{A}\nsize 12\n")), "{version}");
        }
        assert!(is_lfs_pointer("\n version https://git-lfs.github.com/spec/v1\r\n"), "Git LFS trims it too");
        for text in ["", "version 1\n", "// version https://git-lfs.github.com/spec/v1\n", "https://git-lfs.github.com/spec/v1\n"] {
            assert!(!is_lfs_pointer(text), "{text}");
        }
    }

    #[test]
    fn ls_tree_entries_keep_their_mode() {
        let out = format!("100644 blob {A}\tcrates/a/src/lib.rs\0160000 commit {A}\tcrates/b\0120000 blob {A}\tapps/c/src\0");
        let entries = parse_ls_tree(out.as_bytes()).expect("parse");
        let modes: Vec<(&str, bool)> = entries.iter().map(|e| (e.path.as_str(), e.is_file())).collect();
        assert_eq!(modes, [("crates/a/src/lib.rs", true), ("crates/b", false), ("apps/c/src", false)]);
        assert!(parse_ls_tree(b"100644 blob x\tpath\0").is_err(), "not an object id");
        assert!(parse_ls_tree(format!("100644 blob {A} path\0").as_bytes()).is_err(), "no tab");
    }
}
