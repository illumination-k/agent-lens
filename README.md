# agent-lens

[![CI Rust](https://github.com/illumination-k/agent-lens/actions/workflows/ci_rust.yml/badge.svg)](https://github.com/illumination-k/agent-lens/actions/workflows/ci_rust.yml)
[![Lint Base](https://github.com/illumination-k/agent-lens/actions/workflows/lint_base.yml/badge.svg)](https://github.com/illumination-k/agent-lens/actions/workflows/lint_base.yml)
[![Lint GHA](https://github.com/illumination-k/agent-lens/actions/workflows/lint_gha.yml/badge.svg)](https://github.com/illumination-k/agent-lens/actions/workflows/lint_gha.yml)
[![Mutation Tests](https://github.com/illumination-k/agent-lens/actions/workflows/mutants.yml/badge.svg)](https://github.com/illumination-k/agent-lens/actions/workflows/mutants.yml)
[![codecov](https://codecov.io/gh/illumination-k/agent-lens/branch/main/graph/badge.svg)](https://codecov.io/gh/illumination-k/agent-lens)

> A sharper view of your codebase, tuned for the agent that's about to edit it.

**Website:** <https://illumination-k.github.io/agent-lens/> — the analyzer
catalogue in short form, plus a live
[function-graph viewer](https://illumination-k.github.io/agent-lens/analyze/)
for `analyze graph` JSON.

Agents can start from
[`llms.txt`](https://illumination-k.github.io/agent-lens/llms.txt), which
links the CLI reference and `agent-lens.toml` schema generated from the code
(also served together as `llms-full.txt`).

`agent-lens` is a single-binary Rust CLI that bundles two things coding agents
(Claude Code, Codex, opencode, …) need but usually don't get:

1. **Hooks** — handlers that speak each agent's stdin/stdout hook protocol, so
   the agent can be nudged with feedback the moment it finishes editing a file.
2. **Analyzers** — on-demand code analysis that answers questions agents
   actually ask: _which functions duplicate this one?_, _how tangled is this
   module?_, _which `impl` block is doing too many things?_ The output is
   structured for an LLM context window, not for a terminal user.

This is not another lint tool. Lints tell humans how to write nicer code.
`agent-lens` tells an LLM where the dangerous corners of your repo are, so it
can plan around them.

The project is pre-alpha. The API, CLI details, and report schemas are still
allowed to change without a major version bump while the tool settles.

Two commands are the authoritative reference for everything below:

- `agent-lens help --md` — the entire command surface (every subcommand,
  option, and worked example) as one dense Markdown document.
- `agent-lens config schema` — the full `agent-lens.toml` reference.

Both are generated from the code. This README is a narrative over them, not a
substitute for them.

## Why

Coding agents make decisions on partial context. They can read the file
they're editing, but they don't see the near-duplicate function three modules
over, the `impl` block whose methods touch disjoint sets of fields, the module
that's a Fan-In bottleneck, or the function whose Cognitive Complexity is 40
and is a landmine to refactor.

`agent-lens` produces small, structured reports — JSON by default, compact
Markdown on demand — that fit in a context window and surface that information
the moment the agent needs it.

## Install

### One-liner (Linux x86_64 / arm64, glibc or musl; macOS arm64 / x86_64)

```bash
curl -fsSL https://raw.githubusercontent.com/illumination-k/agent-lens/main/install.sh | bash
```

This pulls the matching tarball from the latest stable GitHub Release,
verifies its SHA-256 (verification fails closed; pass `--no-verify` to skip
deliberately), and drops the binary into `$HOME/.local/bin`. Pass
`--dir <path>` for another destination, `AGENT_LENS_TAG=<tag>` to pin a
release, or `--help` for every flag and environment variable.

### Via mise (GitHub backend)

[mise](https://mise.jdx.dev/) installs directly from GitHub Releases — no Rust
toolchain required, version pinned per project:

```bash
mise use -g github:illumination-k/agent-lens          # user-global
mise use github:illumination-k/agent-lens@v0.1.0      # project-local, pinned

# rolling prerelease built from main (mise excludes prereleases by default)
mise use 'github:illumination-k/agent-lens@rolling[prerelease=true]'
```

### Nix (flake)

The repo is a flake; `agent-lens` builds from source, pinned by `flake.lock`:

```bash
nix run github:illumination-k/agent-lens -- --version   # run without installing
nix profile install github:illumination-k/agent-lens    # install into profile
```

Consume it from another flake via `packages.default` or `overlays.default`
(which provides `pkgs.agent-lens`). Linux and macOS, x86_64 and aarch64, are
wired up; only `x86_64-linux` is exercised in CI.

### From source

Requires rustc 1.85+ (the workspace is on `edition = "2024"`):

```bash
cargo install --path crates/agent-lens
```

### Manual download

Pre-built binaries are on the
[GitHub Releases page](https://github.com/illumination-k/agent-lens/releases):
normal releases for version tags, plus a rolling prerelease named `rolling`
built from `main`.

## Quick start

### As an analyzer

Stdin is not used; pass one or more paths and pick an output format. A few
representative invocations:

```bash
# Near-duplicate functions (TSED >= 0.85), as JSON or a compact summary
agent-lens analyze similarity crates/lens-rust/src
agent-lens analyze similarity crates/lens-rust/src --format md --top 10 --min-score 0.9

# Semantic clones: same statements and dependences, whatever the order or the local names
agent-lens analyze similarity crates --format md --method pdg

# Duplicated type definitions, or copy-pasted fragments inside function bodies
agent-lens analyze similarity crates --format md --target types
agent-lens analyze similarity crates --format md --target blocks

# Parallel implementations that have drifted apart (matched by name, scored second)
agent-lens analyze similarity . --format md --paired-by name

# Rank functions by relevance to a query — for when you can describe the thing
# but don't know its name
agent-lens analyze search crates/ --query 'diff range gate' --format md

# Complexity, cohesion (LCOM4), forwarding wrappers, delegation chains
agent-lens analyze complexity src/foo.rs --format md --top 20 --min-score 8
agent-lens analyze complexity crates --format jsonl | jq -c 'select(.cognitive >= 15)'
# Per-directory rollup of several metrics, and its before → after against a ref
agent-lens analyze complexity crates --rollup --exclude-tests --format md
agent-lens analyze complexity crates --base main --exclude-tests --format md
agent-lens analyze cohesion src/foo.rs --format md --min-score 2

# One struct joined across every file: which fields can be split out of it
agent-lens analyze cohesion . --by-type --exclude-tests --format md
# What moving a file out of its package takes along, and still needs back
agent-lens analyze cohesion . --seams --exclude-tests --format md
agent-lens analyze cohesion . --extract billing.go --exclude-tests --format md
# Functions that could move down a layer without a new dependency
agent-lens analyze hubs . --movable --exclude-tests --format md
agent-lens analyze forwarding src/foo.rs --section wrapper
agent-lens analyze forwarding crates/agent-lens --format md   # wrappers + chains

# Declarations wider than their uses: functions one caller needs (with a
# calibration section for tuning --max-loc / --max-cyclomatic), abstractions
# one type implements, one-value parameters, over-exposed `pub`
agent-lens analyze narrowable crates/agent-lens --format md
agent-lens analyze narrowable crates/agent-lens --section single-use --format md

# Who reaches each function: untested, only tests keep alive, or unreachable
agent-lens analyze reach crates --format md
agent-lens analyze reach crates --section test-only --format md

# Tests that are near-copies of each other: which one to keep, and which
# of the rest are safe to fold into it
agent-lens analyze similarity crates/agent-lens --target tests --format md

# Module-level structure: coupling, detected vs declared boundaries, layers
agent-lens analyze coupling crates/agent-lens --format md --top 15
agent-lens analyze communities crates/agent-lens --format md
agent-lens analyze communities crates/agent-lens --algorithm leiden --weights both --format md

# Files that cannot do without each other, and what one cut would free
agent-lens analyze cycles crates/agent-lens --granularity source-file --exclude-tests --format md
agent-lens analyze cycles ./pkg/billing --granularity source-file --without server.go --format md
agent-lens analyze layers crates/agent-lens --format md

# Git history: hotspots, blast-radius risk, co-change, change scatter, ownership
agent-lens analyze hotspot . --since 90.days.ago --top 20
agent-lens analyze risk . --since 90.days.ago --top 20
agent-lens analyze co-change . --since 180.days.ago --min-support 5
agent-lens analyze hidden-coupling . --min-support 5 --format md
agent-lens analyze ownership . --since 180.days.ago --format md

# Scope any report to pending work: --diff-only gates on the unstaged
# working-tree diff, --diff-range on an explicit range
agent-lens analyze similarity src/foo.rs --diff-only
agent-lens analyze complexity src/foo.rs --diff-range main...HEAD

# The pending diff as a whole: how far it sprawled, and what it left behind
agent-lens analyze footprint . --format md

# Path filters work everywhere; several trees form one corpus, so a duplicate
# or call edge spanning them is visible where per-tree runs would miss it
agent-lens analyze similarity packages cli web/src --format md --exclude-tests
agent-lens analyze hotspot . --exclude vendor --exclude 'docs/generated/**'
```

Conventions that hold across analyzers:

- Analyzer commands share `PATH...`, `--format json|md|jsonl`, `--only-tests`,
  `--exclude-tests`, and repeatable `--exclude GLOB`. Directory walks follow
  `.gitignore` and do not descend symlinked directories, so a linked build
  output or virtualenv never joins the corpus. The test flags select whole
  files; `complexity`, `similarity`, and `search` also apply them to test
  functions inside non-test files (Rust `#[cfg(test)]` modules, Python
  `test_*`).
- `--top N` caps the Markdown ranking; JSON always carries the full result.
  `cycles` rejects it — a truncated cycle list reads as the whole list.
- Every analyzer takes multiple `PATH`s except `coupling` and
  `communities`, which grow one module graph from one entry point.
- `--diff-only` and `--diff-range` conflict (they name different diffs). On
  `impact` the diff is the seed rather than a gate, so only `--diff-range`
  applies; on `footprint` the diff is the subject, and an unset scope reads
  the working tree.

`search` complements `grep` rather than replacing it: reach for `search` when
you can only describe the thing, and switch to `grep` once you have a name.
Its retrieval unit is a function, so macro bodies, `const` items, and files no
adapter parses are invisible — and scores are absolute, so a list of weak
matches looks like a list of strong ones. Two to four content words beat a
full sentence.

Per-analyzer options (thresholds, sweep, `--since`, graph queries, …) are in
`agent-lens help --md`.

### As a profile runner

For a repeatable multi-analyzer pass, declare a named profile in
`agent-lens.toml` and run it with `agent-lens run <name>`:

```toml
# agent-lens.toml — discovered by walking up from the current directory
[profile.web]
path = "web/" # target handed to every tool; also takes an array
format = "md" # json (default), md, or jsonl
exclude-tests = true # or only-tests, plus extra `exclude` globs
tools = ["similarity", "complexity", "cohesion"]

# Per-tool overrides mirror the matching CLI flags
[profile.web.similarity]
threshold = 0.9
min-lines = 8
```

```bash
agent-lens run web                       # nearest agent-lens.toml defining `web`
agent-lens run web --config path/to/agent-lens.toml
agent-lens run web --format json         # override the profile's format
agent-lens run web --digest              # entity-joined rollup, not sections
```

In a monorepo, configs nest: every `agent-lens.toml` from the current
directory up is read, and a profile comes whole from the nearest file that
defines it. A package's own config adds or overrides profiles while the
root's stay runnable from inside the package, and each profile's `path`
resolves against the directory of the file that defined it.

Keys are kebab-case and match the CLI flags. Unknown keys — a typo, or an
option set on the wrong tool — are rejected at parse time rather than silently
ignored. `agent-lens config schema` prints the full reference: every profile
key and per-tool table, with types, defaults, and a worked example.

`--digest` transposes the report for a context budget: instead of one section
per tool it prints one row per file, aggregating every analyzer's findings
about it and ranked by cross-tool weight — a file that is simultaneously a
hotspot, complex, low-cohesion, and load-bearing floats to the top. Results no
single file owns (module cycles, modularity gaps, co-changing pairs) become
one line each. Rows carry no inline evidence; each names the
`agent-lens analyze …` command that reproduces the full detail, so the digest
stays a small fraction of the sections' size without losing reach to any of
it.

### As a baseline

An analyzer report says what is wrong now. A **baseline** says whether it got
worse: `baseline create` reduces a profile's reports to named metrics, and
`baseline compare` re-runs the profile against the stored snapshot — exiting
**2** when a gated metric regressed, distinct from the **1** of a failed run,
so CI can tell "the code got worse" from "the tool broke".

```bash
agent-lens baseline create baseline --out target/agent-lens/baseline.json
agent-lens baseline compare baseline target/agent-lens/baseline.json
agent-lens baseline compare baseline baseline.json --update   # ratchet
```

Each metric gates in its own direction: maxima like `cognitive_max`,
`lcom4_max`, `type_field_count_max` or `file_cycle_max` may only fall, `maintainability_index_min` may only rise, and
context metrics (surface size like `file_count`, git-accumulating numbers like
`commits_max`) are reported but never gated — a check that fails on every new
commit is not a check. Snapshots are deterministic (nothing reads the clock)
and honest about gaps (an unmeasured metric is omitted, never written as `0`).

For `cohesion` and `cycles` a snapshot reads both report shapes, whichever the
profile prints: units and whole types, function cycles and file cycles. Width is
easy to hide, since moving fields into a nested struct lowers
`type_field_count_max`; `field_functions_max`, the most functions using one
field, rises when they all go through the new one.

`--update` turns one way only: a gated metric takes the better of the two
values — re-running after a regression cannot launder it into the new bar, and
the exit status stays 2. Analyzers a snapshot cannot yet cover are listed
under `skipped` with a reason rather than silently dropped.

### As a Claude Code hook

Wire `agent-lens` into Claude Code at six event points: a one-shot
`SessionStart` summary of the repo's hotspots, a `PreToolUse` heads-up about
complex / low-cohesion code the agent is about to edit, a `PostToolUse`
follow-up flagging duplicated or forwarding-only functions in the file just
changed and where the pending diff sprawled, and a session checkpoint: a
snapshot at `SessionStart` (and at `CwdChanged` for each worktree the session
enters), compared at every `Stop` / `SubagentStop` so the agent hears what got
worse over the session before it hands control back.

```bash
agent-lens hook setup                 # project scope: ./.claude/settings.json
agent-lens hook setup --scope user    # user scope: $HOME/.claude/settings.json
agent-lens hook setup --dry-run       # preview the exact block without writing
agent-lens hook setup --only pre-tool-use,stop       # just these handlers
agent-lens hook setup --skip post-tool-use:footprint # everything but this one
agent-lens hook setup --command 'mise exec -- agent-lens' # not on the hooks' PATH
```

The merge is conservative: existing entries are preserved, missing handlers
are appended, and re-running is a no-op once everything is installed.
`--only` / `--skip` take a hook id (`post-tool-use:similarity`) or a bare event
(`post-tool-use`); an unknown one is rejected with the valid list. Selecting a
stop `delta` also installs the `session-start:snapshot` it compares against.

Hooks run without your interactive shell's setup, so a per-project mise install
is often not on their `PATH`. `--command` writes a path or a launcher in place
of the bare `agent-lens`; re-running with it rewrites the handlers already
wired up instead of appending duplicates.

### As a Codex hook

Codex's hook protocol differs (every payload carries a `model` slug,
`apply_patch` can touch multiple files at once), so `agent-lens` ships a
separate `codex-hook` command tree with the same handlers:

```bash
agent-lens codex-hook setup                    # user scope: $HOME/.codex/config.toml
agent-lens codex-hook setup --scope project    # <repo-root>/.codex/config.toml
agent-lens codex-hook setup --dry-run          # preview without writing
agent-lens codex-hook setup --skip session-start:summary
```

The same conservative merge, `--only` / `--skip` selection and `--command`
apply: existing keys and comments are preserved and re-running is a no-op.

### As an opencode plugin

opencode takes plugins rather than stdin hooks, so
[`integrations/opencode/agent-lens.ts`](integrations/opencode/agent-lens.ts)
bridges its plugin events onto the `hook` / `codex-hook` handlers above. It is
one dependency-free file; drop it into `.opencode/plugins/` (project) or
`~/.config/opencode/plugins/` (user):

```bash
mkdir -p .opencode/plugins
curl -fsSL -o .opencode/plugins/agent-lens.ts \
  https://raw.githubusercontent.com/illumination-k/agent-lens/main/integrations/opencode/agent-lens.ts
```

| opencode                         | handlers                                                        |
| -------------------------------- | --------------------------------------------------------------- |
| first system prompt of a session | `session-start snapshot`, then `summary` appended to the prompt |
| `write` / `edit`                 | `hook pre-tool-use *`, `hook post-tool-use *`                   |
| `apply_patch`                    | `codex-hook pre-tool-use *`, `codex-hook post-tool-use *`       |
| `session.idle`                   | `hook stop delta`                                               |

opencode cannot inject context before a tool runs, so the pre-edit report is
taken before the edit lands and appended to the tool output together with the
post-edit one. It cannot veto going idle either, so a blocking stop resumes the
session with the regression report as the next prompt, and a non-blocking one
is a toast. Subagent (child) sessions get the per-edit reports only.
`AGENT_LENS_BIN` points the plugin at a binary other than `agent-lens` on
`PATH`, and `AGENT_LENS_OPENCODE_SKIP` takes the same hook ids / bare events as
`--skip` (`post-tool-use:footprint,stop`).

### Command surface

| Command tree | Commands                                                                                                                                                                                                                                                                             |
| ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `hook`       | `setup`, `session-start summary`, `session-start snapshot`, `pre-tool-use complexity`, `pre-tool-use cohesion`, `pre-tool-use snapshot`, `cwd-changed snapshot`, `post-tool-use similarity`, `post-tool-use wrapper`, `post-tool-use footprint`, `stop delta`, `subagent-stop delta` |
| `codex-hook` | same handlers as `hook` (Codex has no `SubagentStop`), speaking Codex's protocol                                                                                                                                                                                                     |
| `analyze`    | `search`, `similarity`, `forwarding`, `narrowable`, `cohesion`, `complexity`, `coupling`, `communities`, `cycles`, `graph`, `hubs`, `impact`, `footprint`, `layers`, `reach`, `hotspot`, `risk`, `co-change`, `change-entropy`, `hidden-coupling`, `ownership`                       |
| `run`        | `run <profile>` — execute every analyzer in a named `agent-lens.toml` profile                                                                                                                                                                                                        |
| `baseline`   | `create <profile>` — snapshot a profile's metrics; `compare <profile> <SNAPSHOT> [--update]` — gate a fresh run against one                                                                                                                                                          |
| `skills`     | `list`, `install` — the bundled Claude Code skills                                                                                                                                                                                                                                   |
| `config`     | `schema` — print the `agent-lens.toml` reference                                                                                                                                                                                                                                     |
| `help`       | `help [--md]` — print the command reference, optionally as one Markdown document                                                                                                                                                                                                     |

`agent-lens --help` opens with a question-to-analyzer routing table ("what
breaks if I change this?" → `analyze impact`), and each subcommand's `--help`
ends with worked invocations.

`agent-lens skills install` drops the same skills this repo dogfoods (under
`.claude/skills/`) into a target project — `--scope user` for
`$HOME/.claude/skills`, `--dry-run` to preview, `--force` to overwrite a
conflicting local edit (otherwise conflicts are reported and left untouched).

## What's in the box

### Hook handlers

| Event          | Handler      | What it does                                                                            |
| -------------- | ------------ | --------------------------------------------------------------------------------------- |
| `SessionStart` | `summary`    | Injects a one-shot hotspot + coupling thumbnail into the new session.                   |
| `PreToolUse`   | `complexity` | Flags functions in the file about to be edited whose complexity crosses a threshold.    |
| `PreToolUse`   | `cohesion`   | Flags cohesion units in the file about to be edited whose LCOM4 is greater than 1.      |
| `PostToolUse`  | `similarity` | Reports near-duplicate function pairs in the file just edited.                          |
| `PostToolUse`  | `wrapper`    | Reports thin forwarding functions in the file just edited.                              |
| `PostToolUse`  | `footprint`  | Reports the pending diff's `analyze footprint` flags that land in the file just edited. |
| `SessionStart` | `snapshot`   | Records the session checkpoint `stop delta` compares against; injects nothing.          |
| `CwdChanged`   | `snapshot`   | The same for a checkout the session moves to, such as a worktree it enters.             |
| `PreToolUse`   | `snapshot`   | The same before the first edit in a checkout still without one.                         |
| `Stop`         | `delta`      | Reports only what got worse since the snapshot; a new regression blocks the stop once.  |
| `SubagentStop` | `delta`      | The same checkpoint when a sub-agent finishes.                                          |

The `codex-hook` tree ships the same handlers except `subagent-stop` and
`cwd-changed`, which Codex has no event for, and `pre-tool-use snapshot`, which
without async would stall the first edit on a whole-tree pass; the `PreToolUse` / `PostToolUse` ones run across every
file the `apply_patch` touches. Schemas for the remaining events
(`UserPromptSubmit`, Codex's `PermissionRequest`) live in the `agent-hooks`
crate with no handler wired yet, so a new handler is a domain-logic change
rather than a schema change.

The checkpoint snapshot lives under `<git-common-dir>/agent-lens/sessions/<id>/`
(outside git, `target/agent-lens/`), one per working directory, and covers
production sources under the session's directory. Claude Code runs every
snapshot handler with `async: true`, so the whole-tree pass never delays a
turn: files that turn dirty while it scans are read back from `HEAD`, and each
handler is a no-op once its directory has a snapshot. `SessionStart` takes the
first, `CwdChanged` one for each worktree the session enters, and `PreToolUse`
one before the first edit anywhere still uncovered, such as a subagent's
isolated worktree. A stop in a directory none of them reached (Codex, or a
worktree only touched through the shell) compares against that checkout's
`HEAD` when the session started, from its reflog — the creation commit for a
newer worktree — checked out into a temporary tree once and kept.

Hook handlers are advisory — never a gate on the agent's tool call. A handler
that fails still answers in the agent's response schema (prefixed with
`agent-lens <event> hook failed:`) and exits 0 so the agent parses it; the
full error goes to stderr. The `setup` commands are not hooks and keep the
ordinary CLI contract: errors exit non-zero.

### Analyzers

| Subcommand        | What it surfaces                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `search`          | Functions ranked by BM25F relevance to a query over weighted fields (name, path, signature, doc, body), with identifier-aware tokenization and trigram expansion for near-miss terms. `--rank graph` folds in call-graph importance.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `similarity`      | Near-duplicate pairs (normalised-AST TSED via APTED, complete-link clusters). `--target` picks functions (default), type definitions compared on member shape, or statement blocks inside bodies — the copy-paste whole-definition comparison cannot see. `--target tests` reads the test suite instead: near-copy tests reduced to one keeper per set by a greedy dominating-set pass, each group labelled `duplicate` or `parameterize`, with the call graph dropping pairs that exercise nothing in common and never offering a test that is the sole static caller of some function as foldable (a pair it could not check is `unguarded`). `--method` swaps the body score: token k-gram overlap (optionally IDF-weighted with `--idf`), token longest common subsequence, or a program-dependence-graph kernel that ignores statement order and local names. |
| `forwarding`      | Functions that only pass the call along, one section each: `wrapper` — a body that is a forwarding call modulo `?`, `.unwrap()`, `.into()`, `.await`, …, with argument-level evidence (Go interface-satisfying wrappers are annotated since deleting them isn't the fix); `delegation` — the chains those hops stack into (`api::save -> service::save -> repo::save`), with the terminus doing the work as the headline and a per-module delegator roll-up. Language-mandated hops are marked.                                                                                                                                                                                                                                                                                                                                                                    |
| `narrowable`      | Declarations wider than their uses, one section each: `single-use` — functions with exactly one resolved production caller, small and simple enough (`--max-loc`, `--max-cyclomatic`) to inline, with a calibration section and collapsible chains; `single-impl` — traits and interfaces with at most one production implementor, with mock-seam / `dyn` / visibility caveats and a removal-cost reference count; `parameters` — constant arguments and dead parameters, with a distinct-value calibration for `--min-call-sites`; `visibility` — `pub` / exported functions whose callers all sit in a narrower scope, with the declaration that would still compile. Every row is caveated where a hidden caller could make it wrong.                                                                                                                           |
| `cohesion`        | LCOM4 per `impl` block, class, or module unit (connected components of the field-sharing graph). `--by-type` reports one row per Go or Rust struct instead, joined across every file: width, the functions reading, writing or constructing each field, fields only one file uses, groups of fields never used together, type-wide LCOM4 next to the per-file figures, and fields through which two types hold each other. `--seams` ranks what each file and cluster of files would cost to move out of its package: the fields that leave with it against the functions, values and shared fields it needs back, and whether a dependency cycle is left; `--extract` details one cut.                                                                                                                                                                            |
| `complexity`      | Per-function Cyclomatic, Cognitive, Max Nesting Depth, Halstead Volume, and Maintainability Index, plus cognitive/cyclomatic sums rolled up per file and per directory. `--rollup` reports one row per directory — cognitive sum, cyclomatic sum, function count, LOC, worst function, clone clusters and members — and `--base <REV>` shows each as before → after against a git revision, so a cognitive sum that fell while cyclomatic sum and function count rose reads as a split rather than a simplification.                                                                                                                                                                                                                                                                                                                                               |
| `coupling`        | Module-level Fan-In / Fan-Out, Henry-Kafura IFC, Instability, Abstractness and main-sequence distance (Rust, Go), transitive span (how many files an agent must read to reason about a module), shared-symbol counts, and cyclic SCCs; per source file on request, which looks inside a Go package.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `communities`     | The module clusters the dependency graph (optionally blended with git co-change) actually forms, via greedy agglomeration or deterministic Leiden, scored (modularity at a chosen resolution) against the declared boundaries — naming misfiled members, clusters no declared module owns, and where static and co-change clusterings disagree; per source file on request, inside a Go package too.                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `graph`           | Static function nodes and heuristic caller→callee edges as visualization-ready JSON, with structural and complexity weights per node. With `--query`, one canned traversal over the same graph instead: `callers`, `callees`, `neighborhood`, or the shortest `path` between two symbols.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `cycles`          | Function-level SCCs of the call graph: recursion knots and cross-file tangles, with advisory cheapest-cut break suggestions and call-line evidence. Or cycles between source files, inside one Go package too, measured over every reference and over calls alone, with a what-if for a removed file, declaration or dependency (Go, Rust).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `hubs`            | Call-graph hub smells: outlier fan-out (god functions), outlier fan-in (blast radius), Henry-Kafura bottlenecks, cross-module pull, with PageRank-importance percentiles. `--movable` lists the functions that could live in a module further down without adding a dependency, judged by everything they refer to rather than by calls.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `layers`          | Inferred Lakos levelization: function and module levels, entry points, module cycles, and skip-level calls with call-site evidence.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `reach`           | Who reaches each production function, one section per cell of reached-from-entries × reached-from-tests: `untested` — no resolved call path from any test, ranked by untested LOC; `test-only` — only tests keep it alive, candidates to move into test scope; `unreachable` — no entry point reaches it, in confidence tiers (`confirmed` / `likely` / `unknown`), sound in the "confirmed ⇒ really dead" direction only, with deletable islands and a deletion order.                                                                                                                                                                                                                                                                                                                                                                                            |
| `impact`          | Blast radius of a change: transitive callers of the seeds (working-tree diff or `--function`), plus reachable tests as a verification checklist.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `footprint`       | The pending diff as a whole: functions touched (body text changed), added/deleted lines, cognitive complexity before and after, functions it turned into forwarders, added functions nothing calls outside tests, and touched functions whose blast radius shares nothing with the rest of the change — edits outside its impact closure. Untracked files count as added.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `hotspot`         | Files ranked by `commits × cognitive_max` over an optional `--since` window — where churn and complexity overlap.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `risk`            | Files ranked by the rank product of git churn and call-graph centrality — separating "hot but leaf" from "hot and load-bearing".                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `change-entropy`  | How scattered change activity was per period (Hassan's history complexity), attributed onto files; `--diff-only` scores the pending change against the repo's own commit distribution.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `co-change`       | File pairs git history says change together: support, per-direction confidence, and lift, with renames followed. Correlation only.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `hidden-coupling` | The differential between history and the static graph: co-changing pairs with no declared dependency (undeclared contracts), and declared dependencies history never exercised — reported as separate buckets.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `ownership`       | Files ranked by low code ownership × churn: top-author share, contributor count, and minor contributors (Bird et al.), with identities normalised through `.mailmap`, bots filtered and counted, and `Co-authored-by:` trailers credited.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |

All analyzers default to JSON on stdout; `--format md` emits a compact
Markdown summary tuned to drop straight into an LLM prompt, and ends a capped
ranking with what it left out and where to narrow. `--format jsonl` prints one
flat JSON object per finding — `analyzer`, `kind`, `file`, `line`, `name`,
then the finding's own fields — so `grep` and `jq -c 'select(…)'` work the
same on every analyzer that supports it (`agent-lens help --md` lists them).

## Languages

Analysis is split into a language-neutral core and per-language adapters.
Adding a language means writing one adapter crate and wiring it into the
`SourceLang` match — the metric implementations are shared.

| Language                | Parser                                                        | Adapter crate |
| ----------------------- | ------------------------------------------------------------- | ------------- |
| Rust                    | [`syn`](https://docs.rs/syn)                                  | `lens-rust`   |
| TypeScript / JavaScript | [oxc](https://oxc.rs/) (`oxc_parser`, `oxc_ast`)              | `lens-ts`     |
| Astro (experimental)    | `tree-sitter-astro-next` to locate scripts, then oxc          | `lens-ts`     |
| Python                  | [`ruff_python_parser`](https://docs.rs/ruff_python_parser)    | `lens-py`     |
| Go                      | [tree-sitter](https://docs.rs/tree-sitter) + `tree-sitter-go` | `lens-golang` |
| Quint (experimental)    | the `quint` CLI's JSON IR (`quint parse --out`)               | `lens-quint`  |

Supported source extensions: `.rs`; `.ts`, `.tsx`, `.mts`, `.cts`, `.js`,
`.jsx`, `.mjs`, `.cjs`, `.astro`; `.py`; `.go`; `.qnt`.

`.qnt` support is **experimental** and needs the
[`quint`](https://github.com/informalsystems/quint) CLI at run time
(`npm i -g @informalsystems/quint`; `AGENT_LENS_QUINT` names another
binary). Without it, `.qnt` files are skipped with a warning. A unit is a
top-level definition (`def`, `pure def`, `action`, `val`, `temporal`,
`run`; `run` counts as a test), named `Module::name` when a file declares
several modules. `complexity` scores `if` / `match` / `any { }` /
`and`-`or` chains, `similarity` and `forwarding`'s `wrapper` section
compare definitions, `hotspot` ranks `.qnt` files, and `coupling` and
`communities` take a `.qnt` file or a directory (read as Quint when it holds no `.py` file) whose `module`s are
the units, with `import` / `export` / instances and cross-module
references as edges. Cohesion, `--target types` / `blocks`, and the
call-graph analyzers do not read Quint yet.

`cohesion --by-type`, `--seams` and `--extract`, and `hubs --movable`, read
Go and Rust only.

`.astro` support is **experimental**: only the frontmatter and JavaScript
`<script>` bodies are analyzed, as one TypeScript module whose line numbers
are the component's own. The template — `{expr}` interpolations and
`<Component />` usages — is not analyzed, so a function called only from the
template looks unused to the call-graph analyzers, and a component imported
only for the template still counts as a module dependency.

A file that cannot be read or parsed — usually one that is not valid UTF-8,
or syntax newer than the bundled grammars — fails the run only when it was
named explicitly. Files found by walking a directory or module are skipped
with a stderr warning (and dropped from call/module graphs), so one vendored
fixture or too-new file cannot disable analysis of the code around it.

Go 1.27's `new(expr)` (`new(3)`, `new(mk("hi"))`) and methods with type
parameters are newer than `tree-sitter-go`. A Go file the grammar rejects is
retried through the Go toolchain's own `go/parser`, so analyzing such code
needs `go` on `PATH` (`AGENT_LENS_GO` names another binary), 1.27 or newer for
the generic methods; without it the file is skipped under the rule above. The
type parameters of such a method are not part of its reported signature.

Language coverage per analyzer:

- Most analyzers cover the four language families Rust, TypeScript /
  JavaScript, Python, and Go; experimental Quint covers the subset listed
  above.
- The `test-only` and `unreachable` sections of `reach`, and the
  `single-impl` and `visibility` sections of `narrowable`, judge Rust and
  Go only — the two adapters that extract export status (and, for
  `single-impl`, trait/interface declarations). `forwarding`'s `delegation`
  section runs everywhere
  but can only apply its module-facade exemption where export status exists.
  The `single-use` and `parameters` sections also run everywhere, but only
  Rust and Go rows can be caveat-free: TypeScript and Python rows always
  carry the unknown-export-status caveat.
- `similarity --target tests` scores bodies in all four families, but its call-graph
  guard only speaks where the graph resolves the test's calls; a pair it
  could not check is reported as `unguarded` and counted. A Rust test
  whose body is one unexpanded `assert_eq!` has no visible body and no
  outgoing edges, so it is skipped by `--min-body-nodes` rather than
  reported; the count of those is in the report.
- `co-change`, `change-entropy`, and `ownership` are language-agnostic: they
  read `git log` and never parse a file, so `.toml`, `.md`, and CI config are
  covered too.
- `hotspot`, `risk`, `co-change`, `change-entropy`, `hidden-coupling`, and
  `ownership` require a git working tree, as does `communities` with
  `--weights co-change` or `both`.

`coupling` and `communities` name modules the way the
analyzed language does (`crate::analyze::coupling`, `github.com/x/proj/internal/store`,
`components/Chat`, `util.text`); TS/JS and Python modules are one per file.

TS/JS imports resolve the way the TypeScript toolchain does
([`oxc_resolver`](https://github.com/oxc-project/oxc-resolver)): relative
paths, `tsconfig` `paths` aliases (through `extends`), `exports` maps, and
TS ESM's `./util.js` for `util.ts`. In a monorepo, imports of workspace
member packages (`package.json#workspaces` or `pnpm-workspace.yaml`) —
`import { Button } from "@acme/ui"` — land on that package's source,
falling back to `src/` when its manifest points at build output. Other
bare specifiers (`react`, `node:fs`) stay external. Call graphs also bind
each TS/JS callee's name with `oxc_semantic`: a call through an import or
a module-scope declaration resolves with `resolution_method: "binding"`,
following barrel re-exports (`export { x } from`, `export * from`) to the
declaring module, and a call to a global or an external package's import
is never matched to a same-named workspace function.
Python callees are bound the same way through the module's scopes with
[`ruff_python_semantic`](https://github.com/astral-sh/ruff/tree/main/crates/ruff_python_semantic):
a call through an import or to a module-level `def` / `class` resolves
with `binding`, a call to a builtin or through an import of a package
outside the workspace (the standard library, a dependency) is never
matched to a workspace function, a bare call to a parameter or local is
never matched by name, and a receiver held in a parameter or local is
read as a value, bound through its class where an annotation
(`s: Session`) or a constructor call (`s = Session()`) names one.
Imports follow a package's `__init__.py` re-exports and find a package
that sits below the analysed root (`import click` over `src/click/`).
`A()` and `cls()` in a class method reach `A.__init__`, `cls.m()` binds
like `self.m()`, and `super().m()` binds through the class's first base.

Go packages are named by the nearest `go.mod` above them, so a scan can span
several modules. A directory holding `go.work` is a Go root in its own
right: one graph over every module under it, with imports between those
modules as edges and labels relative to the workspace root.
Go call graphs bind a method call through the receiver's declared type,
across the package's files: a method receiver, a typed parameter or
`var`, a composite literal, `new(T)`, a type assertion, a function's
declared result, a package variable, a struct field, and a method promoted
from an embedded struct resolve with `binding`. A receiver of a type from a
package outside the workspace (`*flag.FlagSet`) is never matched to a
workspace method; an interface value keeps name-based resolution.

The call-graph analyzers can also read the type-checked call graph the Go
toolchain prints
([`golang.org/x/tools/cmd/callgraph`](https://pkg.go.dev/golang.org/x/tools/cmd/callgraph)),
which settles interface calls, function values, and receivers whose type is
only inferred. Write it from inside the module, which must build, and pass it
with `--go-callgraph` (`go-callgraph` in a profile):

```bash
go run golang.org/x/tools/cmd/callgraph@latest -algo=vta -test \
  -format '{{.Filename}}:{{.Line}}:{{.Column}}{{"\t"}}{{.Dynamic}}{{"\t"}}{{posn .Callee}}{{"\t"}}{{.Callee.Name}}' \
  ./... > callgraph.tsv
agent-lens analyze graph . --go-callgraph callgraph.tsv --format md
```

A call with one possible callee resolves with `type_checked` (static) or
`type_flow` (dynamic); a dynamic call with several is `ambiguous` over exactly
those callees. A call the file does not describe, or describes as it was before
an edit, keeps the resolution above. Files `tree-sitter-go` cannot parse are
still skipped, so their functions are not nodes.

In TypeScript / JavaScript, callbacks registered with a recognised test
harness (`describe`, `it`, `test`, hooks, `it.skip`-style chains) are units
named after the callee and its literal title — so a vitest / jest suite is not
an empty module, which matters most to `reach`'s `untested` section.

## Workspace layout

```
crates/
├── agent-lens/    # the CLI binary: clap dispatch, hook handlers, analyzers,
│                  # call-graph passes, profile runner, baselines, skills
├── agent-hooks/   # Claude Code & Codex hook protocol schemas + Hook trait
├── lens-domain/   # language-neutral primitives and metric machinery
│                  # (TreeNode, APTED, TSED, PDG kernel, LCOM, IFC, Maintainability Index)
├── lens-rust/     # syn-based Rust adapter
├── lens-ts/       # oxc-based TypeScript / JavaScript adapter
├── lens-py/       # ruff_python_parser-based Python adapter
├── lens-golang/   # tree-sitter-based Go adapter
└── lens-quint/    # Quint adapter over the `quint` CLI's JSON IR
```

Adapters translate a language's AST into the neutral primitives and nothing
else; `agent-lens` owns everything that needs a whole corpus rather than one
AST (the call graph, git-churn joins, report rendering, the CLI itself).

`integrations/opencode/` holds the opencode plugin, a single file opencode
loads as-is; it borrows the `web/` toolchain for lint and type-check.

`web/` is a separate pnpm workspace: the TanStack Start site deployed to
GitHub Pages, holding the landing page and the static function-graph viewer.

## Output discipline

- **stdout** is reserved for protocol JSON or analyzer reports.
- **stderr** is for diagnostics, via [`tracing`](https://docs.rs/tracing);
  control verbosity with `RUST_LOG`.
- Direct `println!` / `eprintln!`, `unwrap()`, and `expect()` are clippy
  `deny`, so a renegade `dbg!` can't pollute a hook response.

## Development

All tools are pinned by [mise](https://mise.jdx.dev/):

```bash
mise install      # one-shot setup

mise run fmt      # format everything (cargo fmt, dprint, shfmt, oxfmt)
mise run lint     # clippy, cargo-deny/audit, prek, shell + GHA lints
mise run test     # cargo nextest + doctests + vitest
mise run ci       # the full lint + test pipeline CI runs
mise run bench    # Criterion benchmarks
mise run bench-compare [ref]  # benchmark ref vs working tree; fails on a regression (what CI runs on a PR)
mise run mutants  # full-workspace cargo-mutants (slow; not in normal CI)
mise run mutants:rust:diff [base]  # diff-scoped mutation tests (what CI runs on a PR)
mise run mutants:minimize <package>  # redundant tests of a package, via mutrim (needs mutrim on PATH)
mise run selftest # run agent-lens over its own sources (dogfooding)
```

A green `mise run ci` means a green PR — it covers every required GitHub
check, and the web tasks install `web/node_modules` themselves.

On NixOS — or anywhere mise's pre-built binaries won't run — `nix develop`
provides the same toolchain from nixpkgs; run the underlying commands directly
(`cargo clippy …`, `cargo nextest run …`, `dprint check`) rather than
`mise run`. `nix build` builds the CLI and `nix flake check` evaluates every
flake output. mise and `ci_rust.yml` remain the source of truth for exact tool
versions.

Testing conventions: prefer [`rstest`](https://docs.rs/rstest) for
parameterized cases and fixtures, property-based tests where regression risk
is high, and diff-scoped mutation testing (`mise run mutants:rust:diff`) for
Rust logic changes. Benchmarks cover every whole-tree analyzer, each language
adapter, and end-to-end `agent-lens run` profiles over a git repository;
`mise run bench-compare [ref]` runs them on `ref` and on the working tree back
to back and fails when one slowed down by more than `--threshold` (20% by
default, judged on the lower 95% confidence bound). `bench.yml` runs it on
every PR against the base branch. To compare by hand instead:

```bash
git stash && mise run bench:rust --save-baseline base && git stash pop
mise run bench:rust --baseline base   # reports % change vs the saved run
```

### Dogfooding

`agent-lens` is its own first user. The repository's `agent-lens.toml`
declares one profile per view of this codebase, and `mise run selftest` builds
the binary and drives every one of them (`mise run selftest <profile>` for
one):

| profile      | what it looks at                                                                                                                                        |
| ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `self`       | the `agent-lens` crate, tests excluded — the product-side refactor audit                                                                                |
| `self-reach` | the workspace with tests kept — `reach` and `narrowable`: untested, unreachable, test-only, over-exposed code, single-caller and single-impl candidates |
| `self-tests` | the same crate, tests only — copy-pasted fixtures, dead helpers, near-copy tests to fold                                                                |
| `lenses`     | the four language front-ends, where a fix applied to one can miss three                                                                                 |
| `web`        | the TypeScript viewer, the only end-to-end run of the TS front-end                                                                                      |
| `changes`    | every tool in `--diff-only` mode: a pre-commit review of the working tree                                                                               |
| `history`    | git history repo-wide: which files change together, and how scattered                                                                                   |
| `baseline`   | the metric snapshot `baseline create` reduces to numbers                                                                                                |

This is not a test — there is nothing to assert on a report an agent reads. It
is the cheapest check for the failure mode unit tests cannot see: an analyzer
that still returns `Ok` while saying something absurd about code the
maintainers know by heart. Run it after touching an analyzer and read the diff
against the previous run, not the report in isolation. Before a commit,
`mise run selftest changes` is the fast one: an empty report means the pending
edit introduced no duplicate, no forwarding-only wrapper, and no complexity
spike.

### CI

`.github/workflows/` runs Rust and TypeScript lint/test, base and GHA lints,
CodeQL, dependency review, Trivy, TruffleHog, SBOM generation, the flake
build, and PR-diff mutation testing. Releases share one reusable workflow
behind two triggers: the rolling prerelease from `main`, and `v*` tags, which
also publish build-provenance attestations.

## Design principles

- **Signal density over decoration.** Reports go to LLMs. Color, ASCII art,
  emoji, and human-only flourishes don't earn their tokens.
- **One binary, many surfaces.** Hooks and analyzers ship together so the
  install + config story stays simple.
- **Schema in one place.** Hook protocol types live in `agent-hooks`, so a
  spec change is a one-crate update.
- **Fail loudly.** Missing required fields error out non-zero. Unknown fields
  are tolerated so upstream additions don't break existing handlers.

## Roadmap

Keep improving the analyzer surfaces that help agents make better edit
decisions, prioritised by _does this change how an agent decides what to do?_
rather than _does it look nice in a dashboard?_ Turning analyzers into checks
is the other half — `baseline create` / `baseline compare --update` cover it
today; which analyzers a snapshot can cover is still open. An MCP server
front-end is a likely next surface, but the CLI is the source of truth.

## License

MIT. See [`LICENSE`](./LICENSE).
