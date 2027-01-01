//! What the compile errors in a log say about the merges since the last green commit: the merge that last changed the
//! line an error points to, and the merges that add or remove a definition of a name it quotes. A suspect is not a
//! culprit: two merges that each build alone can break the build together, and a log can't say which. The text of the
//! log is from strangers, so only a validated path, a line number, an error code and names made of `[A-Za-z0-9_]` are
//! ever printed. Pure: no git; `main.rs` asks git for the blame and the patches.

use std::fmt::Write;

use crate::red::{Commit, Moves, body, in_name, short};

/// The errors of one log that are read, and no more: the first of a log are the ones that cause the rest.
const MAX_ERRORS: usize = 5;
/// The names read from one error.
const MAX_NAMES: usize = 8;
/// The lines of one error, which rustc prints as a block that ends with an empty line.
const MAX_BLOCK: usize = 80;
/// Reasons the line of an error can't be tied to a merge.
pub(crate) const NO_PLACE: &str = "the log has no place for it; it may be cut off";
pub(crate) const NO_SOURCE: &str = "the log doesn't show the source line, so it can't be checked against the file";
pub(crate) const OTHER_SOURCE: &str =
    "the source line in the log is not that line of the file at the commit the log is from (a job in a subfolder, or another commit?)";
pub(crate) const CUT_SOURCE: &str =
    "rustc cut the source line it shows in the log (at 140 columns), so it can't be checked against the file";
pub(crate) const EMPTY_SOURCE: &str =
    "that line of the file is empty, which any other empty line matches, so the log's line proves nothing";
pub(crate) const NOT_A_FILE: &str = "its place isn't a file of the repository (generated code, a dependency or the toolchain)";

/// Where rustc says an error is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// A path relative to the repository, and a line.
    Found { path: String, line: u32 },
    /// The log stops before the error says.
    Missing,
    /// Not a path that can be in the repository.
    NotAFile,
}

/// One error of the compiler in a log.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    /// `E0004`, if it has one.
    pub(crate) code: Option<String>,
    pub(crate) place: Place,
    /// The last segment of each path it quotes in backticks, as in `Shape::Circle(_)`.
    pub(crate) names: Vec<String>,
    /// There were more names than are kept.
    pub(crate) names_cut: bool,
    /// It says it originates in a macro, so the cause may not be at its place.
    pub(crate) in_macro: bool,
    /// The line of source that rustc shows for the place, as text to compare and never to print.
    pub(crate) source: Option<String>,
}

/// How the line of an error relates to the merges.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// The commit that last changed the line, on the first-parent chain.
    Merge(String),
    /// Nothing in the range changed it.
    Unchanged,
    Unknown(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// An `fn`, `struct`, `enum`, `trait`, `type`, `const`, `static`, `mod` or `union` of that name.
    Item,
    /// A line that has the shape of a variant or a field of that name; an expression has it too.
    Member,
}

/// A name an error quotes, and the merges that changed a definition of it, newest first.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Named {
    pub(crate) name: String,
    pub(crate) added: Vec<(String, Kind)>,
    pub(crate) removed: Vec<(String, Kind)>,
    /// Merges that both add and remove a line that may define it: a changed signature, or a move.
    pub(crate) changed: Vec<(String, Kind)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Blame {
    pub(crate) diagnostic: Diagnostic,
    pub(crate) line: Origin,
    /// `None` if the patches couldn't be read.
    pub(crate) named: Option<Vec<Named>>,
}

/// What is known of the errors of one job: of its log, or of the logs of all jobs with its name.
#[derive(Default)]
pub(crate) struct Errors {
    pub(crate) blames: Vec<Blame>,
    /// How many more errors the log has than are read.
    pub(crate) more: usize,
}

/// What is known of the errors of every job, in the order of `red::by_job`.
#[derive(Default)]
pub(crate) struct Compile {
    /// The commit whose lines the errors point to.
    pub(crate) logged_at: Option<String>,
    pub(crate) logs: Vec<Errors>,
}

/// What the first line of a compiler error says: `error[E0004]: ...` or `error: ...`.
enum Head {
    Code(String),
    Plain,
}

fn header(line: &str) -> Option<Head> {
    let rest = line.strip_prefix("error")?;
    if rest.starts_with(": ") {
        return Some(Head::Plain);
    }
    let code = rest.strip_prefix('[')?.split_once("]: ")?.0;
    (code.len() == 5 && code.starts_with('E') && code[1..].bytes().all(|b| b.is_ascii_digit())).then(|| Head::Code(code.to_owned()))
}

/// A path as the repository has it: relative, without `..`, and made of the characters of a name that is safe to print and to
/// give to git. A runner on Windows prints backslashes.
fn repo_path(text: &str) -> Option<String> {
    let path = if text.contains('/') { text.to_owned() } else { text.replace('\\', "/") };
    let safe = !path.is_empty()
        && path.len() <= 200
        && !path.starts_with(['/', '-'])
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./+-".contains(&b))
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    safe.then_some(path)
}

