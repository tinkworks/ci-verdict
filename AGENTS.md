# ci-verdict

Decides which CI checks a change needs, and whether they all passed.

## Map

- `src/audit.rs`: runs an advisory check and tells what it found from a check that couldn't run, by its exit code and the
  verdict line that cargo-deny, `bun audit` or `npm audit` prints. `tests/audit.rs` runs it on made-up tools.
- `src/blobs.rs`: the files of a commit from git's object store (`git cat-file --batch`), named by `git diff --raw` and
  `git ls-tree` as bytes, and where a link leads in it, for `contains` and the harness scan at `--head`.
- `src/crates.rs`: the folders a crate builds from, read with `cargo metadata`.
- `src/kani.rs`: which crates have Kani harnesses in a checkout or a commit's tree (a `cfg(…kani…)` or
  `cfg_attr(…kani…)` line, `kani::proof`, or an import from `kani`, under `crates/*/src` or `apps/*/src`), which of them are
  links, and the line that says so. `src/main.rs` drives `kani` and `plan`'s `kani` check with it.
- `src/globs.rs`: all patterns as one automaton that counts its steps. No cache: a stranger's pattern could fill it.
- `src/lib.rs`: the library, for programs that link it. Its input can come from strangers, so each cost has a limit in
  `src/plan.rs`, and `tests/library.rs` tries them.
- `src/plan.rs`: the config and the plan for a list of changed paths, and for what the changed files contain
  (`contains`). No git.
- `src/result.rs`: the plan against GitHub's `needs`, and the summary, with which evidence stands in for a skipped check.
- `src/evidence.rs`: the evidence in a job's outputs, the pull request's commits from GitHub's event file, and whether the
  pull request left the config as it is.
- `src/gate.rs`: the plan-less required check against GitHub's `needs` (the command's own, driven by `main.rs` with the inputs and the push range from `src/fetch.rs`).
- `src/pin.rs`: the commit that a release's tag names, which changes only `binary.json` (`pin`). `src/fetch.rs` reads and makes it
  with `gh`, and `tests/pin.rs` runs it with a made-up one.
- `src/red.rs`: nextest logs and merges in, the reruns that find the broken merge out. No git.
- `src/compile.rs`: the compile errors in a log (`-->` place, quoted names) and what blame and the patches say of them, as
  text. A suspect is not a culprit: where the log or the history doesn't settle it, it says "can't tell". No git; `src/main.rs`
  asks git.
- `src/prs.rs`: what a job did on the pull request behind a merge.
- `src/culprit.rs`: which green run starts `explain`'s range of merges, which merge fails first, and which is inferred when
  nothing can be rerun, compared with a model on every input up to a size. No git; `src/main.rs` answers what it asks.
- `src/fetch.rs`: what GitHub knows about a red run, read with the authenticated `gh`, and the bare clone it is judged
  in. The token goes through the environment, never an argument. It also makes the writes `explain-issue` is run for
  (label, issue create/edit/comment/close) and those of `stale-base refresh` (update a branch, comment), through `gh` only.
- `src/flaky.rs`: the tests of nextest's JUnit report that passed only on retry, and those that failed. `tests/flaky.rs` runs it.
- `src/stale.rs`: whether a pull request is red because main was at the commit its run tested, and which ones a fix on main helps
  (`stale-base`). What it asks GitHub is a trait: `src/fetch.rs` answers with `gh`, `src/stale/tests.rs` makes it up, and
  `tests/stale_base.rs` runs it with a made-up `gh`.
- `src/walltime.rs`: how long pull requests wait for their required check, from GitHub's runs and jobs. Pure. `src/main.rs` reads
  them, and `tests/wall_time.rs` runs it.
- `src/workflows/dispatch.rs`: which `repository_dispatch` events the workflows take and which jobs each can be asked for, read
  from their `if:`s. `src/main.rs` sends the event through `src/fetch.rs`, and `tests/dispatch.rs` runs it with a made-up `gh`.
