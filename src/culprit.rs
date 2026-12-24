//! The choices `explain` makes to name a culprit: which green run starts the range of merges, which
//! merge in it fails first, and which one is inferred when no check can be rerun. No git, no
//! processes: `src/main.rs` answers what these ask. The tests compare them with a model, on every
//! input up to a size.

use std::cmp::Reverse;

use crate::fetch::GreenRun;

/// The red run a green one is looked for.
pub(crate) struct Red<'a> {
    pub(crate) sha: &'a str,
    pub(crate) created_at: &'a str,
    pub(crate) scheduled: bool,
}

/// The newest green run before `red` whose commit leads to the red one, as that commit's full name
/// and the run's id. `leads_to_red` gives the full name of such a commit, and `None` for one that
/// isn't in the clone or isn't an ancestor. A green run of the red commit itself counts only for a
/// scheduled run: the same commit can pass one night and fail the next.
pub(crate) fn last_green(
    mut greens: Vec<GreenRun>,
    red: &Red<'_>,
    mut leads_to_red: impl FnMut(&str) -> Option<String>,
) -> Option<(String, u64)> {
    greens.sort_by_key(|run| Reverse((run.created_at.clone(), run.id)));
    greens
        .iter()
        .filter(|run| run.created_at.as_str() < red.created_at && (red.scheduled || run.head_sha != red.sha))
        .find_map(|run| leads_to_red(&run.head_sha).map(|sha| (sha, run.id)))
}

/// Where a bisection ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FirstFailing {
    pub(crate) index: usize,
    /// How many merges were rerun to find it.
    pub(crate) reruns: usize,
}

/// Bisects `merges`, oldest first, when the commit before them passes and the last of them fails.
/// `check` answers as `explain::classify_at` does. A merge where the check can't run (2) or other
/// tests fail (3) counts as passing, one that fails before any test (4) as failing. `None` when
/// there are no merges.
pub(crate) fn first_failing<E>(merges: &[String], mut check: impl FnMut(&str) -> Result<u8, E>) -> Result<Option<FirstFailing>, E> {
    let Some(mut last) = merges.len().checked_sub(1) else {
        return Ok(None);
    };
    // The merge before `first` passes (or is the green commit), and `last` fails.
    let (mut first, mut reruns) = (0, 0);
    while first < last {
        let mid = first + (last - first - 1) / 2;
        reruns += 1;
        if matches!(check(&merges[mid])?, 1 | 4) {
            last = mid;
        } else {
            first = mid + 1;
        }
    }
    Ok(Some(FirstFailing { index: last, reruns }))
}

/// The culprit when nothing was rerun, and how it was told: the only merge there is, or the one
/// that `added_by` names for the first of the failed `tests` it has an answer for. It is asked with
/// the test's own name, without its modules, and gives none when it can't tell.
pub(crate) fn inferred(
    merges: &[String],
    tests: &[(String, String)],
    mut added_by: impl FnMut(&str) -> Option<String>,
) -> Option<(String, String)> {
    if let [only] = merges {
        return Some((only.clone(), "the only merge in the range".to_owned()));
    }
    tests
        .iter()
        .filter_map(|(_, test)| test.rsplit("::").next().filter(|name| !name.is_empty()))
        .find_map(|name| added_by(name).map(|sha| (sha, format!("added the failed test `{name}`"))))
}

#[cfg(test)]
mod model {
    use std::collections::HashSet;
    use std::convert::Infallible;