/// The place of an arrow line, `--> src/lib.rs:4:11`: `None` if it isn't one. The column is required, so that a line cut
/// short in its number (`src/lib.rs:1` for `:17:12`) is not read as a line.
fn place(arrow: &str) -> Option<Place> {
    let rest = ["--> ", "╭▸ ", "┌─ "].iter().find_map(|head| arrow.trim_start().strip_prefix(head))?.trim();
    let number =
        |s: &str| if !s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()) { s.parse::<u32>().ok() } else { None };
    let (rest, column) = rest.rsplit_once(':')?;
    let (path, line) = rest.rsplit_once(':')?;
    number(column)?;
    let line = number(line)?;
    Some(match repo_path(path) {
        Some(path) if line > 0 => Place::Found { path, line },
        _ => Place::NotAFile,
    })
}

/// Words that name nothing a merge can define, or too many of them.
const NOT_NAMES: &[&str] = &[
    "self", "Self", "crate", "super", "let", "mut", "ref", "dyn", "impl", "for", "where", "async", "await", "move", "true", "false", "str",
    "bool", "char", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64", "String", "Vec",
    "Option", "Some", "None", "Ok", "Err", "Result", "Box", "Default", "Clone", "Copy", "Debug", "Display",
];

/// The last segment of each path in the backticks of `text`, in order and without repeats.
fn quoted_names(text: &str, names: &mut Vec<String>, cut: &mut bool) {
    // The odd parts are between backticks, unless the last has no closing one.
    let parts: Vec<&str> = text.split('`').collect();
    for span in parts
        .iter()
        .enumerate()
        .filter(|(at, _)| at % 2 == 1 && at + 1 < parts.len())
        .map(|(_, span)| *span)
        .filter(|span| span.len() <= 80)
    {
        for token in span.split(|c: char| !(in_name(c) || c == ':')) {
            let name = token.rsplit("::").next().unwrap_or_default();
            let starts = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(in_name);
            if !starts || name.len() < 3 || name.len() > 64 || NOT_NAMES.contains(&name) || names.iter().any(|seen| seen == name) {
                continue;
            }
            if names.len() == MAX_NAMES {
                *cut = true;
            } else {
                names.push(name.to_owned());
            }
        }
    }
}

/// The errors of the compiler in a log, in order and without repeats, at most `MAX_ERRORS`, and how many more there are. An
/// error has the place on the line after it. One with a code and no place is kept: the log may stop in it.
pub(crate) fn diagnostics(text: &str) -> (Vec<Diagnostic>, usize) {
    let lines: Vec<String> = text.lines().map(body).collect();
    let mut found: Vec<Diagnostic> = Vec::new();
    let mut more = 0;
    for (at, line) in lines.iter().enumerate() {
        let Some(head) = header(line) else { continue };
        let block = lines[at + 1..]
            .iter()
            .take(MAX_BLOCK)
            .take_while(|l| !l.trim().is_empty() && !l.starts_with("error") && !l.starts_with("warning"))
            .collect::<Vec<_>>();
        let place = block.first().and_then(|arrow| place(arrow));
        let code = match head {
            Head::Code(code) => Some(code),
            Head::Plain if place.is_none() => continue,
            Head::Plain => None,
        };
        let (mut names, mut names_cut) = (Vec::new(), false);
        quoted_names(line, &mut names, &mut names_cut);
        // Not the lines of source: a string in them can have backticks. The labels under them start with `|`, the notes with `=`.
        for label in block.iter().filter(|l| l.trim_start().starts_with(['|', '='])) {
            quoted_names(label, &mut names, &mut names_cut);
        }
        let in_macro = block.iter().any(|l| l.contains("originates in the macro") || l.contains("in this macro invocation"));
        let source = match place {
            Some(Place::Found { line, .. }) => source_line(&block, line),
            _ => None,
        };
        let diagnostic = Diagnostic { code, place: place.unwrap_or(Place::Missing), names, names_cut, in_macro, source };
        if found.contains(&diagnostic) {
            continue;
        }
        if found.len() < MAX_ERRORS {
            found.push(diagnostic);
        } else {
            more += 1;
        }
    }
    (found, more)
}

/// The text of line `line` in the source that rustc shows under an error: `4 |     match s {`, after the gutter and as it is, with
/// rustc's marks for spans over several lines in front of it.
fn source_line(block: &[&String], line: u32) -> Option<String> {
    block.iter().find_map(|l| {
        let (number, text) = l.trim_start().split_once('|')?;
        (number.trim() == line.to_string()).then(|| text.strip_prefix(' ').unwrap_or(text).to_owned())
    })
}

/// What a line of source in the log says of a line of the file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Line {
    Same,
    /// Not the same line.
    Other,
    /// rustc cut the line it shows (at 140 columns): nothing can be said.
    Cut,
    /// An empty line is the same as any other empty line: nothing can be said.
    Empty,
}

