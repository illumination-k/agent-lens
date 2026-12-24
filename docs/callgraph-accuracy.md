# Call-graph accuracy

Every call-graph analyzer (`hubs`, `impact`, `unreachable`, `untested`, `risk`,
`layers`, ...) sits on the syntactic resolver in
`crates/agent-lens/src/analyze/call_graph/`. This benchmark measures that
resolver: precision and recall of `agent-lens analyze graph` per
`ResolutionMethod`, against mechanical oracles, with humans adjudicating only
the disagreements (issue #579).

```sh
mise run callgraph-accuracy            # every target in targets.toml
mise run callgraph-accuracy pflag      # one or more targets
```

The task builds the release binary and runs
`scripts/callgraph-accuracy/run.py`. It needs network access (git, Go module
proxy, PyPI, crates.io, npm); mise supplies `go`, `uv` and `node` through the
task's `tools`, the task adds the `rust-analyzer` rustup component, and `uvx`
fetches the pinned pyright (`PYRIGHT_LANGSERVER` names another
`pyright-langserver` command). Output
goes to `target/callgraph-accuracy/` and is never committed:

| Path                                         | Content                                                                       |
| -------------------------------------------- | ----------------------------------------------------------------------------- |
| `summary.md`, `summary.json`                 | combined table per language and oracle                                        |
| `results/<target>/report.md`, `score.json`   | per-target tables and raw counts                                              |
| `results/<target>/disagreements.json`        | every unadjudicated disagreement, each with a TOML snippet                    |
| `results/<target>/graph.json`, `oracle.json` | the two inputs of the scorer                                                  |
| `repos/<target>`, `venvs/<target>`           | checkout at the pinned commit, Python venv (what pyright resolves imports in) |

Rust checkouts sit under this repository's `target/`, which the root
`Cargo.toml` excludes from its workspace so that cargo treats each as its own.

It is outside `ci` like `bench`: it clones third-party code and runs language
servers and type checkers over it, and the result is a report, not a gate. What does run
in `ci`: `ruff check` and the unit tests of the scorer and the Python (pyright) oracle
(`test:callgraph-accuracy`, under `ci:rust`; `ci_rust.yml` also triggers on
`scripts/callgraph-accuracy/**`) and the metamorphic resolver
tests (cargo tests). The Rust oracle's tests are discovered with the others; its
end-to-end test skips unless rust-analyzer is installed. The Go oracle's own
tests (`go test ./...` in `scripts/callgraph-accuracy/oracle-go`) and the
TypeScript oracle's (`npm ci && npm test` in
`scripts/callgraph-accuracy/oracle-ts`) are not wired into `ci`.

## Edge definition

An edge is **function → function**: from the innermost agent-lens node
containing the call site to the node of the function that runs. Both oracles
are normalised to this before comparison.

| Case                                                                                      | Rule                                                                                                                                                                      |
| ----------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| builtins, stdlib, third-party, vendored, generated code                                   | excluded; only functions defined in files under the analysed root are endpoints                                                                                           |
| constructor                                                                               | Python `A()` → `A.__init__`, TypeScript `new A()` → `A`'s `constructor` (when declared). Go and Rust have no constructors: `NewX()` / `X::new()` is a plain function edge |
| static dispatch                                                                           | a direct call of a named function, or a method on a concrete type: must be a `resolved` edge                                                                              |
| `dyn` / interface / virtual dispatch, call through a function value                       | a **candidate set**, scored apart from static dispatch; not expected to be resolved syntactically                                                                         |
| callback (a function passed as a value and invoked outside root, e.g. `sorted(key=f)`)    | not an edge: no oracle reports one, and agent-lens emits no edge for passing a function as a value                                                                        |
| call inside a closure, lambda, comprehension or nested function                           | attributed to the innermost named function agent-lens has a node for (see below)                                                                                          |
| a closure / lambda / nested function as the callee                                        | no node, so unmapped (`callee_nested_or_anonymous`)                                                                                                                       |
| test code                                                                                 | included (test functions are ordinary nodes with `is_test`)                                                                                                               |
| recursion                                                                                 | kept (self edges count)                                                                                                                                                   |
| decorators                                                                                | the decorated function is the callee; a decorator's wrapper is not an edge of its own                                                                                     |
| implicit calls (Python `__iter__` / `__next__` in a `for`, operators, `with`, properties) | edges, since the function runs, but there is no call expression; missed pairs of this kind show up under `of which no call site`                                          |

What agent-lens does today with nested code, measured on small samples (keep
this table in sync when the resolver changes):

| Construct                             | Rust                                                                                                                                                                                                                                                  | Go                                                             | Python                                   | TypeScript                                         |
| ------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- | ---------------------------------------- | -------------------------------------------------- |
| calls in a closure / lambda body      | attributed to the enclosing fn                                                                                                                                                                                                                        | attributed to the enclosing function                           | attributed to the enclosing function     | attributed to the closure's own `::closure#N` node |
| calls in a nested named fn / def      | attributed to the enclosing fn                                                                                                                                                                                                                        | n/a                                                            | attributed to the enclosing function     | attributed to the nested function's own node       |
| calling the closure / nested fn       | `unresolved`                                                                                                                                                                                                                                          | `unresolved` (named variable) or `anonymous` (`func(){...}()`) | `unresolved`                             | `unresolved`                                       |
| `A()` on a class                      | n/a                                                                                                                                                                                                                                                   | n/a                                                            | `A.__init__` when `A` declares one       | `new A()`: no call site at all                     |
| calls inside a macro invocation       | attributed to the enclosing fn when the arguments parse as an expression list (`assert_eq!`, `format!`, `write!`, `vec![a, b]`) and for the scrutinee of `matches!(f(x), ..)`; none for `vec![x; n]`, a `matches!` pattern or a macro's own expansion | n/a                                                            | n/a                                      | n/a                                                |
| method an `impl` gains from a macro   | a node at the invocation's span when the invocation spells `fn <name>` or a workspace `macro_rules!` of that name writes `fn <name>` out; visibility, signature and body unknown. `fn $name` alone, or a macro writing a whole `impl`, adds none      | n/a                                                            | n/a                                      | n/a                                                |
| method on an interface / trait object | `resolved` via `last_segment` if one impl has that name, else a candidate set                                                                                                                                                                         | same                                                           | same                                     | same                                               |
| decorated def                         | n/a                                                                                                                                                                                                                                                   | n/a                                                            | node spans from the first decorator line | node spans from the first decorator line           |

