//! How long pull requests wait for their required check: from when a run's first job was created to the end of that one, and each
//! job's time in the queue and running. Pure: GitHub's answers in, a report out. `src/main.rs` reads them.

use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub(crate) struct Run {
    pub(crate) id: u64,
    #[serde(default)]
    created_at: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Job {
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
    created_at: String,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
}

/// GitHub's answer, or only the list in it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Page<T> {
    List(Vec<T>),
    Runs { workflow_runs: Vec<T> },
    Jobs { jobs: Vec<T> },
}

/// The runs or jobs of `text`: one answer, or one for each page.
pub(crate) fn listed<T: serde::de::DeserializeOwned>(text: &str) -> anyhow::Result<Vec<T>> {
    let mut all = Vec::new();
    let mut pages = 0;
    for page in serde_json::Deserializer::from_str(text).into_iter::<Page<T>>() {
        let (Page::List(list) | Page::Runs { workflow_runs: list } | Page::Jobs { jobs: list }) =
            page.context("not what GitHub answers")?;
        all.extend(list);
        pages += 1;
    }
    ensure!(pages > 0, "empty");
    Ok(all)
}

/// The seconds since 1970 of a time as GitHub writes it: `2026-12-01T10:00:00Z`.
pub(crate) fn seconds(time: &str) -> anyhow::Result<i64> {
    let read = || {
        let digits = |range: std::ops::Range<usize>| {
            let part = time.get(range)?;
            part.bytes().all(|b| b.is_ascii_digit()).then(|| part.parse::<i64>().ok())?
        };
        let marks = time.len() == 20
            && [(4, '-'), (7, '-'), (10, 'T'), (13, ':'), (16, ':'), (19, 'Z')].iter().all(|&(i, c)| time[i..].starts_with(c));
        let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
        let (hour, minute, second) = (digits(11..13)?, digits(14..16)?, digits(17..19)?);
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            2 => 28 + i64::from(leap),
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        let valid = marks && (1..=12).contains(&month) && (1..=days).contains(&day) && hour < 24 && minute < 60 && second <= 60;
        // Days of the civil calendar, with years that start in March so that a leap day is the last.
        let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
        let day = y * 365 + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day - 1 - 719_468;
        valid.then_some(((day * 24 + hour) * 60 + minute) * 60 + second)
    };
    // Slicing is by bytes, which only ASCII allows anywhere.
    time.is_ascii().then(read).flatten().with_context(|| format!("`{}` is not a time like 2026-12-01T10:00:00Z", crate::escaped(time)))
}

/// A job that ran, in seconds.
struct Ran {
    name: String,
    queue: i64,
    run: i64,
    end: i64,
}

/// The times of one run, in seconds.
pub(crate) struct Report {
    run: u64,
    wall: i64,
    /// From when the run itself was created, which is earlier when it was held behind another.
    since_run: Option<i64>,
    held: Option<i64>,
    jobs: Vec<Ran>,
}

impl Report {
    /// The job that ended last before the final one: the one worth making shorter.
    fn last(&self) -> Option<&str> {
        first_max(&self.jobs, |job| job.end)
    }

    fn longest(&self) -> Option<&str> {
        first_max(&self.jobs, |job| job.run)
    }
}

/// The name of the first job with the largest `key`.
fn first_max(jobs: &[Ran], key: impl Fn(&Ran) -> i64) -> Option<&str> {
    jobs.iter().rev().max_by_key(|job| key(job)).map(|job| job.name.as_str())
}

/// The report of a run with `jobs`, or `None` when its job `last` isn't there or didn't finish. Skipped jobs are left out.
pub(crate) fn report(run: &Run, jobs: &[Job], last: &str) -> anyhow::Result<Option<Report>> {
    let Some(end) = jobs.iter().find(|job| job.name == last).and_then(|job| job.completed_at.as_deref()) else {
        return Ok(None);
    };
    let end = seconds(end)?;
    let created = jobs.iter().map(|job| seconds(&job.created_at)).collect::<anyhow::Result<Vec<_>>>()?;
    let first = created.iter().copied().min().unwrap_or(end);
    let mut ran = Vec::new();
    for (job, created) in jobs.iter().zip(created) {
        let (Some(started), Some(completed)) = (&job.started_at, &job.completed_at) else { continue };
        let (started, completed) = (seconds(started)?, seconds(completed)?);
        if job.name == last || job.conclusion.as_deref() == Some("skipped") || started == completed {
            continue;
        }
        let (queue, run) = ((started - created).max(0), (completed - started).max(0));
        ran.push(Ran { name: job.name.clone(), queue, run, end: completed });
    }
    let created = run.created_at.as_deref().map(seconds).transpose()?;
    Ok(Some(Report {
        run: run.id,
        wall: end - first,
        since_run: created.map(|created| end - created),
        held: created.map(|created| (first - created).max(0)),
        jobs: ran,
    }))
}

