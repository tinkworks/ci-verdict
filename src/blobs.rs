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

    pub(crate) fn is_link(&self) -> bool {
        self.mode == "120000"
    }

    pub(crate) fn is_submodule(&self) -> bool {
        self.mode == "160000"
    }

    /// Nothing is there at this commit.
    pub(crate) fn is_gone(&self) -> bool {
        self.mode == "000000"
    }
}

/// A changed path at both commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Changed {
    pub(crate) old: Entry,
    pub(crate) new: Entry,
}

/// `git diff --raw -z --no-abbrev`: each changed path with its mode and object at both commits. A path that isn't there at
/// one of them has mode `000000` for it.
pub(crate) fn parse_raw_diff(out: &[u8]) -> anyhow::Result<Vec<Changed>> {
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
        let [old_mode, mode, old_oid, oid, _] = parts.as_slice() else {
            anyhow::bail!("git diff --raw: `{status}` has not five fields");
        };
        let path = fields.next().context("git diff --raw: a record without a path")?;
        entries.push(Changed { old: entry(old_mode, old_oid, path)?, new: entry(mode, oid, path)? });
    }
    Ok(entries)
}

/// The text in `bytes`, or `None` where it can't be told what a program would read in the file: it isn't UTF-8, it has a
/// NUL (as UTF-16 and encrypted files have), or it is a pointer that Git LFS replaces with another file.
pub(crate) fn text(bytes: Vec<u8>) -> Option<String> {
    // The names of the pointer's format, also those that Git LFS had before and still reads.
    let pointers = ["https://git-lfs.github.com/spec/", "https://hawser.github.com/spec/", "http://git-media.io/v/"];
    let text = String::from_utf8(bytes).ok()?;
    let pointer = text.strip_prefix("version ").is_some_and(|rest| pointers.iter().any(|p| rest.starts_with(p)));
    (!pointer && !text.contains('\0')).then_some(text)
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

fn entry(mode: &str, oid: &str, path: &[u8]) -> anyhow::Result<Entry> {
    ensure!(mode.len() == 6 && mode.bytes().all(|b| b.is_ascii_digit()), "git: `{mode}` isn't a mode");
    ensure!([40, 64].contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit()), "git: `{oid}` isn't an object id");
    ensure!(!path.is_empty(), "git: an empty path");
    let exact = std::str::from_utf8(path).is_ok();
    Ok(Entry { mode: mode.to_owned(), oid: oid.to_owned(), path: String::from_utf8_lossy(path).into_owned(), exact })
}

/// One `git cat-file --batch`, asked for one object at a time.
pub(crate) struct Blobs {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Blobs {
    pub(crate) fn start(dir: &Path) -> anyhow::Result<Self> {
        Self::run(dir, &["cat-file", "--batch"])
    }

    /// For [`Self::is_a_file`] only.
    pub(crate) fn start_following(dir: &Path) -> anyhow::Result<Self> {
        Self::run(dir, &["cat-file", "--batch-check", "--follow-symlinks"])
    }

    fn run(dir: &Path, args: &[&str]) -> anyhow::Result<Self> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start git cat-file")?;
        let stdin = child.stdin.take().context("git cat-file: no stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("git cat-file: no stdout")?);
        Ok(Self { child, stdin: Some(stdin), stdout })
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

    /// Whether `path` in the commit `rev` leads to a regular file of that commit, through any links. A folder, a submodule,
    /// a place outside the repository and nothing at all aren't one.
    pub(crate) fn is_a_file(&mut self, rev: &str, path: &str) -> anyhow::Result<bool> {
        ensure!(!path.contains('\n') && !rev.contains('\n'), "git cat-file: a name with a newline");
        let header = self.ask(&format!("{rev}:{path}"))?;
        // Where a link leads to that git can't follow comes after its length, on lines of its own.
        if let Some((_, size)) = header.split_once(' ').filter(|(k, _)| ["symlink", "dangling", "loop", "notdir"].contains(k)) {
            let size: u64 = size.parse().with_context(|| format!("git cat-file: `{header}`"))?;
            let end = size.checked_add(1).context("git cat-file: a size")?;
            let read = std::io::copy(&mut Read::by_ref(&mut self.stdout).take(end), &mut std::io::sink()).context("read git cat-file")?;
            ensure!(read == end, "git cat-file: `{header}` ended early");
            return Ok(false);
        }
        Ok(matches!(header.split(' ').collect::<Vec<_>>()[..], [_, "blob", _]))
    }

    /// Asks for one object, and returns the first line of the answer.
    fn ask(&mut self, object: &str) -> anyhow::Result<String> {
        let stdin = self.stdin.as_mut().context("git cat-file: closed")?;
        writeln!(stdin, "{object}").and_then(|()| stdin.flush()).context("ask git cat-file")?;
        let mut header = String::new();
        self.stdout.read_line(&mut header).context("read git cat-file")?;
        Ok(header.strip_suffix('\n').context("git cat-file: no answer")?.to_owned())
    }
}

impl Drop for Blobs {
    fn drop(&mut self) {
        // Closing its input ends it.
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "8b7fa4a131ff60d76128e595ed7437d342389562";
    const Z: &str = "0000000000000000000000000000000000000000";

    #[test]
    fn a_raw_diff_names_both_sides_of_each_path_as_bytes() {
        let out = format!(":000000 100644 {Z} {A} A\0src/\u{ff}.rs\0:100644 000000 {A} {Z} D\0gone\0");
        let mut out = out.into_bytes();
        // The name `src/\xff.rs`, which isn't UTF-8.
        let at = out.windows(2).position(|w| w == "\u{ff}".as_bytes()).expect("ÿ");
        out.splice(at..at + 2, [0xff]);
        let entries = parse_raw_diff(&out).expect("parse");
        assert_eq!(entries.len(), 2);
        let (new, gone) = (&entries[0].new, &entries[1].new);
        assert!(new.is_file() && !new.exact && new.path == "src/\u{fffd}.rs" && new.oid == A && entries[0].old.is_gone());
        assert!(gone.is_gone() && gone.exact && gone.path == "gone" && entries[1].old.is_file() && entries[1].old.oid == A);
        for bad in [&b":100644 A\0x\0"[..], b"100644 100644 a b M\0x\0", format!(":000000 100644 {Z} {A} A\0").as_bytes()] {
            assert!(parse_raw_diff(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        assert_eq!(parse_raw_diff(b"").expect("empty"), []);
    }

    #[test]
    fn a_text_that_stands_for_another_is_none() {
        let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a\nsize 12345\n";
        for unknown in [pointer.as_bytes(), b"version http://git-media.io/v/2\noid x\n", b"c\0f\0g\0(\0", b"\0GITCRYPT\0", b"\xff"] {
            assert_eq!(text(unknown.to_vec()), None, "{}", String::from_utf8_lossy(unknown));
        }
        for known in ["", "fn a() {}\n", "// see\nversion https://git-lfs.github.com/spec/v1\n", "version 2\n"] {
            assert_eq!(text(known.into()).as_deref(), Some(known));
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
