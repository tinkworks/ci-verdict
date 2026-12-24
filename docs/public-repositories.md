# Trial on five public repositories

What `plan`, `gate` and `workflows` say about Rust repositories that weren't made from tinkworks' template
([#79](https://github.com/tinkworks/ci-verdict/issues/79)). Measured on 2026-12-23 with a release build of `d32371d`, on an
Apple M3 Max with cargo 1.100.1 and git 2.54.0, while other builds ran. Everything ran on local clones. Nothing was sent to
the repositories, and none of their code was built or run.

## The repositories

| Repository | At | Shape | Merges from |
| --- | --- | --- | --- |
| [sharkdp/fd](https://github.com/sharkdp/fd) | `d5e5384` | a single crate | 2026-06-28 to 2026-12-13 |
| [sharkdp/bat](https://github.com/sharkdp/bat) | `61398f0` | a build script (`build/main.rs`), submodules | 2026-11-02 to 2026-12-23 |
| [rustls/rustls](https://github.com/rustls/rustls) | `e3b09ee` | a fuzz workspace with its own `Cargo.lock` | 2026-10-21 to 2026-12-23 |
| [GitoxideLabs/gitoxide](https://github.com/GitoxideLabs/gitoxide) | `3f41593` | 101 manifests, 3 lockfiles, 5 `build.rs` | 2026-11-27 to 2026-12-23 |
| [typst/typst](https://github.com/typst/typst) | `172df91` | git dependencies (8 sources in `Cargo.lock`) | 2026-09-23 to 2026-12-21 |

None of them has a `ci-verdict.toml`. The ones used are [below](#the-configurations): written for this trial from each
repository's workflows, not by its maintainers. Another author would draw some lines elsewhere, and the counts would change.

## `plan`

For each of the last 100 merged pull requests, at its merge:

```bash
ci-verdict plan --base <the commit before the pull request> --head <its merge>
```

| Repository | Skip at least one check | Skipped, by check | Median | Slowest |
| --- | --- | --- | --- | --- |
| fd | 45 of 100 | fmt 45, clippy 20, msrv 20, build 9 | 107 ms | 166 ms |
| bat | 90 of 100 | audit 90, the six that compile 5 each | 73 ms | 92 ms |
| rustls | 78 of 100 | audit 75, openssl 13, bogo 11, fmt 8, library 7, fuzz 7, website 6, build 5, clippy 5 | 152 ms | 234 ms |
| gitoxide | 68 of 100 | advisories 63, reqwest 40, lint 9, tests 4 | 156 ms | 175 ms |
| typst | 40 of 100 | miri 40, fuzz 16, docs 8, checks 6, min-version 6, tests 5 | 146 ms | 258 ms |

- No plan crashed, and none took a second. The first run of the trial was on a busier machine; its slowest plan took 903 ms.
- Most of what is skipped in bat, rustls and gitoxide is the cheap dependency audit. The skips that save machines are fd's 15
  build targets (9 merges), gitoxide's `gix-reqwest` workflow of about 40 jobs (40 merges) and typst's Miri and fuzz builds.
- gitoxide added the `gix-reqwest` crate in this period. With a configuration that names it, `plan` is exit 2 on an older
  tree ("no crate `gix-reqwest` in the workspace"). For those merges the check was left out of the configuration, as it would
  have been then. So its 40 skips are of the 68 merges that have the crate.
- Two rustls merges ran everything because the configuration has no rule for a file: a crate's `README.md`, as `*.md` stops at
  `/`, and a `LICENSE` beside test data. `strict = true` would have named both.

### Did it skip a check that was red?

A merged pull request is nearly always green at the end, so its earlier commits were looked at too: each commit still in one
of the 500 pull requests whose checks GitHub shows as failed, planned from where the pull request left main. GitHub shows only
the last attempt of a rerun job, and commits that a forced push took away are missing.

| Repository | Commits with a red check | Red checks that the configuration has | Planned | Skipped |
| --- | --- | --- | --- | --- |
| fd | 20 | 22 | 19 | 3 |
| bat | 89 | 194 | 191 | 3 |
| rustls | 20 | 25 | 24 | 1 |
| gitoxide | 132 | 13 | 13 | 0 |
| typst | 3 | 9 | 9 | 0 |

A cancelled check isn't counted as red. Of rustls' 25, 15 are Codecov's statuses, which count here as part of `build`.

**None of the 7 skipped ones was a mistake in the change**, as far as can still be told:

- **fd, clippy, 3 times** (pull requests 2063, 2064 and 2075). Each changes only `README.md`, which clippy doesn't read. Main was
  itself red for 2075, and "fix: New clippy warnings" landed on main between them. GitHub has deleted the logs.
- **bat, `cargo audit`, 3 times** (3837, on two commits, and 4116). Neither changes a manifest or the lockfile. 4116 failed on two new
  advisories for `serde_json`, and main got the fix the same day. The logs of 3837 are deleted.
- **rustls, CIFuzz, once** (3439). It changes a benchmark program. The job couldn't download packages from Ubuntu's
  servers.

They do show what a path rule can't see: a check whose answer changes with the day, such as an audit against new advisories or
clippy on the newest stable Rust, turns red later, on another change. Run such a check on a schedule as well, or give it
`always = true`.

Red checks that the configurations leave out: gitoxide's `Consumer / …` jobs (red on nearly every commit, and
`continue-on-error` in its workflow), each repository's own gate job, fd's release job, and one CodeQL result.

## `gate`

bat and typst have a job of their own that turns the others into one check. Compared were the `pull_request` runs of its
workflow on the last commit of each of the 100 pull requests, and on each of their commits that GitHub shows as failed: 177
commits in bat and 103 in typst. Of each run, the results of the jobs that its gate job needs (as of the run's last attempt, and one
result for a whole matrix) went to `ci-verdict gate --needs - --event pull_request`:

| Repository | Runs | Both green | Both red | They disagree |
| --- | --- | --- | --- | --- |
| bat (`all-jobs`) | 179 | 133 | 46 | 0 |
| typst (`Tests`) | 104 | 103 | 1 | 0 |

A commit can have more than one run. typst's workflow also runs on `push`, and those 28 runs aren't counted. typst's own job looks
only for `failure`, so by its text a cancelled test job would leave it green, where `gate` is red. No run here had that.

## `workflows`

Which checks these repositories require isn't public in their files, so each likely one was tried with `--required`:

- **Without `--required`** it is exit 2 for all five: none has a check called `ci`. Before
  [#93](https://github.com/tinkworks/ci-verdict/issues/93) was fixed, that passed.
- **bat, `all-jobs`:** the only problem named is that it doesn't need the release job `winget`, which is meant for `--outside`.
- **bat, `Check for changelog entry`:** right. Its `if:` skips it for Dependabot, as the workflow intends.
- **gitoxide, `gix-reqwest tests pass`:** right. The workflow has a `paths:` filter, so on other changes the check never comes.
- **gitoxide, `Tests pass`:** exit 2. It needs a job whose matrix, and `continue-on-error`, an earlier job computes. It also says that
  the job doesn't need `downstream`, whose jobs may fail and which is meant for `--outside`.
- **rustls, `Generate pre-release documentation` with `--merge-queue`:** right. That workflow doesn't run on `merge_group`. It
  also says that the job doesn't need `deploy`.
- **rustls, `Build+test (stable, ubuntu-latest)`, and any build target of fd or bat:** was exit 2, can't tell. rustls has an expression in an
  `exclude`, and fd and bat list mappings in their matrix. Since [#102](https://github.com/tinkworks/ci-verdict/issues/102) these jobs
  are named: see [below](#names-against-the-checks-github-posted).

Two defects came up, each shown here on a small workflow. Both are fixed since
([#118](https://github.com/tinkworks/ci-verdict/issues/118), [#119](https://github.com/tinkworks/ci-verdict/issues/119)).

**Checks that are each required are told to need each other.** A failure of either job turns its own required check red, but
`--required fmt --required clippy` said that `fmt` doesn't need `clippy` and that `clippy` doesn't need `fmt`, exit 1. Now it is exit 0:

```yaml
on: pull_request
jobs:
  fmt:
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
  clippy:
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
```

fd, rustls and typst have several jobs that stand alone like this, and got a line for each pair.

**A matrix that can't be expanded can give two answers.** `--required Build` said both that `build` posts the required check, but
doesn't need `fmt`, and that it can't tell whether any job posts it, exit 2. This matrix is expanded since #102: `Build` is
the check of none of its jobs, exit 2, and `Build (ubuntu-latest)` is posted. One that still can't be, such as
`matrix: ${{ fromJSON(…) }}`, gave both answers, and since #119 gives only "can't tell":

```yaml
on: pull_request
jobs:
  build:
    name: Build
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest]
        exclude:
          - os: ${{ github.event_name == 'merge_group' && 'macos-latest' }}
    steps: [{ run: "true" }]
  fmt:
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
```

The first line needed something to complain about, here the second job.

### Names against the checks GitHub posted

On 2026-12-23 each check that these matrices posted on the newest commit of the default branch
(`gh api repos/<repository>/commits/<commit>/check-runs --paginate`) was given to
`ci-verdict workflows --dir <the workflow at that commit> --required <the check>`:

| Repository | Commit | Checks of the matrix | Posted, by the command | Can't tell |
| --- | --- | --- | --- | --- |
| fd | `d5e53849ce96` | 15 | 15 | 0 |
| bat | `61398f0338a7` | 13 | 13 | 0 |
| rustls (`Build+test`) | `e3b09eeb8ad9` | 8 | 6 | 2 |

The two are rustls' jobs on `windows-latest` and `macos-latest`, which its workflow leaves out in a merge queue. Before the change all
36 were "can't tell".

## What it says about the tool

- `plan` fits all five shapes, with no change to the tool, and stayed under a second.
- `gate` could take the place of bat's `all-jobs`. It gave the same answer on each of the 179 runs compared.
- `workflows` fits a repository with one gate job. For one that requires many separate checks, it said too much until the first defect
  above was fixed.

## The configurations

Files that no rule covers at the commits above: 3 in fd, none in bat, 3 in rustls, 2 in gitoxide and 3 in typst (READMEs,
licenses, logos and `.gitattributes`). A change to one of them runs everything.

<details>
<summary>fd</summary>

```toml
full = [".github/workflows/CICD.yml"]
nothing = [".github/**", "*.md", "doc/*.md", "doc/screencast*", ".gitignore"]

[check.fmt]
paths = ["**/*.rs", "Cargo.toml", "rustfmt.toml"]

[check.clippy]
paths = ["src/**", "tests/**", "build.rs", "Cargo.toml", "Cargo.lock", ".cargo/**"]

[check.msrv]
paths = ["src/**", "tests/**", "build.rs", "Cargo.toml", "Cargo.lock", ".cargo/**"]

# Builds, tests and packages on 15 targets.
[check.build]
paths = ["src/**", "tests/**", "build.rs", "Cargo.toml", "Cargo.lock", ".cargo/**", "Cross.toml", "Makefile", "scripts/**", "contrib/**", "doc/fd.1", "LICENSE-*"]
```

</details>

<details>
<summary>bat</summary>

```toml
full = [".github/workflows/CICD.yml"]
nothing = [".github/**", "*.md", "doc/**", ".plumber.yaml", ".gitignore", ".envrc", "flake.*", "diagnostics/**"]

[check.lint]
paths = ["src/**", "build/**", "tests/**", "examples/**", "assets/**", "NOTICE", "doc/*-help.txt", "Cargo.toml", "Cargo.lock", ".cargo/**", "rustfmt.toml"]

[check.msrv]
paths = ["src/**", "build/**", "tests/**", "examples/**", "assets/**", "NOTICE", "doc/*-help.txt", "Cargo.toml", "Cargo.lock", ".cargo/**"]

[check.syntaxes]
paths = ["src/**", "build/**", "tests/**", "examples/**", "assets/**", "NOTICE", "doc/*-help.txt", "Cargo.toml", "Cargo.lock", ".cargo/**", ".gitmodules"]

[check.system-config]
paths = ["src/**", "build/**", "tests/**", "examples/**", "assets/**", "NOTICE", "doc/*-help.txt", "Cargo.toml", "Cargo.lock", ".cargo/**"]

[check.documentation]
paths = ["src/**", "build/**", "tests/**", "examples/**", "assets/**", "NOTICE", "doc/*-help.txt", "Cargo.toml", "Cargo.lock", ".cargo/**"]

[check.audit]
paths = ["Cargo.toml", "Cargo.lock"]

# Builds, tests and packages on 13 targets.
[check.build]
paths = ["src/**", "build/**", "tests/**", "examples/**", "assets/**", "NOTICE", "doc/*-help.txt", "Cargo.toml", "Cargo.lock", ".cargo/**", "Cross.toml", "LICENSE-*"]

# Greps every file for the GPL.
[check.licenses]
always = true

[check.changelog]
always = true
```

</details>

<details>
<summary>rustls</summary>

```toml
full = [".github/workflows/build.yml"]
nothing = [".github/**", "*.md", "audit/**", ".gitignore", ".lycheeignore", ".taplo.toml", "ci-bench/README.md", "LICENSE*"]

# Everything that builds or tests the whole workspace: build, features, benchmarks, coverage.
[check.build]
paths = ["**/*.rs", "**/Cargo.toml", "Cargo.lock", ".cargo/**", "admin/**", "test-ca/**", "rustls-provider-test/src/testdata/**", "rustls/src/testdata/**", "rustls-test/**"]

[check.clippy]
paths = ["**/*.rs", "**/Cargo.toml", "Cargo.lock", ".cargo/**", "admin/**", "test-ca/**", "rustls-provider-test/src/testdata/**", "rustls/src/testdata/**", "rustls-test/**", "fuzz/Cargo.lock"]

# The checks of the `rustls` crate alone: MSRV, minimum versions, semver, external types.
[check.library]
crates = ["rustls"]

[check.bogo]
crates = ["bogo"]

[check.openssl]
crates = ["rustls-openssl-tests"]

# A workspace and a lockfile of its own.
[check.fuzz]
crates = ["rustls", "rustls-fuzzing-provider"]
paths = ["fuzz/**"]

[check.website]
crates = ["rustls"]
paths = ["website/**"]

[check.audit]
paths = ["**/Cargo.toml", "Cargo.lock", "deny.toml"]

[check.fmt]
paths = ["**/*.rs", "**/Cargo.toml", ".rustfmt*.toml"]

# Also spells every file.
[check.docs]
always = true
```

</details>

<details>
<summary>gitoxide</summary>

```toml
full = [".github/workflows/ci.yml", ".github/workflows/gix-reqwest.yml"]
nothing = [".github/**", "*.md", "gix*/**/*.md", "gitoxide-core/*.md", "tests/tools/*.md", "etc/**", "ets/**", ".gov/**", ".agents/**", ".zed/**", ".devcontainer/**", ".mailmap", ".gitignore", ".editorconfig", "FUNDING.json"]

# All that the planner of the `ci` workflow hands out, but for the two below.
[check.tests]
paths = ["src/**", "gix*/**", "gitoxide-core/**", "tests/**", "examples/**", "build.rs", "**/Cargo.toml", "**/Cargo.lock", ".config/**", ".gitattributes", "justfile", "Makefile"]

[check.lint]
paths = ["**/*.rs", "**/Cargo.toml", "**/Cargo.lock", "rustfmt*.toml", "deny.toml", "_typos.toml", "justfile"]

[check.advisories]
paths = ["**/Cargo.toml", "**/Cargo.lock", "deny.toml"]

# 40 or so jobs of their own workflow.
[check.reqwest]
crates = ["gix-reqwest"]
```

</details>

<details>
<summary>typst</summary>

```toml
full = [".github/workflows/ci.yml"]
nothing = [".github/**", "*.md", "tools/**", ".editorconfig", ".gitignore", "CITATION.cff", "Dockerfile", "docs/README.md", "tests/README.md"]

# `cargo test --workspace` builds docs/src too, and reads nothing else there.
[check.tests]
paths = ["crates/**", "tests/**", "docs/src/**", "docs/Cargo.toml", "Cargo.toml", "Cargo.lock", ".cargo/**"]

# Clippy, rustfmt and the crates' documentation.
[check.checks]
paths = ["**/*.rs", "**/Cargo.toml", "Cargo.lock", ".cargo/**", "clippy.toml", "rustfmt.toml", "crates/**"]

[check.docs]
crates = ["typst-docs"]

[check.min-version]
paths = ["**/*.rs", "**/Cargo.toml", "Cargo.lock", ".cargo/**", "crates/**"]

[check.fuzz]
crates = ["typst-fuzz"]

[check.miri]
crates = ["typst-library"]
```

</details>