A Go oracle edge whose call site is inside a func literal is attributed to
the enclosing named function by both sides (the oracle keeps the real call
line).

Where the oracles fall short of the definition:

- Go: calls made by package-level `var x = f()` initialisers have no named
  caller and are dropped; so are the synthetic package `init`. Files a build
  constraint excludes (`//go:build cmp_debug`, another GOOS) are never
  type-checked; the oracle lists the files it did check (`analyzed_files`)
  and the scorer leaves agent-lens edges from other files out of precision.
- Python (`python-pyright`): a call whose receiver pyright cannot type (an
  unannotated parameter, a value from an untyped dependency) has no
  declaration; the oracle lists such call sites (`unresolved_call_sites`) and
  the scorer leaves an agent-lens edge out of precision when every call site
  of it is one of them. A call through a value (a parameter, a local, a
  loop variable, an attribute) has no edge, like a Rust closure call; a
  binding to a call's result (`get = curry(itertoolz.get)` in
  `toolz.curried`) is not followed, so an agent-lens edge through it to the
  wrapped function is a disagreement to adjudicate. Implicit calls other than
  property reads (operators, `for`, `with`, `len(x)`) and functions passed as
  values (`sorted(key=f)`) have no edge. A method call on a concrete class is
  `static` to the method pyright names even when a subclass overrides it, as
  in TypeScript.
- Rust: rust-analyzer resolves with one feature set (all features unless the
  target names some), so a fn behind an inactive `cfg` is unresolved: the
  oracle lists it in `unanalyzed_functions` and the scorer leaves agent-lens
  edges from it out of precision. A `#[cfg]` on a block or statement inside
  an analysed fn is not seen that way, so its calls are neither edges nor
  excluded: pick the target's features to keep such code active.
- Rust: a call through a trait (`dyn`, a generic `T: Trait`, a default
  method) is `dynamic` to the trait method and to every in-root impl
  (`textDocument/implementation`): a CHA-style set, far larger than the VTA
  sets of the Go oracle. A trait method declared without a body has no
  agent-lens node, so those edges are unmapped (`callee_no_enclosing_node`).
- TypeScript: interface / abstract method calls fan out only to classes that
  name the type in an `extends` / `implements` clause (transitively); an
  object literal or a structurally compatible class without the clause is not
  a candidate. Implicit calls (getters, JSX elements, tagged templates,
  decorators, iterators) have no edge, and neither do calls whose callee type
  comes from an uninstalled dependency (the checkout has no `node_modules`,
  so such a value is `any`).

## Oracles

| Language | Oracle           | Kind         | Tool                                                                                                                                 |
| -------- | ---------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------ |
| Go       | `go-vta`         | type-checker | `golang.org/x/tools/go/callgraph/vta` over the packages and their tests (`scripts/callgraph-accuracy/oracle-go`)                     |
| Python   | `python-pyright` | type-checker | pyright's language server: `textDocument/definition` at every call site `ast` finds (`scripts/callgraph-accuracy/oracle_pyright.py`) |

Static-dispatch edges of a type-checker oracle are near exact, so precision
and recall are both verdicts.

### Oracle JSON contract

```json
{
  "oracle": "go-vta | python-pyright | rust-analyzer | typescript-checker",
  "language": "go | python | rust | typescript",
  "kind": "type-checker",
  "root": "<absolute path of the analysed tree>",
  "caller_is_innermost_function": false,
  "edges": [{
    "caller_file": "<posix path relative to root>",
    "caller_def_line": 12,
    "call_line": 15,
    "callee_file": "<relative>",
    "callee_def_line": 40,
    "dispatch": "static | dynamic"
  }],
  "analyzed_files": ["<relative>"],
  "unanalyzed_functions": [{ "file": "<relative>", "def_line": 12 }],
  "unresolved_call_sites": [{ "file": "<relative>", "line": 15, "name": "run" }]
}
```

- Lines are 1-based. A def line is the line of the `def` / `func` / `fn`
  keyword (Python: after skipping decorator lines); TypeScript: the first line
  of the declaration, decorators and modifiers included, and for a function or
  arrow that initialises a variable, property or object key, the line of that
  declaration.
- Edges are deduplicated on all fields; only functions defined under `root`
  appear.
- `static`: callee fixed at compile time. `dynamic`: interface / virtual
  dispatch or a call through a function value.
- `analyzed_files` (optional): every file under `root`
  the oracle type-checked. When present, an agent-lens edge whose caller is in
  another file is outside the oracle's view and left out of precision.
- `unanalyzed_functions` (optional): functions in an
  analysed file the oracle could not resolve (Rust: cfg-inactive). An
  agent-lens edge whose caller maps to one is left out of precision, as for
  `analyzed_files`.
- `unresolved_call_sites` (optional): call sites the
  oracle found no declaration for, with the called name (Python: a receiver
  pyright cannot type). An agent-lens pair all of whose call sites (caller's
  file, call line, callee name) are listed is left out of precision.
- `caller_is_innermost_function` (optional, default false): when true,
  `caller_def_line` is the innermost function around the call, anonymous ones
  included, and the scorer maps the caller from it (see below).
- The `python-pyright` oracle: `static` when pyright names one function under
  root, or a class under root (the edge goes to the `__init__` and the
  `__new__` its MRO reaches first under root); `dynamic` when it names several
  (a union receiver, conditional definitions), for an abstract method
  (`@abstractmethod`, a `Protocol` member, a body that is only `...` or
  `raise NotImplementedError`), which also gets a `dynamic` edge to every
  override in a subclass under root, and for a read of a `@property` /
  `cached_property` getter under root. The callee of a decorated function is
  its `def`; a simple alias (`g = f`) is followed; of `@overload` stubs and
  their implementation, only the implementation is kept. `call_line` is the
  line of the callee's name; the caller is the innermost `def` lexically
  around the call.
- The Go oracle: `static` when the SSA call site has a static callee and the
  call expression names it (an identifier or selector resolving to a declared
  function, or to a method on a concrete receiver); otherwise `dynamic`,
  including a local function value SSA forwards (`f := a.M; f()`) and a method
  called on a type-parameter value in a generic body. Synthetic wrappers (method values, promoted methods,
  generic instances) are followed to the declared function they forward to.
  `call_line` is the line of the call's `(`.