    use super::*;

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("m{i}")).collect()
    }

    fn position(merges: &[String], sha: &str) -> usize {
        merges.iter().position(|merge| merge == sha).expect("only merges in the range are checked")
    }

    /// Every list of `len` numbers below `base`.
    fn every(base: usize, len: u32) -> impl Iterator<Item = Vec<usize>> {
        (0..base.pow(len)).map(move |mut code| {
            (0..len)
                .map(|_| {
                    let digit = code % base;
                    code /= base;
                    digit
                })
                .collect()
        })
    }

    fn fails(code: u8) -> bool {
        code == 1 || code == 4
    }

    /// Whatever each merge answers, even when passing and failing alternate: the one named fails, the
    /// one before it passes, no merge is rerun twice, and the last, known to fail, is not rerun.
    #[test]
    fn the_merge_named_fails_and_the_one_before_it_passes() {
        for n in 1..=6_u32 {
            let merges = names(n as usize);
            for codes in every(5, n - 1) {
                let mut codes: Vec<u8> = codes.into_iter().map(|code| u8::try_from(code).expect("below 5")).collect();
                codes.push(1);
                let mut asked = HashSet::new();
                let found = first_failing(&merges, |sha| {
                    let at = position(&merges, sha);
                    assert!(asked.insert(at), "{sha} rerun twice: {codes:?}");
                    assert_ne!(at, merges.len() - 1, "the red commit rerun: {codes:?}");
                    Ok::<_, Infallible>(codes[at])
                })
                .expect("no error")
                .expect("a merge");
                assert!(fails(codes[found.index]), "{codes:?}: {found:?}");
                assert!(found.index == 0 || !fails(codes[found.index - 1]), "{codes:?}: {found:?}");
                assert_eq!(found.reruns, asked.len(), "{codes:?}");
            }
        }
    }

    /// When every merge from the culprit on fails, the culprit is named, in at most log2(n) reruns, rounded up.
    #[test]
    fn a_break_that_stays_is_found_in_few_reruns() {
        for n in 1..=130_usize {
            let merges = names(n);
            for culprit in 0..n {
                let found = first_failing(&merges, |sha| Ok::<_, Infallible>(u8::from(position(&merges, sha) >= culprit)))
                    .expect("no error")
                    .expect("a merge");
                assert_eq!(found.index, culprit, "of {n}");
                assert!(found.reruns <= n.next_power_of_two().ilog2() as usize, "{} reruns for {n}", found.reruns);
            }
        }
    }

    #[test]
    fn no_merge_is_no_culprit_and_a_failed_checkout_is_an_error() {
        assert_eq!(first_failing(&[], |_| Err("not asked")), Ok(None));
        assert_eq!(first_failing(&names(1), |_| Err("not asked")), Ok(Some(FirstFailing { index: 0, reruns: 0 })));
        assert_eq!(first_failing(&names(3), |_| Err("no checkout")), Err("no checkout"));
    }

    /// Three green runs at every mix of four moments and four kinds of commit, for a pushed and a
    /// scheduled red run, against the plain rule: of the runs that count, the newest, then the
    /// highest id.
    #[test]
    fn the_range_starts_at_the_newest_green_run_that_counts() {
        const RED_AT: usize = 2;
        const SHAS: [&str; 4] = ["red", "ancestor", "side", "missing"];
        let moment = |at: usize| format!("2026-12-05T00:00:0{at}Z");
        let full = |sha: &str| matches!(sha, "red" | "ancestor").then(|| format!("full-{sha}"));
        for scheduled in [false, true] {
            for picks in every(16, 3) {
                let runs: Vec<(usize, &str, u64)> = picks.iter().zip([2, 3, 1]).map(|(pick, id)| (pick / 4, SHAS[pick % 4], id)).collect();
                let want = runs
                    .iter()
                    .filter(|(at, sha, _)| *at < RED_AT && (*sha == "ancestor" || (*sha == "red" && scheduled)))
                    .max_by_key(|(at, _, id)| (*at, *id))
                    .map(|(_, sha, id)| (format!("full-{sha}"), *id));
                let greens =
                    runs.iter().map(|(at, sha, id)| GreenRun { id: *id, head_sha: (*sha).to_owned(), created_at: moment(*at) }).collect();
                let red = Red { sha: "red", created_at: &moment(RED_AT), scheduled };
                assert_eq!(last_green(greens, &red, full), want, "scheduled {scheduled}: {runs:?}");
            }
        }
    }

    /// Up to three merges and three failed tests, each test added by one of the merges or by none:
    /// the only merge, or the one that added the first test that has one, or nothing.
    #[test]
    fn a_culprit_is_inferred_only_from_the_only_merge_or_an_added_test() {
        for n in 0..=3_usize {
            let merges = names(n);
            for adders in every(n + 1, 3) {
                let tests: Vec<(String, String)> = (0..adders.len()).map(|i| ("demo".to_owned(), format!("tests::t{i}"))).collect();
                let added_by = |name: &str| {
                    let test: usize = name.strip_prefix('t').and_then(|i| i.parse().ok()).expect("a test's own name");
                    merges.get(adders[test]).cloned()
                };
                let want = if n == 1 { Some(0) } else { adders.iter().copied().find(|adder| *adder < n) };
                let got = inferred(&merges, &tests, added_by);
                assert_eq!(got.map(|(sha, _)| sha), want.map(|i| merges[i].clone()), "{n} merges, {adders:?}");
            }
        }
    }

    #[test]
    fn an_inferred_culprit_says_how_and_a_test_without_a_name_is_passed_over() {
        let tests = [("demo".to_owned(), "tests::".to_owned()), ("demo".to_owned(), "tests::new".to_owned())];
        let found = inferred(&names(2), &tests, |name| (name == "new" || name.is_empty()).then(|| "m1".to_owned()));
        assert_eq!(found, Some(("m1".to_owned(), "added the failed test `new`".to_owned())));
        assert_eq!(inferred(&names(1), &tests, |_| None), Some(("m0".to_owned(), "the only merge in the range".to_owned())));
    }
}
