# ci-verdict

Decides which CI checks a change needs, and whether they all passed. It replaces two scripts every repository
writes for itself: the one that looks at changed paths, and the one that turns many jobs into one required check.

```console
$ ci-verdict plan --base origin/main
{"checks":{"rust":{"run":true,"why":"src/main.rs changed"},"web":{"run":false,"why":"no changed file needs it"}}}
```

## Install

```bash
cargo binstall ci-verdict            # a prebuilt binary
cargo install --locked ci-verdict    # from source
```

Each [release](https://github.com/tinkworks/ci-verdict/releases) has `ci-verdict-<target>-v<version>.tar.gz` for Linux
(x86-64 and arm64, static) and macOS (arm64), with a `.sha256` next to each.

In GitHub Actions, one step puts the released binary on the PATH, with its checksum checked:

```yaml
- uses: tinkworks/ci-verdict@<full commit id>
```

## Use

List the checks and the paths they cover in `ci-verdict.toml`:

```toml
full = [".github/**"]            # a change here runs every check
nothing = ["docs/**", "*.md"]    # known to need no check

[check.rust]
paths = ["**/*.rs", "Cargo.toml", "Cargo.lock"]

[check.web]
paths = ["web/**"]

[check.spelling]
always = true
```

`plan` prints one line of JSON with a reason for each check. **In doubt, everything runs:** a changed file that
nothing in the config covers turns on every check, and so does a change to the config itself. In a glob, `*` stops at
`/` and `**` doesn't. A pattern adds a check and never takes one away, so one that starts with `!`, as in a workflow's
`paths:` filter or `.gitignore`, is an error rather than a name that matches nothing; for a name that does start with
`!`, write `\!`.

To make sure every file has a rule, add `strict = true` at the top of the config. A changed file that no pattern covers
is then exit 2, and the message names it. A change to the config checks every file in the repository, so turning
`strict` on lists all that still need a rule. An `always` check is not a rule. A deleted file and the config itself need
none, and `--all` doesn't look.

A check can name crates instead of paths, or both:

```toml
[check.mobile]
crates = ["store"]               # and every crate in this repository that it builds from
paths = ["scripts/mobile/**"]
```

It runs when a file changes in the folder of `store`, or of a crate that it or its tests depend on, however far down. A
change to the workspace's `Cargo.toml` or `Cargo.lock`, to the toolchain file, to `.cargo/` or to vendored or patched crates
runs every check with `crates`. A new dependency needs no change to the config. The names come from the `Cargo.toml` beside the
config, through `cargo metadata --offline`. If the `cargo` on the PATH is too old for it, the toolchain that the repository
pins is asked, and rustup may then install that first.

A check can also run on what a changed file contains, with literal `contains` substrings:

```toml
[check.loom]
paths = ["Cargo.lock"]
contains = ["cfg(loom)", "[target.'cfg(loom)'.dev-dependencies]"]
```

`contains` is an additional, independent trigger, not gated by `paths`: the check runs when a changed file's
contents hold a substring, whatever its path. The library's `Config::plan` sees paths only, so a `contains`
check runs there; the command reads the changed files as they are at `--head` (`HEAD` if not given), from git's
object store whatever is checked out, or in the work tree for `--paths`. When two commits are compared, a
file is read up to 1 MiB: a larger, unreadable or non-UTF-8 file, a link or a submodule counts as maybe
containing one, so the check runs, and so does a file in Git LFS, which git has only a pointer to; a deleted file
holds nothing; and a file whose name isn't UTF-8 is read too. With `--paths`, a link is read through to its target,
a file in Git LFS is read if the checkout has its text, and a name that isn't UTF-8 is exit 2. `contains` covers no
path: it is no rule for `strict`, and stops no file from running everything.

A `kani` check is the stable name for the crates with Kani harnesses, so a crate gaining its first harness
never loses its check:

```toml
[check.kani]
kani = true
paths = ["ci/tools.txt", "scripts/verify.sh", "Cargo.lock"]   # optional: changes that re-run every harness
```

At most one check may set `kani`, and not with `always`, `crates` or `contains`. `plan` finds the harness
crates in the checkout, or in the tree of `--head` when that isn't the checkout's — a crate under `crates/` or
`apps/` with a line under its `src/` that holds `cfg(` or `cfg_attr(` and later the word `kani` (`#[cfg(kani)]`,
`#[cfg_attr(kani, kani::proof)]` and their nested forms), the attribute `kani::proof` or
`kani::proof_for_contract` under any condition, or an import such as `use kani::{any, proof};` or
`use kani as k;`, also as one of a group over several lines — and runs the check for every one of them when a `paths` file changed, and only for its own crate when a file under that crate's `src/` changed, or the crate's folder or its `src` is a submodule that moved: git names only the submodule, not the files in it. With no harness crates it is
`false`, unless everything runs. The library's `Config::plan`, which has no checkout, runs it whenever either rule could need it. `kani`
covers no path beyond its `paths`, as `contains` does not.

A harness that a macro from another crate makes, or whose `proof` is imported from another crate than `kani`, can't be seen. Put a comment with `cfg(kani)` in the `src/` of the crate that
has it: a comment counts, too. So does a `.rs` file that is a Git LFS pointer, as its text isn't known. A crate's folder, or its
`src/`, can be a link. Its files then change under the name they have where the link leads, so if it has harnesses, they run for
every change, but in `plan` not for an edit that is only to other jobs of the workflow. In the checkout, a crate whose folder or
`src/` is a submodule that isn't checked out, or that has one under its `src/`, counts as a crate with harnesses, and the output says so: its files aren't known.
To have them looked at, check out the submodule (`submodules: true` for `actions/checkout`). `crates` or `apps` itself as such a submodule is exit 2. In the tree of `--head`, a submodule there, or a link to one, out of the repository or to nothing, is exit 2, and so
are more than 100 links to folders. A link further down in `src/` isn't followed: mark such a crate with a comment, too, and add the files that the link leads to to the check's `paths`.

`kani` prints the same list on its own, as one `kani=<crates>` line on stdout and in `$GITHUB_OUTPUT`:

```bash
ci-verdict kani --base HEAD^1 --event push   # the crates the push's diff needs
ci-verdict kani --paths list                 # classify these paths, whatever the event
ci-verdict kani --all                        # every harness crate
```

The event is `--event`, else `$EVENT`: a pull request and the merge queue run none, a `*_dispatch` runs
every harness crate, a push classifies its diff (a rename counts at its old path too), and anything else, no event
included, runs none. For a push and for `--paths` it lists every harness crate where `plan` would run everything: the config, a
path in `full` or a path without a rule changed, no change was found, the two commits have none in common, or the change takes too
long to look at. A file without a rule in a strict config, for which `plan` is exit 2, does the same. So if a push's `plan` runs
the `kani` check, the list is empty only when no crate has a harness. As for `plan`, `--base` is where the branch left it, their
merge base, so what `--base` gained since doesn't count, unless it is a change of the config. It can
name more than `plan` asks for: a change to a workflow in another job's block counts. For a shallow clone, two merge bases or a
forced push see Limits.

In commits mode, a change to a workflow file is scoped to the job asking, when GitHub names that job
(`$GITHUB_JOB`) and its workflow (`$GITHUB_WORKFLOW_REF`): an edit outside the job's block, and the blocks
it transitively `needs:`, is not its input, and the reason is said on stderr. If that was the only change,
only the always checks run. Jobs that read workflow files themselves are listed in the top-level
`workflow_readers` setting and are never scoped. When the two versions can't be compared — a workflow
added or deleted, anything outside `jobs:` changed, or text that can't be read as a workflow — the file
is an input of every job, as it always is with `--paths` and `--all`. A strict config is checked before
any scoping, on the unscoped list.

Some things still need a path: what the code reads from another folder, with `include_str!`, `#[path]` or a link, and the manifest of
a crate that isn't built but is in the workspace, if an error in it should run the check. Of a package at the top of the repository only
the code counts (`src`, `tests`, `benches`, `examples`, `build.rs` and its targets' folders), and its other files need a rule.

A job can decide for itself in its first step. `--check` prints `rust=true` or `rust=false`, appends the same line to
the file `$GITHUB_OUTPUT` names, and gives the reason on stderr. A pull request checkout is the merge commit, so the
base is `HEAD^1`:

```yaml
steps:
  - uses: actions/checkout@v4
    with:
      fetch-depth: 2
  - id: plan
    run: ci-verdict plan --base HEAD^1 --check rust
  - if: steps.plan.outputs.rust == 'true'
    run: cargo test
```

Give `--check` more than once for several answers from one run, a line each. An unknown name among them, and none is
written.

For files that aren't in a commit yet, give the paths instead of `--base`:

```bash
cd "$(git rev-parse --show-toplevel)" # git ls-files starts its paths here
{
  git diff --name-only --no-renames -z HEAD &&
  git ls-files --others --exclude-standard -z # the new files
} | ci-verdict plan --paths -
```

`--paths` takes a file or `-`, one path a line or separated by NUL. Without `-z`, git quotes names with unusual characters,
and those are refused. So is a path that doesn't start at the top, like `./a.rs`, a folder, and a list in which only some
names end in NUL. An empty list runs everything. With a strict config, a file that is gone from the disk needs no rule, even if it
is still staged.

To see what each file needs on its own, add `--each`. It prints a line for each path, with the plan as if only that file
had changed. Run `git ls-files` at the top of the repository here too:

```console
$ git ls-files -z | ci-verdict plan --paths - --each
{"path":"README.md","checks":{"rust":{"run":false,"why":"no changed file needs it"}}}
{"path":"src/main.rs","checks":{"rust":{"run":true,"why":"src/main.rs changed"}}}
```

With a strict config, one file without a rule is exit 2 and no lines. The message names all such files.

Other events use `--all`, which runs every check and reads no git. An unknown check name, an unreadable diff, or a
check name that isn't letters, digits, `_` and `-` is exit 2, never `false`.

`result` compares that plan with what the jobs did, prints a Markdown summary, and is the one check to require:

```bash
ci-verdict result --plan plan.json --needs needs.json >> "$GITHUB_STEP_SUMMARY"
```

`needs.json` is GitHub's `${{ toJSON(needs) }}`. Job ids must match the check names. A check that was planned but
skipped is red, so a typo in a job's condition can't pass as green, unless evidence stands in for it (below). A job the plan doesn't name was never asked for: it is
green when it succeeded or was skipped, such as a bookkeeping job, or one with an `if:` of its own. Whatever the plan says, a
job that failed or was cancelled is red, and so is one with an empty result or one GitHub doesn't name; an entry of `needs`
with no `result` at all, or not written as an object, is exit 2.

A planned check that a trusted gate already ran, such as one that signs what it checked before the push, can be skipped if a
job verified that. Name the job in the config:

```toml
[check.rust]
paths = ["**/*.rs"]
satisfied_by = ["attest"]        # the ids of jobs, none by default
```

The job says what it verified in its output `evidence`, and has to be in the `needs` of the job that runs `result`:

```json
{"commit":"<full id of the pull request's head>","checks":{"rust":"signer alice, tree key 3f9a"}}
```

`rust` is then green though it was planned and skipped, and the summary lists it apart, with the job and the text it gave. In every
other case it stays red: the job isn't in `needs`, or its result there isn't `success`; the output is missing, can't be read, repeats a
key, is for another commit or doesn't name the check; or the plan doesn't accept evidence for it. `gate` doesn't read evidence.

- **The commit is the pull request's newest one** (`github.event.pull_request.head.sha`), not the merge commit that GitHub checks out
  (`$GITHUB_SHA`), as a gate can't have seen that before the push. So nothing has checked the merge with a base that moved since: run
  every check after the merge. `result` takes the commit from the file `$GITHUB_EVENT_PATH` names, and there is no option for another.
- **Only `pull_request` runs accept evidence.** In any other, and with `--all`, `--paths` or `--each`, the plan accepts none.
- **A pull request that changes the config gets none accepted.** `plan` puts `satisfied_by` in its output only if the config is, byte
  for byte, the one at `--base`, and `--base` is the pull request's base in GitHub's event or the first parent of the merge commit that is
  checked out (`HEAD^1`). When that can't be told, it leaves it out, as it does for a config that is a link.
- That is the base at the time of the run. If the pull request then gets another base, GitHub starts no new run unless the workflow's `types:`
  has `edited`, so a green check from a base whose config accepts more stays on the commit.
- **The job must not have a `continue-on-error:`.** With it, GitHub gives `success` in `needs` for a job that failed, `result` can't tell, and
  evidence that the job set before it failed counts. `ci-verdict workflows` reports such a job.
- **Set the output before any code of the pull request runs in that job**, the verifier's build included: such code could write the
  output itself. ci-verdict doesn't verify the evidence and can't see who wrote it. Set it only once the verification has passed, as a job
  also succeeds when there was nothing to verify, or when a step with `continue-on-error:` failed.
- A pull request that changes the workflow can change what this job says, as it can any other job's result. Have the job give no evidence for
  a change to the workflows or to the verifier.

`gate` is the plan-less version of that check, the drop-in for the script a workflow's one required job runs instead:
red if any job it needs failed or was cancelled, or if a `*_dispatch` ran no job at all (every job skipped — a
misspelled name, or a job that only runs on a pull request). A skipped job is otherwise fine, for a dispatch that ran a
subset or a pull-request-only job on main. Green needs every job to have succeeded or been skipped: a job with no
result (a misspelled key such as `Result` is none), an empty one or any other (`timed_out`) is exit 2, with a line on stderr naming the
job and the result. A job or a result written as anything else, such as a list (`["success"]`), is exit 2 too, as `needs` that can't be
read, even beside a job that failed. So is an empty `needs` (`{}`), on every event, since the job that runs the gate then needs
nothing. Otherwise red wins over exit 2. That is the deliberate difference from `result`, which judges
against a plan and is red for a planned job that skipped; `gate` has no plan to judge against.

```bash
ci-verdict gate --needs needs.json --event push --repo o/r --sha <sha> --run <run id>
```

Every flag defaults to the environment the script read: `--needs` to `$NEEDS` parsed as JSON (`-` reads stdin),
`--event` to `$EVENT`, `--workflow` to `$WORKFLOW` (else `ci.yml`), `--repo` to `$REPO` then `$GITHUB_REPOSITORY`,
`--sha` to `$SHA` then `$GITHUB_SHA`, and `--run` to `$RUN_ID` then `$GITHUB_RUN_ID` (one that doesn't parse simply
skips the range below). The summary — `## <workflow>: <green|red> at <sha>`, with the failed and the skipped jobs —
goes to the file `$GITHUB_STEP_SUMMARY` names when it is set, and to stdout otherwise; the `::error` lines always go
to stdout. On a `push` it also reports, best-effort and without changing the verdict when `gh` can't read it, the
merges since the last completed run of this workflow on `main` with a success or a failure, and when main turned red
in that range, the `gh workflow run` command that reruns each failed job at one commit. Missing repo, sha or run
only skip that range. Exit 1 is red, 0 green, and 2 when `needs` can't be read or parsed or the gate can't tell, as
above; then the summary's head says `can't tell`.

`workflows` checks that a required check always reports. It reads every `.yml` and `.yaml` workflow in
`.github/workflows` (give `--dir` for another directory), parses each as YAML, and for every workflow with a
job posting a required check — the job's `name:` if set, else its id, for each `--required` name (repeatable,
default `ci`) — it names each way the check could fail to report, or report green when a job it needed failed:
the workflow must run on `pull_request`, and with `--merge-queue` on `merge_group`, neither filtered by `paths:` or
`paths-ignore:` where it is written, and a `types:` on `pull_request` must keep `opened`, `synchronize` and `reopened`; with `needs:`, the job's `if:`
must be `always()` or `!cancelled()` (also as `${{ always() }}`), and without `needs:` it must have no `if:` at
all, since a skipped check counts as passing; its `continue-on-error:` must be absent or `false`, also for the one job of a matrix it is judged for (below); every name in its
`needs:` must be a job of that workflow; and it must need every other job of the workflow, except one whose failure turns a
required check red without it: one whose every check is required, or one that another job with a required check needs. So checks that are each
required need not need each other. That counts only for a check that no other job posts, in any of the workflows: of two jobs with the same
check, the files don't say which one GitHub takes. If another job may post it, by a name only GitHub knows, the line says that it can't
tell, exit 2. An expression in a name can be anything, also empty. GitHub's documentation doesn't say whether it trims a name or tells
upper from lower case, so a name that differs only in case or spaces may be the same check too. A required job with `if: always()` is trusted to look at the results of the jobs it needs, as `gate` does: the command doesn't
read its steps. Where the other job needs this one, the line says so instead of asking for a cycle. A job
deliberately left out is listed with `--outside <workflow>:<job>` (repeatable), with its reason where it is
left out, and so is a needed job that may fail (below); an `--outside` naming a job the workflow doesn't have is a problem itself. A workflow that posts no
required check is left alone. Each problem is one line on stderr, `ci-verdict workflows: <problem>`, and the
exit code is 1; no problem is 0, and a directory or workflow that cannot be read or parsed is 2.

Give `--merge-queue` when the repository has a merge queue, or is to get one: a required check of a workflow that doesn't run
on `merge_group` never comes there, so the queue can't merge. The command reads only files, and they don't say whether there is
a queue. So without the option such a workflow is no problem, and one line on stderr that starts with
`ci-verdict workflows: not checked: merge_group` names it. It changes no exit code, and it isn't printed when a workflow can't be read.

Give `--no-dispatch` when a `workflow_dispatch` or `repository_dispatch` can be asked for some jobs only. A dispatched run that
posts the required check can turn it green without the others, so each job that posts one in a workflow with such a trigger is a
problem, whatever its `if:`, as a skipped check counts as passing. Put the trigger in a workflow that calls the other
(`uses: ./.github/workflows/ci.yml`): its checks are then named `<caller> / <job>`. A job whose check only GitHub knows is exit 2.

A job with a `strategy:` matrix posts one check for each job the matrix makes, and is judged for each of them
that is required. The command makes them as GitHub's runner does: every combination of the values of the
matrix's lists, less each that an `exclude` entry matches (in part is enough); an `include` entry adds its other
values to each combination whose lists' values it matches, and one that matches none is a job of its own.
Strings compare without regard to case (`é` equals `É`, but `ı` isn't `i`), values of different types compare as numbers (`1` equals `'1'` and `true`), and keys are
read without case. A list or a mapping in a list (`node: [{version: 20, env: x}]`) is compared value by value. Each job is named by the job's `name:` with
each `${{ matrix.<key> }}` replaced by its value, or else by the job's `name:` or id followed by its values:
`test (Linux, 1)`, where the values an `include` entry adds to a combination don't appear, a job of an `include`
entry of its own shows all its values, a list or a mapping shows each value in it, and an empty string or a null is left out. Such a
name of more than 100 characters is cut to 97 and `...`. Numbers are named as GitHub prints them,
so `0x10` is `16` and `3.10` is `3.1`. `${{ matrix.job.os }}` is the value of `os` in the mapping `job`.

An expression in an `exclude` entry leaves open only the jobs it can match. `${{ <condition> && 'macos-latest' }}` is that text or
a false value, so the job for `ubuntu-latest` is always made, and any other expression can be anything. In a list
(`a: ["${{ fromJSON(vars.SKIP) }}", b]`) such an expression leaves the whole list open, as GitHub puts the items of one that is a list
in its place, which moves those after it. A required check that only such an open job posts is exit 2.

GitHub skips a job before it expands the job's matrix, and then posts one skipped check, by the
job's `name:` unexpanded (`${{ matrix.os }} / test`) or its id. It writes a `${{matrix.os}}` there with spaces, `${{ matrix.os }}`; how it
writes a longer expression isn't known here, so that is taken as the file has it. So a matrix job that can be skipped, by its `if:`
or by a failed need, is judged for that name too.

A `continue-on-error: ${{ matrix.<key> }}` is judged for each job by its own value: `false` is fine, and `true` is a problem. If
several jobs post the same name, one `true` is enough. Any other value (`'false'` in quotes is text, and GitHub takes only a boolean), a job
without the key, a matrix that can't be expanded, and any other expression with `matrix` in it (`${{ matrix.x || false }}`) are exit 2: a line
says it can't tell whether a failure would fail the run. An expression without the matrix counts as a problem, since it can be true.

A job that the required job needs is judged for its `continue-on-error:` too, for all jobs of its matrix together: when it fails,
GitHub gives `success` as its `needs.<job>.result`, so `gate` and any other step of the required job sees nothing. It is a problem, or
exit 2, as above. Where that is meant, say so with `--outside <workflow>:<job>`, as for a job that isn't needed.

If the config (`--config`, else `ci-verdict.toml`, which may be missing) names a job in a `satisfied_by`, and another job of its workflow
needs it, any `continue-on-error:` of it but `false` is a problem, an expression too, and `--outside` doesn't allow it. A config that can't be read, or that `--config` names and isn't there, is exit 2.
If that job calls a reusable workflow (`uses:`), a `continue-on-error:` inside the called one isn't checked.

A `continue-on-error:` on a step of the job that posts the required check is no problem, as some steps are only advice: unless it is
`false`, one line that starts with `ci-verdict workflows: not checked:` names the step, and the exit code stays the same. The steps of
other jobs aren't looked at: many set up a cache, and a later step reads their outcome.

A required check that no job of the workflows posts by that name is 2 too, one line each, as nothing was judged
for it: a misspelled name, the default `ci` where the check is called something else, or a check posted from
outside these workflows (a GitHub App), which the command can't judge. GitHub prints a bare number: `name: 1.10`
posts the check `1.1`, and `name: '1.10'` posts `1.10`. Some jobs' check names aren't written in
their workflow: a `name:` with `${{ }}`, other than `${{ matrix.<key> }}` or `${{ matrix.<key>.<key> }}` in a job with a matrix; a `uses:` of a
reusable workflow, whose checks are named `<caller> / <called job>`; a `name:` that is a bare number and that GitHub may print
another way, as below; and a matrix the command can't expand
exactly. That is one with an expression in it (`${{ fromJSON(…) }}`) anywhere but in a value of an `exclude` entry, or where that may
leave out every job; a `strategy:` not written as a
mapping; a number of more than 15 digits, one GitHub prints with an exponent (`1e15`), `-0` or `.inf`; a value nested more than 8 deep;
a key that isn't a name in ASCII; a tag or a merge key; a comparison of texts that differ only in the case of letters
new in Unicode 18, of a number with a text of more than 15 digits, or of a list with a mapping; what GitHub refuses (an empty list or entry, an `exclude` key that isn't a list, a key twice); a
`${{ matrix.<key> }}` that one of its jobs doesn't have, or that is null, a list or a mapping there; a `name:` with an expression that
comes out empty, with spaces around it, or longer than 100 characters; or
more than 256 jobs, GitHub's limit, more than 256 `include` or `exclude` entries, or more than 262,144 steps to
expand it, so a crafted workflow costs little. Such a job never counts as posting a check. Where there is one,
the line says it can't tell whether a job posts the check, and names those jobs. If another job surely posts the check, such a job
written with its name gets a line of its own, and exit 2, only when something would be wrong if it posts it too. Exit 2 outweighs 1, and every
line is still printed:

```bash
ci-verdict workflows --outside ci.yml:cache-prune
```

`audit` runs an advisory check and says which of three things happened, so that a check that couldn't run isn't taken for
a vulnerable dependency, or the other way round:

```bash
ci-verdict audit cargo deny --locked check advisories
ci-verdict audit --report report.txt bun audit
```

| `result=` | Exit | When |
| --- | --- | --- |
| `clean` | 0 | The command exited 0 |
| `advisories` | 1 | It failed, and a line of its output says it found some |
| `broken` | 2 | It failed without such a line (a wrong flag, no network, a crash), can't be started, or its output can't be written |

The line is `advisories FAILED` from cargo-deny, `4 vulnerabilities (1 critical, 3 high)` from `bun audit` and `npm audit`, or
npm's `2 high severity vulnerabilities`; the output of another tool that fails is `broken`. Everything after the first word of the
command goes to the command, so `--report` comes before it. No shell reads it. Its stdout and stderr are printed as they come, and
appended to the file `--report` or else `$REPORT` names. The `result=` line goes to stdout, and to the file
`$GITHUB_OUTPUT` names, so a later step or job can read it. A `broken` one also prints an `::error` line with the reason. A
step that ends before there is a result, such as one that couldn't install the tool, writes none: treat that as `broken` too.

`flaky` names the tests that failed and then passed on a retry, from nextest's JUnit report, so that a retry stays visible:

```bash
ci-verdict flaky                        # reads target/nextest/ci/junit.xml
ci-verdict flaky --fail report.xml      # exit 1 when a test is flaky, as with FLAKY_FAIL=1
```

It prints a `::warning` line for each, and appends a list to the file `$GITHUB_STEP_SUMMARY` names, or prints that too. A report
that is missing, cut short or without a test is exit 2, as it says nothing about the tests: run the step only when the tests ran.

`dispatch` runs some jobs of a workflow at one commit, by a `repository_dispatch` event. That takes only write access to the
contents, where `gh workflow run` takes it to the actions:

```bash
ci-verdict dispatch --list                          # each event, and the jobs it can be asked for; sends nothing
ci-verdict dispatch ci lint,test <sha>              # those jobs of the workflow that takes the event `ci`
ci-verdict dispatch stress all my-branch            # a workflow that runs whole
```

The events and the jobs come from the workflows of the checkout (`--dir`), so there is no table to keep; GitHub runs those of the
default branch. The payload is `jobs` and `ref`, and a workflow must read `github.event.client_payload.ref`. Its jobs, or their
steps, pick themselves by an `if:` that has
`contains(format(',{0},', github.event.client_payload.jobs), ',lint,')`, or `format(',{0},', matrix.id)` in place of `',lint,'`,
and that has `github.event.client_payload.jobs == 'all'` too. The `if:` can be in a workflow of the same repository that the job calls with an input. A job no
workflow knows is exit 2 and nothing is sent, as that run would skip everything and be green. Where the jobs are picked in another
way, `dispatch` sends the event, for `all` too, and says on stderr that it can't tell. It doesn't look at `needs:`: GitHub skips a
job whose needed job was skipped, unless its `if:` has `!cancelled()` or `always()`, so ask for both. Exit 0 means that GitHub took the event, not that the run
passed. The repository is `--repo`, else `$GH_REPO`, else the remote `origin`.

`stale-base` says whether a pull request is red because of main. Its run tests it merged with main as main was when the run
started: if main was red then, so is the pull request, and a rerun tests the same base again. It has three parts:

```bash
ci-verdict stale-base failed-tests          # in the job that ran nextest, if it failed: names the failed tests
ci-verdict stale-base explain               # in the required job of a pull request: whose failure is it?
ci-verdict stale-base refresh --dry-run     # after main went green again: the pull requests that helps
```

- `failed-tests` reads nextest's JUnit report (`target/nextest/ci/junit.xml`, or the file given) and prints an `::error` line titled
  `failed test` for each of the first ten, which is what GitHub keeps of a step. The other two read them. A report that is missing,
  cut short or without a test is exit 2.
- `explain` prints the commit of main that the run tested as a `tested base` notice. For each failed job it then says, in the job
  summary, whether main was red the same way there, is red now, or neither. The commit is the first parent of `--sha` (`$SHA`, else
  `$GITHUB_SHA`), or `--base` (`$BASE_SHA`) when that is no merge; if GitHub can't be asked, it is exit 2, as `--base` may be older; the run is `--run` (`$RUN_ID`, else `$GITHUB_RUN_ID`).
- `refresh` runs after main's green run `--run` (`$RUN_ID`, else the newest finished one). Where main was red before it, it updates
  the branch of each open pull request whose last run tested a commit main was red at and failed the same way. A fork's branch, or
  one that GitHub won't update, gets a comment instead, once for each fix. It writes with the token in `$WRITE_TOKEN`, else the one
  `gh` has: a push made with a workflow's own `GITHUB_TOKEN` starts no CI, so give it an App's, or `--comment-only`
  (`COMMENT_ONLY=1`). `--dry-run` (`DRY_RUN=1`) only prints. A pull request it can't read, update or comment on is a `failed` line
  and exit 2, after the others had their turn.

"The same way" is the same job, whatever its matrix values, and a test in common where both runs name some. Main's state at a commit
is that of its first finished run that has it; a cancelled run says nothing. Where that isn't known (no such run yet, a commit
further back than main's last 100, ten names on one side and none in common), it says that it can't tell. Both take `--repo` (`$REPO`,
else `$GITHUB_REPOSITORY`), `--workflow` (`$WORKFLOW`, else `ci.yml`), `--branch` (`$BRANCH`, else `main`) and `--job`, the job that
only reports the others (`ci`). They read with `gh`, which needs `actions: read`, `checks: read` and `contents: read`, and for
`refresh` `pull-requests: read`, or `write` where it comments with that token.

`wall-time` measures how long pull requests wait for their required check, and which job is worth making shorter:

```bash
ci-verdict wall-time                        # the newest 20 successful pull request runs of ci.yml; --runs N, or --since YYYY-MM-DD
ci-verdict wall-time 137 138 --json         # the runs of these pull requests' head commits, as JSON in seconds
```

The time is from when a run's first job was created to the end of `--job` (`ci`), and `since run` counts from when the run was created,
which is earlier if it was held behind another. For each job it gives the median and the 90th percentile of its time in the queue and
running, and in how many runs it ended last or ran longest. Skipped jobs don't count. A run whose jobs were rerun counts the
time between the attempts too. `--from DIR` reads `runs.json` and `jobs-<run id>.json`, saved from GitHub's answers, instead of
asking `gh`. The repository is `--repo`, else `$GH_REPO`, else the remote `origin`. No run to measure is exit 2.

`main` helps find the merge that broke main. Give it the last green commit and the log of each failed job, as
`JOB=FILE`; it needs no network:

```bash
gh run view --job <job id> --log-failed > rust.log
ci-verdict main --base <last green sha> --log rust=rust.log
```

Logs given with the same `JOB` are joined into one entry, with the failed tests of all of them: the parts of a matrix can share a
name, and one start of it runs them all.

It prints the merges since that commit, and first the `gh workflow run` command that reruns the failed job on that
commit: if it fails there too, something outside the repository changed, or a merge changed the workflow itself. Then, for each failed
nextest test, it prints the command that reruns it alone at the middle merge. The workflow needs `job`, `ref` and `test` inputs. The report then gives the `--base` and
`--head` for the next step, until one merge is left. `--head` defaults to `HEAD`, `--logged-at` (the commit the logs are from, for compile errors) to `--head` when that is not given, and `--workflow` to `ci.yml`.

A merge that adds a function with the name of a failed test says so. It may not be the one to blame: the code the test
checks may have changed in another merge.

When the log has compile errors (`error[E0004]: ...` followed by `--> path:line:col`; the first five of a job are read), each
merge says what it did to them, and the job's section ties the error to merges in two ways. A merge named is a suspect, not
a culprit: two merges that each build alone can break the build together, and the report says "not the same merge" when the
two ways name different ones.

- The line: `git blame` on that line, as of the commit the log is from, following first parents and stopping at `--base`,
  names the merge that last changed it, or says nothing in the range did. The lines are those of `--logged-at`, which is
  `--head` when `--head` is not given and `--sha` with `--fetch`. With a narrower `--head` and no `--logged-at` the report
  says it can't tell, and the commands it prints for the next round add `--logged-at`. The path is read relative to the
  repository root; one that isn't a path of it (an absolute path of the toolchain or a dependency, generated code in
  `target`, `..`) or not in that commit is "can't tell". So is a log that stops before the place, a place without its column,
  and a repository with `blame.ignoreRevsFile` set. An error that originates in a macro is named as such: its cause may be
  where the macro is defined. The report states a merge only if the source line that rustc shows under the place ends with the line `git blame` reads
  there, with only rustc's marks for spans over several lines (`/`, `|` and spaces) in front of it. Nothing is squeezed, and
  a tab counts as the 4 spaces rustc writes. A log that doesn't show the line, a log of another commit or from a job in a subfolder, whose line differs, is
  "can't tell"; so is a line rustc cut at 140 columns, and an empty line of the file, which proves nothing.
- The names: the last segment of each path in backticks in the error and under it (`Shape::Circle(_)` gives `Circle`, up to
  eight names) is looked for in the Rust files the merges changed. The match is by that last segment alone, so another
  type's `create` matches too: the report always says "may". A merge that adds, removes or both (a changed signature, or a
  definition moved to another type) a line defining it as an `fn`, `struct`, `enum`, `trait`, `type`, `const`, `static`,
  `mod`, `union` or `macro_rules!`, or a line that has the shape of a variant or a field, is named. A name that no merge
  changed a line of is said so; a definition whose own line didn't change can't be seen.

With `--prs`, a pull request whose run passed before such a merge landed says "may have changed a definition of ...". Only
file paths, line numbers, error codes and names made of letters, digits and `_` from the log are printed. The title of a merge is written in a code span, which GitHub doesn't parse, so it forms no link, image, mention, issue reference or e-mail link; backslashes would not prevent those, as GitHub links what is left after taking them out.

A pull request can be green and still break main. To see how, add what GitHub knows about the pull requests:

```bash
gh pr list --state merged --limit 60 --json number,mergeCommit,statusCheckRollup > prs.json
ci-verdict main --base <last green sha> --log rust=rust.log --prs prs.json
```

With `--limit 100`, GitHub answered HTTP 504 for three of the five public repositories it was tried on in December 2026, and with 60 for none ([#95](https://github.com/tinkworks/ci-verdict/issues/95)). If
it still does, ask for fewer.

Each merge then says what the failed job did on its pull request, and names the other merges that run can't have had, and
the one that added a function with the name of the failed test if that came later. There
can be more, because a rerun keeps the main of the first run. JOB must be the name of a check. A job that passed by skipping
its steps counts as passed, and a stacked pull request may have been tested with the commits of one that is named.

If a log shows no failed test, or something may have failed that isn't listed (a run that stopped early, a doctest), the
report says so and adds a command for the whole job. If no test is listed, it shows what each
step that reported an error said: its first errors, or its last lines. A log from `gh api --allow-escape-sequences repos/OWNER/REPO/actions/jobs/ID/logs` works too.

`main --fetch <run-id>` gathers all of it itself, so nothing has to be collected first:

```bash
ci-verdict main --fetch 12345678901
```

It reads the run's failed jobs and their logs, the green pushes before its commit, and the merged pull requests with
the authenticated `gh` command (`GH_TOKEN` is inherited from the environment and never passed as an argument), and
clones the repository bare into a temporary folder, removed at the end, to judge the merges in. A log `gh` cannot
read is skipped with a `::warning::` line naming its job, and the merged pull requests are only a help, as with
`--prs`. The flags, each with the environment variable it defaults to, are `--repo` (`$GITHUB_REPOSITORY`), `--branch`
(`$BRANCH`) and `--sha` (`$GITHUB_SHA`), all three required and named in the error when missing, `--workflow` (the file
name of `$GITHUB_WORKFLOW_REF` before `@`, else `ci.yml`), and `--github-url` (`$GITHUB_SERVER_URL`, else
`https://github.com`).

There are two ways for `--fetch` to end without a report, both exit 0: when `$GITHUB_REF` is set and is not
`refs/heads/<branch>`, it warns `::warning title=red-main::` and stops; and when no failed job has a readable log, or
no green push to the branch is an ancestor of `--sha`, it warns and stops. Otherwise it prints the report to stdout
and, when `$GITHUB_STEP_SUMMARY` is set, appends the same report there.

In GitHub Actions, one step does all of this and adds the report to the run's summary. Put it last in a job that needs
the others:

```yaml
ci:
  if: always()
  needs: [rust, policy]
  runs-on: ubuntu-latest
  permissions:
    contents: read
    actions: read
  steps:
    # ... the step that fails if a job it needs did
    - if: failure() && github.event_name == 'push'
      uses: tinkworks/ci-verdict/red-main@<full commit id>
```

It compares with the newest green push to the default branch, and for a push to another branch it only warns. While main is
green, ci-verdict isn't downloaded. The commands it prints name each job as GitHub shows it, so that has to be what the workflow's
`job` input takes.

`explain` goes further: it reruns the failed jobs' checks at historical commits and names the merge that broke main, or
says that nothing in the repository did, and why the culprit's pull request was green:

```bash
ci-verdict explain 12345678901
```

It reads the run with the authenticated `gh`, clones the repository bare, and explains only a `push` or `schedule` run of
this repository on the default branch, at a commit on that branch in the clone: it runs that commit's code, so never anyone
else's. Progress (`ci-verdict explain: checking <sha>`) goes to stderr and the Markdown report to stdout, ending in a
`<!-- explain-red verdict: <workflow> <verdict> -->` marker. First it reruns the failed checks at the last green run of the
same workflow and event: if they fail there too, something outside the repository changed, unless the workflow now runs a
failed step with another command or environment than it did there: then it names the merges that changed that, and can't
tell. Then at the red commit: if they pass there, the failure doesn't reproduce. Otherwise it bisects the merges between, and says why the first failing
merge's pull request was green — its checks never ran this workflow, skipped the job, or passed on an older main, naming
the merges it didn't see that touch a file the failure points at or the merge changed. A check that can't run at the green
commit (its command or a package it needs came in since) counts as passing there. A finished report exits 0 whatever its
verdict; a refusal or a failure partway prints the report so far ending `**explain-red failed**: <why>` and exits 2, as do
a non-numeric run id, a missing `--repo` (`$GITHUB_REPOSITORY`) and a malformed config, which are answered on stderr. The
branch is `--branch` (default `$BRANCH`, else `main`), and `--github-url` defaults to `$GITHUB_SERVER_URL`, else
`https://github.com`.

Only some jobs are rerun, and only with plain commands: a nextest run of the failed tests, or a failed step that is a
plain `cargo …` or `scripts/<path>.sh …` call, each through `bash -c` in a work tree added from the clone (removed with
it; `--work-tree PATH` uses and keeps a checkout there instead). `--check-cmd CMD` runs CMD instead of the derived
command for every rerun job. The checks run with `GH_TOKEN` and `GITHUB_TOKEN` removed. Any other job — another host
(`--host` says which this machine is), services, a container, a matrix, `--features`, an environment the config doesn't
account for, or no command known — is inferred from the history instead: the one merge in the range, or the one that
added a failed test (when no function of its name was there before and only one merge added one), with `gh workflow run <workflow> -f job=<job> -f ref=<sha>` to confirm.

Which jobs may be rerun is the config's `replay` table, one entry per `<workflow-file-stem>/<job-id>`:

```toml
[[replay]]
job = 'ci/test'
copy = ['PBT_SEED']          # job-level env: keys copied into the rerun, plain literals only
ignore = ['EVENT', 'RELEASE'] # job-level env: keys the rerun may leave out
```

An entry with an empty or repeated `job` is a malformed config. `--config` defaults to `ci-verdict.toml`; a missing file
means an empty table, so every job is inferred. `plan` ignores the table.

The failed step's own `env:` needs no entry: a plain literal goes into the rerun, over the job's value. If one is an expression that
`ignore` doesn't name, or which step failed can't be told and one of them has an `env:`, the job is inferred, as a step that passes without
its variables says nothing. The workflow's own top-level `env:` isn't passed on: a rerun that passes at the red commit names the keys it
ran without.

`explain-issue` keeps the one open issue that says main is red up to date. It is the write half of `explain`, run
explicitly by the caller, through the authenticated `gh` (the token is inherited from the environment and never
passed as an argument):

```bash
ci-verdict explain-issue report 12345678901 --report report.md --result success --watch CI --watch Hosts
ci-verdict explain-issue close 12345678901 --watch CI --watch Hosts
```

`report` makes the report the issue's body: at most 60,000 bytes, cut on a character boundary (the script this replaces
cut bytes, and could split one), with every `@` followed by a zero-width space so no mention reaches anyone, and a
line saying how the explain-red job ended when `--result` is not `success`. It posts nothing, and says why, when the
report says the run was refused, when the run's workflow is not red on the branch any more, or when a newer failed run
of it has finished. Which workflows are red is read from GitHub every time, never from the issue: for each `--watch`
name (repeatable, and required — the caller names the workflows), the newest finished push or scheduled run on the
branch, cancelled and skipped runs not counting. A verdict the bot has not already said — in the body, or in its own
comments — also posts the report as a comment; the same verdict again only updates the body. The oldest open labeled
issue wins; if two jobs open one at the same moment, the older goes on with the report and the newer is closed.

`close` closes every open labeled issue, saying the run's workflow passed, when nothing watched is red. While
something still is, it updates the oldest issue's red line and comments once, and says it already does on the next run.

The shared flags are `--repo` (default `$GITHUB_REPOSITORY`, required), `--branch` (default `$BRANCH`, else `main`),
`--watch NAME`, `--label` (default `main-red-explained`), `--title` (default `Main is red: what broke it`) and `--bot`
(default `github-actions[bot]`). `report` also takes `--result` and an optional `--url`. A bad run id, a missing
`--repo` or `--watch`, and an unreadable or empty report file are exit 2 on stderr; the outcomes above are exit 0,
said on stdout.

## As a library

The same decisions without git, files or a process to start:

```bash
cargo add ci-verdict --no-default-features
```

`Config::new` takes the settings as data and `Config::parse` as TOML, `Config::plan` says what to run and why
(paths only, so a `contains` check runs there), `Config::plan_with_contents` takes the changed files' texts
too, and `judge` is `result`. Paths and configs can come from strangers: [the documentation](https://docs.rs/ci-verdict) says which limits hold.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Planned, or green; or a clean `audit`; or no flaky test, or `flaky` without `--fail`; or GitHub took the event of `dispatch`; or `pin` has its commit; or `stale-base` said what it found or did; or a `wall-time` report; or a finished `explain` report, whatever its verdict |
| 1 | Red: a check failed, was cancelled, or was planned and didn't run; or a required check might not report, or a dispatched run posts it (`workflows`, with `--no-dispatch`); or `gate` is red, including a dispatch that skipped every job; or `audit` found advisories; or `flaky --fail` found a flaky test |
| 2 | Can't decide: an `audit` that couldn't run, a JUnit report `flaky` can't read, an event `dispatch` didn't send, a commit `pin` can't make or reuse, a base `stale-base` can't tell or a pull request it couldn't judge, update or comment on, no run for `wall-time` to measure, a bad config, a file without a rule when the config is strict, an unknown commit, a missing or empty file, a workflow `workflows` can't read or parse or a required check no job of them posts by its name, or one whose `continue-on-error:`, or that of a job it needs, comes from a matrix and can't be told, a nextest Summary that can't be read (a stress run) or doesn't match the failed tests, an `explain-issue` with a bad run id, a missing `--repo` or `--watch`, an unreadable or empty report, or `gate`'s `needs` can't be read or parsed, is empty, or has a job with no result or one GitHub doesn't name. `main` only exits 0 or 2; `explain` also exits 2 when it refuses a run or stops partway, after printing what it has |

## Limits

- A command may take 10 million steps, and 4096 more for each byte of the paths it looks at, at most 128 million. They are
  for the whole command: the plan, the strict check and every path of `--each` share them. Past them everything runs, the rest
  of `--each` too, and a strict config is exit 2, as it can't tell whether every file has a rule. Each byte of a path takes
  one for each place in the patterns that the path can still be at: a few, or about 3,400 for 1,000 patterns that each
  start with `**/`, unless a pattern is made to be slow. On an Apple M3 Max (release build), 128 million steps
  take 0.3 to 0.5 s, by the pattern (2026-12-22), so a runner half as fast still answers in about a second, and on that Mac's
  slowest cores (`taskpolicy -b`) they take up to 1.7 s. Of 100,000 made-up
  paths of about 37 bytes, mek's and reseetz's configs plan every list tried; tot's runs everything for all three, and erk's and
  rust-build's for two of them (2026-12-22): `ci-verdict plan --paths <list> --config <config>`, with
  `crates/thing-core/src/module<N>/a.rs`, `docs/some/deeper/folder/page<N>.md` and `unknown/place/with/some/file<N>.bin`.
- A config can have 1000 checks, patterns and crates, and 64 kB of them.
- `crates` reads the manifests of the checkout. If `--head` names other files than those of `HEAD`, it is exit 2.
- Both commits must be in the clone: in `actions/checkout`, set `fetch-depth`. `--base` is where `--head` left it, their merge
  base, as `git diff base...head` reads it, so a branch behind `origin/main` isn't charged for what main changed since. With no
  commit in common everything runs. A shallow clone, or two merge bases, compares the two commits instead: a file both sides changed the same way then counts as unchanged, since it is the same at `--base` and
  `--head`. A config that differs between them runs everything. Workflow changes aren't scoped to a
  job's blocks when `--head` is behind.
- `--base` has to be a commit whose checks passed. A push on top of a red commit is judged only by what it adds.
- After a forced push, neither the commit that was pushed over nor the merge base is sure to have passed. So where `--base` is
  the `before` of the event of a GitHub run (`$GITHUB_EVENT_NAME` and `$GITHUB_EVENT_PATH`) and `--head` isn't on top of it,
  `plan` and `kani` run what either comparison needs, so a skip is right if the check passed at one of them.
  Without a single merge base that can be told (none, two, or a shallow clone), or with no change since it, everything runs.
  A shallow clone may not show that `--head` is on top of `--base`. An ordinary push is still seen as one there, because its event
  says `"forced": false`. A pull request's event doesn't say, so there everything runs: fetch the commits between the two. An
  event that can't be read, or a push that doesn't name its `before`, counts as a forced push. Elsewhere the command can't tell:
  don't give `--base` a commit that was pushed over.
- `workflows` parses each workflow as YAML; a workflow the parser refuses — malformed, or with an alias to
  nothing in a field it judges — is exit 2, never a pass.

## License

Licensed under the [Functional Source License, Version 1.1, ALv2 Future License](LICENSE-FSL.md)
(FSL-1.1-ALv2): the source is available, you may use it for anything except a competing service, and
each version becomes Apache-2.0 two years after its release. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this project by you is licensed the same way.