- The Rust oracle: `static` unless the callee is declared in a `trait` block;
  then `dynamic`, plus a `dynamic` edge to every in-root impl of that method.
  Calls rust-analyzer's call hierarchy lists come with the callee pinned by
  the type checker; for a trait method (std traits included) the call site is
  re-resolved with `textDocument/definition`, which gives the impl when the
  receiver type is known (`Version::from_str(s)`). Calls inside macro
  arguments, which the call hierarchy skips, are found by lexing each macro
  invocation's token tree for `name(` / `.name(` / `name::<..>(` and asking
  `textDocument/definition` at each. `call_line` is the line of the callee's
  name.
- The TypeScript oracle: `static` when the callee expression names the callee
  (the identifier or property resolves, through import aliases, to the
  function, the method, or a `const` / `readonly` binding initialised with
  it), and for `new C()` / `super()`; `dynamic` for a call through any other
  value, for an interface / abstract method (to every class implementing it
  by heritage clause) and for a method on a union-typed receiver (to every
  member's method). `call_line` is the line of the callee's name.

### Mapping to agent-lens nodes

- Caller: the innermost node in `caller_file` whose `[start_line, end_line]`
  contains `call_line` (fallback: `caller_def_line`). With
  `caller_is_innermost_function`, the node defined at `caller_def_line`, else
  the innermost node containing it: mapping by `call_line` would give a call
  to the callback that opens on its own line (`safeTry(function* () {`), which
  TypeScript nodes (one per closure) make common.
- Callee: the innermost node in `callee_file` containing `callee_def_line`,
  provided that line is the node's own definition (its first line, or reached
  from it through decorator lines only). Otherwise the callee is a nested or
  anonymous function.
- Two nodes of equal span containing the line (several one-line functions on
  one line) are disambiguated by an exact `start_line`, else unmapped.
- A pair reported under several dispatch kinds counts once, as the first of
  static, dynamic.
- Unmappable oracle edges go to the **unmapped** bucket with a reason:
  `caller_no_enclosing_node` (e.g. module-level code), `callee_nested_or_anonymous`,
  `*_file_not_in_graph`, `*_ambiguous_node`.

## Metrics

`O` is the set of mapped oracle pairs (caller node, callee node); `R_m` the
agent-lens `resolved` pairs with resolution method `m` (`lexical`,
`self_method`, `last_segment`, `path_suffix`, `crate_narrowed`, and for
TypeScript, Python and Go `binding`; `--go-callgraph` adds `type_checked` and
`type_flow`, which `run.py` does not use). A resolved edge with no caller node (a call in
module-level code: a Rust `const` initialiser) is outside every set and only
counted (`resolved edge excluded`).

- **Precision**, per `m`: TP = |R_m ∩ O|,
  FP = |R_m \ O|, precision = TP / (TP + FP), over the pairs whose caller is
  in a file the oracle type-checked and resolved, and that have a call site
  the oracle resolved (`unresolved_call_sites`); the others are counted as
  excluded. The `overall` row is over the union
  R of all methods; a pair reached by two methods counts in both method rows
  and once overall.
- **Recall**, per oracle dispatch kind (static, dynamic): found =
  oracle pairs in R, split by the method that found them (a pair found by two
  methods counts in both columns); `only in candidate set` = among an
  ambiguous edge's candidates from that caller but not resolved; `missed` =
  neither. `of which no call site` counts the missed pairs where agent-lens
  recorded no call site at all on the oracle's call line in that caller
  (implicit calls such as `__iter__`, calls in Rust macro arguments); the rest of
  `missed` are call sites agent-lens saw but left unresolved.
- **Candidate sets**, per method over `ambiguous` edges whose caller is in the
  oracle's view (same scope as precision; the others are counted as
  excluded): number of sets, mean set size, hit rate (sets with any candidate
  in O from that caller), candidate precision (Σ |cands ∩ O| / Σ |cands|).
- **Unknown / adjudicated**: unmapped oracle edges by reason, adjudications
  applied by verdict, stale adjudications, unadjudicated disagreements.

`run.py` sums the raw counts of every target per (language, oracle) and
recomputes the ratios, so the combined row is micro-averaged.

## Adjudication

Humans look only at disagreements: agent-lens-only pairs (for a dynamic
oracle, only those whose caller ran) and oracle-only pairs. Each is listed in
`results/<target>/disagreements.json` with qualified names, locations,
method or dispatch, and a pre-filled snippet. The verdict goes into
`scripts/callgraph-accuracy/adjudications.toml`, keyed by target and
agent-lens qualified names so it survives line shifts, and is reused on every
run:

| Verdict            | Effect on the numbers                                                                         |
| ------------------ | --------------------------------------------------------------------------------------------- |
| `oracle_wrong`     | the oracle is corrected: an agent-lens-only pair becomes a TP, an oracle-only pair is removed |
| `agent_lens_wrong` | none; counted as a confirmed resolver bug                                                     |
| `definition_gap`   | the pair leaves both sides; counted. Also a prompt to extend the edge definition above        |

A record applies only to pairs the disagreement listing shows, so an
agent-lens-only pair whose caller the oracle cannot see is never adjudicated.
Qualified names are not unique (build-tagged twins, same-named scripts): a
record matching several node pairs applies to all of them, counts once, and
warns on stderr; pin it with optional `caller_file` / `callee_file` (paths
relative to the target root). A verdict that no longer matches a disagreement
(fixed bug, moved code) is reported as stale; delete it. Always fill `note` with the call site and the
reason.

## Targets

`scripts/callgraph-accuracy/targets.toml` pins small, well-tested,
single-language projects by full commit SHA: Go `spf13/pflag`, `google/go-cmp`;
Python `more-itertools`, `toolz`; Rust `dtolnay/semver`, `rust-lang/log`;
TypeScript `supermacro/neverthrow`, `pmndrs/zustand`. A Rust target may
name the cargo `features` rust-analyzer enables (default: all). Add one by resolving a release tag with
`git ls-remote <repo> refs/tags/<tag>` and checking its test suite passes at
that commit.

## Baseline

