//! The tests that failed and then passed on a retry, from nextest's `JUnit` report: a `<testcase>` that holds a
//! `<flakyFailure>`; and those that failed, which hold a `<failure>` or an `<error>`. No XML library: only the tags count, and a report that doesn't end as it should is an error, as a
//! run that was killed while writing it would otherwise read as one without flaky tests.

use std::collections::BTreeSet;

use anyhow::{Context, bail, ensure};

/// A test: the `classname` of its test case, which nextest makes the binary's id, and its name.
pub(crate) type Test = (String, String);

/// The flaky tests of the `JUnit` report `text`, sorted, each once.
pub(crate) fn tests(text: &str) -> anyhow::Result<BTreeSet<Test>> {
    holding(text, &["flakyFailure"])
}

/// The failed tests of the `JUnit` report `text`, sorted, each once.
pub(crate) fn failed(text: &str) -> anyhow::Result<BTreeSet<Test>> {
    holding(text, &["failure", "error"])
}

/// The tests of the report `text` whose test case holds one of `tags`.
fn holding(text: &str, tags: &[&str]) -> anyhow::Result<BTreeSet<Test>> {
    let (mut found, mut cases) = (BTreeSet::new(), 0_usize);
    let mut open: Vec<&str> = Vec::new();
    let mut case: Option<Test> = None;
    let mut rest = text;
    let mut root = false;
    while let Some(at) = rest.find('<') {
        rest = &rest[at..];
        let skipped = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")].into_iter().find(|(start, _)| rest.starts_with(start));
        if let Some((start, end)) = skipped {
            let to = rest[start.len()..].find(end).with_context(|| format!("a `{start}` without its `{end}`"))?;
            rest = &rest[start.len() + to + end.len()..];
            continue;
        }
        let end = tag_end(rest).context("it ends inside a tag")?;
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            let name = name.trim_end();
            ensure!(open.pop() == Some(name), "`</{name}>` closes what isn't open");
            if name == "testcase" {
                case = None;
            }
            continue;
        }
        let (tag, closed) = tag.strip_suffix('/').map_or((tag, false), |tag| (tag, true));
        let name = tag.split(|c: char| c.is_ascii_whitespace()).next().unwrap_or_default();
        if open.is_empty() {
            ensure!(!root && matches!(name, "testsuites" | "testsuite"), "`<{name}>` is not the start of a JUnit report");
            root = true;
        }
        match name {
            "testcase" => {
                cases += 1;
                let called = attribute(tag, "name").context("a test case without a name")?;
                case = Some((attribute(tag, "classname").unwrap_or_default(), called));
            }
            _ if tags.contains(&name) && open.last() == Some(&"testcase") => found.extend(case.clone()),
            _ => {}
        }
        if !closed {
            open.push(name);
        }
    }
    if let Some(name) = open.last() {
        bail!("it ends inside `<{name}>`");
    }
    ensure!(cases > 0, "no test case in it");
    Ok(found)
}

/// Where the tag at the start of `text` ends: the first `>` that no attribute's quotes hold.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    text.char_indices().find_map(|(i, c)| {
        match quote {
            Some(open) if c == open => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => return Some(i),
            Some(_) | None => {}
        }
        None
    })
}

/// The value of the attribute `name` of `tag`, unescaped.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag.split_once(|c: char| c.is_ascii_whitespace())?.1;
    loop {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (value, next) = after[1..].split_once(quote)?;
        if key.trim() == name {
            return Some(unescaped(value));
        }
        rest = next;
    }
}

/// `text` with XML's references read. One that isn't known stays as it is.
fn unescaped(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let read = rest.split_once(';').and_then(|(reference, after)| {
            let c = match &reference[1..] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                number => {
                    let number = number.strip_prefix('#')?;
                    let code = number.strip_prefix('x').map_or_else(|| number.parse(), |hex| u32::from_str_radix(hex, 16));
                    char::from_u32(code.ok()?)?
                }
            };
            Some((c, after))
        });
        let (c, after) = read.unwrap_or(('&', &rest[1..]));
        out.push(c);
        rest = after;
    }
    out + rest
}

/// The part of the job summary that lists `tests`.
pub(crate) fn summary(tests: &BTreeSet<Test>) -> String {
    let n = tests.len();
    let mut out = format!("## {n} flaky {}: passed only on retry\n\n", if n == 1 { "test" } else { "tests" });
    for (class, name) in tests {
        out.push_str(&format!("- {} {}\n", crate::red::inert(class), crate::red::inert(name)));
    }
    out + "\nA retry hides a real bug: fix the test, or open an issue for it.\n"
}