/// The median and the 90th percentile of some times.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Stats {
    /// The sum of the two in the middle, which are the same one for an odd count.
    middle: i64,
    /// By the nearest rank, so it is a time that was seen.
    p90: i64,
}

impl Stats {
    fn of(times: impl Iterator<Item = i64>) -> Option<Self> {
        let mut times: Vec<i64> = times.collect();
        times.sort_unstable();
        let n = times.len();
        let p90 = *times.get((n * 9).div_ceil(10).checked_sub(1)?)?;
        Some(Self { middle: times[(n - 1) / 2] + times[n / 2], p90 })
    }

    fn json(stats: Option<Self>) -> Value {
        stats.map_or(Value::Null, |stats| {
            let half = stats.middle / 2;
            // A half is written `.5`; a whole number stays one.
            let median = if stats.middle % 2 == 0 { json!(half) } else { serde_json::from_str(&format!("{half}.5")).unwrap_or_default() };
            json!({"median": median, "p90": stats.p90})
        })
    }

    fn median(self) -> String {
        shown((self.middle + 1) / 2)
    }
}

fn shown(seconds: i64) -> String {
    let sign = if seconds < 0 { "-" } else { "" };
    format!("{sign}{}m{:02}s", seconds.abs() / 60, seconds.abs() % 60)
}

/// What a job did in all the runs.
struct Total<'a> {
    name: &'a str,
    runs: usize,
    queue: Stats,
    run: Stats,
    last: usize,
    longest: usize,
}

/// The jobs of `reports`, the slowest first.
fn totals(reports: &[Report]) -> Vec<Total<'_>> {
    let mut jobs: BTreeMap<&str, Vec<&Ran>> = BTreeMap::new();
    for job in reports.iter().flat_map(|report| &report.jobs) {
        jobs.entry(&job.name).or_default().push(job);
    }
    let mut totals: Vec<Total<'_>> = jobs
        .into_iter()
        .filter_map(|(name, ran)| {
            Some(Total {
                name,
                runs: ran.len(),
                queue: Stats::of(ran.iter().map(|job| job.queue))?,
                run: Stats::of(ran.iter().map(|job| job.run))?,
                last: reports.iter().filter(|report| report.last() == Some(name)).count(),
                longest: reports.iter().filter(|report| report.longest() == Some(name)).count(),
            })
        })
        .collect();
    totals.sort_by_key(|total| std::cmp::Reverse(total.run.middle));
    totals
}

/// The reports and their summary as JSON, in seconds.
pub(crate) fn as_json(reports: &[Report]) -> Value {
    let runs: Vec<Value> = reports
        .iter()
        .map(|report| {
            let jobs: Vec<Value> = report.jobs.iter().map(|job| json!({"name": job.name, "queue": job.queue, "run": job.run})).collect();
            json!({
                "run": report.run, "wall": report.wall, "since_run": report.since_run, "held": report.held, "jobs": jobs,
                "last_job": report.last(), "longest_job": report.longest(),
            })
        })
        .collect();
    let jobs: serde_json::Map<String, Value> = totals(reports)
        .into_iter()
        .map(|job| {
            let (queue, run) = (Stats::json(Some(job.queue)), Stats::json(Some(job.run)));
            (job.name.to_owned(), json!({"runs": job.runs, "queue": queue, "run": run, "last_in": job.last, "longest_in": job.longest}))
        })
        .collect();
    let summary = json!({
        "runs": reports.len(),
        "wall": Stats::json(Stats::of(reports.iter().map(|report| report.wall))),
        "since_run": Stats::json(Stats::of(reports.iter().filter_map(|report| report.since_run))),
        "jobs": jobs,
    });
    json!({"summary": summary, "runs": runs})
}