The number to beat (#578, #586); for Python, see "Python" below. The Python
rows here were measured against `python-setprofile`, a dynamic oracle
(`sys.setprofile` over the pytest suite, precision replaced by the share of
agent-lens edges never observed) that `python-pyright` replaced and that has
since been removed. Measured 2026-09-26 with
`mise run callgraph-accuracy` on agent-lens `bb273cb` (plus the resolver fixes
that landed with this benchmark), with the adjudications committed at the
time. Targets: pflag `0491e57` (v1.0.10), go-cmp `9b12f36` (v0.7.0),
more-itertools `64be96c` (v11.1.0), toolz `568c2b8` (1.1.0); full SHAs in
`targets.toml`. Rerun and compare against this table rather than a single
target.

Per language (targets summed, micro-averaged):

| Language (oracle)   | Precision (type-checker) / unobserved rate (dynamic) | Static recall      | Static pairs only in a candidate set | Dynamic recall | Callback recall | Candidate-set hit rate |
| ------------------- | ---------------------------------------------------- | ------------------ | ------------------------------------ | -------------- | --------------- | ---------------------- |
| Go (go-vta)         | 0.973 (940 / 966)                                    | 0.536 (940 / 1754) | 543                                  | 0 / 1059       | n/a             | 0.920 (623 sets)       |
| Python (setprofile) | 0.239 unobserved (108 / 452)                         | 0.304 (344 / 1132) | 20                                   | 0 / 424        | 0 / 31          | 0.692 (26 sets)        |

Per resolution method:

| Method           | Go precision      | Go static pairs found | Python unobserved rate | Python static pairs found |
| ---------------- | ----------------- | --------------------- | ---------------------- | ------------------------- |
| `lexical`        | 0.986 (436 / 442) | 436                   | 0.121 (35 / 289)       | 254                       |
| `self_method`    | n/a               | n/a                   | 0.070 (3 / 43)         | 40                        |
| `last_segment`   | 0.952 (393 / 413) | 393                   | 0.590 (69 / 117)       | 48                        |
| `path_suffix`    | 1.000 (111 / 111) | 111                   | 0.000 (0 / 2)          | 2                         |
| `crate_narrowed` | resolves nothing  | n/a                   | 1.000 (1 / 1)          | 0                         |

Per target: Go precision pflag 0.989, go-cmp 0.945; Go static recall pflag
0.470, go-cmp 0.724. Python static recall more-itertools 0.129, toolz 0.827;
unobserved rate more-itertools 0.374, toolz 0.155.

Unknown / adjudicated: Go 12 `agent_lens_wrong`, 1887 unadjudicated
disagreements, nothing unmapped, 2 resolved edges excluded (caller in a file
behind a build constraint). Python 4 `oracle_wrong`, 6 `agent_lens_wrong`,
1345 unadjudicated; 183 oracle edges unmapped (179 nested or anonymous
callees, 1 callee and 3 callers with no enclosing node).

What the misses are, from reading the disagreements:

- Go static misses without a call site (84 of 271; every one sampled) were calls inside func
  literals, which agent-lens dropped (fixed since: see "Go" below); the rest are method calls on a typed
  package variable or local (`CommandLine.StringP(...)`, `err.Unwrap()`) left
  unresolved.
- Go false positives: a method on a call expression's result read as the
  package-level function of that name (`(expr).String()`,
  `s.statelessCompare(step).Equal()`), and `last_segment` binding a stdlib
  method (`reflect.Type.Name`, `time.Time.IsZero`, `reflect.Value.IsNil`) to
  the only in-repo method with that name. All but `reflect.Type.Name` are
  fixed since (see "Go" below).
- Python static misses were almost all `mi.foo(...)` in more-itertools' tests:
  `import more_itertools as mi` over an `__init__.py` that re-exports with
  `from .more import *`. Re-exports are followed since, so those calls now
  resolve with `binding` instead of the `path_suffix` fallback.
- Python unobserved `last_segment` edges are mostly shadowed names: a local, a
  parameter or an `itertools` import bound to a same-named in-repo function.

### Go

Measured 2026-09-26 on pflag and go-cmp after four Go fixes, found by running
the oracle over google/uuid `0f11ee6` (v1.6.0), BurntSushi/toml `d97def5`
(v1.5.0), samber/lo `203faca` (v1.51.0), gorilla/mux `b4617d0` (v1.8.1) and
spf13/cast `40e8e07` (v1.9.2):

- calls inside a func literal are attributed to the enclosing function
  instead of dropped;
- a method on a value that is no plain path (`NewDecoder(r).Decode(v)`,
  `net.IP(b).String()`) is a receiver call, not a bare call to the
  package-level function named like it;
- the name fallback keeps a bare call to free functions (`Domain(b)` is a
  conversion or a function, never `UUID.Domain`) and a receiver call to
  methods (`wg.Add(1)` is never the package-level `tag.Add`);
- an explicit single type argument (`Empty[K]()`) names the generic
  function instead of reading as an index;

plus `IsNil` / `IsZero` in Go's ubiquitous method names.

Per repository, after the fixes (the five discovery targets are not in
`targets.toml`; their precision counts every agent-lens-only pair as a false
positive, since none is adjudicated):

| Repository                  | Commit    | Precision           | Static recall       | Static pairs only in a candidate set | Dynamic recall |
| --------------------------- | --------- | ------------------- | ------------------- | ------------------------------------ | -------------- |
| spf13/pflag v1.0.10         | `0491e57` | 0.985 (1098 / 1115) | 0.841 (1094 / 1301) | 30                                   | 4 / 837        |
| google/go-cmp v0.7.0        | `9b12f36` | 1.000 (376 / 376)   | 0.830 (376 / 453)   | 63                                   | 0 / 222        |
| google/uuid v1.6.0          | `0f11ee6` | 1.000 (159 / 159)   | 0.828 (159 / 192)   | 8                                    | 0 / 5          |
| BurntSushi/toml v1.5.0      | `d97def5` | 0.972 (692 / 712)   | 0.889 (690 / 776)   | 65                                   | 2 / 87         |
| samber/lo v1.51.0           | `203faca` | 0.993 (144 / 145)   | 0.706 (144 / 204)   | 7                                    | 0 / 3          |
| gorilla/mux v1.8.1          | `b4617d0` | 0.981 (358 / 365)   | 0.669 (358 / 535)   | 177                                  | 0 / 66         |
| spf13/cast v1.9.2           | `40e8e07` | 0.887 (94 / 106)    | 0.803 (94 / 117)    | 0                                    | 0 / 37         |
| pflag + go-cmp (micro-avg.) |           | 0.989 (1474 / 1491) | 0.838 (1470 / 1754) | 93                                   | 4 / 1059       |

Against the baseline above, pflag + go-cmp went from precision 0.973 and
static recall 0.536. On the five discovery targets, the fixes raised
precision from 0.968 to 0.973 and static recall from 0.678 to 0.792. What is
left there: `reflect.Value.Type` bound to an in-repo `Type` method by
`crate_narrowed` (toml), `Get` on an `http.Header` (mux), edges to
`zz_generated.go`, which the oracle excludes as generated (cast, all 12 of
its false positives), and lo's self-edges on generic functions
(`Contains → Contains`), which come from the oracle collapsing instantiation
wrappers.

#### Typed receivers

Measured 2026-11-20 after binding Go receiver calls through declared types
(`lens-golang`'s `value_types`, joined across files by the call graph's
`go_types`): a receiver's type comes from a method receiver, a typed
parameter or `var`, a composite literal, `new(T)`, a type assertion, a
function's declared result, a package variable, a struct field, or an
embedded struct (promoted methods and fields), and the call binds to that
type's method (`binding`). A receiver of a type or package variable from
outside the workspace (`newSet *goflag.FlagSet`, `os.Stdout`) binds
`External`, so no same-named workspace method absorbs it. A name the
function binds to two different types, an interface, and a type parameter
keep the name-based resolution. The same change fixed the root package's
module path for a file that opens with a `/* ... */` package doc (pflag's
`flag.go` was `module::`, every other root file `pflag::`), which had split
pflag's root package in two.

| Repository                  | Precision before    | Precision after     | Static recall before | Static recall after |
| --------------------------- | ------------------- | ------------------- | -------------------- | ------------------- |
| pflag + go-cmp (micro-avg.) | 0.989 (1474 / 1491) | 0.997 (1733 / 1739) | 0.838 (1470 / 1754)  | 0.986 (1729 / 1754) |
| google/uuid v1.6.0          | 1.000 (159 / 159)   | 1.000 (182 / 182)   | 0.828                | 0.948               |
| BurntSushi/toml v1.5.0      | 0.968 (692 / 715)   | 0.987 (773 / 783)   | 0.889                | 0.994               |
| samber/lo v1.51.0           | 0.993 (144 / 145)   | 0.993 (147 / 148)   | 0.706                | 0.721               |
| gorilla/mux v1.8.1          | 0.981 (358 / 365)   | 0.986 (489 / 496)   | 0.669                | 0.914               |
| spf13/cast v1.9.2           | 0.667 (94 / 141)    | 0.667 (94 / 141)    | 0.803                | 0.803               |

Both columns were measured with the same harness on the same day (the
discovery targets' precision counts every agent-lens-only pair, cast's
generated-file edges included). On pflag + go-cmp, `binding` resolves 1032
edges at precision 1.000 (1029 / 1029 in scope). What is left: pflag's
`reflect.TypeOf(x).Name()` and `goflag.NewFlagSet(...)` locals (a call into
an external package can return a workspace type when generic, so its result
is not read as external), go-cmp receivers bound per case of a type switch
(`switch s := ps.(type)`), indexed values (`pp[0].IsNil()`), a call through a
func-typed parameter (`f(x, y).Equal()`), and a package variable whose type
differs between build-tagged files (`debug`).

#### With `--go-callgraph`

Measured 2026-12-24, reading `golang.org/x/tools/cmd/callgraph` v0.54.0
(`-algo=vta -test`) through `--go-callgraph`. The oracle runs the same VTA
analysis, so these numbers check the join onto agent-lens's call sites and
nodes, not VTA itself; `run.py` keeps measuring the syntactic resolver.

| Target | Precision before    | Precision after     | Static recall before | Static recall after |
| ------ | ------------------- | ------------------- | -------------------- | ------------------- |
| pflag  | 0.995 (1305 / 1311) | 1.000 (1304 / 1304) | 1.000 (1301 / 1301)  | 1.000 (1301 / 1301) |
| go-cmp | 1.000 (428 / 428)   | 1.000 (454 / 454)   | 0.945 (428 / 453)    | 1.000 (453 / 453)   |
| mux    | 0.986 (489 / 496)   | 1.000 (535 / 535)   | 0.914 (489 / 535)    | 1.000 (535 / 535)   |

Every dynamic oracle edge is resolved or in a candidate set (none missed;
368, 32 and 44 were), and candidate precision goes from 0.733, 0.377 and
0.397 to 1.000.

### TypeScript

Measured 2026-09-26 after seven TypeScript fixes, found by running the oracle
over neverthrow and zustand plus four more projects: immerjs/immer `b00474e`
(v11.1.18), pmndrs/jotai `3e0b9ff` (v2.20.3), ianstormtaylor/superstruct
`d31f007` (v2.0.2) and sindresorhus/ky `a6faace` (v2.1.0):

- functions and classes inside a `namespace` are named under it
  (`Result::combine`), which is how every caller outside spells them;
- `new C()` is a call to `C::constructor`, bound like a static path call;
- `this.#m()` / `x.#m()` name the private method `#m`, and `this.m()` in an
  arrow inside a method finds `m` on the enclosing class;
- a bare call through a local bound to a closure or a nested function
  (`const parse = (s) => ...; parse(x)`, `function helper() {}` inside a
  function, a sibling in a `namespace`) binds that closure's node;
- a module-scope value the file computes (`const { isFrozen } = Object`,
  `const useStore = create(...)`) shadows same-named functions elsewhere, as a
  local does; a CommonJS `require(...)` still binds a module;
- a receiver bound to a value (a parameter, a local, a computed module-scope
  value, but not an object literal, which may hold functions by reference)
  reaches methods only: `retry.delay()` is never the free function `delay`;
- `constructor` joins the ubiquitous method names (`arr.constructor(1)`).

The oracle also changed: a call through a type-annotated `const` bound to a
function (`const f: Api["set"] = (x) => ...`) goes to that function instead of
the annotation's signature, which had made every such call an agent-lens-only
pair. Both columns below use the updated oracle; the discovery targets are not
in `targets.toml`, and every agent-lens-only pair counts as a false positive.

| Repository                     | Commit    | Precision before    | Precision after     | Static recall before | Static recall after |
| ------------------------------ | --------- | ------------------- | ------------------- | -------------------- | ------------------- |
| supermacro/neverthrow v8.2.0   | `1b7a959` | 1.000 (563 / 563)   | 1.000 (699 / 699)   | 0.650 (562 / 864)    | 0.808 (698 / 864)   |
| pmndrs/zustand v5.0.15         | `2115efb` | 0.981 (202 / 206)   | 0.978 (220 / 225)   | 0.894 (202 / 226)    | 0.973 (220 / 226)   |
| immerjs/immer v11.1.18         | `b00474e` | 0.920 (506 / 550)   | 0.980 (647 / 660)   | 0.621 (292 / 470)    | 0.919 (432 / 470)   |
| pmndrs/jotai v2.20.3           | `3e0b9ff` | 0.997 (1300 / 1304) | 0.993 (1363 / 1372) | 0.929 (1300 / 1399)  | 0.974 (1363 / 1399) |
| ianstormtaylor/superstruct 2.0 | `d31f007` | 1.000 (356 / 356)   | 1.000 (376 / 376)   | 0.734 (356 / 485)    | 0.775 (376 / 485)   |
| sindresorhus/ky v2.1.0         | `a6faace` | 0.987 (620 / 628)   | 1.000 (714 / 714)   | 0.862 (620 / 719)    | 0.993 (714 / 719)   |
| all six (micro-avg.)           |           | 0.983 (3547 / 3607) | 0.993 (4019 / 4046) | 0.800 (3332 / 4163)  | 0.914 (3803 / 4163) |

Dynamic recall is unchanged (215 → 216 of 703). What is left:

- agent-lens-only pairs that are real calls: the oracle's caller or callee
  line holds two nodes (a curried `const f = (a) => (b) => ...`, a closure
  written on the line of the closure it is passed to), so the scorer cannot
  map its edge (zustand, jotai); immer's benchmarks import `../dist/immer.mjs`,
  which is not analysed, and the name fallback binds `setAutoFreeze()` to the
  `Immer` method that `dist` re-exports;
- static misses: calls through a barrel re-export (`import { mask } from
  '../src'` in superstruct's tests, `export { f as g }` aliases in jotai),
  which left an ambiguous candidate set or nothing until barrel re-exports
  were followed (they now resolve with `binding`), and method chains on
  returned values (`ok(1).andThen(...)` in neverthrow), which need a type.

### Rust and TypeScript

Measured 2026-09-26 with `mise run callgraph-accuracy semver log neverthrow
zustand` on agent-lens `ec8e182`, with no adjudications yet (every
disagreement is still unadjudicated, so these precisions count every
agent-lens-only pair as a false positive). Targets: semver `5368cdf` (1.0.28),
log `8034743` (0.4.34, features `kv_serde`, `kv_sval`), neverthrow `1b7a959`
(v8.2.0), zustand `2115efb` (v5.0.15).

| Language (oracle)               | Precision         | Static recall      | Static pairs only in a candidate set | Dynamic recall | Candidate-set hit rate |
| ------------------------------- | ----------------- | ------------------ | ------------------------------------ | -------------- | ---------------------- |
| Rust (rust-analyzer)            | 0.924 (269 / 291) | 0.550 (260 / 473)  | 86                                   | 9 / 606        | 0.932 (118 sets)       |
| TypeScript (typescript-checker) | 0.995 (765 / 769) | 0.704 (764 / 1085) | 148                                  | 1 / 392        | 1.000 (315 sets)       |

| Method           | Rust precision    | Rust static pairs found | TypeScript precision | TypeScript static pairs found |
| ---------------- | ----------------- | ----------------------- | -------------------- | ----------------------------- |
| `lexical`        | 0.942 (162 / 172) | 162                     | n/a                  | n/a                           |
| `self_method`    | 1.000 (20 / 20)   | 18                      | 1.000 (2 / 2)        | 2                             |
| `last_segment`   | 0.792 (38 / 48)   | 37                      | 0.993 (419 / 422)    | 418                           |
| `path_suffix`    | 0.961 (49 / 51)   | 43                      | 1.000 (72 / 72)      | 72                            |
| `binding`        | n/a               | n/a                     | 0.996 (272 / 273)    | 272                           |
| `crate_narrowed` | resolves nothing  | n/a                     | resolves nothing     | n/a                           |

Per target: precision semver 1.000, log 0.847, neverthrow 1.000, zustand
0.981; static recall semver 0.714, log 0.423, neverthrow 0.651, zustand 0.910.

Unknown: Rust 95 oracle edges unmapped (63 to trait methods without a body,
32 to closures / nested fns), 10 resolved edges excluded as their caller is
cfg-inactive, 2 as module-level; TypeScript 8 unmapped (5 callers with no
enclosing node, 3 ambiguous: a `const f = (a) => (b) => {...}` curried arrow
gives two nodes of the same span).

What the misses are, from reading the disagreements:

- Rust static misses without a call site are mostly calls inside macro
  arguments (`assert_eq!(f(x), ...)`, `write!(f, "{}", g())`): 59 of 72 in
  semver. agent-lens records no call site in a macro invocation (fixed
  since: see "Rust" below).
- Rust: semver's `display.rs` has two `Version::fmt` (the `Display` and the
  `Debug` impl); the first gets no edges at all, not even to `pad` or
  `digits`, which are called outside any closure (fixed since).
- Rust false positives: `last_segment` binding a call to the cfg-selected shim
  (`log::AtomicUsize::load` / `store`, compiled only without native atomics);
  `BTreeMap::get(self, ..)` inside `impl Source for BTreeMap` resolved
  `lexical` to the enclosing method itself.
- TypeScript static misses: calls to functions of a `namespace`
  (`Result.combine(...)`, 66 of neverthrow's 153), `new C()` (35; no call
  site is recorded for a `new` expression), and calls to local closures
  (`const parse = (s) => ...; parse(x)`, all 20 of zustand's). All three are
  fixed; see TypeScript above.
- TypeScript false positives: `last_segment` binding `useStore()` in the
  zustand examples, where `useStore` is the local result of `create(...)`, to
  `src/react.ts`'s `useStore`. Fixed; see TypeScript above.

### Rust

Measured 2026-09-26 after five Rust fixes, found by running the oracle over
rayon-rs/either `ce6f07f` (1.18.0), smol-rs/fastrand `7a1cc2c` (v2.5.0),
rust-lang/glob `cfa2a58` (v0.3.4), seanmonstar/httparse `97c7e6e` (v1.9.5)
and rapidfuzz/strsim-rs `f72cd1c` (v0.11.1), all with default features but
fastrand (`std`, `alloc`):

- calls in the arguments of an expression- or statement-position macro
  (`assert_eq!(f(x), 1)`, `format!("{}", g())`) are call sites of the
  enclosing function when the arguments parse as a comma-separated
  expression list; `vec![x; n]`, `matches!` and DSL macros stay opaque
  (since #660 the scrutinee of `matches!(f(x), ..)` is read, its pattern is
  not);
- calls in a nested `fn` item are attributed to the enclosing function, as a
  closure's are, instead of dropped;
- one file declaring the same qualified name twice (`impl Display for V` and
  `impl Debug for V` both define `V::fmt`) attributes each call to the node
  whose span holds it instead of dropping both;
- the name fallback keeps a receiver call (`rng.u8(..)`) to methods and a
  single-segment call (`u8(..)`) to free functions; the methods of an
  `impl` for a reference, tuple, slice or array (`impl Extend<..> for (A, B)`)
  are now methods, not free functions;
- `krate::Type::name()` reaches `impl Type` anywhere in `krate`
  (`fastrand::Rng::new()` is `impl Rng` in `fastrand::global_rng`);

plus `as_ptr` / `as_mut_ptr` in Rust's ubiquitous method names.

Per repository, after the fixes (the five discovery targets are not in
`targets.toml`; their precision counts every agent-lens-only pair as a false
positive, since none is adjudicated):

| Repository                  | Commit    | Precision         | Static recall     | Static pairs only in a candidate set | Dynamic recall |
| --------------------------- | --------- | ----------------- | ----------------- | ------------------------------------ | -------------- |
| dtolnay/semver 1.0.28       | `5368cdf` | 1.000 (157 / 157) | 0.762 (157 / 206) | 13                                   | 0 / 0          |
| rust-lang/log 0.4.34        | `8034743` | 0.796 (144 / 181) | 0.491 (131 / 267) | 85                                   | 13 / 606       |
| rayon-rs/either 1.18.0      | `ce6f07f` | 1.000 (11 / 11)   | 0.526 (10 / 19)   | 0                                    | 1 / 1          |
| smol-rs/fastrand v2.5.0     | `7a1cc2c` | 0.991 (107 / 108) | 0.939 (107 / 114) | 0                                    | 0 / 0          |
| rust-lang/glob v0.3.4       | `cfa2a58` | 0.962 (51 / 53)   | 0.823 (51 / 62)   | 0                                    | 0 / 0          |
| seanmonstar/httparse v1.9.5 | `97c7e6e` | 1.000 (247 / 247) | 0.870 (247 / 284) | 4                                    | 0 / 0          |
| rapidfuzz/strsim-rs v0.11.1 | `f72cd1c` | 1.000 (123 / 123) | 0.961 (123 / 128) | 0                                    | 0 / 0          |
| semver + log (micro-avg.)   |           | 0.891 (301 / 338) | 0.609 (288 / 473) | 98                                   | 13 / 606       |

Against "Rust and TypeScript" above, semver + log went from precision 0.924 and static
recall 0.550. On the five discovery targets, the fixes raised precision from
0.961 to 0.994 and static recall from 0.568 to 0.886.

log's precision fell because its macro arguments are now visible, not
because a resolution changed: the new false positives are receiver calls
to methods a macro generates (`v.to_u64()` inside `assert!` binding
`Inner::to_u64`, since `Value::to_u64` comes from `impl_to_primitive!` and is
no node), and trait-qualified calls on a concrete value
(`Source::get(&vec, k)` inside `assert_eq!`), which agent-lens binds to the
trait's default method and rust-analyzer to the `Vec` impl. The same shapes
outside a macro were already false positives. What is left on the discovery
targets: `e.path()` on a `std::fs::DirEntry` bound to glob's
`GlobError::path`, re-exports through `pub use m::*` or a `pub mod` of
`pub use` items (`fastrand::bool()`, httparse's `_benchable`), and calls on
ubiquitous names (`is_empty`, `as_str`, `parse`, `next`), which the
resolver refuses by design.

### Python

Measured 2026-09-27 with `mise run callgraph-accuracy more-itertools toolz`
on agent-lens `5c83ef2`, against the `python-pyright` oracle (pyright
1.1.408) that replaced `python-setprofile`: a
type-checker oracle gives a precision verdict where the dynamic one gave only
an unobserved rate, sees code the tests never run, and follows decorators,
generators and `__init__` re-exports the way the edge definition does. The
four `oracle_wrong` verdicts the dynamic oracle needed (decorator wrappers,
generators first advanced elsewhere) went stale and were deleted; the six
`agent_lens_wrong` ones still apply. Every other agent-lens-only pair counts
as a false positive.

| Target         | Precision         | Static recall      | Static pairs only in a candidate set | Dynamic recall | Excluded (call site unresolved) |
| -------------- | ----------------- | ------------------ | ------------------------------------ | -------------- | ------------------------------- |
| more-itertools | 0.768 (129 / 168) | 0.142 (129 / 911)  | 14                                   | 0 / 10         | 6                               |
| toolz          | 0.833 (250 / 300) | 0.868 (244 / 281)  | 4                                    | 6 / 15         | 2                               |
| both           | 0.810 (379 / 468) | 0.313 (373 / 1192) | 18                                   | 6 / 25         | 8                               |

Per method (both targets): `lexical` 0.983 (287 / 292), `self_method` 1.000
(45 / 45), `last_segment` 0.352 (45 / 128), `path_suffix` 1.000 (2 / 2),
`crate_narrowed` 0 / 1.

What the disagreements are:

- `last_segment` false positives are shadowed names, as the dynamic oracle
  suggested, now confirmed: `count()` from `itertools` bound to
  `numeric_range.count` (32 pairs in more-itertools), a parameter or local
  `func(...)` bound to the `curry.func` property (12 pairs in toolz), a class attribute
  `D = dict` bound to a test method `D`. The five `lexical` ones are a local
  (`f = compose(...)`) shadowing a module-level `def f`.
- Static misses were almost all `mi.foo(...)` in more-itertools' tests
  (`import more_itertools as mi` over `from .more import *`); re-exports are
  followed since, and those calls resolve with `binding`.
- 9 oracle edges have no agent-lens callee node: functions defined inside an
  `if` / `try` at module level (`dl_split`, `_fsumprod` and `batched` in
  more-itertools, `_check_sigspec` in toolz), which agent-lens does not index.

Measured again on 2026-09-27 (pyright 1.1.408) after the Python fixes below,
found by running the oracle over six more projects: pallets/click `934813e`
(8.1.8), psf/requests `0e322af` (v2.32.3), python-attrs/attrs `6771a04`
(24.2.0), mahmoud/boltons `5aed99e` (24.1.0), hukkin/tomli `73c3d10` (2.2.1)
and pallets/itsdangerous `096c8d4` (2.2.0). The six are not in
`targets.toml`; as for Go, their precision counts every agent-lens-only pair
as a false positive. Before is agent-lens `bec70e9`:

- a bare call to any parameter or local (`httpbin("get")` on a pytest
  fixture, `func(*args)`, `f = compose(...); f(x)`) calls what the local
  holds and is never matched by name, not only one bound to a `lambda`,
  a nested `def` or a `Callable` annotation; a local assigned once from a
  path that starts at an import or a module-level definition
  (`extract = mi.extract`) is an alias for that path;
- an import whose top-level package is no module segment of the workspace
  (`from itertools import count`, `from math import floor`,
  `import pytest`) binds no workspace function, however unique the name;
- `A()` reaches `A.__init__` when `A` declares one, through the same rungs
  as a function of that path;
- `super().m()` reads as `Base.m()` through the class's first base (a
  class without one reaches `object`), never as a receiver call the name
  fallback could bind to the caller's own override;
- a receiver whose class an annotation (`s: Session`, `Optional[...]`,
  `... | None`) or a once-assigned constructor call (`s = Session()`,
  `e = threading.Event()`) names binds the method through that class;
  a builtin or out-of-workspace class leaves it external;
- `pkg.name()` through a package import (`import more_itertools as mi;
  mi.extract()`, `click.Group.get_command`) narrows to the candidates
  under that package, which re-exports its submodules' names from
  `__init__.py`;
- `import a.b` binds `a`, so the alias names `a`, not `a.b`: `click.edit()`
  after `import click._termui_impl` no longer expands to
  `click::_termui_impl::edit`.

| Repository                 | Commit    | Precision before    | Static recall before | Precision after     | Static recall after |
| -------------------------- | --------- | ------------------- | -------------------- | ------------------- | ------------------- |
| more-itertools v11.1.0     | `64be96c` | 0.787 (140 / 178)   | 0.154 (140 / 911)    | 0.999 (885 / 886)   | 0.971 (885 / 911)   |
| toolz 1.1.0                | `568c2b8` | 0.831 (250 / 301)   | 0.868 (244 / 281)    | 0.972 (278 / 286)   | 0.968 (272 / 281)   |
| pallets/click 8.1.8        | `934813e` | 0.973 (438 / 450)   | 0.310 (438 / 1413)   | 0.994 (1053 / 1059) | 0.745 (1053 / 1413) |
| psf/requests v2.32.3       | `0e322af` | 0.652 (330 / 506)   | 0.423 (330 / 781)    | 0.969 (556 / 574)   | 0.712 (556 / 781)   |
| python-attrs/attrs 24.2.0  | `6771a04` | 1.000 (440 / 440)   | 0.685 (440 / 642)    | 0.965 (547 / 567)   | 0.852 (547 / 642)   |
| mahmoud/boltons 24.1.0     | `5aed99e` | 0.956 (603 / 631)   | 0.592 (603 / 1019)   | 0.985 (773 / 785)   | 0.759 (773 / 1019)  |
| hukkin/tomli 2.2.1         | `73c3d10` | 1.000 (88 / 88)     | 0.815 (88 / 108)     | 1.000 (106 / 106)   | 0.981 (106 / 108)   |
| pallets/itsdangerous 2.2.0 | `096c8d4` | 1.000 (64 / 64)     | 0.562 (63 / 112)     | 1.000 (81 / 81)     | 0.714 (80 / 112)    |
| all eight (micro-avg.)     |           | 0.885 (2353 / 2658) | 0.445 (2346 / 5267)  | 0.985 (4279 / 4344) | 0.811 (4272 / 5267) |

What is left among the 65 agent-lens-only pairs:

- `attr.field()` / `attr.define()` in attrs (20): pyright names the
  declaration in `src/attr/__init__.pyi`, a stub that is no node, so the
  oracle drops the edge agent-lens gets right (`__init__.py` re-exports
  `_next_gen.field`).
- A receiver whose type flows from something other than an annotation or a
  constructor (`s = requests.Session()` through the package barrel, whose
  class path names no node, then crate-narrowed to a test subclass's
  `send`; `x, y = socket.socketpair()`), bound by name to a workspace method.
- Calls through a `toolz.curried` binding (`get = curry(itertoolz.get)`),
  which pyright does not follow, and `super()` inside a class nested in a
  function body, which agent-lens does not index as a class.
- `_get_windows_console_stream` in click: the call binds to a `def` inside
  a module-level `if`, which has no node, and falls back to the other
  module's function of that name.

The static misses left are mostly methods reached through inheritance
(`self._method()` defined on a base class, `Sub().m()` where only the base
declares `m`) and constructors whose `__init__` a base class declares, both
of which need the class hierarchy.

## Metamorphic checks

Transformations that must not change the graph (renaming functions, aliasing
imports, splitting or moving modules, re-exporting through a barrel file) need
no oracle: any difference is a resolver bug. They run as ordinary cargo tests
in `ci` (`crates/agent-lens/src/analyze/call_graph/metamorphic_tests.rs`), for
Rust, TypeScript, Python and Go. Differences the resolver does not handle yet
(Rust re-exports through a `pub use` barrel)
are pinned exactly in its `KNOWN_GAPS` table; deleting a row records the fix.

## Existing suites and literature

The PyCG micro-benchmark (112 cases, 16 categories) and SWARM-JS (126 cases,
18 categories) are smoke tests at most; borrow their category taxonomy, not a
headline number. Hand-labelled suites miss edges no tool finds, and their
edge definitions (constructors, builtins, decorators, dispatch, unexecuted
paths) differ from each other more than their annotation errors do.

| Tool                                                                   | Language | Precision | Recall |
| ---------------------------------------------------------------------- | -------- | --------- | ------ |
| [PyCG](https://arxiv.org/abs/2103.00587)                               | Python   | 99%       | 70%    |
| [HeaderGen](https://github.com/secure-software-engineering/HeaderGen)  | Python   | 95%       | 95%    |
| npm-callgraph ([2405.07206](https://arxiv.org/abs/2405.07206))         | JS       | 91%       | 68%    |
| Closure name-matching ([2405.07206](https://arxiv.org/abs/2405.07206)) | JS       | 81%       | 89%    |

These use other edge definitions and oracles, so they are orientation, not a
target to compare against directly.
