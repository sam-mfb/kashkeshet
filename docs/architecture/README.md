# The crate map

`kkt-map.toml` is a map of kkt's crates, made with sst
([sharsheret](https://github.com/sam-mfb/sharsheret)). sst reads one build of
the four programs, `kkt` (package `kashkeshet`), `kkt-keymode`,
`kkt-fake-product` and `kkt-webapp-preview`. It records what each crate
exposes, who uses it, and the routes values take between crates. The map
records judgments about the crates and their connections with source
evidence. Open the map in a browser and follow an arrow down
to the evidence behind it. Each piece of evidence says what it shows. When it
has a place in the source, the page also gives the file, relative to the
repository root, and a range of byte offsets in it
(`file · bytes start–end`). Some evidence has no place, such as a crate's
declared dependency, and shows without one.

The map describes the code at the commit in its `[source]` table. It is
refreshed when a release is prepared (`docs/releases.md`), not on every pull
request, so between releases it can lag behind `next`.

## Viewing it

Build sst once from a checkout of sharsheret. Its `rust-toolchain.toml` pins
the compiler and installs the `rustc-dev` component sst needs:

```
git clone https://github.com/sam-mfb/sharsheret
cd sharsheret
cargo build -p mapper          # the program is target/debug/sst
```

Then, from kkt's checkout, with sst on your `PATH`:

```
sst show docs/architecture/kkt-map.toml --serve 127.0.0.1:8080   # then visit http://127.0.0.1:8080/
mkdir -p target/tmp
sst show docs/architecture/kkt-map.toml --page target/tmp/kkt-map.html
```

`--page` does not create the folder it writes into, hence the `mkdir`. It
writes the map as one HTML file that loads nothing from the network.
The page is not checked in: it is about 11 MB, and `sst show` rebuilds it from
the map.

## Regenerating it

Run this from the root of a clean checkout of `next`, with sst on your
`PATH` and Claude Code installed. The layers come from `concerns.json`, top
to bottom. The workbook (sst's questions and Claude Code's answers) goes in a
fresh, empty folder outside the repository:

```
layers=$(python3 -c 'import json; print(",".join(l["id"] for l in json.load(open("docs/architecture/concerns.json"))["layers"]))')
workbook=$(mktemp -d)/workbook
sst map . --language rust \
    --target kashkeshet --target kkt-keymode --target kkt-fake-product --target kkt-webapp-preview \
    --configuration "default features" --layers "$layers" \
    --evaluator manual --workbook "$workbook" --agent claude \
    --out docs/architecture/kkt-map.toml
```

It takes about 11 minutes. sst builds the four programs together in one
`cargo check`, so the map covers every crate they use. `kkt-scratch`, which
only tests use, is listed in the map's gaps instead. Routes that start in
`std`, `serde`, `tokio` and the other crates that shape the language are left
out by sst's default; the gaps say how many.

Record the sharsheret commit you built sst from in the table below. The map
records kkt's commit, but not sst's.

| kkt-map.toml made at | sharsheret commit |
|---|---|
| e8014cd1 (2.0.0-rc.1) | d40c610 |
| 0ed5653d (`next`, after 1.1.0) | d40c610 |
| 8bc805dc (`next`) | ce20f5d |

The 2.0.0 candidate map uses `concerns.json` for crate judgments and
carries earlier route judgments forward where the source evidence still
matches. The refresh reviews new direct uses, implementations, and value
flows. Every route has a relationship judgment or a recorded reason for
setting it aside. Declaration locations for generated files outside the
checkout are omitted.

The `2.0.0-rc.1` map was made at `e8014cd1`. The code that opens and
upgrades the database, the product endpoints and `kkt-fake-product` have
changed since, so its entries for them may be out of date.

## Layers and kinds

`concerns.json`, written by hand, stays the source of each crate's layer and
kind. It holds the layers (where in the system a crate sits, top to bottom),
the kinds (what sort of crate it is), and each crate's layer, kind and
concern, from CLAUDE.md and the crates' own docs.

sst takes the layers from it through `--layers`, and the evaluator places
each crate in one of them. sst knows four kinds: contract, logic, effect and
composition. It has no test support kind, so `kkt-api-sim` appears on the map
as logic, while concerns.json says test support. Where the map and
concerns.json disagree, concerns.json is the record; check the difference
when the map is refreshed.

The CI rule checks read concerns.json, not the map:

- `.github/scripts/check-crates.sh` takes from it the effect and
  composition crates and the platform layer.
- `.github/scripts/check-platform-words.py` takes the platform layer, and
  checks the descriptions and layer texts.
- `check-programs.py` takes the kinds (below).

## Kinds

Each crate is one kind, written by hand in concerns.json:

- **contract**: traits and plain values, with pure behaviour on its own value types (Time arithmetic, query checks, search matching), and no effect or wiring;
- **logic**: behaviour, with every effect injected (protocol translation counts, so kkt-mcp and kkt-web are logic);
- **effect**: touches the operating system, disk, network, real time or real randomness directly; a named tool wrapper also owns its tool knowledge, tested through a private runner;
- **composition**: wires others and decides nothing (kkt-server and the programs);
- **test support**: for tests only;
- **mixed**: a contract or logic together with a real effect. Named tool wrappers are the explicit exception and are marked effect. A mixed crate breaks a rule (the rule checks).

`kinds.py` checks what it can: a contract that does more than compute on its
own values (behaviour through an injected dependency, or wiring); a contract or
logic crate that touches the machine (machine work in its own code, or an I/O
library); an effect crate that touches it nowhere the graph can see; and a
composition crate, programs included, that does machine work in its own code.
It reports a mismatch and does not change the kind.

The rule checks (`kinds.rule_breaks`) find where the code breaks the rules
that rest on the kinds: only programs depend on an effect crate, in code or
in tests; only programs depend on a composition crate in code; a crate
implements another crate's trait only if that crate is a contract, unless it
is a program, a composition or test support; and no crate is mixed.

Test code is everything under a condition that can hold only for tests or
the crate's own `testing` feature, which only tests turn on:
`test`, `feature = "testing"`, an `all(...)` with such a part (`all(test,
unix)`), or an `any(...)` whose every part is such. It is a module, a
function, a `use` or a field. What a crate names only there counts as a test
dependency, never as its code's. Likewise a dependency only the crate's own
`testing` feature turns on (optional, and enabled by no other feature, read
from Cargo's metadata) is a test dependency, as kkt-db's kkt-search, which
only its stand-ins use. The kind and rule checks treat it as they treat a
dev-dependency.

Machine work is what `generate.py` finds in a crate's own code, outside its
tests and outside the modules only tests or the `testing` feature bring (a
stand-in's work is test support's): a third-party crate that reaches the
machine (libc, tracing-subscriber, rusqlite, reqwest, rand); a path under
`std` for files, the environment, processes, sockets, the terminal or the
clock (`std::fs`, `std::env::var`, `std::process::Command`, `std::io::stdin`,
`std::path::absolute` and the like); the same under `tokio` (`tokio::fs`,
`tokio::net`, `tokio::process`, `tokio::signal`, its terminal streams, and
`tokio::time::sleep` and the like); a print macro; or a `Path` method that asks the file system about a
path (`exists`, `is_file`, `canonicalize` and the like, called with no
arguments, so an effect crate's `host.exists(path)` is not counted).
Reading the command line (`std::env::args`) is not machine work: parsing its
arguments is the program's. Value types such as `SocketAddr` and `ExitCode`
are not either. The scan reads names, so it misses calls such as
`path.exists()` on a `Path`. The graph records the work by file.

## What still uses generate.py

`generate.py` no longer writes a page. It builds the crate graph that
`check-programs.py` checks: the crates and their dependencies from
`cargo metadata`; public items, trait impls, contracts and slots from
rustdoc's JSON; each dependency's roles; and each crate's machine work, read
from its sources. It runs the kind and rule checks over that graph with
`kinds.py`. It stops if concerns.json lacks a package, names one that is
gone, or gives a layer or kind it does not know. It also stops if
`assembly.json` no longer fits the code. Its docstring says where each part
comes from.

CI's `programs-do-no-machine-work` job runs the scripts' tests and then
`check-programs.py`. That runs `generate.py --out` into `target/tmp` and
fails on machine work in a composition crate's own code that the
"Temporary breaks" table of `refactor-plan.md` does not list, on a kind that
does not fit, and on a broken rule.

```
python3 docs/architecture/check-programs.py
```

It needs the pinned toolchain, and builds rustdoc's JSON
(`RUSTC_BOOTSTRAP=1`, since that output is not yet stable) into
`target/architecture-map`.

| File | What it is |
|---|---|
| `kkt-map.toml` | The sst map of the four programs; regenerate it as above |
| `concerns.json` | Written by hand: the layers, the kinds, and each crate's layer, kind and concern |
| `assembly.json` | Written by hand: how each program assembles the server, and what each program and injector injects into which slots. Its `about` says what each entry means; generate.py checks every item, supplier and slot it names against the code |
| `generate.py` | Builds the crate graph for `check-programs.py`, and checks concerns.json and assembly.json against the code |
| `kinds.py` | The kinds, the checks a crate's kind must pass, and the rule checks; `generate.py` and `check-programs.py` use it |
| `check-programs.py` | CI's check that the programs do no machine work beyond the plan's temporary breaks, that every kind fits and that no rule is broken |
| `test_check_programs.py`, `test_kinds.py` | Tests of the scripts, including generate.py's machine-work scan and its assembly.json check; CI runs them |
| `refactor-plan.md`, `decisions.md`, `refactor-merge.md`, `contract-audit.md` | The refactor's history: its plan, the decisions behind it, the merge's description and the contract audit. They name the earlier hand-made page, which this map replaces. `check-programs.py` reads the plan's "Temporary breaks" table |