- `src/workflows.rs`: whether a required check always reports, in a merge queue too when asked, parsed as YAML (which required checks a workflow's
  jobs post, a matrix's expanded as GitHub's runner names its jobs, and which jobs' check names it can't read), and
  which jobs an edit to a workflow touches (`jobs_touched`), and how a job's step runs, to compare two versions
  (`how_it_runs`). Pure: text in, problems out; what it cannot read is an
  error.
- `src/explain.rs`: the pure pieces of `explain` — the rerun command for a failed job, the excerpt, how a rerun at a
  commit is judged, and whether a job may be rerun with the environment its workflow gives it, from the config's
  `replay` table. It also holds `explain-issue`'s pure pieces: the sanitized report, the verdict marker, the red line,
  and which of a workflow's runs is the latest. `src/main.rs` drives it with `gh`, a clone and a work tree.
- `src/main.rs`: commands; gets the changed paths from `git diff`, the merges from `git log`.
- `docs/public-repositories.md`: a trial of `plan`, `gate` and `workflows` on five public repositories.

This is the one tool where a check can disappear without anyone noticing. Every unknown leans the same way: an
unknown path runs everything, a missing or skipped planned job is red, unless its config accepts evidence for it. A change that makes any input run *less*
needs a test that shows why it is safe.

## Rules

- Work on a branch and open a pull request. Never push to `main`.
- A check answers in under a second. Work grows with the change or the named target, never with the
  size of the repository.
- Never report success for work that didn't happen: no match, no input or an unreadable file is an
  error with its own exit code.
- A new dependency needs a reason: `default-features = false`, only the features used, one version
  of every crate (`deny.toml`).
- No `unsafe`.
- Unit tests live in the module. `tests/cli.rs` runs the built binary. Tests write only under
  `CARGO_TARGET_TMPDIR`.
- A number in the README names the machine, the date and the command that reproduces it.

## Validate

```bash
cargo fmt --check && cargo lint && cargo t
```

CI also runs `cargo deny`, `lock-rules`, `repo-rules` (its rules are in `repo-rules.toml`), `cargo shear`, actionlint,
zizmor, shellcheck and typos. `ci` is the one check to require.

`ci-verdict workflows --merge-queue` runs in CI's `policy` job with the pinned release, so a workflow that could lose its
required check fails CI, and so does one that no longer runs on `merge_group`.

## Releasing

Dispatching the Release workflow publishes main's newest green commit, and its bump pull request moves main to the
next version. Do it without asking once the version is ready and has proven its value:
[RELEASING.md](RELEASING.md), which is the same in every tool, says what that takes. The workflow runs the released
release-plan that `ci/tools.txt` pins (`scripts/pinned-binary.sh`), never the one in the tree.

`binary.json` pins the release that `action.yml` and `red-main/action.yml` install. The Release workflow runs
the built `ci-verdict pin`, which makes the pinning commit with the new version and checksums, and the bump pull request
copies it from the tag, so the pin moves with the release.

## Main is red

The run's summary has the report of `ci-verdict main` (README): the merges since the last green push, the command that
reruns the failed job on that commit, and the one that reruns each failed test at the middle merge. Repeat until one
merge is left, then fix forward.

If the test fails on your machine too, [one-unit](https://github.com/tinkworks/one-unit) finds the merge with one command, and
leaves the checkout alone. Name the test as nextest prints it:

```bash
one-unit test ci-verdict::cli <name> --range <last green sha>..<red sha>
```

To rerun one in CI by hand:

```bash
gh workflow run ci.yml -f job=rust -f ref=<full sha> -f test='test(=name)'
```

## Next

1. Run beside rust-build's `changes.sh` and `result.sh` until they agree, then replace them.

## Measured, and not worth building

On rust-build's CI, 2026-12-12. Measure again before taking one up.

- A cache of verdicts by a job's inputs (rust-build#105): if only main records, it saves 0.1 s of a pull request's 63 s
  wait on average; if every run does, 1.6 s. Of 116 follow-up pushes, 97 changed a Rust input. `deny` can never be in it:
  the same files failed later, on a new advisory.
- A rule on what a changed file contains, to run loom less: 23 of 77 merges would run it for nothing, at 2 to 3 s each.
- Speed as the reason to replace `changes.sh`: it takes 26 to 39 ms on a normal change, less than downloading this tool.