/// Whether `shown`, the source line of the log after its gutter, is `file`, the line of the file: it ends with it, and what is
/// in front can only be rustc's marks for spans over several lines, `/` and `|`, and spaces: `| |/ match s {`, `||   1 => 2,`,
/// `//  foo(`. A line of the file can start with `|` or `//` itself. Neither is squeezed: rustc writes a tab as 4 spaces and
/// nothing else. A line longer than 140 columns is cut by rustc, with `...`, at its start, its end or both.
pub(crate) fn compare(shown: &str, file: &str) -> Line {
    let file = file.replace('\t', "    ");
    let (file, shown) = (file.trim_end(), shown.trim_end());
    if file.is_empty() {
        return Line::Empty;
    }
    if shown.strip_suffix(file).is_some_and(|marks| marks.chars().all(|c| matches!(c, '/' | '|' | ' '))) {
        return Line::Same;
    }
    let after_marks = shown.trim_start_matches(['/', '|', ' ']);
    let cut =
        (shown.ends_with("...") && !file.ends_with("...")) || (after_marks.starts_with("...") && !file.trim_start().starts_with("..."));
    if cut { Line::Cut } else { Line::Other }
}

/// The lines that `sha` adds and removes that may define `name`.
fn moves(changes: &Moves, name: &str, sha: &str) -> (u32, u32) {
    changes.get(name).and_then(|of_name| of_name.iter().find(|(by, ..)| by == sha)).map_or((0, 0), |(_, added, removed)| (*added, *removed))
}

/// The merges in `order` that add, remove or change a line that may define each of `names`. `items` and `members` are from
/// `red::moves_by` for `item` and `member`.
pub(crate) fn named(names: &[String], order: &[String], items: &Moves, members: &Moves) -> Vec<Named> {
    let mut all = Vec::new();
    for name in names {
        let mut of_name = Named { name: name.clone(), added: Vec::new(), removed: Vec::new(), changed: Vec::new() };
        for sha in order {
            for (kind, (added, removed)) in [(Kind::Item, moves(items, name, sha)), (Kind::Member, moves(members, name, sha))] {
                match (added, removed) {
                    (0, 0) => {}
                    (_, 0) => of_name.added.push((sha.clone(), kind)),
                    (0, _) => of_name.removed.push((sha.clone(), kind)),
                    _ => of_name.changed.push((sha.clone(), kind)),
                }
            }
        }
        all.push(of_name);
    }
    all
}

/// The name of the definition that a line of Rust is, if its first word is a keyword that defines one.
pub(crate) fn item(line: &str) -> Option<&str> {
    const KEYWORDS: [&str; 9] = ["fn", "struct", "enum", "trait", "type", "const", "static", "mod", "union"];
    let words: Vec<&str> = line.split_whitespace().take(12).collect();
    for (at, word) in words.iter().enumerate() {
        let next = words.get(at + 1).copied().unwrap_or_default();
        let abi = at > 0 && words[at - 1] == "extern" && word.starts_with('"');
        // `const fn` and `unsafe trait` still define what follows.
        let qualifies = abi
            || matches!(*word, "pub" | "async" | "unsafe" | "extern" | "default")
            || word.starts_with("pub(")
            || word.starts_with("#[")
            || (*word == "const" && matches!(next, "fn" | "unsafe" | "async" | "extern"));
        if qualifies {
            continue;
        }
        let name = match *word {
            "macro_rules!" => next,
            "static" if next == "mut" => words.get(at + 2).copied().unwrap_or_default(),
            word if KEYWORDS.contains(&word) => next,
            _ => return None,
        };
        let name = &name[..name.find(|c| !in_name(c)).unwrap_or(name.len())];
        return name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_').then_some(name);
    }
    None
}

/// The name that an indented line of Rust has the shape of a variant or a field of: `Circle(f64),`, `Arc { r: f64 },`,
/// `Empty,` or `radius: f64,`. An expression has these shapes too: it is a hint and never says more than "may".
pub(crate) fn member(line: &str) -> Option<&str> {
    const NOT_MEMBERS: [&str; 18] = [
        "let", "if", "else", "match", "return", "use", "mut", "fn", "for", "while", "loop", "break", "continue", "impl", "pub", "where",
        "struct", "enum",
    ];
    let text = line.trim_start();
    if text.len() == line.len() {
        return None;
    }
    let text = match text.strip_prefix("pub") {
        Some(rest) if rest.starts_with(' ') => rest.trim_start(),
        Some(rest) if rest.starts_with('(') => rest.split_once(')')?.1.trim_start(),
        _ => text,
    };
    let name = &text[..text.find(|c| !in_name(c)).unwrap_or(text.len())];
    let after = text[name.len()..].trim_start();
    let first = name.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') || NOT_MEMBERS.contains(&name) || NOT_NAMES.contains(&name) {
        return None;
    }
    // A call is `name(`; a variant has a capital.
    let shape = after.is_empty()
        || after.starts_with([',', '='])
        || (first.is_ascii_uppercase() && after.starts_with(['(', '{']))
        || (after.starts_with(':') && !after.starts_with("::"));
    shape.then_some(name)
}

fn label(d: &Diagnostic) -> String {
    d.code.as_ref().map_or_else(|| "error".to_owned(), |code| format!("error[{code}]"))
}

fn at(d: &Diagnostic) -> Option<String> {
    match &d.place {
        Place::Found { path, line } => Some(format!("{path}:{line}")),
        _ => None,
    }
}