/// The warning line of each of `tests`.
pub(crate) fn warnings(tests: &BTreeSet<Test>) -> String {
    let line = |(class, name): &Test| {
        let test = crate::audit::message(&crate::escaped(&format!("{class} {name}")));
        format!("::warning title=flaky test::{test} passed only on retry\n")
    };
    tests.iter().map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flaky(text: &str) -> Vec<Test> {
        super::tests(text).expect("a report").into_iter().collect()
    }

    fn test(class: &str, name: &str) -> Test {
        (class.to_owned(), name.to_owned())
    }

    /// What nextest 0.9.152 wrote for four tests with one retry: one passes, one fails first and prints tags, one does and
    /// has `flaky-result = "fail"`, and one always fails.
    const REAL: &str = include_str!("../tests/fixtures/nextest-flaky.junit.xml");

    #[test]
    fn a_real_report_names_the_tests_that_passed_on_retry() {
        assert_eq!(flaky(REAL), [test("fl", "tests::sometimes"), test("fl", "tests::strict")]);
    }

    #[test]
    fn a_real_report_names_the_tests_that_failed() {
        // `strict` passed on retry, and its `flaky-result = "fail"` makes that a failure.
        let failed: Vec<Test> = super::failed(REAL).expect("a report").into_iter().collect();
        assert_eq!(failed, [test("fl", "tests::never"), test("fl", "tests::strict")]);
        let error = "<testsuite><testcase name='n' classname='c'><error/></testcase><testcase name='ok'/></testsuite>";
        assert_eq!(super::failed(error).expect("a report"), BTreeSet::from([test("c", "n")]));
    }

    #[test]
    fn a_report_that_is_cut_short_is_an_error_wherever_it_is_cut() {
        let whole = REAL.trim_end();
        for (at, _) in whole.char_indices() {
            assert!(super::tests(&whole[..at]).is_err(), "cut at byte {at}");
        }
    }

    #[test]
    fn only_the_tags_of_a_report_count() {
        let suite = |body: &str| format!("<testsuites><testsuite name='s'>{body}</testsuite></testsuites>");
        let case = |body: &str| suite(&format!("<testcase classname=\"c\" name=\"n\">{body}</testcase>"));
        assert_eq!(flaky(&case("<flakyFailure/>")), [test("c", "n")]);
        for quiet in [
            "",
            "<system-out>&lt;flakyFailure&gt;</system-out>",
            "<system-out><![CDATA[<flakyFailure/>]]></system-out>",
            "<!-- <flakyFailure/> -->",
            "<failure message='<flakyFailure/>'/>",
            "<rerunFailure><flakyFailure/></rerunFailure>",
        ] {
            assert_eq!(flaky(&case(quiet)), [], "{quiet}");
        }
        // The name of the test is not the class's, whichever comes first, and a test is listed once.
        let twice =
            suite(&"<testcase name=\"a&lt;b&gt; &#38; &#x26; &no; &\" classname='x &quot;y&quot;'><flakyFailure/></testcase>".repeat(2));
        assert_eq!(flaky(&twice), [test("x \"y\"", "a<b> & & &no; &")]);
    }

    #[test]
    fn what_is_not_a_report_is_an_error() {
        for (text, why) in [
            ("", "no test case in it"),
            ("not xml", "no test case in it"),
            ("<testsuites></testsuites>", "no test case in it"),
            ("<html><testcase name='a'/></html>", "`<html>` is not the start of a JUnit report"),
            ("<testsuites></testsuite>", "`</testsuite>` closes what isn't open"),
            ("<testsuites><testcase/></testsuites>", "a test case without a name"),
            ("<testsuite><testcase name='a'/></testsuite><testsuite/>", "`<testsuite>` is not the start of a JUnit report"),
        ] {
            assert_eq!(super::tests(text).expect_err(text).to_string(), why, "{text}");
        }
    }

    #[test]
    fn a_name_can_give_the_runner_no_command_and_the_summary_no_markup() {
        let tests = BTreeSet::from([test("c", "a\n::error::100%`x`")]);
        assert_eq!(warnings(&tests), "::warning title=flaky test::c a\\n::error::100%25`x` passed only on retry\n");
        assert!(summary(&tests).contains("\n- `c` `` a\\n::error::100%`x` ``\n"), "{}", summary(&tests));
    }
}