/// The reports and their summary as two tables.
pub(crate) fn table(reports: &[Report]) -> String {
    let name = |job: Option<&str>| job.map_or_else(|| "-".to_owned(), crate::escaped);
    let mut out = format!("{:<13}{:>8}{:>11}  {:<20} longest job\n", "run", "wall", "since run", "last job");
    for report in reports {
        let since = report.since_run.map_or_else(|| "-".to_owned(), shown);
        let (last, longest) = (name(report.last()), name(report.longest()));
        out.push_str(&format!("{:<13}{:>8}{since:>11}  {last:<20} {longest}\n", report.run, shown(report.wall)));
    }
    if let Some(wall) = Stats::of(reports.iter().map(|report| report.wall)) {
        out.push_str(&format!("{:<13}{:>8}   p90 {}  over {} runs\n\n", "median", wall.median(), shown(wall.p90), reports.len()));
    }
    let head = ["runs", "queue med", "queue p90", "run med", "run p90", "last", "longest"];
    let row = |job: &str, cells: [String; 7]| {
        let [runs, queue, queue_p90, run, run_p90, last, longest] = cells;
        format!("{job:<24}{runs:>5}{queue:>11}{queue_p90:>11}{run:>9}{run_p90:>9}{last:>6}{longest:>8}\n")
    };
    out.push_str(&row("job", head.map(str::to_owned)));
    for job in totals(reports) {
        let (queue, run) = ((job.queue.median(), shown(job.queue.p90)), (job.run.median(), shown(job.run.p90)));
        let cells = [job.runs.to_string(), queue.0, queue.1, run.0, run.1, job.last.to_string(), job.longest.to_string()];
        out.push_str(&row(&crate::escaped(job.name), cells));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held for 5 min behind another run. `big` runs longest and `late` ends last; `slow` and `skip` were skipped.
    const RUN: &str = r#"{"total_count":1,"workflow_runs":[{"id":7,"created_at":"2026-12-01T09:55:00Z"}]}"#;
    const JOBS: &str = r#"{"total_count":5,"jobs":[
 {"name":"big","conclusion":"success","created_at":"2026-12-01T10:00:00Z","started_at":"2026-12-01T10:00:30Z","completed_at":"2026-12-01T10:05:30Z"},
 {"name":"late","conclusion":"success","created_at":"2026-12-01T10:00:00Z","started_at":"2026-12-01T10:03:00Z","completed_at":"2026-12-01T10:06:00Z"},
 {"name":"slow","conclusion":"success","created_at":"2026-12-01T10:00:00Z","started_at":"2026-12-01T10:09:00Z","completed_at":"2026-12-01T10:09:00Z"},
 {"name":"skip","conclusion":"skipped","created_at":"2026-12-01T10:00:00Z","started_at":"2026-12-01T10:08:00Z","completed_at":"2026-12-01T10:08:59Z"},
 {"name":"ci","conclusion":"success","created_at":"2026-12-01T10:06:00Z","started_at":"2026-12-01T10:06:10Z","completed_at":"2026-12-01T10:06:30Z"}]}"#;

    fn reports(runs: &str, jobs: &[String]) -> Vec<Report> {
        let runs: Vec<Run> = listed(runs).expect("runs");
        let of = |(run, jobs): (&Run, &String)| report(run, &listed::<Job>(jobs).expect("jobs"), "ci").expect("times");
        runs.iter().zip(jobs).filter_map(of).collect()
    }

    #[test]
    fn a_run_is_timed_from_its_first_job_to_the_last() {
        let found = as_json(&reports(RUN, &[JOBS.to_owned()]));
        let want = json!({
            "run": 7, "wall": 390, "since_run": 690, "held": 300, "last_job": "late", "longest_job": "big",
            "jobs": [{"name": "big", "queue": 30, "run": 300}, {"name": "late", "queue": 180, "run": 180}],
        });
        assert_eq!(found["runs"], json!([want]));
        let table = table(&reports(RUN, &[JOBS.to_owned()]));
        assert!(table.contains("7               6m30s     11m30s  late                 big\n"), "{table}");
        assert!(table.contains("median          6m30s   p90 6m30s  over 1 runs\n"), "{table}");
        assert!(table.contains("big                         1      0m30s      0m30s    5m00s    5m00s     0       1\n"), "{table}");
    }

    #[test]
    fn the_median_is_between_the_middle_two_and_the_p90_was_seen() {
        let jobs = |i: i64| {
            let job = |name: &str, end: i64| {
                format!(
                    r#"{{"name":"{name}","conclusion":"success","created_at":"2026-12-01T10:00:00Z","started_at":"2026-12-01T10:00:01Z","completed_at":"2026-12-01T10:00:{end}Z"}}"#
                )
            };
            format!("[{},{}]", job("a", i * 10 + 1), job("ci", i * 10 + 2))
        };
        let found = as_json(&reports(r#"[{"id":1},{"id":2},{"id":3},{"id":4}]"#, &[jobs(1), jobs(2), jobs(3), jobs(4)]));
        assert_eq!(found["summary"]["jobs"]["a"]["run"], json!({"median": 25, "p90": 40}));
        assert_eq!(found["summary"]["wall"]["p90"], 42);
        // Without the run's own time there is none since it.
        assert_eq!((&found["runs"][0]["since_run"], &found["summary"]["since_run"]), (&Value::Null, &Value::Null));
        for (times, middle, p90) in [(&[3][..], 6, 3), (&[1, 2], 3, 2), (&[5, 1, 9], 10, 9)] {
            assert_eq!(Stats::of(times.iter().copied()), Some(Stats { middle, p90 }), "{times:?}");
        }
        assert_eq!(Stats::of((1..=20).rev()), Some(Stats { middle: 21, p90: 18 }));
        assert_eq!(Stats::json(Stats::of([1, 2].into_iter())), json!({"median": 1.5, "p90": 2}));
        assert_eq!(Stats::of(std::iter::empty()), None);
    }

    #[test]
    fn a_run_whose_last_job_did_not_finish_has_no_report() {
        let jobs = r#"[{"name":"a","created_at":"2026-12-01T10:00:00Z","started_at":null,"completed_at":null}]"#;
        assert!(reports(r#"[{"id":8}]"#, &[jobs.to_owned()]).is_empty());
        assert!(reports(r#"[{"id":8}]"#, &[jobs.replace("\"a\"", "\"ci\"")]).is_empty());
    }

    #[test]
    fn every_page_of_an_answer_counts_and_no_answer_is_an_error() {
        let ids = |text: &str| listed::<Run>(text).map(|runs| runs.iter().map(|run| run.id).collect::<Vec<_>>());
        assert_eq!(ids(r#"{"workflow_runs":[{"id":1}]}{"workflow_runs":[{"id":2}]}"#).expect("two pages"), [1, 2]);
        assert_eq!(ids(r#"[{"id":1}][{"id":2}]"#).expect("two lists"), [1, 2]);
        for bad in ["", "{}", "{\"message\":\"Not Found\"}", "[{\"id\":1}", "[{}]"] {
            assert!(ids(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_time_is_read_as_github_writes_it() {
        for (time, want) in [
            ("1970-01-01T00:00:00Z", 0),
            ("1969-12-31T23:59:59Z", -1),
            ("2000-02-29T12:00:00Z", 951_825_600),
            ("2024-03-01T00:00:00Z", 1_709_251_200),
            ("2026-12-25T04:04:37Z", 1_798_171_477),
        ] {
            assert_eq!(seconds(time).expect(time), want, "{time}");
        }
        // Each day is one after the one before, over a whole cycle of leap years.
        let mut last = seconds("1999-12-31T00:00:00Z").expect("a day");
        for year in 2000..2400 {
            for (month, day) in (1..=12).flat_map(|month| (1..=31).map(move |day| (month, day))) {
                if let Ok(next) = seconds(&format!("{year}-{month:02}-{day:02}T00:00:00Z")) {
                    assert_eq!(next - last, 86_400, "{year}-{month}-{day}");
                    last = next;
                }
            }
        }
        for bad in [
            "",
            "2026-12-01",
            "2026-12-01T10:00:00",
            "2026-12-01T10:00:00+0",
            "2026-13-01T10:00:00Z",
            "2026-02-29T10:00:00Z",
            "2026-12-01T24:00:00Z",
            "+026-12-01T10:00:00Z",
            "２026-12-01T10:00Z",
        ] {
            assert!(seconds(bad).is_err(), "{bad}");
        }
    }
}