/// What an error says about merge `sha`, for the line of the report that lists it.
pub(crate) fn notes(blames: &[Blame], sha: &str) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    for blame in blames {
        let error = label(&blame.diagnostic);
        if blame.line == Origin::Merge(sha.to_owned())
            && let Some(place) = at(&blame.diagnostic)
        {
            notes.push(format!("last changed `{place}`, where `{error}` is"));
        }
        for named in blame.named.iter().flatten() {
            let name = &named.name;
            for (verb, changes) in [("adds", &named.added), ("removes", &named.removed), ("changes", &named.changed)] {
                for (_, kind) in changes.iter().filter(|(by, _)| by == sha) {
                    // Names are matched by their last segment alone: another `name` can be what this line defines.
                    notes.push(match kind {
                        Kind::Item => format!("{verb} a line that may define `{name}`, a name `{error}` quotes"),
                        Kind::Member => format!("{verb} a line that may define the variant or field `{name}`, a name `{error}` quotes"),
                    });
                }
            }
        }
    }
    notes.dedup();
    let mut seen = std::collections::HashSet::new();
    notes.retain(|note| seen.insert(note.clone()));
    notes
}

/// The names of `blames` that merge `sha` adds or removes a definition of, for a pull request that ran before it landed.
pub(crate) fn changed_names<'a>(blames: &'a [Blame], sha: &str) -> Vec<&'a str> {
    let mut names: Vec<&str> = blames
        .iter()
        .flat_map(|b| b.named.iter().flatten())
        .filter(|n| n.added.iter().chain(&n.removed).chain(&n.changed).any(|(by, _)| by == sha))
        .map(|n| n.name.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// `abc1234`, and where it isn't in the list of merges.
fn merge(sha: &str, commits: &[Commit]) -> String {
    let out = if commits.iter().any(|c| c.sha == sha) { "" } else { " (not in the merges above)" };
    format!("`{}`{out}", short(sha))
}

pub(crate) fn names_list(names: &[&str]) -> String {
    names.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ")
}

/// The paragraph about the compile errors of one log, or nothing if it has none.
pub(crate) fn section(errors: &Errors, commits: &[Commit], base: &str, logged_at: Option<&str>) -> String {
    if errors.blames.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\nThis log has compile errors. A merge named here is a suspect and not a culprit: the log and the history may not settle \
         which is to blame, and two merges that each build alone can break the build together.\n",
    );
    if let Some(sha) = logged_at {
        let _ = writeln!(out, "\nLines are read as lines of `{}`, the commit the log is from.", short(sha));
    }
    for blame in &errors.blames {
        let d = &blame.diagnostic;
        let _ = writeln!(out, "\n- `{}`{}:", label(d), at(d).map_or(String::new(), |place| format!(" at `{place}`")));
        let mut involved: Vec<&str> = Vec::new();
        match &blame.line {
            Origin::Merge(sha) => {
                let _ = writeln!(out, "  - that line was last changed by {}", merge(sha, commits));
                involved.push(sha);
            }
            Origin::Unchanged => {
                let _ = writeln!(out, "  - that line is unchanged since `{}`, so no merge in the range last changed it", short(base));
            }
            Origin::Unknown(why) => {
                let _ = writeln!(out, "  - can't tell which merge last changed the line: {why}");
            }
        }
        let mut others: Vec<&str> = Vec::new();
        match &blame.named {
            None => {
                if !d.names.is_empty() {
                    let _ = writeln!(out, "  - can't tell which merges define what it quotes: git couldn't read the patches");
                }
            }
            Some(named) => {
                let mut unchanged = Vec::new();
                for n in named {
                    let mut parts = Vec::new();
                    for (verb, changes) in [("adds", &n.added), ("removes", &n.removed), ("changes", &n.changed)] {
                        for (sha, kind) in changes {
                            let what = match kind {
                                Kind::Item => "a line that may define it",
                                Kind::Member => "a line that may define it, as a variant or a field",
                            };
                            parts.push(format!("{} {verb} {what}", merge(sha, commits)));
                            others.push(sha);
                        }
                    }
                    if parts.is_empty() {
                        unchanged.push(n.name.as_str());
                    } else {
                        let _ = writeln!(out, "  - it quotes `{}`: {}", n.name, parts.join("; "));
                    }
                }
                if !unchanged.is_empty() {
                    let _ = writeln!(
                        out,
                        "  - no merge in the range adds, removes or changes a line that may define {}",
                        names_list(&unchanged)
                    );
                }
            }
        }
        others.sort_unstable();
        others.dedup();
        if let [line] = involved[..] {
            let different: Vec<String> = others.iter().filter(|sha| **sha != line).map(|sha| merge(sha, commits)).collect();
            if !different.is_empty() {
                let _ = writeln!(
                    out,
                    "  - not the same merge: the error is at a line from {} and quotes a name that a line changed by {} may define",
                    merge(line, commits),
                    different.join(", ")
                );
            } else if !others.is_empty() {
                let _ = writeln!(out, "  - the same merge changed that line and a line that may define a name it quotes");
            }
        }
        if d.in_macro {
            out.push_str("  - it originates in a macro: its cause may be where the macro is defined, not at that line\n");
        }
        if d.names_cut {
            out.push_str("  - it quotes more names than are looked at\n");
        }
    }
    if errors.more > 0 {
        let _ = writeln!(out, "\n{} more compile errors in this log are not looked at.", errors.more);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo check --workspace --keep-going` on a workspace whose crates show these errors: missing variants, a missing
    /// field, a non-exhaustive match in another crate than the enum, an error in a macro and one in generated code.
    const ERRORS: &str = include_str!("../tests/fixtures/rustc-errors.plain.txt");

    fn found(text: &str) -> Vec<(Option<String>, Option<String>, Vec<String>)> {
        diagnostics(text).0.into_iter().map(|d| (d.code.clone(), at(&d), d.names)).collect()
    }

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn reads_the_errors_of_a_real_log_with_their_places_and_the_names_they_quote() {
        let (errors, more) = diagnostics(ERRORS);
        assert_eq!(more, 0);
        let got = found(ERRORS);
        let (code, place, names) = &got[2];
        assert_eq!((code.as_deref(), place.as_deref()), (Some("E0004"), Some("app/src/lib.rs:4")));
        // The enum is named in a note under it, which is not read for names.
        assert_eq!(names, &strings(&["Circle", "Arc", "Shape"]));
        assert_eq!(got[0], (Some("E0599".into()), Some("app/src/lib.rs:17".into()), strings(&["Triangle", "Shape"])));
        assert_eq!(got[1], (Some("E0609".into()), Some("app/src/lib.rs:21".into()), strings(&["factor", "Config", "scale"])));
        // A macro: rustc points at its definition. Generated code: the place is outside the repository.
        assert_eq!(got[3], (Some("E0425".into()), Some("gen/src/lib.rs:2".into()), strings(&["undefined_thing"])));
        assert!(errors[3].in_macro && !errors[0].in_macro);
        assert_eq!(errors[4].place, Place::NotAFile);
        assert_eq!(errors.len(), 5, "`could not compile` and the summary lines are not errors");
    }

    #[test]
    fn reads_a_log_as_github_gives_it() {
        let mut wrapped = String::new();
        for l in ERRORS.lines() {
            let _ = write!(wrapped, "rust\tBuild\t2026-12-17T10:00:00.1234567Z \x1b[1m{l}\x1b[0m\r\n");
        }
        assert_eq!(found(&wrapped), found(ERRORS));
    }

    #[test]
    fn a_log_that_stops_in_an_error_says_so_and_does_not_guess() {
        let at = ERRORS.find("error[E0004]").expect("it is there");
        // Just the header, and the header and the arrow.
        let (errors, _) = diagnostics(&ERRORS[..at + 20]);
        assert_eq!(errors.last().map(|d| &d.place), Some(&Place::Missing));
        let arrow = ERRORS[at..].find("--> ").map(|i| at + i + 4).expect("it is there");
        let (errors, _) = diagnostics(&ERRORS[..arrow + 4]);
        assert_eq!(errors.last().map(|d| &d.place), Some(&Place::Missing), "a path cut short is not a place");
        let (errors, _) = diagnostics(&ERRORS[..arrow + 16]);
        assert_eq!(errors.last().map(|d| &d.place), Some(&Place::Missing), "nor is a line cut short");
        let (errors, _) = diagnostics(&ERRORS[..arrow + 18]);
        assert_eq!(at_of(errors.last()), Some("app/src/lib.rs:4".to_owned()));
    }

    fn at_of(d: Option<&Diagnostic>) -> Option<String> {
        d.and_then(at)
    }

    #[test]
    fn no_prefix_or_damaged_copy_of_a_log_panics_or_grows_the_work() {
        for end in (0..=ERRORS.len()).filter(|i| ERRORS.is_char_boundary(*i)) {
            let (errors, more) = diagnostics(&ERRORS[..end]);
            assert!(errors.len() <= MAX_ERRORS && errors.iter().all(|d| d.names.len() <= MAX_NAMES), "{end}");
            assert!(more <= 5, "{end}");
        }
        let bytes = ERRORS.as_bytes();
        for at in 0..bytes.len() {
            for byte in [b'`', b':', b'\n', 0xff, b'-', b'['] {
                let mut copy = bytes.to_vec();
                copy[at] = byte;
                let text = String::from_utf8_lossy(&copy);
                let (errors, _) = diagnostics(&text);
                assert!(errors.len() <= MAX_ERRORS);
            }
        }
    }

    #[test]
    fn many_errors_and_long_lines_are_cut_and_counted() {
        let one = "error[E0425]: cannot find value `x` in this scope\n --> src/a.rs:1:1\n  |\n";
        let many: String = (1..=40).map(|i| one.replace("src/a.rs:1", &format!("src/a.rs:{i}"))).collect();
        let (errors, more) = diagnostics(&many);
        assert_eq!((errors.len(), more), (5, 35));
        let long = format!("error[E0425]: cannot find `{}`\n --> src/a.rs:1:1\n{}", "a".repeat(1 << 20), "|".repeat(1 << 20));
        assert_eq!(diagnostics(&long).0[0].names, Vec::<String>::new());
        let mut names = String::new();
        for i in 0..100 {
            let _ = write!(names, "`name_{i}` ");
        }
        let (errors, _) = diagnostics(&format!("error: {names}\n --> src/a.rs:1:1\n"));
        assert_eq!((errors[0].names.len(), errors[0].names_cut), (MAX_NAMES, true));
    }

    #[test]
    fn a_place_is_only_a_path_of_the_repository() {
        let place = |p: &str| place(&format!(" --> {p}"));
        let found = |path: &str, line| Some(Place::Found { path: path.to_owned(), line });
        assert_eq!(place("src/a.rs:4:11"), found("src/a.rs", 4));
        assert_eq!(place("src\\a.rs:4:11"), found("src/a.rs", 4), "a runner on Windows");
        for bad in [
            "/root/.cargo/registry/src/x/lib.rs:1:1",
            "C:\\x\\lib.rs:1:1",
            "../x/lib.rs:1:1",
            "a/../b.rs:1:1",
            "-L/x.rs:1:1",
            "<macros>:1:1",
            "src/a b.rs:1:1",
            "src/`a`.rs:1:1",
            "src/a.rs:0:1",
            "src//a.rs:1:1",
            ":1:1",
        ] {
            assert_eq!(place(bad), Some(Place::NotAFile), "{bad}");
        }
        for cut in ["src/a.rs", "src/a.rs:4", "src/a.rs:4:", "src/a.rs:99999999999:1", "src/a.rs:4:x", ""] {
            assert_eq!(place(cut), None, "{cut}");
        }
        assert_eq!(place("src/a.rs:x:1"), None);
    }

    #[test]
    fn only_names_are_taken_from_the_text_in_backticks() {
        let names = |text: &str| {
            let (mut names, mut cut) = (Vec::new(), false);
            quoted_names(text, &mut names, &mut cut);
            names
        };
        assert_eq!(names("`Shape::Circle(_)` and `crate::a::b::Arc`"), strings(&["Circle", "Arc"]));
        assert_eq!(names("`Vec<Foo>` `&mut self` `i32` `Option`"), strings(&["Foo"]));
        assert_eq!(names("no backticks Circle"), Vec::<String>::new());
        assert_eq!(
            names("`[x](http://evil.example/) @octocat ::set-output name=x`"),
            strings(&["evil", "example", "octocat", "set", "output", "name"])
        );
        assert_eq!(names("`unclosed Circle"), Vec::<String>::new());
        assert_eq!(names("`日本語::名前` `Shape::`"), Vec::<String>::new());
    }

    #[test]
    fn reads_the_name_a_line_defines() {
        for (line, name) in [
            ("pub fn area(s: &Shape)", "area"),
            ("    pub(crate) async fn run()", "run"),
            ("const fn zero() -> u32", "zero"),
            ("pub const MAX: u32 = 3;", "MAX"),
            ("pub enum Shape {", "Shape"),
            ("struct Config;", "Config"),
            ("unsafe trait Marker {}", "Marker"),
            ("type Output = u32;", "Output"),
            ("pub mod shapes;", "shapes"),
            ("macro_rules! bad {", "bad"),
            ("#[derive(Debug)] struct Point {", "Point"),
            ("extern \"C\" fn hook()", "hook"),
            ("static mut COUNT: u32", "COUNT"),
        ] {
            assert_eq!(item(line), Some(name), "{line}");
        }
        for line in ["let fn_ = 1;", "// pub fn area()", "x.fn area()", "enum", "struct (u8)", "return struct_;", ""] {
            assert_eq!(item(line), None, "{line}");
        }
    }

    #[test]
    fn reads_the_name_a_line_has_the_shape_of_a_variant_or_a_field_of() {
        for (line, name) in [
            ("    Circle(f64),", "Circle"),
            ("    Arc { r: f64 },", "Arc"),
            ("    Empty,", "Empty"),
            ("    Last", "Last"),
            ("    radius: f64,", "radius"),
            ("    pub radius: f64,", "radius"),
            ("    pub(crate) radius: f64,", "radius"),
            ("    Zero = 0,", "Zero"),
        ] {
            assert_eq!(member(line), Some(name), "{line}");
        }
        for line in [
            "Circle(f64),",
            "    let x = 1;",
            "    foo(bar),",
            "    a::b,",
            "    Option::None,",
            "    // Circle,",
            "    None,",
            "    pub fn f(),",
            "    }",
            "",
        ] {
            assert_eq!(member(line), None, "{line}");
        }
    }

    fn commit(sha: &str) -> Commit {
        Commit { sha: sha.to_owned(), subject: "s".to_owned(), notes: Vec::new() }
    }

    fn blame(line: Origin, named: Option<Vec<Named>>) -> Blame {
        let d = Diagnostic {
            code: Some("E0004".into()),
            place: Place::Found { path: "app/src/lib.rs".into(), line: 4 },
            names: strings(&["Circle"]),
            names_cut: false,
            in_macro: false,
            source: None,
        };
        Blame { diagnostic: d, line, named }
    }

    fn added(sha: &str, kind: Kind) -> Named {
        Named { name: "Circle".into(), added: vec![(sha.to_owned(), kind)], removed: Vec::new(), changed: Vec::new() }
    }

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn section_of(blames: Vec<Blame>) -> String {
        let errors = Errors { blames, more: 0 };
        section(&errors, &[commit(B), commit(A)], C, Some(B))
    }

    #[test]
    fn two_different_merges_are_said_to_be_two() {
        let out = section_of(vec![blame(Origin::Merge(B.into()), Some(vec![added(A, Kind::Member)]))]);
        assert!(out.contains("that line was last changed by `bbbbbbb`"), "{out}");
        assert!(out.contains("`aaaaaaa` adds a line that may define it, as a variant or a field"), "{out}");
        assert!(
            out.contains(
                "not the same merge: the error is at a line from `bbbbbbb` and quotes a name that a line changed by `aaaaaaa` may define"
            ),
            "{out}"
        );
        let out = section_of(vec![blame(Origin::Merge(B.into()), Some(vec![added(B, Kind::Item)]))]);
        assert!(
            out.contains("the same merge changed that line and a line that may define a name it quotes") && !out.contains("not the same"),
            "{out}"
        );
    }

    #[test]
    fn says_can_t_tell_where_it_can_not() {
        let out = section_of(vec![blame(Origin::Unknown(NO_PLACE), None)]);
        assert!(out.contains("can't tell which merge last changed the line: the log has no place"), "{out}");
        assert!(out.contains("can't tell which merges define what it quotes"), "{out}");
        let out = section_of(vec![blame(
            Origin::Unchanged,
            Some(vec![Named { name: "Circle".into(), added: vec![], removed: vec![], changed: vec![] }]),
        )]);
        assert!(
            out.contains("unchanged since `ccccccc`")
                && out.contains("no merge in the range adds, removes or changes a line that may define `Circle`"),
            "{out}"
        );
        // A merge outside the list is named as such.
        let out = section_of(vec![blame(Origin::Merge(C.into()), None)]);
        assert!(out.contains("`ccccccc` (not in the merges above)"), "{out}");
        assert_eq!(section_of(Vec::new()), "");
    }

    #[test]
    fn the_notes_of_a_merge_say_what_it_did_and_never_more() {
        let blames = vec![blame(Origin::Merge(B.into()), Some(vec![added(A, Kind::Member)]))];
        assert_eq!(notes(&blames, B), ["last changed `app/src/lib.rs:4`, where `error[E0004]` is"]);
        assert_eq!(notes(&blames, A), ["adds a line that may define the variant or field `Circle`, a name `error[E0004]` quotes"]);
        assert_eq!(notes(&blames, C), Vec::<String>::new());
        assert_eq!(changed_names(&blames, A), ["Circle"]);
        assert_eq!(changed_names(&blames, B), Vec::<&str>::new());
    }

    #[test]
    fn the_merges_that_change_a_name_come_from_the_counts() {
        let mut items = Moves::new();
        items.insert("Circle".into(), vec![(A.into(), 1, 0), (C.into(), 0, 1), (B.into(), 1, 1)]);
        let mut members = Moves::new();
        members.insert("Circle".into(), vec![(B.into(), 2, 0)]);
        let order = vec![C.to_owned(), B.to_owned(), A.to_owned()];
        let got = named(&strings(&["Circle", "Gone"]), &order, &items, &members);
        assert_eq!(got[0].added, [(B.to_owned(), Kind::Member), (A.to_owned(), Kind::Item)]);
        assert_eq!(got[0].removed, [(C.to_owned(), Kind::Item)]);
        // One merge that removes a definition and adds another is not "no change".
        assert_eq!(got[0].changed, [(B.to_owned(), Kind::Item)]);
        assert!(got[1].added.is_empty() && got[1].removed.is_empty() && got[1].changed.is_empty());
    }

    #[test]
    fn a_merge_that_removes_one_definition_and_adds_another_is_named() {
        let changed = Named { name: "create".into(), added: vec![], removed: vec![], changed: vec![(A.to_owned(), Kind::Item)] };
        let blames = vec![blame(Origin::Unchanged, Some(vec![changed]))];
        assert_eq!(notes(&blames, A), ["changes a line that may define `create`, a name `error[E0004]` quotes"]);
        assert_eq!(changed_names(&blames, A), ["create"]);
        let out = section_of(blames);
        assert!(out.contains("`aaaaaaa` changes a line that may define it"), "{out}");
        assert!(!out.contains("no merge in the range adds"), "{out}");
    }

    #[test]
    fn a_name_match_is_only_ever_a_may() {
        let out = section_of(vec![blame(Origin::Merge(B.into()), Some(vec![added(A, Kind::Item)]))]);
        assert!(out.contains("`aaaaaaa` adds a line that may define it"), "{out}");
        assert!(out.contains("and quotes a name that a line changed by `aaaaaaa` may define"), "{out}");
        assert!(!out.contains("names an item") && !out.contains("adds a definition of"), "{out}");
    }

    #[test]
    fn the_source_line_of_the_place_is_read_from_the_log() {
        let (errors, _) = diagnostics(ERRORS);
        assert_eq!(errors[2].source.as_deref(), Some("    match s {"));
        assert_eq!(errors[0].source.as_deref(), Some("    Shape::Triangle(1.0)"));
        // The log cut after the arrow has none.
        let at = ERRORS.find("error[E0004]").expect("it is there");
        let (errors, _) = diagnostics(&ERRORS[..at + 60]);
        assert_eq!(errors.last().and_then(|d| d.source.clone()), None);
    }

    /// Real rustc output for errors over several lines, and the file it is from.
    #[test]
    fn a_source_line_with_rustcs_marks_is_the_line_of_the_file() {
        let sets = [
            (include_str!("../tests/fixtures/rustc-multiline.rs.txt"), include_str!("../tests/fixtures/rustc-multiline.plain.txt")),
            // Two spans that start in neighboring columns, the second on the place line: `|/` and `||`.
            (include_str!("../tests/fixtures/rustc-twomarks.rs.txt"), include_str!("../tests/fixtures/rustc-twomarks.plain.txt")),
            // A chain, two spans that start on one line, three deep, a doc comment, a line that starts with `|`.
            (include_str!("../tests/fixtures/rustc-marks.rs.txt"), include_str!("../tests/fixtures/rustc-marks.plain.txt")),
        ];
        for (file, log) in sets {
            let file: Vec<&str> = file.lines().collect();
            let (errors, _) = diagnostics(log);
            assert!(errors.len() == 5 || errors.len() == 1);
            for d in &errors {
                let Place::Found { line, .. } = d.place else { panic!("{d:?}") };
                let shown = d.source.as_deref().expect("the log shows the line");
                let at = line as usize - 1;
                assert_eq!(compare(shown, file[at]), Line::Same, "{line}: {shown:?}");
                // No neighbor is it, and a file of another commit, where lines moved, isn't.
                for other in [at - 1, at + 1] {
                    assert_ne!(compare(shown, file[other]), Line::Same, "{line}: {shown:?} / {:?}", file[other]);
                }
            }
        }
        let (errors, _) = diagnostics(include_str!("../tests/fixtures/rustc-twomarks.plain.txt"));
        assert_eq!(errors[0].source.as_deref(), Some("|/         match s {"));
        let (errors, _) = diagnostics(include_str!("../tests/fixtures/rustc-marks.plain.txt"));
        // A doc comment and a line that starts with a bar are lines of the file that start like marks; spans three deep.
        assert!(errors[0].source.as_deref().is_some_and(|s| s.trim_start().starts_with("///")));
        assert!(errors[3].source.as_deref().is_some_and(|s| s.trim_start().starts_with("| ")));
        assert!(errors[2].source.as_deref().is_some_and(|s| s.starts_with("|/") && s.contains("match s")), "{:?}", errors[2].source);
    }

    #[test]
    fn a_line_rustc_cuts_is_not_said_to_be_another_line() {
        let file: Vec<&str> = include_str!("../tests/fixtures/rustc-cut.rs.txt").lines().collect();
        let (errors, _) = diagnostics(include_str!("../tests/fixtures/rustc-cut.plain.txt"));
        assert_eq!(errors.len(), 2);
        for d in &errors {
            let Place::Found { line, .. } = d.place else { panic!("{d:?}") };
            let shown = d.source.as_deref().expect("shown");
            assert!(shown.contains("..."), "{shown:?}");
            assert_eq!(compare(shown, file[line as usize - 1]), Line::Cut, "{line}");
        }
        // A line that has `...` in it itself is judged as any other.
        assert_eq!(compare("    let x = 1; // ...", "    let x = 1; // ..."), Line::Same);
        assert_eq!(compare("    let x = 1; // ...", "    let x = 2; // ..."), Line::Other);
    }

    #[test]
    fn a_line_is_the_same_after_marks_and_only_after_marks() {
        // rustc draws `//` for two spans that start on one line; hand-written, as it was not made to here.
        assert_eq!(compare("//  foo(", "foo("), Line::Same);
        assert_eq!(compare(" | // not a mark", " // not a mark"), Line::Same);
        assert_eq!(compare("||   1 => 2u8,", "1 => 2u8,"), Line::Same);
        assert_eq!(compare("| |/     match s {  ", "    match s {"), Line::Same, "trailing space and nothing else");
        assert_eq!(compare("    a    b", "\ta\tb"), Line::Same, "a tab is four spaces");
        assert_eq!(compare("| foo x", "x"), Line::Other);
        assert_eq!(compare("|x", "y"), Line::Other);
        assert_eq!(compare("| x", "    x"), Line::Other, "less indentation");
        assert_eq!(compare("|", ""), Line::Empty);
        assert_eq!(compare("| x", "  "), Line::Empty);
    }

    #[test]
    fn nothing_from_the_log_but_names_paths_and_numbers_is_printed() {
        let log =
            "error[E0004]: `[click](https://evil.example)` @octocat ::error::boom\n --> src/a.rs:4:1\n  |\n  = note: `x` ::set-output\n";
        let (errors, _) = diagnostics(log);
        let blame = Blame { diagnostic: errors.into_iter().next().expect("one"), line: Origin::Unchanged, named: Some(Vec::new()) };
        let out = section_of(vec![blame]);
        for bad in ["evil", "octocat", "::", "](", "boom", "set-output"] {
            assert!(!out.contains(bad) || bad == "evil" && out.contains("`evil`"), "{bad}: {out}");
        }
        assert!(!out.lines().any(|l| l.starts_with("##") || l.starts_with("::")), "{out}");
    }
}
