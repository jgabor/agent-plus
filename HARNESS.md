# Harness design

> **Status: built.** Every stage in [Build stages](#build-stages) is in place.
> Numeric settings are initial values.

## Purpose

The harness develops Agent+ to v0.1.0 with several unattended agents working
concurrently, over runs of hours to days. It selects work, proves changes,
measures them, and merges them.

Scope:

- scoring progress toward v0.1.0
- the gate every change passes
- the queue, roles, and merge process
- isolation between concurrent workers
- recovery from failures

Out of scope:

- product behavior, defined in [SPEC.md](SPEC.md)
- the conduct of an individual agent, defined in [AGENTS.md](AGENTS.md)
- publishing releases, which the owner does

## Requirements

| ID | Requirement |
|---|---|
| R1 | Workers run concurrently, and share no mutable state outside the declared slots |
| R2 | A worker can stop at any point, and any other agent can continue from GitHub and git alone |
| R3 | Scoring, gating, issue selection, and merge order are decided by programs |
| R4 | Every change is compared with its base on the same scores |
| R5 | Two changes that pass separately can't merge through `xtask merge` without being tested together |
| R6 | The harness needs the owner only for the actions listed in [Owner actions](#owner-actions) |
| R7 | Only tier T3 spends on model calls for checks |

## Release criteria

v0.1.0 is complete when all of these hold on a release binary installed on a
clean machine:

- Every promise within v0.1.0 has a passing check.
- No sentence within v0.1.0 is marked *Proposed*.
- Every journey step passes on Linux x86_64 and macOS on Apple Silicon.
- Every budget is met.
- Every floor holds, and none is pending.

## Terms

| Term | Meaning |
|---|---|
| Unit | A sentence, list item, or table row extracted from SPEC.md |
| Promise | A unit that isn't marked or waived |
| Check | An automated test that proves one or more promises |
| Hill | A score that one change can raise |
| Floor | A condition that must always hold |
| Journey | The ordered steps of real use of `ap` |
| Milestone | A named group of journey steps that one parent issue delivers |
| Roadmap | The milestones in order, and what comes after v0.1.0 |
| Budget | A performance or size target |
| Ledger | The per-merge record of scores and budgets |
| Gate | The program that decides whether a change may merge |
| Lane | An independently buildable area of the codebase |
| Slot | An exclusive or counted right to use a shared resource |
| Activity lock | A host-wide lock that builds and VM runs share, and a bench holds alone |
| Lease | A time-limited claim on an issue |

## Architecture

```
drafter: milestone -> draft parent issue
owner -> labeled parent issue
planner: score gaps -> sub-issues
dispatcher: claimable issues -> one worker per free slot
worker: worktree -> check -> change -> gate -> review -> PR
merge slot: rebase -> gate -> ledger record -> squash merge -> main
nightly job: main -> slow tiers -> report, or a revert PR
```

| Component | Kind | Model | Responsibility |
|---|---|---|---|
| `xtask` | Program | None | Scoring, gating, measuring, selection, and merging |
| Dispatcher | T3 Code scheduled task | `gemini-4-neon` | Starts workers for claimable issues |
| Planner | T3 Code scheduled task | `gemini-4-neon` | Files issues from score gaps |
| Triage | T3 Code scheduled task | `gemini-4-neon` | Says what each unlabeled issue needs, and closes the fixed and the covered |
| Drafter | Delegated agent, from the planner | `claude-opus-5-6` (fallback `gemini-4-neon`) | Drafts the parent of a milestone that has none |
| Worker | T3 Code thread, one per issue | `gemini-4-neon` (fallback `claude-opus-5-6`) | Takes one issue from claim to merge |
| Reviewer | Delegated agent, one per round | Another provider | Reviews a diff, and changes nothing |
| Nightly job | T3 Code scheduled task | `gemini-4-neon` | Runs `cargo xtask nightly` on `main`, and files an issue on failure |
| Mac check | T3 Code scheduled task, on the Mac | `gemini-4-neon` | Runs the tests on macOS at `main`, and files an issue on failure |

| State | Stored in |
|---|---|
| Work queue, claims, and progress | GitHub issues, labels, and status comments |
| Work in flight | Pushed branches |
| Scores and budgets over time | `harness/ledger/` |
| Waived sentences | A comment beside each in `SPEC.md` |
| Journey and milestone definitions | `harness/journey.toml` |
| Budget targets and bands | `harness/budgets.toml` |
| Audited build scripts | `harness/build-scripts.txt` |

No component keeps state anywhere else.

## Hills

Hills are compared as counts: proven promises, passing steps, and budgets met.
A new sentence raises a denominator, which doesn't lower a hill.

A PR raises at least one count and lowers none. A PR for tooling or seams that
can't raise one carries a `Hill: none, <reason>` line in its body, which
`cargo xtask merge` requires and the reviewer confirms. A `Hill:` line that
gives no reason fails the merge, whatever the counts do.

### Spec coverage

**Score:** proven promises divided by all promises.

`xtask` extracts units from SPEC.md by this rule:

- Code fences are ignored. A unit belongs to the nearest heading above it, and
  headings are unique.
- A paragraph or list item is unwrapped, then split after `.`, `?`, or `!`
  followed by a space, outside code spans. `e.g.` and `i.e.` don't end a
  sentence.
- A non-header table row is one unit.
- A fragment ending in a colon isn't a unit.
- A unit's text is its source with whitespace collapsed and any list marker
  removed.
- Identical units in one section count once.
- A `*Proposed*`, `*Proposed:*`, or `**Planned.**` marker covers its whole
  paragraph, list item, or table row. Marked units aren't promises.
- A [waiver](#waivers-and-audited-build-scripts) is an HTML comment that
  waives one sentence, which then isn't a promise. On a line of its own, it
  waives the first sentence of the paragraph or list item on the next line.
  It ends any paragraph above it, as CommonMark does, so it comes after the
  end of a sentence. Inside a line, it waives the sentence that starts at the
  next word. Waivers are taken out before the split, so a waiver changes no
  unit's text. Only a sentence that would be a promise can be waived, so a
  table row, a marked unit, and a fragment ending in a colon can't.

A check names its promise in a comment directly above the test, quoting the
sentence exactly:

```rust
// spec(SHARE): A missing `<src>` is an error, at build time and at run time.
#[test]
fn missing_src_fails() { /* ... */ }
```

- `spec(<heading>)` names the SPEC.md section that holds the sentence.
- A quote is the unit's text on one line, however long.
- A quote that no longer matches SPEC.md fails the gate.
- A promise is proven when a check quoting it passes. A check in a package
  whose tests the gate leaves out counts as passing when a run would run it,
  as [Check tiers](#check-tiers) says. A test in a package that depends on a
  `fake-*` crate earns no score. The fake harness running inside
  a T1 guest is allowed, because it isn't linked into the test.
- A check that only macOS compiles counts as passing, because the count is
  taken on Linux, which can't run it. A `cfg` on the test, its module, or its
  file has to rule out every other system, and has to hold in `cargo test` on
  Apple Silicon. A check that is ignored there, that depends on a feature or
  another option `xtask` doesn't know, or that no test target reaches proves
  nothing, and neither does one that Linux compiles too and that fails there.
  The gate's `lint-macos` compiles these checks, and the [Mac
  check](#mac-check) runs them each night. A failure there files an issue, and
  will fail the journey's hosts step. No program sees a check that skips
  itself there, so such a check quotes no sentence. A count taken on a Mac
  needs these checks to pass there. When some promises have no other proof,
  `cargo xtask score` says how many, as `only a Mac proves 2 of them`, or as
  `only_mac` in its JSON.
- Check function names are unique within a package, which is how a test result
  maps back to its check.
- A sentence that claims no behavior has a waiver beside it, whose kind says
  why. The gate fails a waiver that isn't directly before a sentence or that
  cuts one in two, a second waiver beside one sentence, a kind that isn't on
  the list, and a waiver at the start of a line with text after it, which
  GitHub shows as raw HTML. It also fails a check that quotes a waived
  sentence.
- A PR shows each new check failing before the change that makes it pass. This
  is evidence for the reviewer, not something a program can check.
- The nightly job runs mutation testing on crates changed that day. A check
  that survives a mutation of the code it covers opens an issue.

### Journey

**Score:** passing steps divided by all steps.

A step is a script that drives an installed release binary in a clean
environment. On Linux, `ap` and the fakes are statically linked for
`x86_64-unknown-linux-musl`, so the same `ap` runs as the guest's `/init`. On
macOS on Apple Silicon, `cargo xtask journey` builds and packs the guest's `ap`
for `aarch64-unknown-linux-musl` with `--release --locked` and `CC=false` /
`CXX=false`, builds the host `ap` for release with `AP_GUEST` pointing to that
packed file and `CC=false` / `CXX=false`, and signs the host `ap` ad hoc with
`crates/ap/ap.entitlements` when that file exists. It builds `fake-harness`
statically for `aarch64-unknown-linux-musl`, and builds `fake-upstream` and
`fake-client` for the host. A step counts only if every step in its `needs`
also passes.

A step marked `spend` makes a real model call. The merge sequence leaves it,
and any step that needs it, out of the run and the score. The nightly job runs
each one once, as a [paid check](#check-tiers), and the roadmap counts it like
any other step. The nightly report counts those it couldn't run. A step that
names a `floor` fails while that floor's check doesn't exist.

A proof walks the journey only when something that it reads differs between
the commit that holds the base's record and the rebased head, or when there
is no such record. It reads its definition, its steps and the files that they
name, `journey.rs`, which runs them, the floors' checks, and what `ap` and the
fakes are built from. `READS` in `journey.rs` lists these. Otherwise no step
runs, the proof says why on stderr, and its record keeps that record's
counts, and says `walked = false`. A change that merged after that record,
with no record of its own, is in the difference.

`cargo xtask journey` prints each step as `pass`, `fail`, or `skip`, then the
count out of all steps. It exits 0 whenever it could run, because what fails a
merge is a count lower than the base's. Each step gets a new `HOME` and working
directory, and only `HOME`, `PATH`, and `XDG_CACHE_HOME` in its environment.
All the steps share the cache directory that `XDG_CACHE_HOME` names. A step
that spends also gets its provider's key, as [Paid checks](#check-tiers) says.
Step 29 runs `cargo test` on the host, so it also gets the path of the cargo
that runs `xtask`, as `CARGO`.

Step 30 judges the newest [record of a Mac's run](#nightly-job), which the
nightly job gives it as a file, in `MAC_RECORD`. It passes when the record is
less than 36 hours old, its tests passed, and every step before Release's
passed in it. Otherwise it names each thing that is missing. Step 29 is
Release's own, so the Mac needn't pass it. Step 30 needs steps that spend, so
only the nightly job runs it.

A step runs in a process group of its own, which is stopped when the step
ends, and when `xtask` dies. A step that runs for 20 minutes is stopped, and
fails. The journey names each process the step was still running, sends
`SIGTERM` to each other process group the step started, as GNU `timeout`
starts one, and goes on to the next step.

`cargo xtask journey <step>` builds the same binaries, then runs that step and
each step it needs, directly or through another, in id order, and no other
step. It prints a line for each of them, as `journey` does, but no count. It
exits 1 unless the named step passes, so a step that it skips, because the
step spends or a step it needs doesn't pass, exits 1. It exits 2 for a step
that isn't in the journey, before anything builds.

Step 5 proves that `ap build` fetches the pinned `OS minimal` layer, so its
store starts empty. Every other step's store starts with the tree's copies of
the `OS minimal` layer and the kernel in `target/guest`, as the bench's stores
do, so that a proof downloads each once at most. When the walk includes a step
that uses upper OS layers (`standard`, `desktop`, and `compositor`, such as
step 16), the runner also verifies and hard-links the tree's copies of those
layers into each store but step 5's. A walk with no such step skips hashing
them. A copy whose files are incomplete or whose digest isn't its pin's is left
out. The gate keeps each pinned OS layer in the shared git directory, as it
keeps the kernel, and gives it to a fresh tree before the tests run.

After `target/journey` is prepared and before the walk counts new cache
downloads, the runner also seeds `target/journey/cache/ap` with verified
copies, from `xtask/harnesses/<digest>` in the shared git directory, of the
harness files that `crates/t2/harnesses.lock` pins. Missing or corrupt entries
are left out, no `Agentfile.lock` is prewritten, and steps 8, 19, and 22
resolve versions and check their lockfile pins. When GitHub's API refuses to
resolve one, as it does past its limit for an address, the step says so on
stderr, and builds from the pin's line instead. The gate keeps each pinned
harness file in the shared git directory when T2 runs. The nightly job's
`harnesses` channel check keeps its own fresh cache under `target/harnesses`,
and fails when the API refuses it.

The steps, with their `needs` and milestones, are listed only in
`harness/journey.toml`, in the format under
[Journey definition](#journey-definition). The `Roadmap details` issue shows
each step as the last journey ran it.

### Budgets

**Score:** budgets met, out of the budgets with a target.

| Budget | Target | Band |
|---|---|---|
| Boot to guest init | under 150 ms | 10% or 5 ms, whichever is larger |
| `ap run` to a ready harness, with layers cached | under 1 s | 10% or 5 ms, whichever is larger |
| Idle overhead of `ap`, the VMM, and the guest kernel | under 64 MiB | 5% or 2 MiB, whichever is larger |
| `ap build` with nothing changed | under 100 ms | 10% or 5 ms, whichever is larger |
| Desktop cost until first use | under 2 MiB | 2 MiB |
| Stripped release binary | to be set | 5% |
| `ap --version` | none | 20% or 2 ms, whichever is larger |
| The pinned `OS minimal` layer | none | none |
| The pinned guest kernel | none | none |
| Promises in SPEC.md | none | none |
| Promises in SPEC.md outside its `Harnesses` section | under 2,000 | none |
| Promises in SPEC.md that no passing check quotes | none | 20 promises |
| Promises in SPEC.md outside its `Harnesses` section that no passing check quotes | none | none |

`harness/budgets.toml` holds the targets and bands. A budget with no target
and no band is recorded and can't fail.

The sizes of the pinned layer and kernel are the same on every machine, so the
bench doesn't measure them. Nothing compares them, so they can't have a target
or a band. Every record reads them from the copies that T1 fetches into
`target/guest`. A missing copy, or one whose digest isn't the one its pin
names, is a problem. A refreshed record reads them too, from the rebased tree.
A record whose proof ran no test keeps its base record's, because its pins
are that record's.

Four budgets count the spec score of a record's commit, so the bench doesn't
measure them either. `spec_promises` counts its promises, `spec_general` the
promises that aren't under the `Harnesses` heading or a heading nested in it,
`spec_unproven` the promises that no passing check proves, and
`spec_general_unproven` those of them that `spec_general` counts. Every record
whose proof ran the tests reads each of them that its commit's budget file
lists, and a record whose proof ran no test keeps its base record's. Each can
have a target, a band, both, or neither. A band compares the record's value
with the value in its base record. A value more than the band above it fails
`merge` and `prepare`, unless the PR body has a `Budget reason:` line. The
failure names the budget, both values, and the band, and the reason goes into
the record's `reason`. A base record without the value compares nothing.
`spec_promises` and `spec_general_unproven` have no target and no band yet.
`spec_unproven` has a band of 20 promises and no target, so it is never missed.

`spec_general` has a target and no band, so no PR owes a reason for it. The
target limits the size of SPEC.md. A PR that adds more of these promises than it
removes, and takes them to the target or past it, fails `merge`, `prepare`, and
`hand-over` at `spec-room`, before the gate runs. It doesn't wait for the owner.
`cargo xtask gate` fails it too, against the commit its branch started from. The
PR removes, merges, or moves other promises first:

- It removes one that repeats another, follows from a more general one, or says
  what no user can observe.
- It merges those for single cases into one rule with the same meaning. Joining
  sentences with commas isn't a merge.
- It moves what only one harness does to its part of `Harnesses`.

A PR that lowers the count, or leaves it as it is, passes this check, even when
the count is past the target. While the target is missed, the
[planner](#planning) files one issue that makes room, unless one is open. Only
the owner changes the target, and never because the count reached it.

The bench runs 15 interleaved pairs of base and candidate runs. The candidate's
value is its median, and the base's is that less the median difference within a
pair. The two runs of a pair are moments apart, so a machine that speeds up or
slows down partway through the bench changes one pair's difference, and not the
comparison. A budget with a band runs 15 more pairs at a time, up to 45, until
the range that holds the median difference 99 times in 100 lies within the band,
lies past it, or is no wider than it. Work outside the activity lock can load
the machine so unevenly that 45 pairs don't get there. Then the bench stops with
a problem that says the machine was too busy to measure the budget, and doesn't
fail. A change that worsens a budget by more than its band fails, unless its
ledger record has a reason, taken from a `Budget reason: <text>` line in the PR
body. The reviewer confirms the reason. The nightly report lists every reason
given that day.

Boot time runs from spawning `ap boot` until its ready line appears, by the
host's clock. Each build gets one warm-up run first, and all runs share one
`HOME`, so no download is timed. A base with no `ap boot` is reported as no
comparison, and the candidate's value is still recorded. A base whose `ap boot`
rejects `--timeout` is a problem.

A build with nothing changed is timed on a fixed directory, the Agentfile of
step 5, with its grants approved through `--approve`. Each build of `ap` has
its own `HOME`, and builds the directory once first, so every timed run is a
rebuild. A base with no `ap build`, or one from before `--approve`, is
reported as no comparison.

`ap run` is timed headless, with `-p`, from spawning it until the first byte
of its output, on a fixed agent whose harness is the fake one. Each build of
`ap` builds an agent of its own with its grants approved through `--approve`,
and runs it once first. All runs share one `HOME`, so no build or download is
timed. Every run has a timeout, and ends before the next starts. A base with no
`ap run` is reported as no comparison.

Idle overhead is measured the same way, on an agent whose harness waits after
it reports. Once the run has reported, the bench sums the proportional set
size, from `/proc/<pid>/smaps_rollup`, of `ap run` and every process under it,
which includes the run process that holds the VM. It then ends the run, and
waits until those processes have stopped.

Desktop cost until first use is the idle overhead of that agent with `OS
desktop`, less its idle overhead with `OS minimal`, in each run of a pair.
Nothing opens the display, so it is what a desktop costs before its first use.
It reads about 1 MiB, and its target leaves room for noise. Both agents start
in `/tmp` with `WORKDIR`, because the fake harness lists every file under its
working directory, and the desktop tier's `/home/agent` holds the standard
tier's toolchains. The bench's stores start with the tree's copy of each pinned
OS layer that T1 fetched, so the desktop agent downloads none of them again.

## Floors

A failing floor blocks a merge regardless of scores.

| Floor | Verified by |
|---|---|
| No C in the dependency tree, and no build scripts in our crates | `cargo metadata` and `cargo tree` |
| A hidden secret can't be read from the guest | `floor_hidden_secret` |
| A closed network stays closed | `floor_closed_network` |
| A share can't reach outside its root | `floor_share_root` |
| The guest can't run anything on the host | `floor_guest_host` |
| The process that runs a guest can't start a process or a program, reach the network, or open a host file | `floor_vmm_confined` |
| No check is removed while the sentence it quoted is still a promise | Comparison with the base |
| `main` builds and passes the gate | Nightly job |

**C floor.** On Linux x86_64 and Linux arm64, each with glibc and with musl,
and on macOS arm64, with all features on and counting dev and build
dependencies, the packages Cargo builds include none with a `links` key, none
named `cc`, `cmake`, `bindgen`, or `pkg-config`, no C, C++, or assembly source
files, and no prebuilt library. A package reachable only through a weak
feature, like `dep?/x`, isn't built, so it doesn't count. Assembly inside Rust
source, as in graviola, is allowed. A build script is allowed only in a
dependency listed in `harness/build-scripts.txt`, and never in our own crates.
T0 also builds with `CC` and `CXX` pointing at a program that fails.

**The compositor's exception.** The workspace member named `compositor`
ships outside `ap`, and its tree is the only one that may link C:
`xkbcommon` links libxkbcommon. Its tree may also build `cc` and
`pkg-config`. `smithay`, `wayland-backend`, and `cc` may hold `.c` files,
and `cc` may also hold `.cpp` files, but any other C, C++, assembly, or
prebuilt file in them is still a finding. The features the compositor uses
must compile and probe nothing, as the audit of those packages' build
scripts and the build with a failing `CC` show. These five packages are
allowed only where every path to them comes through the compositor, so a
crate that depends on it shares the exception. `ap`'s tree holds neither
`smithay` nor `xkbcommon`.

**The oracle exception.** `nanocodec-dsp` may hold `.s` and `.S` files
only when every path to it from a workspace member starts with a dev
dependency or a normal dependency of `fuzz`, so it never enters `ap`'s non-dev
tree or any other normal or build dependency tree. `crates/fuzz` builds its
oracle crates as normal dependencies, outside `ap`. `nanocodec-dsp` includes
those files through `core::arch::global_asm!` and `include_str!`, so rustc's
integrated assembler compiles them with no C toolchain. Any other C, C++,
assembly, or prebuilt file in `nanocodec-dsp`, and any other normal or build
dependency that reaches it, is still a finding.

**Removed-check floor.** The base is the commit where the branch left
`origin/main`. For each promise, the gate counts the checks that quote it in the
base and in the working tree. A lower count fails, so a check can be renamed or
moved, but not dropped. In a repository with no `origin/main`, the gate prints
`skip base` and compares nothing.

**Pending floors.** A floor whose check doesn't exist yet is pending. A pending
floor passes the gate and fails a release. Escape checks are tests in T1. A
journey step names the floor it needs with its `floor` field in
`harness/journey.toml`, and it can't pass until that floor's check exists.

## Check tiers

| Tier | Runs | Trigger | Model spend |
|---|---|---|---|
| T0 | Format, lint for Linux, macOS, and a Mac's guest, unit tests, spec quotes, floors, the documents' rules, and shell scripts | Every gate, with the tests of the packages that a change reaches | No |
| T1 | The real `ap` and a real microVM, with the fake harness | Changes that reach `t1`, and nightly | No |
| T2 | Real Claude Code and Codex in the guest, at their pins, with no credentials | Adapter changes, and nightly | No |
| T3 | A real model turn, on the cheapest model | Nightly, and before a release | Yes |
| Bench | Budgets, against the base build | Changes that can affect a budget, and nightly | No |

**Paid checks (T3).** They run on a Claude Console workspace, an OpenAI
project, and a Google Cloud project, each used only for them, and each with
a monthly spend limit the owner sets. Google's is the project's spend cap in
Google AI Studio. The providers enforce the limits, so no program here can
pass them. Each key is scoped to its workspace or project, and the Anthropic
and OpenAI keys have an expiry. The nightly job gives a step marked `spend`
its provider's key and no other, the way a user's `AUTH key` run gets it. It
reads the Anthropic key from
`~/.config/agent-plus/paid-checks/anthropic-api-key`, and gives it as
`ANTHROPIC_API_KEY`, to OpenCode's step 23 too. It reads the OpenAI key from
`~/.config/agent-plus/paid-checks/openai-api-key`, and gives it only to step
13, as `CODEX_API_KEY`. It reads the Gemini API key from
`~/.config/agent-plus/paid-checks/google-api-key`, and gives it only to step
21, as `GEMINI_API_KEY`. Nothing prints a key. Without its file, a step
doesn't run. Claude Code runs on Haiku 5.5, `claude-haiku-5-5`, Codex on
GPT-6 Luna, `gpt-6-luna`, and Antigravity on Gemini 3.8 Flash (Low),
`gemini-3.8-flash-low`, the cheapest model that each harness lists. OpenCode
runs on Claude Code's model, as `anthropic/claude-haiku-5-5`.

T1 and T2 checks live in the packages `t1` and `t2`, so T0 leaves them out.
T0 lints the whole workspace three times: for Linux, for `aarch64-apple-darwin`,
and for `aarch64-unknown-linux-musl`, which the init of a Mac's guest is built
for. The last leaves out `t1` and `t2`, whose checks run on a host and don't
build for musl. Linux can't link or run a macOS build, but it can compile and
lint one, so the code that only macOS builds stays checked. A change can affect
a budget that the bench measures when its diff touches `.cargo/`,
`guest/kernel/`, `guest/os/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`,
`harness/budgets.toml`, `xtask/src/accepts.rs`, `xtask/src/bench.rs`, or what
`ap` and `fake-harness` are built from under `crates/`. Under `crates/`, neither
is built from a package's `tests/` directory, or from a package that
`NOT_BENCHED` in `xtask/src/accepts.rs` names. Every other path there counts. A
test fails when a package is on neither side of that rule, or when a Rust file
that counts there includes a file that doesn't.

**Tests on macOS.** `cargo xtask run cargo test --workspace` passes on a Mac
that has the video tools below, and fails there only for a fault on macOS. A
test, or the part of one, that needs Linux is compiled for Linux only, with
`#[cfg(target_os = "linux")]`. It builds for x86_64 musl, needs a systemd scope
or a limit on the memory or time of a process tree, reads `/proc`, makes a
Linux system call or passes Linux's number for an option or a signal, makes a
file name that APFS refuses or folds, or reaches code that doesn't run on macOS
yet, such as a run's connections to other hosts, the share server, `ap run` with
`--gui` or `--record`, and `ap build --exe`. Most T1 checks of what a guest does
past its boot aren't ported yet, so they are compiled for Linux only too. A
Mac's process can have only one VM, so the tests of one program that start one
take turns there. The Mac runs every other test, and the gate on Linux runs them
all for `main` as it is. Of
`xtask`'s tests, the Mac runs all of those in `base`, `floors`, `mirror`,
`quotes`, `score`, and `work`. It also runs those in `journey`, except the one
that checks that Linux's `ap` is a static ELF file. It leaves out most that
build `ap` for musl, which the bench, the nightly job, the gate, `merge`,
`gaps`, `record`, and `roadmap` can each do. The gate can't run a test on macOS,
so the [Mac check](#mac-check) runs them there each night. The gate's
`macos-tests` check scans test files and `#[cfg(test)]` modules in every
workspace package except `t1`, `t2`, `compositor`, and `guest` for unguarded
references to `/proc/`, `systemd-run`, musl target triples, and full-proof
`xtask/tests/merge/` helpers (outside stand-in proofs). It prints each
finding on stderr, then `pass macos-tests` or `fail macos-tests`.

**A Mac's `ap`.** A Mac's guest is Linux, so its init is an `ap` built for
`aarch64-unknown-linux-musl`, which the Mac's `ap` has inside, as a gzip file.
On a Mac, when the command of `cargo xtask run` is one of Cargo's that builds
`ap`, `xtask` builds the guest's first, with `--release` if the command has it,
and names its file in `AP_GUEST`, which the Mac's build reads. `cargo xtask
journey` does the same for its [release build](#journey), and so does each
command that builds `ap` as it does, such as `cargo xtask bench`. For any other
build, such as T0's lint for macOS, `.cargo/config.toml` names an empty file. An
`ap` with that inside says at its first boot which build it needs. macOS lets a
program start a VM only when its signature has the Hypervisor entitlement. So on
a Mac, Cargo starts each program through `harness/sign-macos.sh`, which signs it
ad hoc with `crates/ap/ap.entitlements`, and with it the `ap` that a package's
tests start. `gzip` and `codesign` come with macOS, so the Mac needs nothing but
the toolchain.

**Documents.** The gate's `docs` check holds SPEC.md, README.md, HARNESS.md,
AGENTS.md, and the Markdown files in `harness/tasks/` to the rules that
AGENTS.md sets for them, and skips one that the tree lacks. It fails a line
over 80 columns outside fenced code, indented code, and table rows. A line
that is one link or URL passes, because it can't be broken: past its
indentation and any list marker, it has no space but in a link's text. It
fails an em dash anywhere. Outside code, it fails an inline link to a path
that isn't in the repository: one that doesn't exist, is outside the root,
or is ignored by git, as `notes/` is. A path is relative to the document, or
to the root after a `/`. It also fails a link to an `#anchor` that no
heading in its Markdown file makes, with anchors made as GitHub makes them.
A link with a scheme, such as `https:`, leaves the repository, so it isn't
checked. It prints each finding on stderr, then `pass docs` or `fail docs`.

**Shell scripts.** The gate's `shell` check runs `shellcheck --norc` with
`SHELLCHECK_OPTS` cleared on every tracked `.sh` file (`git ls-files '*.sh'`)
in the repository, and fails on any finding. The gate requires `shellcheck` on
`PATH` and stops before any check when it is missing or can't run. A workspace
with no `.git` or no tracked `.sh` files passes the `shell` check without
linting any file. It prints each finding on stderr, then `pass shell` or
`fail shell`. Releases of ShellCheck differ in their rules, so
`harness/sandbox/setup.sh` pins the release that the Linux machine has, by
its checksum, for a sandbox and the [runner gate](#runner-gate). When the
Linux machine gets a newer one, raise the pin.

**Video tools.** The tests of our AV1 encoder and WebM writer compare them
with `dav1d`, `ffmpeg` with `ffprobe`, and `mkvinfo` from MKVToolNix, and the
tests of a desktop's recording read it with `ffmpeg` and `ffprobe`. The gate
requires all four on `PATH`, and stops before any check when one is missing
or can't run. A test never skips one that is missing. It fails, and names the
tool, so a Mac needs all four for the tests of `crates/av1`.

**Rust test fixtures.** Standalone `.rs` fixtures under
`xtask/tests/fixtures/`, loaded by `xtask`'s tests with `include_str!`, aren't
targets that `cargo fmt` reaches. The gate's `format` check runs `rustfmt
--edition 2024 --check` on every `.rs` file there, except those under
`xtask/tests/fixtures/unformatted/`, which holds fixtures meant to stay
unformatted.

**Spec findings first.** Before the tests, the gate checks what in its
`spec` check needs no test result: a quote that matches no sentence, a
waiver out of place or of a kind not on the list, a check of a waived
sentence, a spec comment that isn't above a test, a check's name used twice
in its package, a promise that a `t2` check quotes with no check in another
tier, and the commands that SPEC.md, the milestones, and the README must
agree on. On such a finding it prints `fail spec` and stops, and starts no
test, so `merge` and `prepare` stop there too. The nightly job then fails
`t2`, which didn't run, and writes no roadmap. Otherwise the `spec` check
runs after the tests, for a promise that a `t2` check quotes and no passing
check in another tier proves. `cargo xtask spec` reports the same findings
in seconds.

**Pins first.** The tests start with the check that a published layer's pin
holds what the tree builds: that the compositor's layer for each architecture,
which `guest/os/pin.toml` pins, holds the compositor built here. The gate runs
that test by name, and prints `pass pins` or `fail pins`. On a failure it
stops, as it does on a spec finding, and starts no other test. A PR's own gate
can pass, and its pin go stale in the rebase, when another PR that changed what
the compositor is built from merged while it waited. The [merge
sequence](#merge-sequence) publishes the layer again before the proof, so a
stale pin reaches a proof only when the check named no `sources` to pin. Then
the proof fails once the lints and that one test have run, and frees the merge
slot, and doesn't hold it through every test. The rest of the tests run the
check again, so a stale pin never passes.

**Level spec count.** When the spec count is level with its base's, the gate
says that the PR body needs a `Hill: none, <reason>` line unless the journey
or a budget rises, and still passes.

**Mutated crate tests.** When the tree, with its untracked files, differs from
its base in non-test code under `src/` of a product crate that nightly mutation
testing covers (every workspace member except `fuzz`, `t1`, `t2`, `xtask`, and
`fake-*`), and adds or edits tests in `t1` or `t2` without changing tests in
that crate itself, the gate prints a warning on stderr and still passes.

**Adapter changes.** A change is an adapter change when the tree, with its
untracked files, differs from its base under `crates/ap/src/adapter/`,
`crates/ap/src/lock.rs`, `crates/t2/`, `crates/fake-upstream/`, `guest/os/`, or
`guest/kernel/`, or in a harness's own file under `crates/guest/src/`. Each test
program in `crates/t2/tests/` checks one harness, and a harness's own file is
one whose name without its extension, or a directory it is in, is the name of
one of those programs, such as `crates/ap/src/adapter/codex.rs`. The gate runs
`t2` for an adapter change, and for a tree that is `main` as it is: one with no
base, or no change from it but in `harness/ledger/`. When each adapter path that
changed is a harness's own file, it runs only those harnesses' programs, with
the rest of `t2`, and names on stderr the programs it left out, and why. It
prints `pass t2` or `fail t2` on a line of its own. Otherwise it prints
`skip t2` and leaves `t2` out. A `t2` check counts toward the spec score only
when its program runs, so a promise needs a check in another tier too. The
gate's `spec` check fails a promise that a `t2` check quotes before the tests
run when no check in another tier quotes it, and after the tests when no passing
check in another tier proves it. A check in a package that links a `fake-*`
crate earns no score, so it doesn't count. The nightly job tests `main` as it
is, so its gate runs `t2`, and that run is its T2 check.

**Packages whose tests run.** The gate runs a package's tests only when it,
or something that its tests read, differs from the base: in a merge, the
commit that holds the base's record, and otherwise the merge base with
`origin/main`. With no base, or no change from it but in `harness/ledger/`,
the tree is `main` as it is, so the nightly job and the runner gate run every
package's tests. A package's tests read:

- what every build reads: `.cargo/`, `Cargo.lock`, the workspace's
  `Cargo.toml`, and `rust-toolchain.toml`, and what decides how every test
  runs: `xtask/src/testrun.rs`, `xtask/src/limit.rs`, and
  `xtask/src/workspace.rs`.
- each package that a build of its tests compiles, as Cargo's dependencies,
  dev-dependencies, and build-dependencies say.
- each package whose binaries they run in a guest, as **Guest programs**
  below says.
- each package and path that a string in its own Rust files names, and each
  that a string names in the files that a package it reads is built from,
  which are those outside the package's `tests/`, `benches/`, and
  `examples/`. A string names a package by its name, as T1 names the fake
  harness that it builds with `cargo build`. A string with a `/` or a `.`
  names a path from the root, from its package, and from its file's
  directory, as `include_str!`, `#[path]`, and
  `concat!(env!("CARGO_MANIFEST_DIR"), ...)` do. A path names each path
  under it.

xtask's code names every package as what its checks read, so for xtask only
Cargo's dependencies count, and a change under `crates/` alone runs none of
its tests. So the xtask tests that check the packages' files, such as those
that a pin's check names its sources, and that no test reads what `UNTESTED`
lists, run for such a change only once it is on `main`, in the runner gate
and the nightly job.

For each package whose tests don't run, the gate prints `skip tests
<package>`, and says why on stderr. When such a package has a check, the gate
builds its tests, and counts each test that `cargo test -- --list` lists, and
`--list --ignored` doesn't, as passed, as it passed in the base's proof. So
the spec count is what a run of every package would earn. `t2` keeps its own
rule, above. The record of a proof that left a package's tests out names
those that ran.

**Test programs whose result is kept.** Each test program but the doc tests
and `t2`'s says in its root file what it reads of the tree while it runs,
each path from the root in backticks, as in
``//! Its tests read `SPEC.md` and `harness/journey/`.`` The sentence can go
on over the `//!` lines after it. A path that ends in `/` names each path
under it, and ``//! Its tests read the whole tree.`` names every path. A `,`
can take the place of its `.`, with the reason after it.
A program that says nothing reads nothing but what every test reads, above. A
declaration that names a path the tree doesn't have, or names one with `.`,
`..`, or an empty part, or names one through a symlink, fails the `tests`
check. A path that a program declares is one its package's tests read, as a
path its code names is, and so is each package under it. The whole tree
isn't, so the tests of a program that reads it run when what its package's
code names changes, and its digests then decide whether it runs.

The gate hashes each test program of each package whose tests run: its bytes,
with those of the package's binaries, which its integration tests can run, and
of the package's guest programs, and the files that it declares, with what
every test reads. A proof's record
lists each test program that passed, or kept its result, with both digests.
When the base's record lists a program with the same digests, the program
doesn't run, and keeps the result it had there. The gate prints `reuse tests
<package> <program>` for it, names the commit of that proof on stderr, and
counts each test that the program lists, and doesn't list as ignored, as
passed. A package whose tests don't run keeps its programs from the base's
record. With no base, or no change from it but in `harness/ledger/`, every
program runs, so the nightly job and the runner gate run every test.

A program's bytes hold each absolute path that it is built with, such as
`env!("CARGO_MANIFEST_DIR")` or `env!("CARGO_BIN_EXE_ap")`, and a proof's tree
is never at the path of a worker's. So a program keeps a proof's result only
when it reads such a path at run time, as `std::env::var` does, because cargo
sets both while a test runs. Cargo sets `CARGO_TARGET_TMPDIR` only for a build,
so T1 finds that directory from the package's own, in `crates/t1/src/target.rs`.

**What a test program reads.** The gate runs each test program that declares
paths under `confine`, as cargo's runner. `confine` is the binary of the
`landlock` package, and it uses Landlock to let the program, and each process it
starts, read entries that existed outside the tree when `confine` started and
what is beneath them, and in the tree only what the program declares, what every
test reads, the target directory, and `.git`. In a Linux worker worktree, where
`.cargo/worktree.toml` points cargo at `scripts/worktree-cargo.sh`, `confine`
also lets a confined program read `scripts/worktree-cargo.sh`. A proof's tree
has no `.cargo/worktree.toml`, so any test that reads that script directly still
declares it. The digest of what a program reads leaves `.cargo/worktree.toml`
out, and covers the script only for a program that declares it, so a gate in
such a worktree keeps a proof's results. A read of any other file in the tree,
or of a new file created directly in a directory above the tree, is refused with
a permission error. When the tree is beneath the caller's temporary directory,
the gate gives confined programs a `TMPDIR` of their own there, outside the
tree, so files created in `TMPDIR` stay readable, and removes it when the run
ends. A program that stops at a permission error fails, and so does the `tests`
check, but one that handles the error passes without the file.
Landlock checks neither `stat` nor a listing, so a program can see that a file
it doesn't declare is there. What a test runs from the target directory is one
of its package's binaries, or what it builds there from files that it declares.
A program that runs cargo on the workspace reads the whole tree, and so does one
that mounts a file system, which Landlock refuses. The doc tests, `t2`, and a
program that reads the whole tree, don't run under `confine`, and `t2` keeps no
result. A workspace without the `landlock` package, or a machine whose kernel
has no Landlock or only its first version, which refuses every move between
directories, runs each program as it is. The gate says so on stderr, and a
program that declares paths then keeps no result of its own.

**Guest programs.** When a package's tests run another program in a guest, such
as the fake harness, `[workspace.metadata.guest-programs]` in the root manifest
names that program's package for them, with the C library that it links: `musl`
for a static program, or `gnu`. The gate builds each one's binaries into
`t1-guest` in the target directory after it builds the package's tests, and
before any test starts. It gives their paths to the tests in
`XTASK_GUEST_PROGRAMS`, joined as `PATH` is, and a test fails when it asks for
a program that isn't there. A Mac builds none that links `gnu`, because only
tests on Linux run one. A test run by hand has no such variable, and builds each
program that it asks for.

**Guest kernel.** T1 fetches the kernel that `guest/kernel/pin.toml` pins
into `target/guest/vmlinux`, and checks its digest on every use. The gate keeps
a copy at `xtask/kernel/vmlinux` in the shared git directory, and gives it to a
tree that lacks it, so a fresh tree doesn't fetch it again. Only a file whose
digest matches the pin moves either way. A gate in a tree that holds the kernel
makes no request for it. A local server proves `ap`'s downloader on every gate.
The t1 tests that download from a real release are ignored, and only the
nightly job runs them.

**OS layer.** T1 fetches each OS layer that `guest/os/pin.toml` pins into a
store of its own in `target/guest` once, and its tests start their stores from
those. The gate keeps one copy of each layer in the shared git directory, which
a new pin replaces: `minimal` at `xtask/os`, and each layer above it at
`xtask/os-<name>`. It gives each one to a tree that lacks it, so a fresh tree
doesn't fetch it again. Only a layer whose digest matches its pin moves either
way. A gate in a tree that holds a layer makes no request for it. One ignored
t1 test has `ap build` download the `OS minimal` layer from its real release,
and only the nightly job runs it.

**Harness versions.** `crates/t2/harnesses.lock` pins the Claude Code and
the Codex that a proof tests, each as the line `ap build` writes for it in
`Agentfile.lock`. The T2 checks use those lines as their lockfiles, and
journey step 8 builds each harness at its pinned version and fails unless
`ap build` writes the pin's line. So a new release upstream changes no
proof. The nightly job also runs step 8's script with `channel`, which
builds `claude:stable` and `codex:latest` with the real download, and checks
what step 8 checks of the pin, apart from the line itself. That check is
`harnesses` in the report, and isn't a journey step. Nothing moves a pin by
itself. Moving one is a PR of its own, which changes `crates/t2/`, so its
gate runs T2 at the new version, and its journey runs step 8 there. The gate
keeps each file that a pin names at `xtask/harnesses/<digest>` in the shared
git directory. Before T2 runs, it gives each one to T2's download cache, and
after T2, it takes each one it lacks from the cache. Only a file whose digest
matches the pin moves either way. So a gate in a fresh tree makes no request
for a file that an earlier gate fetched.

**Fake harness.** A guest program that implements the adapter contract and
records its arguments, environment, files, and network view.

**Harness probe (T2).** The harness starts with no credentials, and the check
reads what it reports before sign-in. For Claude Code, that is the `init` event
of `claude -p <prompt> --output-format stream-json --verbose`, which lists the
working directory, MCP servers, skills, and commands. For Codex, the check
starts `codex app-server` with the `-c` overrides the adapter gives a run. It
sends JSON-RPC requests after the `initialize` request and the `initialized`
notification. The result of `thread/start` gives the working directory, model,
reasoning effort, approval policy, approval reviewer, sandbox, and the
`AGENTS.md` files that Codex loaded. `skills/list` lists the skills, and
`mcpServerStatus/list` lists the MCP servers with their tools. None of these
needs a sign-in or the network. Codex lists no commands, so the check reads
none. `codex exec --json` reports none of this before its first model call.

**Bench.** Builds the static `ap` of the base and of the candidate under a
shared hold of the activity lock, then measures in the measuring slot, which
is an exclusive hold. It interleaves runs of the two builds, and compares them.

**Activity lock.** Every build, test, and VM run started through `xtask` takes
the lock shared. A bench takes it exclusively: it waits for current holders to
finish, and new holders wait while a bench is pending. Every holder passes
through a turnstile file, which a pending bench holds. Both files live in the
shared git directory. A nested `xtask` inherits its parent's hold. The kernel
releases a hold when its process exits. `cargo` builds `xtask` itself before
it can take the lock, which is one reason `xtask` has no dependencies.

A proof whose bench will run asks for the lock as its journey starts. From
then it keeps the turnstile, as a pending bench does, so other runs let the
lock go and new ones wait, while its journey and its bench's builds go on
under holds of its own. So most of the bench's wait is over by the time its
builds are done. A journey and the builds take about 2 minutes. If the
builds haven't started 4 minutes after the ask, the proof lets the turnstile
go, so a journey that runs long holds up other runs no longer than that, and
its bench waits for the lock as one that didn't ask. While another bench
keeps the turnstile, that one has asked already, and the proof asks nothing.
A proof that runs no bench asks for nothing, and one that stops before its
bench lets the turnstile go at once.

**Giving way.** A bench waits at most 5 minutes for a command under `cargo xtask
run`, for the nightly job, or for the [refresh](#refresh)'s gate of `main`. A
proof's bench waits from when it asks. Once a bench has waited that long, the
run, the job, or the refresh holds every process it started still, lets go of
the lock until the bench ends, and then lets them go on. It says so on stderr as
it pauses and as it goes on. A process whose parent had already ended goes on,
as a daemon does. A pause lasts as long as the bench, about a minute, and longer
when a proof's journey ran long or the machine is busy. A time limit inside the
command, or on the gate of `main`, keeps counting through it. A command that
stopped instead would rarely finish, because a merge comes about every 15
minutes.

**Places.** A run of the tests also takes one of a set number of places, so
only that many run at once in a repository, across all its worktrees, and
the rest wait their turn. The gate, a merge, `prepare`, the nightly job, the
refresh's gate of `main`, `score`, `gaps`, `record`, `roadmap --details`, and
`cargo xtask run` each take one, before the activity lock, so a run that waits
for a place never holds up a bench. A nested `xtask`
inherits its parent's place, and the kernel frees a place when its holder
exits. The places live beside the activity lock.

A run of the tests also holds its target directory alone, so a second run in
the same checkout waits for the first. Most tests keep their fixtures at a
fixed path in `CARGO_TARGET_TMPDIR`, and delete it as they start. The run
locks `tests.lock` in the target directory, which is `CARGO_TARGET_DIR`, taken
from the workspace root, when it is set. A run takes the directory before its
place, and waits for it as part of the place, and a nested `xtask` that
inherits the place inherits the directory with it.

A merge reserves the last place from when it starts to wait for the merge
slot until it ends, and through its turn. While one does, other runs take
only the other places, so the proof under the slot finds the last place free,
and has it as soon as it asks. The proof tries that place first. A run that
took the last place before a merge came gives it up before its next `cargo
test`. Until then, or until a `cargo xtask run` that took it ends its
command, the proof waits for a place apart from the queue, and gets the next
one that frees, because every merge waits for it. Before each `cargo test`, a
run of the tests with a place of its own lets waiting work go first. It gives
its place to a proof under the slot that waits for one, gives up the last
place while a merge reserves it, or lets go of the activity lock while a
bench waits for it. Then it takes back what it let go: the place first, then
the lock through the turnstile. While parts of the tests run and work waits,
the run starts no more until they have ended, so it lets nothing go while one
runs. A proof under the slot keeps both, and so does a run whose parent passed
its place down.

The nightly job takes its place ahead of the queue, behind only a proof under
the slot, and keeps it to the end, because its one limit covers the whole
night. It leaves the last place to a merge that reserves it, as other runs do.
Between its checks, it lets go of the activity lock while a bench waits for
it.

The refresh's gate of `main` waits for its place as the nightly job does,
because the refresh merges nothing until that gate ends. It keeps the place to
the end.

**A build outside `xtask`.** In a worker's worktree on Linux, Cargo refuses to
compile, lint, or run what it built unless `cargo xtask` started it, and names
`cargo xtask run`. So a plain `cargo build`, `cargo test`, or `cargo clippy`
can't run beside the places, uncounted. Cargo starts each compiler and each
program it built through `scripts/worktree-cargo.sh`, which lets them run when
`xtask` is above them. It also lets Cargo build `xtask` itself. Cargo runs
`rustdoc` without it, so it refuses a doc test only as the test starts. It
refuses, and doesn't wait for a place, because it ends with each compiler, and a
place is held for Cargo's whole run. A command that only reads, such as `cargo
fmt` or `cargo metadata`, goes on. `scripts/setup-worktree.sh` turns this on,
and `cargo xtask claim` runs it. It writes `.cargo/worktree.toml`, which git
ignores, and which `.cargo/config.toml` includes when it exists. A checkout
inside such a worktree has these settings too, because Cargo reads them from
every parent directory, and so does the copy that `cargo mutants` builds in.
Nothing changes on macOS, where there are no places to wait for, or in the main
checkout, a clone, a merge's tree, or a sandbox.

**The record of the places.** `places.log`, beside the places, has a line
for each take of a place and each release. A run with a place of its own,
the proof under the merge slot among them, adds one as it takes the place,
and one as it lets it go, and does so again when it gives its place up and
takes it back. A merge records its reservation of the last place as a hold
of that place, from its wait for the slot to its end. A nested `xtask` that
inherits its parent's place adds nothing. Each line is JSON. A take has its
number in its process, `take`, and its `pid`, the `place` from 0, or
`"reserved"`, the `command` line after the program, the `worktree`, its
`branch`, and when the run `asked` for the place and when it `got` it. A
release has the take's number, `release`, its `pid`, and when it was
`released`. Times are milliseconds since 1970. A write that fails says so on
stderr, and the run goes on. Once the first line is 8 days old, the next
write drops each line older than 7 days, and puts a new file in the
record's place, so a run that stops partway loses nothing.

`cargo xtask places` reads the record. For the holds that got a place in the
last 24 hours, or in the hours that `--since` gives, it prints each
command's number of holds, how many ended without a release, how long they
held a place in all and at most, and how long they waited, most held first.
A command is `xtask` and its command, and for `run`, the command that runs.
A merge's reservations count apart from its proofs, and a command's
reservations that overlap count as one, because a merge reserves the place
again as it takes the slot and its turn. Then `places` names each hold that
is still open, with its place, PID, command line, worktree, and branch, and
how long it has held the place. An open hold counts up to now in the sums
too. A run that dies writes no release. Once its
PID no longer runs, its hold ended without a release, and isn't open. It
counts as a hold, but its length isn't known, so it adds no time.

**Test programs side by side.** A run of the tests builds each package's
tests in a `cargo test --package --no-run` of its own, one package after
another, so no package is built with another's features. Then it runs parts of
the tests side by side, each in a `cargo test --package` that selects it, and
each a job with its own memory limit. The default scales with available CPUs:
up to six parts at once on 16 or more CPUs, and fewer parts with fewer
`RUST_TEST_THREADS` per part on smaller hosts (at least two parts on two or
more CPUs) so active tests don't oversubscribe. `XTASK_PACKAGES_AT_ONCE` and
`RUST_TEST_THREADS` override either default (except for `t2`, as
[Isolation and limits](#isolation-and-limits) says). A part is one test
program: the unit tests of a package's library, or of one of its binaries,
examples, or benches, or one integration test. A package's doc tests are one
more part. So no package's integration tests but `t2`'s wait for each other,
and the run is bound by the CPUs, not by its longest package. A part that fails
fails the run, and the others finish. A package that doesn't build runs no
part. Each line of a part's output reaches the run's stderr whole. Each
`cargo test` of a run has umask 002, which Ubuntu and Fedora give their users,
so a test that assumes 022 fails on every host.

**Fuzzing.** The nightly job fuzzes the Agentfile parser, network rule
matching, device input from the guest, and the screen that `ap attach` draws
again from an interactive run's output. A target for code with an oracle
compares the two, and a difference fails like a crash. An oracle counts
toward the C floor, as a dev-dependency or as a normal dependency of
`crates/fuzz`.

**Flaky tests.** A busy machine can make a test slower, but can't change its
result. A test waits for the condition it needs, and never for a set time. It
asserts no order between two processes or threads unless it forces that
order. A time limit in a test is either a guard against a hang, set far past
the slowest run seen, or what the test is about, such as a timeout that stops
a hung command. A budget is measured by the bench, and never by a test.

A test is never retried. It is fixed, or quarantined with a linked issue.
Quarantine lowers the spec score, so it needs the owner. The proof of a fix
forces the order the test fails in, for example by holding one side still,
so the test fails every time before the fix and passes every time after it.
A loop under load isn't that proof, because the load differs from one run to
the next, and a loop misses a failure that comes once in 500 runs. If the
order can't be forced, the PR says why.

## Lanes

Each lane is a crate with its own tests. It builds against a fake of each
neighboring lane, so lanes have no ordering dependency during development.

| Lane | Owns | Builds against |
|---|---|---|
| Agentfile | Parser, formatter, lockfile, and grants | Nothing |
| Store | Layers and image assembly | Fixtures |
| VMM | KVM, virtio devices, and boot | A small kernel and test init |
| Filesystem | Copy-on-write shares, `ap diff`, and `ap apply` | An in-process device |
| Network | Proxy, rules, secrets, and TLS | Local fake upstreams |
| Adapters | Claude Code and Codex translation | Golden files, then T2 |
| CLI | Commands and approvals | A fake VM |
| Guest | Init, guest agent, and built-in MCP server | A fake host channel |
| Desktop | Compositor, Chromium, and computer-use tools | A headless display |
| Control | Control API and ACP bridge | A fake run |
| macOS | Hypervisor.framework backend | A macOS host |

Files outside any single lane follow these rules:

| File | Rule |
|---|---|
| `SPEC.md` | A new sentence merges with its check. A rewrite or a new waiver waits for the owner |
| `harness/ledger/` | One new file per merge |
| `harness/journey/` | Step scripts, which any PR may change |
| `Cargo.lock` | Regenerated on rebase. A new dependency gets its own PR, and that PR's ledger record is its cost |

### What waits for the owner

`cargo xtask merge` reads a PR's diff with `main`, and its body, to decide
whether the PR waits for the owner. The owner's merge is for awareness, not a
security boundary. A PR waits when it:

- leaves the owner an action, which a line of its body names as
  `Owner action: #123`. The issue needs the label `action-needed`, and is
  either open or closed as completed. `merge` and `prepare` refuse a PR that
  names any other issue. This reason comes first, with the issue's number and
  title, because the owner's merge is the one moment sure to reach them. Once
  the issue is closed as completed, the action is done, and the PR no longer
  waits for it.
- changes or removes a SPEC.md unit that `main` has. A unit ignores
  whitespace, so a reflowed paragraph doesn't wait.
- waives a SPEC.md unit that `main` has as a promise, or doesn't have. A
  waiver leaves its sentence's text as it was, so this is a reason of its
  own, and `merge` names the sentence and its kind.
- raises a target or a band in `harness/budgets.toml`, or removes a budget.
- adds a line to `harness/build-scripts.txt`.
- lowers the number of `#[test]` functions under `xtask/`. They are counted,
  not named, so a test can be renamed or moved.
- lowers a count.
- changes a path under `.github/`, because a workflow there runs with a token
  that can write, and a leaked token can't be taken back.
- changes a file under `xtask/src/` that decides what a merge accepts:
  `accepts.rs`, `base.rs`, `floors.rs`, `gate.rs`, `journey.rs`, `ledger.rs`,
  `readme.rs`, `rust.rs`, `score.rs`, `spec.rs`, `testrun.rs`, `waits.rs`, or
  `workspace.rs`. A file decides when it says what waits for the owner, what
  a count or a floor is and whether one fell, which checks a proof runs, what
  makes a check pass, or what the owner's approval covers. `workspace.rs`
  decides which packages a proof tests, and which tests earn no score.
  `accepts.rs` reads each budget's target and band, because a band read as
  missing does what removing it does. It also reads what the owner's
  approval and a merge rest on from GitHub: the fields, such as when
  auto-merge was armed, every page of a PR's comments, the owner's login, and
  each reviewer's latest review. Reading another field, fewer pages, another
  login, or other reviews in their place weakens them.

Each of the others lowers the bar for later PRs, or can't be undone by a revert.
Everything else merges under `auto:merge`: a new SPEC.md sentence with its
check, AGENTS.md, HARNESS.md, the task briefs, the rest of `harness/`, and the
rest of `xtask/`, such as the timeout and the slot in `merge.rs`, how
`bench.rs` measures a budget, and how `refresh.rs` runs. Nightly mutation
testing is what notices a weakened test that kept its count. The xtask built
from `main` decides, so a PR can't let itself through. `merge` fails a PR that
waits with `fail owner`, and names each reason. `prepare` passes it, and its
comment lists each reason under "Merging this PR at `<head>` accepts:".

## Data formats

### Journey definition

```toml
[[milestone]]
name = "Boot"
summary = "Start a small virtual machine, and run a command in it"
commands = ["ap --version", "ap boot"]

[[step]]
id = 3
name = "The VMM boots a kernel to guest init"
milestone = "Boot"
needs = [1]
script = "harness/journey/03-boot.sh"
```

A step can also set `floor = "floor_guest_host"`, or `spend = true`. A step
that spends gets the Anthropic key, unless it also sets
`provider = "openai"` or `provider = "google"`.

The `[[milestone]]` tables are in roadmap order. `summary` says what a user
can do when the milestone is done, in words that need no knowledge of the
harness, because the roadmap shows it to anyone. `commands` lists the `ap`
subcommands that the milestone delivers, and it can be empty. Every step names
one milestone, every milestone has a step and a summary, and no command is
listed twice. A file that breaks one of these is an error.

The milestones list exactly the commands that SPEC.md has for v0.1.0. A
command is a heading under SPEC.md's Commands heading, and it is for v0.1.0
unless its entry starts with `**Planned.**` or `*Proposed*`. The gate's `spec`
check fails when a milestone lists a command that has no such heading or is
marked, and when a v0.1.0 command is in no milestone.

The README describes every command in SPEC.md, marked or not, in an item
under its Core commands heading. The item starts with the command in
backticks, as in `` `ap init [dir]`: create an Agentfile ``, and one item can
name two commands. The roadmap shows what follows the colon, so no command is
described twice. The `spec` check fails when a command has no such item.

### Budgets

```toml
[[budget]]
key = "version_ms"
name = "ap --version"
band_pct = 20.0
band_abs = 2.0
```

`target` is optional, and so is the band.

### Waivers and audited build scripts

A waiver is `<!-- waived: <kind> -->` in SPEC.md, beside the sentence it
waives, as [Spec coverage](#spec-coverage) says. GitHub hides it there.

```markdown
<!-- waived: term -->
Grants are what an Agentfile asks of your host. `ap` asks you to approve
them before it uses them.

A value is a word. <!-- waived: advice -->Use a fenced block for long text,
or repeat the instruction.
```

The kind is one of these:

| Kind | The sentence |
|---|---|
| `advice` | Advises the reader, and claims nothing about `ap` |
| `example` | Illustrates a rule that another sentence states |
| `intro` | Introduces the page, a section, or what follows |
| `label` | Is a bold label for what follows |
| `pointer` | Points to the section that states the behavior |
| `policy` | States a cross-release compatibility or governance policy that no single-binary test can check |
| `summary` | Restates what the sentences around it state |
| `term` | Names or defines a term |
| `vendor` | Describes another product, not `ap` |
| `why` | Gives a reason, or records where `ap` departs from a standard |

`harness/build-scripts.txt` holds one audited package per line,
`<name> <version> <reason>`. Lines starting with `#` are comments. A missing
file lists nothing.

### Ledger record

Each merge adds `harness/ledger/<issue>.toml`. Git history orders the records.

```toml
issue = 123
pr = 130
commit = "abc1234"
base = "def5678"
batch = { top = "fed9876", prs = [129, 130, 131] }
date = "2026-11-20"
host = "linux-x86_64"
spec = { proven = 417, promises = 812 }
journey = { passing = 7, steps = 19 }
reason = ""

[budgets]
boot_ms = 141.2
run_ms = 930
idle_mib = 58
noop_build_ms = 71
binary_bytes = 9312000

[seconds]
slot = 12.3
place = 0.0
activity_lock = 2.1
handoff = 4.2
start = 5.8
lint = 41.2
tests = 190.3
t2 = 61.0
journey = 205.1
steps = { 1 = 0.3, 5 = 31.8 }
programs = [{ package = "xtask", name = "tests/nightly.rs", seconds = 41.2, tests = 12, longest = { name = "a_run_stops", seconds = 30.4 }, sum = 61.7 }]

[downloads]
layers = 1
files = 2

[tests]
binaries = [{ package = "ap", name = "tests/apply.rs", bytes = "3f9c2a7e01b4d58c", inputs = "c0e1d2a3b4f5a6b7" }]
```

| Field | Meaning |
|---|---|
| `commit` | The rebased head that was gated. In a batch, it is the PR's own rebased head. The merge is that tree plus this record |
| `batch` | Only in a record whose proof covered other PRs too. `top` is the head that was gated, and `prs` are the PRs that its proof covered, in the order they merged. `base` is then the squash that merged the PR before it, or `main` for the first, so the record is [trusted](#merge-sequence). Its counts are those of its own level of the stack, which is `main` with the PRs before it and its own. `seconds` and `downloads` are those of the batch's proof |
| `spec`, `journey` | Scores at that commit. `spec` adds `tested = false` when the proof ran no test, and `journey` adds `walked = false` when it walked no step. The counts are then its base record's. `spec` adds `ran`, the packages whose tests ran, `t2` among them when it ran, as `ran = ["ap", "t1"]`, when the proof [left some out](#check-tiers) by the packages that a change reaches. A batch's records each name the top's |
| `reason` | Required when a budget is outside its band, otherwise empty |
| `budgets` | Every budget's latest value. One this change didn't measure carries over from the previous record. The pinned sizes and the counts of the spec score are read for every record whose proof ran the tests |
| `seconds` | Where the proof's time went: the waits for the merge slot, a place, and the activity lock, then `handoff` if the merge waited for the slot and a verdict was noted, then `start`, then each phase that ran, in the order it began: `lint`, `tests`, `t2`, `journey`, `bench`, and `own_xtask`. `handoff` is how much of the merge's wait came after the newest verdict of a merge that held the slot before it. `start` is the time from taking the slot to the start of the lint, by the clock, so a wait in between counts in it too. `steps` holds each journey step that ran, by its id, and `programs` the ten test programs that took longest, by package and cargo's name for each |
| `downloads` | What the journey and the bench fetched: the pinned OS layers their stores gained, and the other files that they and the journey's download cache gained |
| `tests` | `binaries` lists each test program that passed in the proof, or [kept its result](#check-tiers), by its package and the file that cargo names it by, with the first 16 digits of the digest of its bytes and of what it reads. Only the top of a batch has them, and a record whose proof hashed none has none |

`seconds` and `downloads` decide nothing, and no check reads them. `merge`,
`prepare`, and `land` write both, and print them as the proof ends. A record is
pushed before its verdict, so the slot's holder notes when it posted its verdict
in a file beside the slot's lock. The xtask of `main` that the next merge runs
reads it once it holds the slot, for its `handoff`. A record without them is
still valid. When the PR's own xtask proves it too, its proof counts only in
`own_xtask`, and the steps, the programs, and the downloads are those of
`main`'s xtask. `downloads` counts files, not bytes, because systemd counts the
bytes a unit receives with a BPF program, and the user manager that the proof
runs under can't attach one.

Each of the `programs` also gives `tests`, `longest`, and `sum`. `tests` is
how many of its tests ran. `longest` is the name and the seconds of the test
that took longest. `sum` is the seconds of all its tests added up. A program
none of whose tests ran has no `longest`. A program whose tests the run
couldn't time has none of the three, and neither does a program in a record
from before. A test's seconds run from when libtest started
it to when its line came. A program runs a test on each of several threads at
once, so a test's seconds also count the time it waited for a CPU while the
others ran, and `sum` can be more than the program's `seconds`.

A change's base scores are those of the newest record in the history of its
base, or zero if there is none.

When the bench runs, both budget counts come from that run: the candidate's
from its values, and the base's from the values measured for the base. A
budget the base can't be measured for isn't met for the base. A budget that
the bench doesn't measure, such as a count of the spec score, comes from the
base's record. When the bench doesn't run, both counts come from the ledger,
the candidate's from its new record.

### Issue and status comment

The issue body and status comment follow [AGENTS.md](AGENTS.md#issues). `xtask`
reads the `Touches` and `Blocked by` lines, how many sub-issues GitHub lists
under an issue, and the `State`, `Handed over`, `Thread`, `Branch`, and `Lease
until` fields.
The [roadmap](#roadmap) also reads the parent that GitHub records for a
sub-issue.

- The paths in `Touches` are its backticked words. Two issues overlap when one
  path is a prefix of the other, in whole parts, unless they name different
  sections of one file.
- A path names one section of a file when it ends in `#` and the heading's
  link anchor, such as `SPEC.md#network`. Anchors compare without case. A
  path with no section overlaps each section of its file.
- An issue with no `## Touches` isn't claimable, and neither is a parent: an
  issue that GitHub lists another issue under, as a sub-issue, or one with a
  line that starts with `Milestone:`, even before it has a sub-issue.
- A parent that delivers a milestone names it on a line of its own,
  `Milestone: <name>.`. The planner and `cargo xtask roadmap` read that line.
- `xtask` reads status comments only from the repository owner's account.
- When two live claims exist, the status comment with the lowest id wins.
- An issue has a live claim when it is open, `in-progress`, not parked, and
  has a live status comment. The thread in the winning comment holds it.
- An issue is handed over when it is open, `in-progress`, not parked, and has no
  live claim, and its last claim's comment reads `**State:** handed over`, with
  a line such as `**Handed over:** #12 at 2026-11-09T14:00:30Z`. That line names
  the PR, and its time is the PR's place among those handed over. A tie goes to
  the lower PR. The lease doesn't matter then. If that line can't be read, the
  comment counts as an ordinary claim.
- When the refresh gives such an issue back, or parks it, its comment reads
  `**State:** parked`, with a `**Handed back:**` line that says why.
- The last claim is the status comment with the latest lease, because every
  edit renews it. A tie goes to the lower id.

## Commands

Every command lives in one `xtask` crate, in Rust. Exit status 0 is a pass, 1
is a failure, and 2 is bad usage or an environment error.

| Command | Behavior |
|---|---|
| `cargo xtask gate [--sandbox \| --without-t2 \| --only-t2 [[--without] <harness>]]` | Runs T0, T1, the floors, and T2 for an [adapter change](#check-tiers), compares counts with the base, and prints the result. It posts no status. With `--sandbox`, it runs in a [sandbox](#worker): a VM on the second machine, or a fork of the warm sandbox, which is the newest stopped one named `agent-plus-warm`. With `--without-t2`, it runs every step but `t2`, and with `--only-t2`, it runs only that one. A harness after `--only-t2`, such as `opencode`, runs only that harness's test program, and `--without` before it runs the rest of `t2`. Either still leaves out a harness that the change can't affect. The jobs of the [runner gate](#runner-gate) use these |
| `cargo xtask spec` | Prints each finding of the gate's `spec` check that needs no test result, and exits 1 if there is one. It runs no test, and takes no [place](#check-tiers) |
| `cargo xtask score` | Runs the score-relevant tests, and prints the three scores |
| `cargo xtask gaps` | Names the first milestone on the roadmap with a step that doesn't pass. Then lists failing steps in journey order, each with its milestone, then missed budgets, then unproven promises in SPEC order |
| `cargo xtask journey [<step>]` | Runs the journey against a release build. Given a step, it runs only that step and the steps it needs, and exits 1 unless that step passes |
| `cargo xtask bench` | Takes the measuring slot, and compares with the base |
| `cargo xtask dist [<tag> [<sha256 file>]]` | Builds the [release archive](#release-archive) and its installer, which has the other host's digest too when it gets that host's `.sha256` file. Prints the archive's SHA-256 and its path. Exits 1 when a crate in `ap` has no license text, when the tag isn't one of `ap`'s version, or when the file isn't the other archive's |
| `cargo xtask notices [<directory> <package> [<cargo argument>...]]` | Prints the [`NOTICES`](#release-archive) of the compositor that this machine's architecture has, for its OS layer, or of a package of the workspace in another directory, built with those arguments, such as `--features`. Exits 1 when a crate in it has no license text |
| `cargo xtask next [--exclude <issue>...]` | Prints claimable issues as JSON, without the excluded ones. Falls back to REST when GraphQL quota is exhausted |
| `cargo xtask workers [<count> --until <time>]` | Prints the number of [worker slots](#isolation-and-limits) in force on this machine as JSON, and until when, or null for the usual number. Given a count and a time to come, such as `2026-11-09T14:00Z`, it sets the number until then first |
| `cargo xtask claim <issue> [--thread <link>]` | Claims an issue for the current branch, prints the status comment id and the thread it replaced as JSON, and exits 1 if another claim wins |
| `cargo xtask status <issue> --thread <link>` | Replaces the holder's status comment with stdin, sets its `Thread` and renews its `Lease until`, and exits 1 for any other thread |
| `cargo xtask record --issue <n> --pr <n>` | Writes the ledger record for the current head |
| `cargo xtask hand-over <pr> --thread <link>` | Runs the checks of the [merge sequence](#merge-sequence) that need no proof, and leaves the PR to the [refresh](#refresh), which merges it. It exits 1 if `merge` would refuse or fail the PR, if the branch conflicts with `main`, or for a thread that doesn't hold the issue. A PR that is handed over again keeps its place |
| `cargo xtask merge <pr> [--thread <link> \| --batch <pr>,...]` | Runs the [merge sequence](#merge-sequence). With `--batch`, as the refresh runs it, those PRs may join its batch, in that order, in place of the queued merges |
| `cargo xtask prepare <pr> [--keep-budgets] [--thread <link>]` | Runs the [merge sequence](#merge-sequence) up to the squash, under the rules for the owner |
| `cargo xtask refresh` | Runs the [refresh](#refresh), which proves and merges the `land-needed` PRs that the owner approved, and the PRs that workers handed over |
| `cargo xtask land <pr>` | Runs the [merge sequence](#merge-sequence) through the squash, under the rules for the owner |
| `cargo xtask prove <pr> <merge\|prepare\|land> [--keep <file>]` | Proves a PR that changes `xtask/` outside `xtask/tests/` with its own xtask, in its rebased tree, for the [merge sequence](#merge-sequence) |
| `cargo xtask run [--sandbox \| --sandbox-only] <command>` | Runs a build or test command in a place, with its target directory held alone, under a shared hold of the activity lock and a memory limit. The command runs with a scratch home, as each run of the tests does: `HOME` is a directory in the target directory, kept from one run to the next, `CARGO_HOME` and `RUSTUP_HOME` stay where the caller would find them, and the caller's `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, and `XDG_STATE_HOME` are left out. It refuses a command that it can't start before it waits for any of them. When it has to wait for one, it says so on stderr once as the wait starts, and when it starts the command, it says how long it waited. On Linux, the command [can't use root](#worker). On macOS it runs with no memory limit, and says so on stderr, and first builds the guest's `ap` for a command that builds the Mac's, as [Check tiers](#check-tiers) says. With `--sandbox`, it runs `cargo xtask run <command>` in a sandbox, as `gate --sandbox` does. With `--sandbox-only`, it runs the command itself in a sandbox, where it can use root, and never here |
| `cargo xtask places [--since <hours>]` | Prints, from the [record of the places](#check-tiers), what took a place in the last 24 hours, or the hours given, by command, and then what holds one now |
| `cargo xtask nightly` | Runs the [nightly sequence](#nightly-job) |
| `cargo xtask warm` | Fetches `main`, and makes the [warm sandbox](#worker) and the second machine's warm disk again at `origin/main`, as the nightly job's `sandbox` and `vm` steps do, with the nightly limit, and without the rest of the job. It takes no place, lock, or target directory here. It exits 1 when the gate on `main` fails in either, and 2 when a build fails or `main` has no setup script |
| `cargo xtask report` | Builds the nightly report from the ledger |
| `cargo xtask roadmap [--details]` | Prints the [roadmap](#roadmap), or its details, and writes nothing |
| `cargo xtask remove` | Removes the worktree it runs in, and its local branch. It exits 1 and keeps both when git refuses a worktree with changes. When git fails after it starts deleting, `remove` deletes what is left at the path git recorded, and deletes the branch only once the directory stays gone |

`cargo xtask next` prints an array of
`{"issue", "touches", "autonomy", "branch", "worktree"}`, lowest issue number
first, with at most one entry per free worker slot on this host. On a Mac it
names only issues with `host:macos`, and on Linux only issues without it.
`claim` refuses an issue for the other host. Only a live claim or a handed-over
PR holds paths, whichever host holds it, so an issue that overlaps one is left
out, and one that overlaps an unclaimed issue for the other host is not. A
handed-over PR takes no worker slot. While 20 of them wait, `next` prints `[]`
on both hosts, and says why on stderr, so that work doesn't start faster than it
merges. When two issues for this host overlap, the lower number stays. An
abandoned issue is included. `branch` names the existing branch of an abandoned
issue, or the branch of the last claim on an available issue, if GitHub still
has it. Without one, it names a local `<issue>-*` branch, such as one whose
worker stopped before it claimed the issue, or one that GitHub no longer has. Of
several, one in a worktree comes first, and then the one with the newest commit.
`worktree` names where that branch is still checked out, but never the main
checkout, or a worktree whose directory is gone. Both are otherwise null. So
that git lets a branch go to a new worktree, `next` first runs `git worktree
prune`, which forgets each worktree whose directory was deleted or moved, unless
it is locked.

Each `--exclude <issue>` leaves out one claimable issue, and gives its worker
slot to the next one that can start. The excluded issue still holds its
`Touches`, so a later issue that overlaps it is left out too. `next` reads the
owner and the open issues through GraphQL. When that quota is exhausted, it
reads them through REST instead, and prints the same array.

`claim` prints `{"issue", "comment", "branch", "replaced"}`. `replaced` is the
thread of the last claim, or null if there was none or it was this thread.
After it writes its status comment, `claim` reads the issue again, and each
open issue for the other host whose `Touches` overlap it, because a claim on
this host waits for the claim slot. It wins only if its comment is the lowest
live one on its issue, and lower than every live one on those that aren't
parked. A claim that edited an earlier comment loses to any live one on
those, because its id is old. Only a claim that wins adds `in-progress`. A
claim that loses, can't read again, or fails to add `in-progress` gives a
comment it edited back its earlier body, and parks a comment it posted. When
adding `in-progress` fails on an issue that wasn't already `in-progress`, it
does so only after reading the issue again confirms `in-progress` didn't land,
so a label never stays beside a parked comment.

While an issue has a live claim, `merge` and `prepare` refuse its PR with exit
1, and name the holder, unless `--thread` names it. They check again after the
proof. With no live claim, as once a PR is handed over, they take any thread or
none. `status` takes only the holder, or with no live claim, the thread of the
last claim, and no thread while the issue is handed over. To `xtask`, a thread
is only a string.

`score`, `gaps`, and `report` take `--json`. Results go to stdout, and
diagnostics go to stderr.

`score`, `gaps`, and `roadmap --details` run only score-relevant checks: within
non-`xtask`, non-fake, non-`t2` packages, they compile (`--no-run`) and run
only test targets whose module tree reaches at least one `// spec(` check,
skipping doc-tests and targets with no check. Because unselected targets are
not compiled, a build error in an unselected target does not fail the package
build or keep selected targets from running (`gate`, `merge`, and `nightly`
still build and run every target). When a promise quoted in `t2` has no passing
non-fake check outside `t2`, they also run `t2`'s spec-bearing targets before
reporting so outputs, findings, and exit statuses match a full run.

With `XTASK_GAPS_TIMING` set to a non-empty value other than `0`, `gaps` prints
a per-phase timing breakdown to stderr while keeping stdout and `--json`
byte-identical. Each line carries a `gaps timing: ` prefix and reports durations
in seconds for `github lookup`, `place`, `activity lock`, `test compile`
(`--no-run`), `test run`, `tests`, `scoring`, `journey setup`, `journey`,
`ledger`, and `total`, followed by each walked journey step and the ten slowest
test programs. `test compile` and `test run` are parts of `tests`, without lock
waits (neither adds to `tests` toward `total`), as `journey setup` and per-step
lines are parts of `journey`.

### Release archive

`cargo xtask dist` empties `target/dist`, and writes three files there for the
host it runs on: `ap-<version>-x86_64-unknown-linux-musl.tar.gz` on Linux
x86_64, or `ap-<version>-aarch64-apple-darwin.tar.gz` on macOS on Apple
Silicon, the same name with `.sha256`, which `sha256sum --check` and
`shasum -a 256 --check` read, and `install.sh`. It takes a
[place](#check-tiers) while it builds. The archive holds one directory, with
the archive's name before `.tar.gz`, and these files in it:

- `ap`, the release build that the journey uses (`journey::build_ap`): on
  Linux, statically linked for `x86_64-unknown-linux-musl`; on macOS, built for
  `aarch64-apple-darwin` with the packed `aarch64-unknown-linux-musl` guest
  `ap` embedded and signed ad hoc with `crates/ap/ap.entitlements`, keeping
  executable mode `0755`
- `LICENSE`, this repository's
- `NOTICES`, with the license text of each crate in `ap` (on macOS, the
  deduplicated crates of both the `aarch64-apple-darwin` host binary and the
  embedded `aarch64-unknown-linux-musl` guest binary), and of what Rust links
  into `ap`: its standard library, and, for a musl build, LLVM's libunwind and
  musl (verified against that musl target's `libc.a`)

A crate that ships no license text fails the command, which names it, unless
the crate offers Apache-2.0, whose text is `LICENSE`, or `harness/licenses/`
has the text from the crate's repository, as `<crate>-<version>.txt`. A crate
that only a build script or a proc macro uses isn't in `ap`, unless its name
ends in `-src`, as `openssl-src` does. Such a crate holds the C source that a
build script compiles into the program.

What a crate took from elsewhere counts too. Outside the crate's `tests/`,
`NOTICES` has each file that is named as a license or a notice, and the notice
inside each Wayland protocol, whether or not `ap` uses that protocol. The
license texts that the `spdx` crate has as data are left out. A data
file that we take has its license beside it, as `us.xkb.LICENSE` is for
`us.xkb`.

A tag is one of the version in `crates/ap/Cargo.toml` when it is `v` and that
version, or a candidate for it, such as `v0.1.0-rc.1` for `0.1.0`.

Two builds of one commit give the same bytes, whatever directory each is in.
`dist` writes POSIX ustar headers directly (with fixed order, owner `0/0`,
modes, and the commit's timestamp) and pipes them through `gzip -9 --no-name`,
so host `tar` differences and extended attributes don't change the archive.
Another toolchain, another system linker, another `gzip`, or another
`CARGO_HOME`, whose path is in `ap`'s panic messages, can give other bytes.

The [`install.sh`](install.sh) in the repository installs nothing, because its
`tag`, `version`, and digests are empty. `dist` writes them into the
release's copy: the tag it was given, or `v` and the version without one, and
the digest of the archive it built (`linux=` on Linux, `macos=` on macOS). The
other host's digest stays empty, unless `dist` also gets the `.sha256` file that
it wrote on that host. The copy downloads the archive from the GitHub release
with that tag. When the digest is right, it puts `ap` in
`~/.local/bin`, over one that is there. It edits no startup file of your shell.
When that directory isn't on your `PATH`, it prints the line to add. On any
failure, it exits with an error, and leaves the `ap` that was there. It runs in
any POSIX `sh`, and needs only `curl` and `tar` beyond what both hosts have. To
install from another server, such as a local one in a test, change the one URL
in the script.

`release.yml` in `.github/workflows/` makes a release from a tag that starts
with `v`, which only the owner pushes. It has three jobs, one after another:

1. On `ubuntu-26.04`, `cargo xtask dist <tag>` builds the Linux archive.
2. On `macos-26`, which is arm64, `dist` builds the macOS archive. It gets the
   Linux `.sha256` file too, so its `install.sh` is the one for both hosts. A
   hosted Mac can build and sign `ap`, but it can't boot a guest.
3. The last job makes a release, with no notes, that holds both archives, their
   `.sha256` files, and that `install.sh`. A candidate's tag gets a prerelease,
   which `releases/latest` never leads to. The version's own tag gets a draft,
   which the owner publishes.

A job that fails stops the ones after it, so a tag of another version makes no
release. The first two jobs have a token that can only read, and use no cache.
Only the last job's token can write, and that job runs no code from the
repository. Each action is pinned to a commit. No test reads the workflow, so a
change to it is tried on a temporary branch, with that branch as the trigger, a
tag written into it, and a last job whose token can only read.

A guest artifact and an exported agent hold code that the archive doesn't.
Each copy has to carry this for what it holds. A program that links other code
needs that code's notices too, as `NOTICES` has them for `ap`. `cargo xtask
notices` writes the compositor's for `guest/os/compositor.sh`, and uv's and
rustup's for `guest/os/standard.sh`, from their source. These also say where
the source of each crate is, because some crates in uv are under the MPL-2.0,
which asks for that.

| Part | Where | License | What goes with it |
|---|---|---|---|
| Linux | The kernel's release, and each export | GPL-2.0 | The license text, and the source it was built from: kernel.org's archive, `config`, and `build.sh`. The release has them. An export has the text, and names that release |
| Debian's packages | The `minimal`, `standard`, and `desktop` layers, and an export with that layer | Each package's own, often the GPL | `/usr/share/doc/<package>/copyright` for each, and the texts in `/usr/share/common-licenses` that those name. For the source, the packages file and the snapshot.debian.org timestamp in the layer's release, which an export names |
| Rust, Go, Python, Node.js, pnpm, rustup, uv, and vp | The `standard` layer, and an export with it | Each one's own | The license file of each, and the notices of what it bundles. The downloads of rustup and uv are only programs, so their files come from their source, to `/usr/share/doc/<program>/`, with the notices of the crates in them as `NOTICES` |
| The compositor | Its layer, and an export with it | Apache-2.0 | `LICENSE`, and the notices of the crates in it, as `NOTICES` has them for `ap`, both in `/usr/share/doc/ap-compositor/`. One notice names the LGPL, whose text is in the `minimal` layer, in `/usr/share/common-licenses` |
| `ap`, as the guest's init | Each export | Apache-2.0 | The archive's `LICENSE` and `NOTICES` |
| Codex and its code-mode host | An export that runs Codex | Apache-2.0 | Its repository's `LICENSE` and `NOTICE`, because its downloads are only programs. They link crates and musl |
| bubblewrap, which `ap` installs beside Codex | An export that runs Codex | LGPL-2.0-or-later | Its `COPYING`, and its source, which is `codex-rs/vendor/bubblewrap` in Codex's repository at the version's tag. An export has the text, and names that directory. It links libcap and musl |
| OpenCode, and the Bun runtime in it | An export that runs it | MIT, and LGPL-2.0 for the JavaScriptCore in Bun | OpenCode's `LICENSE`, because its download is only a program. Bun's `LICENSE.md` at the version that built it, which names WebKit's source and says how to link Bun again |
| Claude Code and Antigravity | No artifact or export for others | Proprietary | Nothing, because `ap build --exe` leaves them out |

## Issue states

| State | Condition | Next |
|---|---|---|
| Unavailable | No `auto:*` label | Available, when the owner labels it, or the planner adopts it under a labeled parent or as an unlabeled blocker of labeled work |
| Blocked | An issue in `Blocked by` is open | Available, on its branch if it has one, when it closes |
| Available | Claimable under AGENTS.md | Claimed |
| Claimed | `in-progress`, with a live lease | Handed over, Parked, Blocked when it waits for another issue, Abandoned, Closed, when someone merges its PR by hand, or Available on its branch, when a Mac hands it to Linux |
| Handed over | `in-progress`, and its status comment hands its PR to the [refresh](#refresh) | Closed, Available on its branch, when its proof fails because of the change, or when the owner removes `in-progress`, or Parked, when it came to wait for the owner |
| Abandoned | `in-progress`, with an expired lease and no commits since | Claimed |
| Parked | `land-needed` or `answer-needed` | Available on its branch, when the owner removes the label |
| Closed | Its PR merged, or triage closed it as fixed or covered | |

An issue with `host:macos` is Available and Abandoned only on a Mac, and one
without it only on Linux. A live claim takes a worker slot only on its own
host, but its `Touches` hold on both, because both push to one `main`. The
`Touches` of a handed-over issue hold on both too, but it takes no slot.

## Processes

### Scheduling

The dispatcher, planner, triage, and nightly job are T3 Code scheduled tasks,
and so is the [Mac check](#mac-check), on the Mac. Each is bound to its own
thread, whose settings give it its model and full access, because no one is
there to answer a prompt. Each run starts a fresh session, so no run depends on
the context of an earlier one. A run moves its checkout to `origin/main`, then
follows its brief in `harness/tasks/`.

### Dispatch

Runs every dispatch period.

1. Stop if free disk is below the minimum.
2. Stop if every worker target is confirmed blocked by a usage limit.
3. Run `cargo xtask next`, which falls back to REST when GraphQL quota is
   exhausted. It names no issue while the [limit](#isolation-and-limits) of
   handed-over PRs wait.
4. For each entry, start one worker with a brief naming the issue: in a new
   worktree on its `branch`, or from `origin/main` if it has none (reading the
   issue title through REST). When `worktree` is set, the dispatcher never
   removes it: it skips the entry if an active T3 Code thread already holds
   that worktree or branch. Whenever it skips an entry, whatever the reason,
   it re-runs `cargo xtask next` with `--exclude <issue>` for each one
   skipped so far, so that a skipped entry doesn't take a slot from an issue
   that can start. It launches nothing until it skips no entry of the newest
   list, because `next` would name a launched issue again until its worker
   claims it. It doesn't replace an entry whose launch failed, because its
   thread may have started. Before reusing a returning local branch, it fetches
   `origin/<branch>` and compares tips: fast-forwarding a strictly behind
   local branch, preserving unpublished local commits, and reporting
   divergence rather than silently choosing either tip. When creating a
   worktree for a returning local branch, it picks an unused path and verifies
   creation and the registered path, repository, and branch before binding
   `existing_worktree`; it verifies existing registrations the same way and
   reports stale registrations without deleting them. Workers run
   `gemini-4-neon` at `high`, balanced across `antigravity_jg` and
   `antigravity` at a 5:1 ratio (`issue % 6 == 0` uses `antigravity`, and all
   others use `antigravity_jg`), falling back to the other Antigravity
   provider and then `claudeAgent` (`claude-opus-5-6` at `high`).

Dispatch is idempotent, because all state is on GitHub. A worker that loses a
claim race exits.

The dispatcher learns whether each worker target is blocked from `to11y
rate_limit_status`, which reads limits from the sign-in it already has. It
checks all three targets: `--harness antigravity --profile t3-4ffd12` (scope
`gemini`) for `antigravity_jg`, `--harness antigravity --profile t3-ac0a3d`
(scope `gemini`) for `antigravity`, and `--harness claude-code` (scope `all`)
for `claudeAgent`. The Antigravity `--profile` names are per-host T3 Code
profile names validated on each host: when `to11y` exits 1 with an
unknown-profile error, the dispatcher leaves that target available without
guessing another profile and reports the mismatch. On macOS, Antigravity
profiles share one macOS Keychain account rather than isolated per-profile
credential files as on Linux, so `antigravity_jg` and `antigravity` share one
quota account there and a confirmed block on that shared account blocks both
Antigravity targets. A target is confirmed blocked when `to11y` exits 0 with
no `stale` entry and its scope has `"blocked": true`, or when `to11y` exits 0
or 3 with a `stale` entry whose `local_activity_since` is `false` and the
target's scope in `last_known.scopes` has `"blocked": true` and a
`depleted_until` still in the future. The dispatcher skips any
confirmed-blocked target and stops only when all three are confirmed blocked.
A command needs no MCP setup in the session that runs it, and it shows in the
transcript. When `to11y` is missing, exits with any other status, or gives any
other stale result, that target isn't treated as blocked, and a worker started
against a limit stops at its first turn, as before. `to11y` gives a `stale`
entry when it can't renew a reading. Unless no local activity happened since
and the old reading stays blocked with a future `depleted_until`, the old
`blocked` may have ended or changed. Triage tells the owner which target's
check fails or needs attention.

A Mac runs a dispatcher of its own, with the same brief. `next` there names
only issues with `host:macos`, against the Mac's own worker slots, and `next`
on Linux leaves those issues out. `xtask` learns the host from `uname -s`.

### Planning

Runs every planning period. The planner reads `cargo xtask gaps`, and files
sub-issues under a parent. Each sub-issue inherits its parent's `auto:*` label,
whatever paths it will touch, because `merge` decides from the diff whether its
PR waits for the owner. Before it files one, the planner looks for an open
issue with no parent and no `auto:*`, `answer-needed`, `land-needed`,
`action-needed`, or `in-progress` label that already covers the gap. It adopts
that issue as a sub-issue, with the parent's label, if it has no sub-issues of
its own, and its definition of done names checks and not a decision of the
owner's. An adopted issue counts as a filed one. The planner files none if the
issues that workers hold and those `cargo xtask next` lists already fill the
worker slots on Linux, or if `next` names none because of handed-over PRs. It
also keeps a parent to at most 5 open sub-issues
without `land-needed`, whether they are blocked or not, because a sub-issue
filed far ahead is written before the work it builds on exists. A prepared PR
waiting for the owner doesn't count.

When the planner files or adopts a sub-issue of #1709 whose definition of done
names a check that only a Mac can run, it adds `host:macos` too. It does so in
the same command that adds the `auto:*` label, so that no worker on Linux can
claim the issue first. It adds the label to nothing else, and never to an issue
that it didn't file or adopt there. An issue with the label takes no worker
slot on Linux, so the planner's count of those leaves it out.

Every run starts by adopting the issues that hold up labeled work: each open
issue with no parent and no label, filed by the owner's account, that an open
issue with `auto:pr` or `auto:merge` names in its `Blocked by` line. The
planner applies the same checks as for a gap adoption, confirms that the
issue has no `Milestone:` line, updates `Touches` and `Blocked by` where they
are out of date, and adds the narrowest `auto:*` label among the open labeled
issues that name it: `auto:pr` if any of them has `auto:pr`, and `auto:merge`
otherwise. It adopts `auto:pr` blockers first and re-lists until none are
adopted before adopting `auto:merge` blockers, so a chain of blockers never
gets a wider `auto:*` label than any issue it blocks. The planner leaves the
blocker without a parent, and never makes it a sub-issue of a blocked issue,
because any issue with a sub-issue is a parent that `cargo xtask next` skips.
It needs no gap, and it is apart from the milestone's limits, because the work
it blocks is already planned. It still takes a worker slot. When choosing
milestone work, the planner also leaves out any gap already covered by an open
standalone `auto:*` issue (one with no parent, no sub-issues, and no
`Milestone:` line, such as an adopted blocker) so it doesn't file a duplicate.
A blocker that someone else filed waits for the owner.

The planner works on one milestone at a time: the first on the roadmap with a
step that doesn't pass. It first takes that milestone from the table in the
[roadmap](#roadmap), as the nightly job last wrote it, so that a run that would
file nothing runs no scan. A run stops there when every milestone is done, the
worker slots are full, `next` names no issue because of handed-over PRs, or
that milestone has no open, labeled parent below its limit. Otherwise it scans
with `cargo xtask gaps`, unless the wait cache described below still matches. If
an earlier scan still holds `target/tests.lock` in its checkout, the run stops
instead. The milestone that the scan names decides where the planner files, so
it makes these checks again for that one first.

`gaps` runs no step marked `spend`, nor one that needs such a step, so for each
of those it skips, it reads the open issue titled `Roadmap details`, which the
nightly job last wrote. The step passes when that issue ticks it under the same
id and name. Otherwise it keeps its milestone current. `cargo xtask gaps --json`
includes `"spend": true` on each step that spends money or needs one that does,
and `"spend": false` on every other step, so a paid step skipped for nightly
stays distinct from a free step skipped for a failing prerequisite. The
milestone's parent is the open issue that the owner has labeled, and whose body
names that milestone in a `Milestone:` line.

The planner never files under a parent whose milestone passes in the scan. But
a milestone that passed since the nightly job ran can hold up the next one until
that job runs again. The roadmap still names it, so a run stops without a scan
when that milestone's parent is at the limit, or is no longer open.

When a remaining step of the current milestone has `"spend": true` and
`"state": "skip"`, the planner checks its `script` path in
`harness/journey.toml` and reads `Roadmap details` once for both its body and
its body timestamp (`lastEditedAt`, falling back to `createdAt`, so triage's
daily comment edit doesn't move it). A missing script is an actionable gap. A
step already ticked `- [x]` in `Roadmap details` passed while `gaps` ran, so
the planner doesn't cache a wait for it and lets the next run rescan. A step
marked `(fails)` is an actionable gap unless an open sub-issue, standalone
`auto:*` issue, or open nightly-failure issue already covers it (a covered
gap, not cached as a wait), or a sub-issue fixing it closed after `Roadmap
details`'s body timestamp. A
step whose script already exists and isn't ticked or marked `(fails)` hasn't
been run by the nightly job yet, so the planner files no sub-issue for it.
When all free steps pass, no other budget or promise in the parent's goal
needs work, no remaining gap is covered by an open issue, and only such
written paid steps keep the milestone current, the milestone waits for the
nightly job rather than advancing to the next milestone, so nightly proves it
before the next begins (the planner still drafts the next milestone's parent
ahead of time). To avoid repeating the full `cargo xtask gaps` scan on every
run until nightly, the planner writes a local cache at `target/gaps-wait.json`
keyed by the roadmap milestone, `HEAD`, `Roadmap details`'s body timestamp
from that same read, and the parent issue's `updatedAt` and sub-issue summary.
Later runs skip the scan while those inputs match, and any change to `HEAD`,
`Roadmap details`'s body, or the parent invalidates the cache. Losing
`target/gaps-wait.json` costs one scan and nothing else.

A milestone never waits for its parent to be written. When that milestone, or
the one after it, has no issue that names it in a `Milestone:` line, open or
closed, the planner has a drafter write one, before it checks the worker slots.
The drafter runs on `claude-opus-5-6` at `high` through `claudeAgent` as its
primary, because every sub-issue builds on the parent. The planner checks
`to11y rate_limit_status` first (`--harness claude-code`, scope `all`) and falls
back to `gemini-4-neon` at `xhigh` on `antigravity_jg` (profile `t3-4ffd12`,
scope `gemini`) and then `antigravity` (profile `t3-ac0a3d`, scope `gemini`)
when a target is confirmed blocked (by the same rule as [Dispatch](#dispatch),
including a stale reading with `local_activity_since: false`, `"blocked":
true`, and a future `depleted_until` in `last_known.scopes`) or fails. When
`to11y` can't say whether a target is blocked, the planner also skips it if T3
Code's latest failed thread for that provider and model hit a usage limit that
hasn't reset yet. It calls `orchestrator_capabilities` before its first
delegation, and delegates each missing draft one at a time with `delegate_task`
in `async` mode, because `wait` mode is capped at 45 seconds. It then ends its
turn without polling to wait for the completion wakeup before checking
`task_status` and continuing or falling back. If T3 Code hasn't started the
drafter when a check scheduled for 5 minutes later looks, the planner cancels it
and falls back. A draft has `answer-needed` and no `auto:*` label, so nothing
claims it or plans under it, and the roadmap lists it under what waits on the
owner. Its decisions separate what it chose from what needs the owner's answer.
Once the owner labels it and removes `answer-needed`, the planner files
sub-issues under it. Until then, the planner says which milestone waits on the
owner, and stops. No program closes a parent, because closing it is the owner's
acceptance of the milestone.

The order of the milestones in `harness/journey.toml` is the order of the work.

### Triage

Runs at the triage time, after the nightly job has written the roadmap. Its
inbox is the open issues with no parent and no `auto:*`, `answer-needed`,
`land-needed`, or `in-progress` label, apart from the ones `xtask` writes. It
paginates every page of open issues so the oldest issues and `Roadmap details`
are never truncated. An issue labeled `action-needed` stays in it. `Roadmap
details` lists nearly the same issues under "To label or close". An agent that
finds other work files it this way, so the inbox grows with every review.

The task reads each issue's structured body, author, timestamp, and comments
against `origin/main`, and closes it only with proof. It classifies
`action-needed` issues and parents (issues with sub-issues or a `Milestone:`
line) before checking fixed or covered, and never closes either, because only
the owner closes those. It closes one as completed when its definition of done
already holds, and names the commit. It closes one as a duplicate when another
open issue has the same goal, after verifying owner attribution and dates to
copy the owner's decisions to the issue that stays; if the surviving issue is
`action-needed` and lacks `## Touches`, it defers duplicate closure and lists
the issue under `To answer`. Before each close, it rechecks that the issue is
still in its inbox, has no `action-needed`, has no sub-issues, and has no
`Milestone:` line. It never adds or removes a label, and never works an issue.

It says what each of the rest needs in one comment on `Roadmap details`: to
label, to answer, waiting, or after v0.1.0, each with one line of reason, and
the most urgent first. The `action-needed` issues come first, above all of
these. The comment also lists the open parents whose sub-issues are all closed,
labeled or not, because closing a parent is the owner's. Before publishing,
triage checks that `Roadmap` is open to detect roadmap shutdown, checks every
API call's exit status, verifies the repository owner's login alongside the
`<!-- triage -->` marker before replacing the comment, and stops without
editing or posting if an API call fails or more than one owner-authored triage
comment matches.

The comment stays at 65,000 bytes or fewer, because GitHub gives 65,536
characters as its limit. When it would be longer, it leaves out the last issues
of the "after v0.1.0" group, then of the waiting ones, then of the ones to
label, and says in each group how many it left out, noting that `Roadmap
details` holds the previous nightly snapshot. It never leaves out an owner
action, a question, or a parent ready to close. If the comment is still over
65,000 bytes, triage compacts `Closed:` and those protected lines without
dropping any of them, and stops without publishing if it still won't fit.

Triage also runs `to11y rate_limit_status` for every `(harness, profile)`
target that `dispatcher.md`, `worker.md`, and `planner.md` name (`antigravity`
with `t3-4ffd12`, `antigravity` with `t3-ac0a3d`, and `claude-code`). Under the
owner's actions, the comment flags a target only when its check exits 1 (the
check fails, including an unknown profile, which `to11y` reports on exit 1
rather than exit 2), exits 2 (which means `to11y` rejects the command line,
such as an unknown harness name or option), or returns a `stale` entry (on
exit 0 or 3) whose `stale.reason` is `sign_in_refused`, `not_signed_in`,
`failed`, or starts with `keyring_`. It ignores any other stale reason, in
particular `stale.reason == "sign_in_expired"` on isolated T3 Antigravity
profiles, because Antigravity refreshes its own token on the next turn. On
exit 1, triage directs the owner to check profile configuration (and sign-in)
without quoting raw `to11y` output. Until the owner fixes a check that exits 1
or 2, no `to11y` result skips that target while it is blocked. For a flagged
`stale` result, the dispatcher, planner, and workers can still skip that target
while its last known block holds, by the same rule as [Dispatch](#dispatch)
(`local_activity_since: false`, and `"blocked": true` with a future
`depleted_until` for the target's scope in `last_known.scopes`). That result
doesn't skip it for new blocks, after local activity, or once that window
passes. The comment names no raw `to11y` output, usage figure, plan, or reset
time.

### Worker

1. Claim the issue with the `xtask` of `main`, which it builds in a temporary
   directory. `next` runs that `xtask` too, so both follow the same rules when
   the issue's branch is older. The compatibility `--thread` exit-2 rebase
   fallback for older checkouts applies only after winning the claim (`status`,
   `hand-over`, or `prepare`), never to `claim` itself.
2. Read the issue, the sentences it names, and the base scores.
3. Write the check, and record it failing.
4. Make the smallest change that passes.
5. Tidy what it changed: one copy of each thing, and nothing left unused.
6. On Linux, push and run `cargo xtask gate --sandbox`, run `cargo xtask
   journey <step>` for any changed script under `harness/journey/` before the
   review, and run the bench on the Linux machine if a budget can be affected.
   When the gate says the spec count is level, add a `Hill: none, <reason>`
   line to the PR body before `hand-over`, unless the journey or a budget
   rises.
7. If a floor failed, or no count rose and the PR has no `Hill: none` line,
   revert and try again, within the attempt limit. Past the limit, park the
   issue.
8. Get a review, within the round limit, from the first reviewer that isn't
   blocked, delegating asynchronously (`mode: "async"`, omitting `timeoutMs`),
   following the returned `next` instruction, and never counting a
   still-running or timed-out review as failed.
9. Open the PR. `xtask/gate` is its only check, which only the proof of its
   merge or its `prepare` posts, and no bot reviews the repository, so the
   worker waits for neither.
10. Hand the PR over with `cargo xtask hand-over` if the issue has `auto:merge`
    and no `auto:pr` (`auto:pr` takes precedence over `auto:merge`, which
    `xtask/src/accepts.rs` enforces too). It fails a PR that the worker still
    has to fix, or that waits for the owner. The [refresh](#refresh) proves and
    merges a PR that was handed over, so the worker doesn't wait for the merge,
    and frees its slot. On any other PR, run `prepare`, as a background command
    with the harness's longest limit, because a wait for the slot can take an
    hour. The worker waits without polling, reading already-finished output
    immediately, passing `{"taskIds": ["<id>"]}` to `t3_background_wait` and
    checking registration when available, and falling back to native background
    completion on registration failure, as `worker.md` says. On `prepare` exit
    0, an open PR (whether proven or awaiting the owner to arm auto-merge) is
    parked with that outcome and has `in-progress` swapped for `land-needed`,
    including on an `auto:merge` issue. If the PR merged already, the worker
    confirms that the issue closed and lost `in-progress`. If the harness stops
    the command all the same, the worker starts it again, and the new command
    waits for a `prepare` that goes on without it, as the
    [Merge sequence](#merge-sequence) says.
11. Remove the worktree and its local branch with `cargo xtask remove`, after
    handing the PR over, or after parking an open PR's issue with `land-needed`
    because `prepare` passed.

A worker that another issue blocks, and not a question for the owner, files
that issue if it doesn't exist, and adds `Blocked by` to its own. It parks
its status and removes `in-progress`, with no `answer-needed`. The issue is
Blocked, and the first dispatch after the other issue closes continues it on
its branch. The planner gives the blocker a label if it has none, as
[Planning](#planning) says.

A worker on a Mac does steps 1 to 5 and 8, with the checks that run there,
because the gate needs Linux, KVM, and systemd. Those checks include `cargo
xtask journey <step>` for journey steps 1 to 7, 24, and 25, which pass on macOS
so far, and it leaves the others to Linux. It then opens the PR with its proof,
its review, and any outstanding Linux checks (including each changed
`harness/journey/` step, whether or not it ran on the Mac), parks its status
comment noting those checks for the Linux handoff, removes `host:macos` and
`in-progress`, and removes its worktree as step 11 does. The issue is Available
on its branch, so the next dispatch on Linux starts a worker that takes it
over, runs any outstanding journey checks and the gate, and hands over or
prepares the PR. That worker keeps the Mac's proof, as AGENTS.md says. Only the
gate on Linux decides a merge, so no merge slot spans machines.

A worker runs its gate, and its focused test runs, in a disposable sandbox, so
that it waits for a place on the Linux machine only when no sandbox can run its
check. `cargo xtask gate --sandbox` runs the gate there, and `cargo xtask run
--sandbox <command>` runs `cargo xtask run <command>` there. Neither takes a
place, a lock, or a target directory on the Linux machine. The sandbox is a VM
on the owner's second Linux machine, if there is one, and otherwise one on
boat.dev, whose starts each day are limited.

The second machine is somebody's desktop, so a check there must never be
noticeable:

- Its SSH name is in the file `sandbox-host` in the shared `xtask` directory.
  Without that file, there is no second machine. The name goes in no commit,
  issue, or PR, so no message of `xtask` holds it.
- `xtask` sends `harness/sandbox/vm.sh` over SSH, which runs the VM under QEMU
  and KVM as a normal user. Nothing is installed there. Everything it writes is
  in one directory, `~/agent-plus-checks`: the warm disk, the cloud image that
  the warm disk is made from, the key that opens the VM, and `pasta`. It
  downloads the image and `pasta` once, and checks each against a pinned hash.
- One VM runs at a time, with 6 virtual CPUs and 8 GiB of memory. QEMU runs in
  a systemd user scope with a limit of 9 GiB of memory and no swap, a time
  limit, an idle CPU weight, and the lowest disk weight, beside the slices that
  hold the desktop. A disk with no I/O scheduler, as NVMe usually has, ignores
  the weight, so the scope also gets at most 400 MB and 20,000 operations a
  second each way. When memory runs out, the kernel kills the VM first.
- No VM starts with less than 10 GiB of memory available, or less than 100 GiB
  of disk free. The VM's disk holds at most 48 GiB, and the directory has at
  most two of them, so all its files stay under 100 GiB.
- A check gets an overlay of the warm disk. QEMU deletes the overlay's name as
  it opens it, so the overlay goes when QEMU ends, however it ends. When the
  command is stopped, or the connection is lost, the script hears no more from
  `xtask`, and stops the VM within a minute.
- The VM gets no directory, secret, SSH agent, or token of either machine. QEMU
  runs in a network namespace that `pasta` connects to the internet, where
  every private range, every network and address of the second machine, and the
  address that its router has on the internet are unreachable. Nothing in the
  guest can change that. The script asks Cloudflare for the router's address.
- `~/agent-plus-checks/checks off` on the second machine turns this off, and
  stops a running check. `~/agent-plus-checks/checks on` turns it on again.
- When the second machine is busy, off, full, or unreachable, has no warm disk
  that the setup script at `HEAD` set up, or loses the VM before the command
  ends, `xtask` says why on stderr, and goes on to boat.dev. The next command
  tries the second machine again, because the try takes seconds.

On boat.dev, the sandbox belongs to the account that `boat`, the service's CLI,
is signed in to on the Linux machine. What follows holds for both places,
except where it names boat.dev, a fork, or `boat`:

- The sandbox tests the commit at `HEAD`. The command refuses a worktree with
  changes, or a `HEAD` that GitHub doesn't have, with exit 2, so the worker
  pushes first. The sandbox fetches the commits of `HEAD` and `origin/main`
  from GitHub. The repository is public, so the fetch needs no secret.
- The sandbox is a fork of the warm sandbox, a stopped one that holds the
  toolchain, a clone of the repository, and the target directory of a gate
  that passed on `main`. A fork is ready in seconds, whatever its disk
  holds, so the gate there builds only what changed since. Every build in
  either one runs with `CARGO_INCREMENTAL=0`, because rustc can crash on an
  incremental cache that a fork gets from the warm sandbox, and can fail to
  write one in a fork. Only an error that can pass, such as a busy service, a
  lost connection, or a warm sandbox replaced by the nightly job, is tried
  again, up to the
  [tries](#isolation-and-limits), and each try looks for the warm sandbox
  again. An error that a retry can't fix, such as a refused sign-in, payment,
  plan, or permission, falls back after one try.
- A fork starts with its home directory on `ascii-lazyfs`, a file system that
  loads files as they are read. Once it has loaded them all, boat.dev moves
  that mount away, and the home directory is on the fork's disk. A process
  from before the move keeps the old mount, and what it does to a file during
  the move can fail. So neither the checkout nor the command starts until the
  home directory is on the disk, which takes one to two minutes as a rule, and
  has a [limit](#isolation-and-limits).
- The fork gets none of the account's stored secrets. It takes no snapshots,
  so it is erased when it stops, and it stops at the end of its
  [lifetime](#isolation-and-limits).
- The command prints what the command in the sandbox prints, as it prints
  it, each line on its own stream, and exits with its status. So `gate
  --sandbox` prints the gate's own result lines. The command there gets the
  [sandbox command timeout](#isolation-and-limits), which
  `XTASK_SANDBOX_TIMEOUT_SECONDS` replaces, and fails when it runs out. Every
  call to `boat` has a time limit of its own, and when a command in a fork
  stays silent for 3 minutes, `xtask` probes the fork so a service or
  sandbox that stops answering falls back within 5 minutes, while a command
  that the gate itself keeps busy still gets the sandbox command timeout.
- The command deletes the sandbox when the command there ends. When the
  command is stopped, however it is stopped, a guard in a session of its own,
  as a merge's supervisor is, deletes the sandbox. If the machine stops as
  well, the sandbox's lifetime ends it.
- While a fork is active, `xtask` writes its metadata (fork id, command,
  commit, PID, and start time) as JSON to `sandbox-fork-<pid>.json` in the
  shared `xtask` directory, so operators and tools can inspect live runs with
  `boat history` even when the command's output is buffered. It removes the
  file when the command exits, and the guard removes it if `xtask` is killed.
- When each `--sandbox` or `--sandbox-only` command finishes, `xtask` appends
  one JSON line to `sandbox.log` in the shared `xtask` directory. Each record
  holds `on` (where the command ran: `vm`, `boat.dev`, or `here`, or `nowhere`
  when `--sandbox-only` kept it from running here), `fork` (the last
  fork id made, or `null` if none), `command` (the `xtask`
  arguments as an array), `commit` (`HEAD`), and `started` (UTC timestamp,
  `YYYY-MM-DDTHH:MM:SSZ`). It also holds `duration_ms` (elapsed
  milliseconds), `exit` (`xtask`'s exit status), `fallback` (whether it ran
  here), and `reason` (why it ran in none of the places before that one, or
  `null` when it ran in the first that there is). Commands
  refused before trying a sandbox, or killed before they finish, write no
  record. Lines aren't trimmed. A write that fails says so on stderr, and
  the command still exits with its status.
- When no sandbox gives an exit status, the command says why on stderr, and
  runs on the Linux machine as it would without `--sandbox`, so the worker
  waits for a place as before. That happens when `boat` is missing or isn't
  signed in, when there is no warm sandbox, when the warm sandbox wasn't set
  up with the script in `harness/sandbox/` at `HEAD`, when the guard can't
  start, when a call to `boat` times out, when forking fails, when the
  fork's home directory isn't on its disk by the limit, when the fork can't
  check out `HEAD`, or when the sandbox is lost before its command ends. The
  nightly job labels the warm sandbox with the blob id of the script that set
  it up, and a warm sandbox with no label counts as set up with another. After
  a fallback, each `--sandbox` command in the repository skips boat.dev for
  the next 30 minutes, and says on stderr why and since when. The first
  command after that tries it again. A fallback for the setup script
  starts no such wait, because only commands at a `HEAD` with another script
  would skip boat.dev for it.
- A command that `cargo xtask run` starts on Linux, with `--sandbox` or
  without, can't gain privileges: it has `no_new_privs` set, so `sudo` and
  every other setuid program stay the caller. A script that is harmless in a
  sandbox can change the Linux machine when it falls back, and `sudo` there
  needs no password. The same holds in a sandbox, so a script that needs root
  fails there too, and not only after a fallback. This stops an accident, and
  isn't a boundary, because a program can still ask a service that has root,
  such as Docker, to act for it. The gate's own tests start without the
  flag, because some of them check that `ap` sets it.
- For a command that needs root, use `cargo xtask run --sandbox-only
  <command>`. It runs the command itself in the sandbox's clone, not under
  `cargo xtask run`, so it can use `sudo` there. When no sandbox gives an exit
  status, it says why on stderr, and exits 2. It never runs on the Linux
  machine, and adding `--sandbox` doesn't change that. It tries boat.dev even
  in the 30 minutes after a fallback, because it has nowhere else to run.
- `xtask` runs `boat` with its automatic update turned off, because a worker
  installs nothing on the machine.

The nightly job makes the warm sandbox again each night, from a fresh
sandbox, so that the target directory doesn't grow from fork to fork. That
sandbox gets none of the account's stored secrets either, so the warm sandbox
holds none. The job sets it up with the script in `harness/sandbox/` (which
clears apt caches after installing packages), and runs the gate there on
`main`. Once that gate passes, it trims disposable test scratch directories
and non-cache leftovers from `target/` while keeping compiled Cargo build
directories, `target/guest/`, and `target/tmp/t2-cache/`, then stops the
sandbox. Once the stop has finished its snapshot, it makes it the warm
sandbox, and deletes the one before, and what an earlier run left. It
deletes only sandboxes made before its own that have stopped or failed, so a
build still running at the same time keeps its sandbox, and of two that pass
together, the later one stays warm. When the gate fails, the warm sandbox
from before stays, and the report names the failure.
A stopped sandbox keeps its disk for at least 14 days, so a missed night
costs only a colder target, unless the setup script changed. The warm
sandbox is a cache, as a target directory is, so losing it costs time and
nothing else.

The job makes the second machine's warm disk again at the same time, with the
same script, from a fresh copy of the cloud image. The new disk replaces the one
before only once the gate has passed on it. The script's blob id is in the
disk's name.

`cargo xtask warm` makes the warm sandbox and the warm disk again in the same
way, at any time, at `origin/main` once it fetches `main`, with the setup
script there, so that a change to the script needn't wait for the nightly job.
It runs only these two builds, and takes no place, lock, or target directory
here.

A gate in a sandbox is the worker's own check before it opens a PR. It is
never proof for `merge`, `prepare`, or `land`, which run their own gate on
the Linux machine as before, so the merge gate doesn't change. The sandbox
holds no GitHub token, so nothing in it can push, post a status, or merge, and
nothing it prints reaches the ledger. A bench never runs there, because the
budgets are measured on the Linux machine. A PR whose proof ran in a sandbox
says so, and which one, as `sandbox.log` does, because that is another host:
Ubuntu 24.04, on ext4, under nested KVM.

Model selection escalates in a fixed order: improve the brief, raise the
effort, then change the model. Reviewers use a different provider from the
worker when one is available: a worker reads `inheritedProviderInstanceId`
from `orchestrator_capabilities` and follows the reviewer chain for its
provider in `harness/tasks/worker.md` (an Antigravity worker tries
`claudeAgent`, then the other Antigravity provider with `claude-opus-5-5` and
then `gemini-4-neon`, then its own Antigravity provider with `claude-opus-5-5`
and then `gemini-4-neon`; a `claudeAgent` worker tries `antigravity_jg`, then
`antigravity`, then `claudeAgent`). Workers delegate reviews with `mode` set to
`async` (omitting `timeoutMs`), follow the returned `next` instruction, and
never count a still-running or timed-out review as failed. Before it asks a
reviewer, a worker checks that target's harness, profile, and scope with
`to11y rate_limit_status`, using the same confirmed-blocked rule as
[Dispatch](#dispatch) (including a stale reading with `local_activity_since:
false`, `"blocked": true`, and a future `depleted_until` in
`last_known.scopes`), and skips it while it is confirmed blocked. Antigravity
`to11y` profile names (`t3-4ffd12`, `t3-ac0a3d` on Linux) are host-specific and
validated per host: an unknown profile exits 1, which confirms no block. On
macOS, Antigravity profiles share one Keychain account, so separate `--profile`
names there do not represent independent quotas (a confirmed block on one
profile applies to the other too). On any other stale result or non-blocking
error it skips the reviewer only when T3 Code's latest failed thread for that
provider and model hit a usage limit that hasn't reset yet. It goes on to the
next reviewer only if delegation fails, the finished review returns an error, or
T3 Code hasn't started the review when a check scheduled for 5 minutes later
looks. The PR names a skipped reviewer, one that never started, and one it
couldn't check because nothing confirmed a block, and nothing else about a
limit, so no usage figure, plan, reset time, profile list, or raw error reaches
GitHub. When nothing confirmed a block, it never says the reviewer was blocked.

### Merge sequence

Only one merge runs at a time, under an exclusive lock on a file in the shared
git directory. The kernel releases the lock when the process exits, so a killed
merge can't keep the slot.

A worker hands its PR over, and the [refresh](#refresh) runs `merge` for it. An
agent or the owner can still run `merge` by hand, and it queues as below.

The slot is a queue. `merge`, `prepare`, `land`, and the refresh get it in the
order they began to wait for it. Each waiter takes the next number, a file it
locks in the same directory, and waits until no lower number is locked, so
only the first in the queue waits on the slot itself. The file names the
command, its PR, and the thread it was given, so the merge in the slot can
read who waits, in order. A waiter that is killed loses its number, and holds
no one up.

`cargo xtask merge` runs every step. `cargo xtask prepare` stops before the
squash, and leaves the owner a complete PR to merge with any button. `cargo
xtask land` follows `prepare`'s rules, and goes on through the squash. Only
these three commands post a green `xtask/gate`, so green means complete.

The checkout that a command starts from doesn't judge the PR, so it can be any
branch, with any changes. Before `merge` or `prepare` joins the queue for the
merge slot, it builds the xtask of the `main` that step 1 fetched, in a worktree
of its own. Once a command holds the slot, it reads where `main` is, and builds
that xtask unless a copy built for that `main` is kept, as when `main` hasn't
moved. It runs the sequence again in that xtask, which reads the PR and fetches
again, and builds again if `main` has moved by then. Before the command lets the
slot go to run that xtask, it takes a second lock, its turn, and keeps it until
that xtask ends. Another merge, or a refresh, that gets the slot during a turn
lets it go, and waits for the turn to end, so the command keeps its place from
the slot to its proof. The one that waits keeps its number, so it is still first
once the turn ends. What takes the slot ahead in a turn, as the xtask of `main`
does, takes no number. Nothing that a merge starts inherits the slot or the
turn, except `gh pr merge`, which keeps the slot. The rebase and the proof run
in another worktree, whose path is padded to 160 bytes. That is longer than a
worker's worktree, and shorter than a `#!` line may be, so a check that passes
only in a short path fails here too.

These worktrees, and the tree the bench builds its base in, are kept in the
system's temp directory, or in `/var/tmp` when only that one is on a disk,
because each build's output takes gigabytes. They stay outside the checkout,
because Cargo reads `.cargo/config.toml` from every parent directory. A run
holds a lock on a file beside its tree. Each of the three commands removes
each tree of the repository whose lock no live run holds, which is what a
killed run leaves, in either place. It does so before it joins the queue,
and again once the xtask of `main` has ended and it has let the turn go,
which removes the tree of that xtask's proof. So it removes none under the
slot, except in a refresh's turn.

A proof keeps what Cargo built for the next proof, in the same place, so the
next one compiles no crate from a registry again. When a tree goes, its
`target/` moves to one directory of the repository there, unless another
tree's is there already. A merge moves it before it lets the turn go, so the
next proof takes it. Only the directories that Cargo builds in, which
hold its lock file, move, and only while they hold 10 GB or less, because
Cargo never removes what it built. The next tree takes that directory before
it checks out its files. So each file is newer than what Cargo built, and
Cargo builds each crate of the workspace again. It trusts a crate from a
registry or git by its version and checksum, not by the time of its files,
and marks a crate built only once it is, so a killed proof leaves the next
one only what Cargo finished. A proof whose bench passed also keeps the
candidate `ap` there, named by the tree of its head with the record, which a
squash gives `main`. A bench takes its base's `ap` from there when a proof
built it, and builds it otherwise. The newest 8 are kept.

A PR that changes `xtask/` outside `xtask/tests/` is proven twice, except an
exact revert under `prepare` or `land`, as step 4 says. `main`'s xtask proves
it, so that it can't pass by changing its judge. The xtask of its rebased tree
proves it too, through its `prove` command, so that the record says what `main`
will measure after the merge. It must pass both, and its record is its own
xtask's. Merging accepts what either accepts, and the comment marks what only
`main`'s accepts. The second proof keeps the place of the first, unless the
first ran a bench, which gives the place up. A PR that changes a file xtask
reads together with the code that reads it, or how `prove` is called, still has
to be staged: teach the reader first, and change the file in a later PR.

1. `merge` refuses a PR whose issue has `auto:pr` or lacks `auto:merge`
   (`auto:pr` takes precedence). All three commands refuse a PR that comes from
   a fork, doesn't close exactly one issue, doesn't target `main`, or has
   changes requested. `merge` and `prepare` refuse a thread that doesn't hold
   the issue's live claim.
   `merge` and `prepare` then fetch `main` and the branch into refs of their
   own, with no tags and no maintenance, so that the fetch takes no lock the
   merge in the slot needs. They compare `main` with the tree that merging the
   branch into it makes, and fail a PR that step 4 would fail before its gate,
   with the words step 4 uses, and post `failure` on the branch's head. The
   xtask that starts a command can be any, so this only saves a wait. `main`'s
   xtask checks again in step 4, and decides. If that comparison finds that the
   PR [waits for the owner](#what-waits-for-the-owner), and the tip of its
   branch isn't a record, `prepare` with `--thread`, as a worker runs it, stops
   here, and exits 0. It comments on the PR with each reason under "Merging this
   PR at `<head>` accepts:", unless the newest such list says that already, and
   says there that the PR isn't proven yet. If the owner armed the PR before
   that list, as one the refresh handed back, and the list says more than they
   approved, it turns auto-merge off, so that arming it again approves the list.
   It takes no slot, runs no proof, and posts no status. A green would be gone
   by the time the owner arms the PR, because `main` moves, so the
   [refresh](#refresh) proves it then, once. A tip that is a record was proven,
   and may be green, so a shorter list would leave that green for the owner to
   arm, and `prepare` proves it again. Without `--thread`, as the refresh, the
   nightly job, and the owner run it, `prepare` proves a PR that waits.
2. Take the merge slot, and read the PR again. If another run holds the slot,
   or waits for it first, the command first says that it waits for it, and
   posts that on the PR, so a queue doesn't look like a hang. If it waited,
   and then refuses the PR, it posts `failure` with why.
3. Fetch `main`, rebase the branch onto it, and drop any ledger record an
   earlier attempt left at the tip. A PR that changes what the compositor is
   built from pins its own layer, so when another such PR merges while it
   waits, both changed the compositor's tables in `guest/os/pin.toml`, one
   for each architecture. Where nothing else conflicts, and at most one side
   changed the pin outside those tables, the rebase takes `main`'s, keeps one
   that only the branch adds, and skips a commit that only pinned the
   branch's layer. Then, if the rebased tree pins the compositor's layer, the
   command runs the check that the layer holds the compositor built here,
   waiting for a place as a proof does. When the check fails, the command
   publishes the layer again for each architecture it is pinned for, so the
   worker needn't:
   - It pushes the rebased head to the PR's branch, with a lease on the head
     it fetched, because the layer's build fetches it from GitHub. The PR
     shows that head from then on.
   - In the repository whose releases the pin names, it names that head in
     `os/source.txt` on `main`, and copies the head's scripts in `guest/os/`
     to `os/`, so that they build the layer. It pushes that with a tag for
     each architecture, all of the layer's next version, which start the
     builds. If an earlier run did that already, it takes that run's tags.
   - Once the builds have passed, it pins each release's layer, with the
     `sources` that the check named, in a commit above the rebased head, and
     pushes that.

   The timeout doesn't stop while the builds run, so a build that takes
   longer stops the command. The next run goes on from what this one pushed.
   It waits for the same builds if its rebase left the head as it was, and
   publishes nothing once the pin is pushed. A build that fails stops the
   command, which links it. Rerun that build, and run the command again.
4. Post `pending` on the branch's current head. Run the gate on the rebased
   head, the journey without `spend` steps if
   [something it reads changed](#journey), and the bench if a budget can be
   affected. The gate runs no test when only paths that no test reads differ
   between the commit that holds the base's record and the rebased head:
   `AGENTS.md`, `harness/tasks/`, and `.github/`, which `UNTESTED` in
   `accepts.rs` lists. It still runs the floors, the `docs` check, the lint,
   and the spec checks that need no test result, and says why on stderr. The
   record then keeps that record's spec counts, and says `tested = false`. If
   the PR changes `xtask/` outside `xtask/tests/`, its own xtask then runs
   them too, except for an exact revert under `prepare` or `land`. The xtask
   that such a revert puts back may not know `prove`, so only `main`'s proves
   it and gives its record, and the comment in step 6 says so. A lowered count
   fails `merge`, and passes `prepare`. So does a PR that
   [waits for the owner](#what-waits-for-the-owner), and `merge` fails it
   before the gate runs. A PR for whose promises SPEC.md has no
   [room](#budgets) fails there too, and under `prepare`. So does a PR with no
   `Hill: none, <reason>` line, if its `Hill:` line gives no reason, or if it
   changes only paths that no count comes from: those that no test reads,
   `HARNESS.md`, and `xtask/tests/`. An exact revert under
   `prepare` skips the bench, because its base may be what doesn't build. If the
   rebase or this proof fails, the command posts `failure` on the branch's
   current head and pushes nothing more.
5. Read the PR again, and stop if it would now be refused or `main` has moved.
   Commit the ledger record, whose `commit` is the gated head and whose `base`
   is the `main` it was tested on. Verify that the new head differs from the
   gated head only by that record, and push with `--force-with-lease`.
6. If the PR waits for the owner, a count fell, or the PR is an exact revert,
   comment on the PR naming what merging accepts. If the PR's auto-merge is
   armed, and the comment names what the owner's approval doesn't cover, as
   [Refresh](#refresh) says, turn auto-merge off. Write the PR's `## Score`
   section, as `spec 412 -> 417 of 812, journey 7 of 19, budgets 4 of 5`: the
   proven promises of the base's record, and then the new record's proven
   promises, promises, passing steps, steps, and budgets met, out of those
   with a target. The section runs from its heading to the next `#` or `##`
   heading, the `<details>` fold, or a line that a program reads: a `Hill:`,
   `Budget reason:`, or `Owner action:` line, or one with a word that makes
   GitHub close the issue after it, as in `Closes #123`. A line in a fenced
   code block neither ends a section nor counts as a heading, unless nothing
   closes that fence. The score replaces what is there, and a body without the
   section gets it after the `## Change` section, or at its end, and no other
   line changes. If the body on GitHub was edited after the proof read it, apart
   from the Score the merge writes, the merge refuses the PR without editing the
   body or posting green. A proof that fails leaves the body as it was. Post
   `xtask/gate` on the new head.
   `prepare` stops here, and so does `land` if merging would accept something,
   so the owner reads it.
7. Squash-merge with `--match-head-commit`, and delete the branch. If
   `gh pr merge` fails, read the PR's state, trying once more two seconds later
   if that read fails. When GitHub already merged the PR, as when deleting the
   branch fails after the squash, treat the PR as merged and go on, alone or in
   a batch. Remove `in-progress` from the issue that the PR closes, because no
   agent holds it once the PR merged. Then close the issue as completed, in
   case GitHub didn't, because no worker waits to see it. A failure there fails
   nothing, since the PR merged all the same, so the merge says on stderr what
   it left. Release the slot.

A `merge` that holds the slot proves the first 3 queued merges with its own
PR, as one batch, so a batch holds 4 PRs at most. It reads the queue in order,
and passes over each `prepare`, `land`, and refresh in it. With `--batch`, the
PRs it names stand in for the queue, with no thread, as when the refresh merges
those that were handed over. Once step 3 has
rebased its own PR onto `main`, it decides on each queued merge as that
merge's own run would, with that run's thread, and rebases it onto the PR
before it in the batch. A PR joins the batch only if, on that level:

- it rebases, once any record an earlier attempt left at its tip is dropped,
- it doesn't [wait for the owner](#what-waits-for-the-owner), SPEC.md has
  [room for its promises](#budgets), and its `Hill:` line passes, as step 4
  checks before the gate,
- it doesn't change `xtask/` outside `xtask/tests/`, since it is proven twice,
- no PR before it closes the issue that it closes,
- it isn't the second PR of the batch that changes what the journey reads, or
  the second that can change a budget, and
- no batch split at the head that it shows.

A PR that doesn't join keeps its place in the queue, and the merge says why on
stderr. The merge leads a batch only if its own PR could join one, and proves
its PR alone when no queued merge joins.

The batch runs one proof, on the top PR's rebased head, and the layer check
runs there too. The proof judges each PR's counts against the level below it,
which is `main` with the PRs before it. The journey and the bench run once, on
the top, and count for the PR that changed what they read, and for each PR
above it. While the batch proves them, each other PR shows `Proving: in PR 5's
batch`.

Once the proof passes, the batch merges each PR in queue order, with steps 5
to 7. Each PR after the first is rebased onto the squash that merged the PR
before it, and its tree must then differ from its level only by the records of
the PRs before it. Its record names the batch, as
[Ledger record](#ledger-record) says. If a step fails for a PR, the batch stops
before it, and its own run proves it again. A step that fails for the merge's
own PR fails that PR, as it would alone. Each other PR that the batch didn't
merge shows `Waiting: the merge slot` again. The queued run of a PR that the
batch merged says so, and exits 0. A queued run that stops once its PR has
joined leaves the PR in the batch, which merges it all the same.

The batch splits when its proof fails or stops with an error, when merging one
of its PRs accepts something, or when the compositor's layer needs a new
build, which only a PR's own run publishes. The merge then notes the head of
each other PR, gives each back `Waiting: the merge slot`, and proves its own
PR alone, in the same hold of the slot. Each other PR's own run proves it
alone later, and it joins no batch at that head again.

GitHub can fail a call that it takes a moment later. So once the proof has
passed, each call in steps 5 and 6 that can fail is tried once more, two
seconds later, and a comment that a failed call posted all the same isn't
posted again. The squash in step 7 is tried up to four more times, after 2, 4,
8, and 16 seconds, when GitHub rejects it with `Pull Request is not mergeable`,
`Base branch was modified`, or `the base branch policy prohibits the merge`,
because GitHub can still be working out that the PR can merge after the push
and the status, and the ruleset on `main` may not have seen the status yet.

The description of `xtask/gate` says what the merge waits for, what the proof
is doing, and then how it ended. A merge that doesn't wait posts no `Waiting:`
status:

| When | State | Description |
|---|---|---|
| The PR is handed over | `pending` | `Queued: the refresh merges it in its turn` |
| The merge waits for the merge slot | `pending` | `Waiting: the merge slot` |
| Another merge's batch proves the PR | `pending` | `Proving: in PR 5's batch` |
| That batch ends without merging the PR | `pending` | `Waiting: the merge slot` |
| The merge waits for a place, or for the activity lock | `pending` | `Waiting: a place`, `Waiting: the activity lock` |
| The merge waits for the compositor's layer to build | `pending` | `Waiting: the compositor's layer` |
| A wait during the proof ends | `pending` | What the proof is doing, as `Proving: lint` |
| The proof starts | `pending` | `Proving: lint` |
| The tests, T2, the journey, or a bench starts | `pending` | `Proving: tests`, `Proving: t2`, `Proving: journey`, `Proving: bench` |
| The PR's own xtask starts | `pending` | `Proving: its own xtask` |
| The PR is proven | `success` | The counts, as `spec 417 of 812, journey 7 of 19` |
| A check failed | `failure` | The checks that failed, as `Failed: lint, tests` |
| A check of the PR's own xtask failed | `failure` | As `Failed in its own xtask: journey` |
| The branch doesn't rebase, the PR or `main` changed during the proof, or the merge refuses the PR after it posted a wait | `failure` | Why, in its first 140 characters |
| An error stopped the merge after it posted a `pending` | `failure` | `Stopped by an error` |
| An error stopped it after the proof passed | `failure` | `Proven, then stopped by an error` |
| The merge stopped at the merge timeout | `failure` | `Stopped at the timeout` |

The status goes on the head that GitHub shows for the PR: the fetched head
until the push, and the new head after it. So proving a green PR again turns
it yellow until the proof ends. Before the fetch, a wait reads that head from
GitHub, and posts nothing on a PR that merged or closed. The timeout does the
same. In a GitHub Actions run, each status links to the run. A `pending` or
`failure` that can't be posted is reported, and changes nothing else.

A merge past the merge timeout stops, with every command it started, and
releases the slot. So does a merge whose caller stops before it holds the slot,
as on Ctrl-C. Once it has held the slot, a merge goes on without its caller, to
its verdict or to the timeout, because one that stopped then would wait at the
back of the queue again. A worker's harness can stop the command, and Claude
Code does so by killing each process in the command's session and each process
that descends from the command by parent. So the merge's supervisor runs in a
session of its own, detached from the command's process tree. While such a
merge goes on, the next run of the same command for the PR waits for it, and
proves nothing. It then says what that merge said, and ends as it ended. A
merge that another merge's proof starts, as that proof's tests do, keeps its
supervisor in its caller, so that it ends with that proof. So does a merge that
a refresh runs in its turn, so that nothing it started outlives the turn.
Running a merge again otherwise starts over from the fetch, and so does running
it after a kill at any step. A merge stopped at the timeout posts `failure` on
the head that the PR shows. One whose caller stops it can leave `pending` until
the next proof.
The timeout stops while the command waits for the slot, and while it removes
trees and builds the xtask of `main` before that. It stops too once the xtask
of `main` has ended, while the command removes trees again. It stops while
`main`'s xtask waits to take the slot again, because the slot is let go as
the merge starts that xtask.
The timeout starts again when `main`'s xtask takes the slot, when a batch
splits, and when a PR's own xtask starts its proof, so each proof gets all of
it. The PR's own xtask can't start it again. It stops while a proof waits for a
place, and while `main`'s xtask then waits for a shared hold of the activity
lock, for its gate or to build the PR's own xtask. It starts again once the
proof has both. It also stops while the proof's bench waits to hold the activity
lock alone, because other work holds that lock for as long as it runs, and then
goes on from where it stopped. A PR's own xtask can't stop the timeout either.
It tells `main`'s xtask when its bench waits, and the timeout stops only while
`main`'s xtask also sees, by trying the locks, that a bench waits for work that
shares the activity lock. So its bench's wait behind another bench counts, and
so does any wait it only claims.
A `gh pr merge` that is still running keeps the slot until it finishes, so the
next merge can't start on a `main` that is about to move.

A record is trusted only if its `base` is its squash commit's parent. If `main`
moved before the owner merged, the record is skipped as a floor, and the
nightly report lists that commit under "Not in the ledger". Records from before
`base` existed have none, and are trusted.

`xtask/gate` is the only check. Since 2026-11-09, a ruleset on `main` makes
GitHub enforce it too:

- `xtask/gate` must be green, on a branch that is up to date with `main`.
- Only squash merges are allowed.
- Nobody can bypass it, the owner included.
- Auto-merge is allowed.

So GitHub refuses a merge that has no current `xtask/gate`, whatever button is
pressed. The nightly job still reports any commit on `main` with no ledger
record.

### Refresh

The refresh proves and merges two kinds of PR: those that wait for the owner,
once the owner approves them, and those that their workers
[handed over](#issue-and-status-comment). They take turns when both wait, one
approved PR and then one batch of handed-over ones, and the approved ones go
first.

A PR that waits for the owner is approved when the owner arms auto-merge on
it, or clicks Merge on it while it is behind `main`, which arms auto-merge.
Nothing proves a waiting PR before that, so until then it shows as behind,
or, when a worker's `prepare` found that it waits, with no green.
The approval covers the reasons of the newest "Merging this PR at `<head>`
accepts:" comment that GitHub took before the owner armed auto-merge, since
that is the one they could read, and nothing if there was none. So a comment
that a proof posted after that isn't approved, even when the proof stopped
before it turned auto-merge off. Only a comment by the owner's account counts,
because `prepare` posts as the owner. If that comment changed after the owner
armed auto-merge, the approval covers nothing, because what they read is gone.
The head in that line doesn't count. A count that fell is covered by a fall
at least as big, on any `main`, and a reason is the same whichever xtask
found it.

`cargo xtask refresh` runs on the owner's Linux machine, in a checkout of its
own at `~/agent-plus-refresh`. That checkout is a worktree of the repository
that the workers' worktrees come from, so the refresh and every worker's merge
take one merge slot. A systemd user timer in `harness/refresh/` starts it every
five minutes, and its service moves the checkout to the newest `main` first,
so the refresh runs the `xtask` of `main`. The owner turns the timer on, as
[Owner actions](#owner-actions) says, and no agent installs or starts it. A
refresh that starts while another runs proves nothing, and exits 0. A refresh
that finds no PR to prove only reads GitHub, so it is cheap to run often.

For each PR it goes on to prove or merge, the refresh takes the merge slot.
If another run holds it, the refresh says that it waits for it, and posts that
on a queued PR. Then it takes the slot's turn, and keeps it until it is done
with the PR. With the slot, it reads the PR and its issue again, since another
run can merge the PR while the refresh waits. A PR that is no longer open,
whose auto-merge was turned off, or whose issue lost `land-needed`, or isn't
handed over any more, is left as it is. The refresh says why in one line, proves
and posts nothing for it, and doesn't fail the run for it. The PR's `prepare`
runs in that turn, and takes the slot ahead of every other merge, as the xtask
of `main` does in a merge. The refresh takes the slot back the same way for the
squash. So no merge moves `main` between a PR's proof and its squash. The
refresh lets both go before it proves `main`. A [batch](#merge-sequence) passes
over a refresh in the queue.

The refresh lists the PRs again after each one, so a PR that comes during a run
waits only for those ahead of it, and a run goes on for as long as PRs come. If
it can't list them, it goes on with the PRs it knows. Once a PR had its turn and
still waits, as when it keeps its place by step 6, the run takes no handed-over
PR that it hadn't listed by then, so that it ends, and no such PR goes ahead of
the one that waited longest. It still takes each approved PR that comes later,
in its turn. A run tries each PR once, unless the PR stopped waiting, and
then came to wait again.

It merges the handed-over PRs in the order they were handed over:

- Once it has the slot, it lists the PRs again. So a PR that the owner took back
  by then doesn't merge, alone or in a batch, and one that was handed over by
  then can join the batch. A take-back during the proof doesn't stop the merge.
- It runs the checks that `hand-over` ran, because `main`, the PR, or its issue
  can have changed since.
- Then it runs `cargo xtask merge <pr> --batch <pr>,...`, with the next 3
  handed-over PRs, in the PR's turn. When no other one waits, it leaves out
  `--batch`, so that queued merges can join. So the rules of a
  [batch](#merge-sequence) hold, and a handed-over PR merges only when `merge`
  would have merged it.
- If the merge of a batch is stopped, as at the timeout, the refresh proves the
  first PR alone, once, in the same turn, because any of them can be at fault.
- A PR whose proof fails because of the change, as steps 5 and 6 below decide
  it, goes back to a worker. So does one that those checks refuse, that no
  longer closes the issue that handed it over, or that someone closed. The
  refresh removes `in-progress`, parks the status comment with why, and says why
  on the PR once for each head. The issue is then Available on its branch. Any
  other failure keeps the PR's place, and the next run proves it again.
- A PR that has come to wait for the owner, by its diff, its body, or its
  issue's label, is parked as its worker would park it. The refresh runs
  `prepare` with the thread that handed the PR over, posts `Waiting: the owner`
  unless `prepare` proved the PR, and swaps `in-progress` for `land-needed`.
- A run that was stopped after a squash can leave the issue handed over. The
  next run finds the PR merged, and closes the issue.

It proves each approved PR alone, as follows:

1. Find each open PR whose issue has `land-needed` and whose auto-merge is
   armed, oldest first. Every other PR, and its status, is left alone.
2. Prove each one that is behind `main`, or whose head has no `success` from
   `xtask/gate`. First post `pending` as `xtask/gate` on each, saying how many
   PRs are proven before it: `Queued, next`, `Queued, 1 PR ahead`, or
   `Queued, 2 PRs ahead`.
3. Run `cargo xtask prepare <pr> --keep-budgets` for each as its own process.
   When the PR's diff can't affect a budget, or it is an exact revert, it runs
   no bench, and the new record has the bench's results of the newest record on
   `main`, and keeps no reason. Otherwise it keeps the reason and the bench's
   results of the record at the tip of the branch, as a proof leaves it,
   when no commit on `main` since the base of that record can affect a budget.
   If one can, the bench runs, because the results are those of an older `main`,
   and would wind the ledger back. It also runs when the tip is no record, as
   of a PR that a worker's `prepare` didn't prove because it waits for the
   owner, or when the commit that the record measured is gone. The new record
   always has the sizes of the layer and kernel that the rebased tree pins.
4. Once a PR's head has `success`, `refresh` squashes it, if its auto-merge is
   still armed, its head is the one that was proven, it still closes the issue
   this run found it with, and no review requests changes. Any other PR stays
   open. A merge moves `main`, so the PRs after it are checked against the new
   `main`. After the squash, `refresh` removes `land-needed` from the PR and its
   issue, so that it waits for no workflow to do it, and `in-progress` from the
   issue, as a merge does. Then it closes the issue as completed, in case
   GitHub didn't. It tries each of these steps, even when one fails. The PR
   merged all the same, so its row says `merged`, and `refresh` names each
   label or issue left behind on stderr, and exits 1. The next run lists only
   open PRs, so it can't retry them.
   A PR whose proof in this run accepts what the approval doesn't cover isn't
   merged, and it and its issue keep `land-needed`. GitHub merges an armed PR
   once it is green, so its `prepare` turned auto-merge off before posting
   `success`, as the [merge sequence](#merge-sequence) does. The PR has the new
   comment, and the owner approves it by arming the PR again.
5. Try every PR, and exit 1 if any failed. A failed `prepare` posts `failure`
   and says why. GitHub's combined status can still show an older `pending` or
   no status for a moment after `prepare` posts, so when the first read after
   `prepare` sees neither `success` nor `failure`, `refresh` reads again up to
   three times, waiting two seconds between reads. If it still sees neither a
   `success` nor a `failure` on the PR's head, as when `prepare` was killed,
   `refresh` posts `failure` as `Not proven`. It posts nothing if it can't read
   the head's status.
6. A proof that failed only because `main` moved keeps `land-needed`, and the
   next run proves it again. So does a proof that passed and was then stopped,
   as by a GitHub call that failed twice, which `refresh` doesn't take as the
   change's. `prepare` pushes only after the proof passes, or before it when
   it publishes the compositor's layer, so `refresh` takes a head that moved
   during the proof the same way, even when GitHub took no status for it. A
   head that someone else pushed during the proof moved too, and nothing
   proved it. A PR whose head or status `refresh` can't read after
   the proof keeps `land-needed` too. So does one whose check failed, or whose
   proof was stopped, while the [memory ceiling](#isolation-and-limits) that
   the refresh shares with the agents was reached, whatever the kernel killed.
   A failure that `prepare` gave in words came from the PR and git: the branch
   doesn't rebase, or what the PR says changed during the proof. `refresh` takes
   each of those as the change's, and proves nothing on `main` for it. After the
   first failure of any other kind, which is a failed check, `Stopped by an
   error`, `Stopped at the timeout`, or `Not proven`, `refresh` runs its own
   gate on the newest `main`, in a tree of its own. Whether it passes or fails,
   that counts for later failures in the run until `main` moves, as when a PR
   merges. The next failure then proves the newer one. That gate takes its
   [place](#check-tiers) ahead of the queue, and gets the merge timeout once it
   has the place and the activity lock. It is stopped at the timeout, with
   every command it started, and that counts as a `main` that fails. It is
   stopped the same way when the refresh itself stops. So a run where every PR
   is proven pays nothing more. If `main` fails too, the fault is the machine's
   or `main`'s. Then no PR that failed that way on that `main` loses
   `land-needed` or gets a comment, and `refresh` names what failed on stderr,
   and exits 1. Otherwise the failure is the change's. For a failure that is the
   change's, `refresh` removes `land-needed` from the PR and its issue, so the
   dispatcher restarts the issue. It tries each one, even when one fails, and
   names each failure. Then it comments on the PR with the reason, and says the
   issue's label is gone only if it is. It comments once for each head, so a
   later run that fails the same head again posts nothing. Either way auto-merge
   stays armed, so the PR merges once a refresh proves it, without another
   approval, unless the worker's new list says more than the owner approved,
   which turns it off.

Before each proof, `refresh` prints `refresh: proving PR 5 (1 of 2)`, or, for
one that it parks, that the PR waits for the owner now, and why. A proven PR
that stays open says why in a line of its own. The owner reads a run in
`journalctl --user -u agent-plus-refresh`. A run that found a PR ends its output
with a table, with a row per PR: the PR, the verdict (`merged`, `proven`, `waits
for the owner`, or `not proven`), the status description, and how long the proof
took. A run that found none prints nothing.

Each `prepare` and `merge` proves its PRs with the xtask of the `main` it
fetched, as in the [merge sequence](#merge-sequence). So a PR that changes
`xtask/` outside `xtask/tests/` is proven both ways here too, except an exact
revert under `prepare`, which only `main`'s xtask proves. If `main` moves during
a run, the rest are proven on the newer `main`.

### Runner gate

Some faults show only on a GitHub-hosted runner, such as a uid that isn't
1000, an AppArmor rule, a small socket buffer, or a slower machine. Nothing
else runs our tests there.

So `runner-gate.yml` runs `cargo xtask gate` on a GitHub-hosted runner at each
push to `main`. GitHub-hosted x86_64 runners can run the VMM, once a udev rule
opens KVM and a systemd user session is started. The `runner-setup` action in
`.github/actions/` does both first, lets the runner's user map ids in a user
namespace, and installs the ShellCheck release that the sandbox pins. The gate
finds such a fault within one merge of the commit that brought it, and it
blocks no PR. The gate on the owner's machines still decides every merge.

Three jobs run the gate side by side, because `t2` takes longer there than any
other step, and OpenCode's tests take about as long as the rest of `t2`:

- `cargo xtask gate --without-t2` runs every step but `t2`.
- `cargo xtask gate --only-t2 opencode` runs OpenCode's tests.
- `cargo xtask gate --only-t2 --without opencode` runs the rest of `t2`, with
  the tests of any harness added later.

Together they run each step of the gate once, and each test of `t2` once.

Every job in `.github/workflows/` runs on `ubuntu-26.04`, but for the one that
[builds on macOS](#release-archive). Each names its image, and not one such as
`ubuntu-latest`, which GitHub moves to a new release without notice. So a check
there changes only when a PR here changes it. Moving to a newer image is a PR of
its own.

- Each job that runs the gate has a token that can only read. None posts an
  `xtask/gate` status, and none merges or labels anything.
- A cache keeps the crates that cargo downloads, and the dependencies it
  compiles, from one run to the next. Its key names the runner's image,
  `rust-toolchain.toml`, `.cargo/config.toml`, `Cargo.lock`, and each
  `Cargo.toml`. All three jobs restore it. Only the job without `t2` saves one,
  when it found none for its key and its tests built. It keeps nothing but
  cargo's builds, and none of the workspace's own packages, so no test sees an
  earlier run. A run that restores no whole cache deletes any part of one
  first. So a cache that is missing, or that can't be restored or saved, costs
  a cold build and changes no result.
- Each job has a second cache, for the pinned files it downloads. The job
  without `t2` keeps the guest's kernel and its OS layers, and each job with
  `t2` keeps the kernel, the `minimal` layer, and the harnesses it runs. The
  key names their pins. No key names the compositor's pin, and no cache keeps
  its small layer, because it changes several times a day. The files are the
  ones the gate keeps in the shared git directory, which it uses only when they
  match their pins. A job saves them only when it found none for its key and
  its gate passed. So a cache that is missing, or that can't be restored or
  saved, costs a download and changes no result.
- The cache service takes the runner's own token, not the job's, so each job's
  token still can only read. Only these jobs, at `main`, save a cache.
- A newer push replaces a run that is queued, not one that runs.
- The job without `t2` sets `XTASK_PACKAGES_AT_ONCE=6` and
  `RUST_TEST_THREADS=4`. On a runner's 4 vCPUs, `testrun` would default to 2
  parts of 2 threads, which leaves the CPUs idle while waiting tests run; 6
  parts of 4 threads keeps them busy. Each job with `t2` sets only
  `RUST_TEST_THREADS=4`, which leaves `t2` at its 4-CPU cap.
- In each job, the gate gets the merge timeout, because a hang is one of the
  faults it is for. A gate that runs out of time fails. The job has a longer
  limit, for the steps around the gate, and a job that reaches it files no
  issue.
- When the gate fails in any of them, a fourth job files one open issue titled
  `` The gate fails on a GitHub runner at `main` ``, with the commit, a link to
  the run, and each different `fail` line that the three jobs printed, if any.
  While that issue is open, a later failure edits its body to show the newest
  failure and posts no comment. That job runs no code from the repository, and
  it is the only one whose token can write.

### Mac check

The gate on Linux decides every merge, and it can't run a test on macOS, as
[Check tiers](#check-tiers) says. So a test that fails only on macOS would
wait until someone looked.

So a scheduled task on the Mac follows `harness/tasks/macos.md` at the Mac
check time. It moves its checkout to `origin/main`, and runs `cargo test
--workspace --locked --no-fail-fast` and `sh harness/cargo-install.sh` there
through `cargo xtask run`, both inside the Mac check limit. That runs the tests
that [Tests on macOS](#check-tiers) names and checks that the README's macOS
`cargo install` commands build an `ap` that passes journey steps 3 and 4. It
finds a fault by the morning after the commit that brought it, and it blocks no
PR.

- When the task runs in Claude Code, its command sandbox refuses the tests'
  sockets and fails `gh`, so the checkout turns it off in
  `.claude/settings.local.json`. The task stops before the tests when `gh`
  can't reach GitHub. It starts the tests once, and takes its result from that
  run.
- Before the tests start, and never while they run, the task deletes
  `target/debug`, and the guest's programs in
  `target/aarch64-unknown-linux-musl` and `target/t1-guest`, so each run builds
  everything from nothing. Cargo never
  removes the output of an older build, so the checkout would otherwise grow
  each night, until the Mac's free disk fell below the minimum that the
  dispatcher needs to start work. `target/macos.log` stays until the new run
  replaces it, and `target/tmp` stays because the tests replace what they
  leave there.
- The run has the Mac check limit. Its `perl` wrapper checks `setpgrp`, gives
  the outer command timeout at least 60 seconds of headroom past the 60-minute
  alarm, and runs the same `SIGTERM`, 5-second wait, `SIGKILL`, and `waitpid`
  reaping sequence on both `ALRM` and `TERM`. The task waits with
  `t3_background_wait` when available and falls back to the harness's native
  background completion notification otherwise. A run that reaches the limit
  fails.
- When the run fails, the task checks for an open issue titled `` The tests
  fail on macOS at `main` `` by paginating open issues and matching the title
  locally instead of using GitHub search. While that issue is open, a later
  failure adds nothing. Otherwise it files one with `host:macos` and no
  `auto:*` label, naming the commit, the failure kind (timeout, failing or
  hung tests, crashed targets, a failing or hung `harness/cargo-install.sh`,
  setup or runner failure preserving `xtask` exit 2, or build failure), and
  the lines that show how it failed.
- `Touches` resolves package paths from rerun arguments, `Doc-tests`, and
  both `target/debug/build/` and `target/debug/deps/` layouts against
  workspace manifests, and keeps them deduplicated. The body stays at 60,000
  bytes or fewer, under GitHub's limit of 65,536 characters. When it would be
  longer, the task leaves out the last blocks of lines, then the last items,
  and as a final fallback collapses package file paths in `Touches` to
  deduplicated package directories, and says what it left out or collapsed. It
  writes `~` in place of the home directory, and takes out anything that looks
  like a secret.
- The task merges nothing, reverts nothing, comments nothing, and adds no
  other label.

### Nightly job

Runs at the nightly time. The scheduled task runs `cargo xtask nightly`, which
does the following on `main`:

1. Run the bench first, because the remaining tiers are long.
2. Start building the warm sandbox again, as [Worker](#worker) says. The
   build runs on boat.dev while the steps below run here, and takes no
   place, lock, or target directory here. It is the `sandbox` check, which
   fails when the build does, and the job's log says why. In the log, each
   line that a command in the sandbox printed starts with `sandbox: `, so
   that no line reads as one of the job's own. When the build fails, or is
   killed, before its sandbox becomes the warm one, the warm sandbox from
   before stays. A build that fails then deletes the sandbox it made. One
   that is killed leaves it, named `agent-plus-build`, and a later build
   that passes deletes it once it has stopped or failed. A tree without the
   setup script skips the check. The build of the second machine's warm disk
   is the `vm` check, and a line that a command there printed starts with
   `vm: `. It is skipped when there is no second machine, or when that
   machine is busy, off, full, or unreachable, and the log says which.
3. Run the gate with T2, the ignored t1 tests that download from a real
   release, the README's `cargo install` command, the check of each harness's
   channel, T3, the journey, fuzzing, and mutation testing. The
   `cargo-install` check runs `harness/cargo-install.sh`, with a limit of 15
   minutes. The script takes the command from the README's own text, and puts
   the tree in place of the URL. It runs it with a new `CARGO_HOME`, so
   Cargo downloads and builds `ap` from nothing, which is too slow for a
   merge. Then it runs journey steps 3 and 4 on what the command installed.
   T2 and journey steps 8, 19, and 22 test the harnesses at their pins, and
   the channel check runs each of their scripts to test the newest release of
   each. The `mcp` check reads the releases and the dated folders under
   `schema/` of the MCP project's repository. It fails when a version there,
   release candidates included, is newer than every version that the guest's
   MCP server lists, and the job's log names the version and links its
   changelog. When the repository can't be reached, the log says so, and the
   check is skipped. One that answers without those releases or folders fails
   it.

   Before the journey, the job reads the newest record of a Mac's run on
   `main`, as described below, and gives it to step 30. When GitHub can't
   say, the log says why, and the step fails without calling the record
   missing. Neither stops the report.

   These checks run in one [place](#check-tiers), which the job waits for once,
   30 minutes at most. When it gets none by then, the gate fails without
   running, the checks after it are skipped, and the log says that no place was
   free. Nothing is bisected, because that says nothing about the commit.
4. If the gate failed, file an issue, bisect from the newest commit with a
   passing `xtask/nightly` to this one, and open a revert PR for the first bad
   commit. The revert is an exact inverse, apart from keeping the reverted
   ledger record, and is exempt from the removed-check floor under `prepare`.
   After commenting on the issue, the job runs `prepare` on the PR. When it
   passes, the job adds `land-needed` to the issue, so arming the PR lets the
   [refresh](#refresh) prove and merge it; when it fails, the job comments how
   to run it. A later night leaves an issue that says how it ended alone.

   This comes before fuzzing and mutation testing, and a night that bisects
   skips both, because they would use up its time. The next night that mutates
   covers what this one didn't. The bisect and the wait for `prepare` stop at
   the report's share. A bisect stopped there reverts nothing, and its comment
   names the commits that are left. When the wait ends first, a `prepare` that
   has held the merge slot goes on without the job, as the
   [Merge sequence](#merge-sequence) says. The job then adds no `land-needed`,
   and its comment says to run `prepare` again and to add the label once it
   passes.
5. Post the report to one pinned issue. It leads with what needs the owner:
   a verdict that names each failed check, the three scores, the size of
   SPEC.md, what regressed and why, commits not in the ledger, what waits on
   the owner, and the version each harness's channel gave, and whether it is
   ahead of the pin, behind it, or the pinned version. The size is
   `spec_promises`, `spec_general`, and `spec_unproven` from the newest
   record that has all three, each with how much it changed in the 7 days
   before the tested commit: since the newest such record from before
   them, or the oldest in them when there is none. As for the scores, a
   record merged after `main` moved doesn't count. When `spec_general` has
   a target, a second line gives the room under it, and how many days that
   is at the 7 days' pace, to the nearest day and at least 1, or no days
   when it didn't grow. At the target or past it, the line says so. With no
   such record, the report leaves the size out. Then come
   each sentence of SPEC.md added, changed, or removed since the last report,
   under its heading and then its PR, and the changes to AGENTS.md and
   HARNESS.md, under each PR, with a line for each file that names the
   headings whose text changed. A sentence with no mark was added, a changed
   one shows what it was and what it is now, and a removed one says so.
   Under one heading, a commit's removed sentences and its added ones pair up
   in order, and each pair is a change. A marked sentence counts, whitespace
   doesn't, and a commit with no record is named by its commit. What merged
   folds below that, leaving out the PRs named above, with both counts in its
   summary, as in `Merged: 41, 17 of them above`. When it leaves out every
   PR, the summary is a line of its own. Last comes a line with the count of
   checks in each state, which names each check that didn't pass. A section
   with nothing in it is left out. A PR or an issue is named as a link whose
   text is its title, at most once under a heading.
6. Post status `xtask/nightly` on the tested commit. A failure of `mcp` alone
   leaves it green, because no commit caused a new MCP version, and the next
   bisect starts from the newest green commit.
7. If the `sandbox` check has failed on two nights in a row (other than when
   `gate` on `main` also failed for the same reason), ask
   `boat status --check` whether `boat` is signed out. If it is, file an
   `action-needed` issue asking the owner to sign `boat` in again or run
   `boat logout`, unless one is already open. When `boat` is signed in, or
   the check can't tell, the job files no issue, and the report names the
   failed check like any other.
8. Write the [roadmap](#roadmap) and its details, with this run of the
   journey, to the open issues titled `Roadmap` and `Roadmap details`.

**The Mac's record.** A record says what a Mac's run gave for one commit. It
is the status `xtask/mac` on the commit that the Mac tested. A status holds
140 characters, so its link leads to a comment on the same commit, and the
comment's body is the record:

```toml
commit = "984b8834a4930ca75ecdbe29b2b9b1ac14d8872c"
ended = 1798800000
tests = "pass"

[steps]
1 = "pass"
2 = "fail"

[budgets]
boot_ms = 141.2
```

`ended` is when the run ended, in seconds since 1970. `tests` is `pass` or
`fail`, and a step can also be `skip`. `Record` in `xtask/src/mac.rs` both
writes and reads it. A record counts only when the owner's account posted both
the status and the comment, because anyone can comment on a commit. The newest
record is the one on the newest commit that has one, among the last 500 on
`main`, which is about a week of them. A record that can't be read, or that
names another commit, is an error, and no older one takes its place.

The command has one limit for the whole run, and keeps the report's share of
it. A step with a limit of its own stops at that limit, or at the time the run
has left before the report's share, whichever comes first. It ends as it does at
its own limit, and a step with no time left fails. Fuzzing leaves mutation
testing 15 minutes, or half of what is left when that is less, because a run
that can't test the code without a mutant fails. The build of the warm
sandbox has no limit of its own, so it stops at the report's share, and its
sandbox lives for the whole run's limit. Each of its calls to `boat` has its
own time limit, clamped to the time left, so a hung call ends the build and
deletes the sandbox it made. The job still waits up to 30 seconds past the
report's share for the build's cleanup to finish before going on.

The command prints every check's `{state} <step>` summary line before
propagating errors from posting the report, posting the commit status,
bisecting, filing a sandbox action, or writing the roadmap, so a reporting
error never hides a failed check.

The command's result is final. The scheduled task waits with
`t3_background_wait` when available and falls back to the harness's native
background completion notification otherwise. If the command fails, the agent
reads the final nightly summary block as a deduplicated set (ignoring
`gate.rs`'s earlier `fail t2` line) and skips filing a separate `t2` issue
when `t2` failed only because the gate stopped before running it. When the
command times out, exits with a status other than `0` or `1` (such as
`exit 2` from a reporting error), or exits `1` with no failed step in the
summary, or its log says that no place was free, the agent also files
`The nightly job can't finish` alongside any remaining failed step. Before
filing any issue, it checks for an open duplicate by paginating open issues
and matching the exact title locally instead of using GitHub search. For a
`harnesses` failure whose log names no repository file, `Touches` maps to the
failing channel's script
(`harness/journey/08-harnesses.sh` for Claude Code or Codex,
`harness/journey/19-antigravity.sh` for Antigravity,
`harness/journey/22-opencode.sh` for OpenCode), or all three when the failing
channel isn't known. Each filed issue has no `auto:*` label. The body stays
at 60,000 bytes or fewer, under GitHub's limit of 65,536 characters. When it
would be longer, the agent cuts the longest lines to 1,000 characters, then
leaves out the last lines, and says what it left out. It writes `~` in place
of the home directory, and takes out anything that looks like a secret.

### Roadmap

The roadmap is two issues, and each has one reader. Nobody edits either one.
To change the roadmap, change what it is built from.

`cargo xtask roadmap` prints the roadmap for anyone, as markdown, and the
nightly job makes it the body of the open issue titled `Roadmap`. A reader
needs no knowledge of the harness, so it names no parent, step, or count of
promises. It has three parts:

1. A table of the milestones, in the order of `harness/journey.toml`, each
   with its `summary` and its status. A milestone is done when every one of
   its steps passes in the journey that just ran. Only the nightly job runs
   the steps marked `spend`, so only its roadmap can show their milestone as
   done. The first one that isn't
   done is in progress, and the ones after it are planned.
2. Each milestone's commands, each with what the README's Core commands says
   about it. A command is ticked when its milestone is done, so nobody ticks
   its box.
3. What comes after the first release: the README's item for each command
   that SPEC.md marks as planned or proposed, and the open sub-issues of the
   roadmap issue.

`cargo xtask roadmap --details` prints the details for the owner and the
agents, and the nightly job makes them the body of the open issue titled
`Roadmap details`. It files that issue when there is none, and the roadmap
ends with a link to it. The details have four parts:

1. Each milestone, with its commands and its steps as the journey just ran
   them. The milestone's parent is the issue whose body names it in a
   `Milestone:` line, and it is shown with how many of its sub-issues are
   closed. GitHub's search finds a closed parent, so one that closed minutes
   ago can be missing until the next run. An open parent whose steps all pass
   is ready to close.
2. What comes after v0.1.0: the commands that SPEC.md marks as planned or
   proposed, and the open sub-issues of the roadmap issue.
3. What waits on the owner. It begins with what to do: each open issue
   labeled `action-needed`, oldest first, with how many whole days it has
   been open when the details are written. With no such issue, that list is
   left out. Then come open PRs and issues labeled `land-needed` or
   `answer-needed`, and open issues with no `auto:*` or `action-needed`
   label and no parent in this repository. A listed PR stands for the issues
   it closes, so they are left out, and so are the issues that `xtask`
   writes.
4. Busy and large files: a table of the 10 Rust files that the most commits
   on `main` changed in the 7 days before the commit the details are written
   at, busiest first, and then every other Rust file with 2,000 lines or
   more, largest first. Each row has the file's count of those commits, each
   a PR, its lines, and how many open issues have an entry under `Touches`
   that overlaps it, by the rule the queue uses. A file that `main` no longer
   has isn't listed. The table only reports. The owner decides which file to
   split.

The details show each command with how many of its promises are proven. Its
promises are those under its own heading in SPEC.md, and under each heading
that its entry says specifies it, as in
`` [Build](#build) specifies `ap build` ``.
A pointer that names no heading fails the gate's `spec` check.

The same inputs give the same text, and the nightly job leaves a body that
already says it alone. With no open issue titled `Roadmap`, it writes neither
issue, so closing that issue turns the roadmap off.

### Release check

The owner starts this check before a release, through a GitHub workflow with a
`workflow_dispatch` trigger. A fresh GitHub-hosted runner installs the release
binary and runs the journey, which is what the clean-machine requirement in
[Release criteria](#release-criteria) needs. Such an x86_64 runner boots our
guest once the `runner-setup` action readies it, as the
[runner gate](#runner-gate) shows, so the release check uses that action
first. It is built once the journey's step "Every other v0.1.0 host passes
the steps above" passes. No scheduled work runs on GitHub.

## Isolation and limits

| Resource | Rule |
|---|---|
| `ap` state | `HOME` is a directory inside the worktree |
| Build output | One target directory per worktree, deleted when its worker is done: when it hands its PR over, or parks a prepared one |
| Ports | Assigned by the OS |
| VMs | Each has a timeout and a recorded PID |
| Builds and VM runs | Shared hold of the activity lock, through `xtask` |
| Test runs and `cargo xtask run` | Their target directory alone, a place, then a shared hold of the activity lock |
| A gate or a run with `--sandbox` | The one VM on the [second machine](#worker), or a fork of the warm sandbox each, deleted when it ends, and no place, lock, or target directory here |
| Warm sandbox and warm disk | Copied by workers, and made again only by the nightly job and `warm` |
| Bench | Exclusive hold of the activity lock |
| Merge | Exclusive merge slot |
| Refresh | One run at a time, and the merge slot from each PR's proof to its squash |

| Setting | Initial value |
|---|---|
| Worker slots on Linux | 10 |
| Worker slots on a Mac | 2 |
| Handed-over PRs that may wait before `next` names no issue | 20 |
| Measuring slots | 1 |
| Merge slots | 1 |
| Places for test runs | 2 per repository |
| Dispatch period | 10 minutes |
| Refresh period | 5 minutes |
| Planning period | 1 hour |
| Nightly time | 03:00 local |
| Triage time | 06:00 local |
| Mac check time | 04:00 local |
| Mac check limit | 60 minutes |
| Nightly limit | 110 minutes, the last 10 kept for the report |
| Nightly job's wait for a place | 30 minutes |
| Fuzzing and mutation limit | 1 hour each, or what the nightly limit leaves |
| Memory for fuzzing, mutation, the gate's tests, and `cargo xtask run` | 8 GiB per job, and none on macOS |
| Concurrency for T2 tests | One program at a time; threads capped by half the host or slice memory ceiling divided across test places (768 MiB per 512 MiB VM) |
| Memory for all agents and the refresh, on Linux | T3 Code's: slowed at 6 GiB less than the machine has, and killed at 4 GiB less |
| CPU weight of all agents and the refresh, on Linux | T3 Code's: 10, where the default is 100 |
| Lease length | 12 hours |
| Merge timeout | 45 minutes |
| Attempts on one failing check | 3 |
| Time limit on an issue | 8 hours of active time |
| Review rounds | 3, or 5 for security, data loss, or concurrency |
| Minimum free disk | 50 GiB |
| Sandbox size | On boat.dev, its `default`: 4 vCPUs, 8 GB, and KVM. On the second machine, 6 vCPUs, 8 GiB, and KVM |
| Sandbox command timeout | 60 minutes (`XTASK_SANDBOX_TIMEOUT_SECONDS`) |
| Wait for a fork's home directory | 5 minutes (`XTASK_SANDBOX_SETTLE_TIMEOUT_SECONDS`) |
| Sandbox lifetime | The sandbox command timeout, the wait for the home directory, and 5 minutes (70 minutes) for a fork, and the nightly limit for the warm sandbox's build. The second machine's VM lives as long, with 3 minutes in place of the wait and the 5 minutes |
| Start of the second machine's VM | 2 minutes (`XTASK_SANDBOX_READY_TIMEOUT_SECONDS`) |
| Tries to fork a sandbox | 3 |
| Boat RPC limit | 30 seconds (4 minutes for `fork --wait` and `new`) |
| Sandbox silence before probe | 3 minutes |
| Sandbox fallback window | 30 minutes, shared across the repository's worktrees |

The owner can change the worker slots of a machine for a while with `cargo
xtask workers`, such as `cargo xtask workers 20 --until 2026-11-09T14:00Z`. An
agent sets them only on the owner's word. The number can be lower than the usual
one, and 0 starts no worker, but a worker that already runs goes on. The setting
is a file in the shared `xtask` directory, so it holds for every worktree of the
repository on that machine, and a later one replaces it. When its time is over,
or it can't be read, the number is the one in the table. `next` and `workers`
say on stderr when they can't read it.

The time limit on an issue is the same for every issue, so none carries an
estimate. Active time runs from the worker's claim, while it holds the issue, so
time parked or handed over doesn't count, and a worker that takes the issue
over starts from zero. The edit history of the status comment shows when its
thread claimed the issue.

A job's memory limit is a systemd scope, because `ulimit` counts each process
alone. macOS has no systemd, and nothing there limits a whole process tree, so
`cargo xtask run` and a test run there have no memory limit. A job with a time
limit doesn't start there, so fuzzing and mutation run only on Linux.

The ceiling on all agent work together is T3 Code's, not this repository's. T3
Code runs every agent in the systemd slice `app-t3code-agents.slice`, and a job
joins the slice of the process that starts it. So the workers' gates and merges
share that slice's `MemoryHigh` and `MemoryMax`, and the `CPUWeight` of
`app-t3code.slice` above it. What the two memory values leave is for the
machine's other services, and the low weight gives those services the CPU first.

A systemd timer starts the refresh, not T3 Code, so its unit names a slice under
that one, `app-t3code-agents-refresh.slice`. It shares the agents' ceiling,
because the two ceilings together would pass the machine's memory if it had its
own. A limit on its service would miss the jobs of a proof, which run beside the
service. T3 Code sets the values each time its server starts. After a boot,
until then, only the limit of each job holds. At the ceiling, the kernel kills a
process of an agent or of the refresh, and the unit's `OOMScoreAdjust` makes it
prefer neither. A check of the refresh that loses one fails, as in a gate, and
the [next refresh](#refresh) proves the PR again.

Each T2 test boots a 512 MiB microVM that can touch all of its memory. Running
every T2 program at once with full CPU threads across two test places can pass
the machine's RAM before the agents' slice ceiling stops it. So `t2` runs after
other packages, one test program at a time (ignoring `XTASK_PACKAGES_AT_ONCE`),
and caps its `RUST_TEST_THREADS` (which can only lower that cap) so all test
places together stay within half the tightest of `MemTotal` and the inherited
slice's `memory.max` and `memory.high` (leaving the other half for other tests,
builds, agents, and host services) and each job stays within its own limit,
budgeting 768 MiB per concurrent VM. A sandbox runs one command, so `xtask` sets
one place there (`XTASK_PLACES=1`), and `t2` runs 4 tests at a time on boat.dev
and 5 on the second machine, in place of 2.

The places stay at 2, below the 10 worker slots on Linux, because three test
runs at once failed on timing in 13 of 18 runs on the owner's host. If gates
start to fail on timing, lower the worker slots on Linux, first back to 5.

## Failure handling

| Fault | Detected by | Response |
|---|---|---|
| Session lost or context compacted | Status comment and branch | The next agent resumes from them |
| Host reboot | Expired lease | Dispatch starts a new worker |
| Usage limit | `to11y`, or a harness error | Dispatch skips any confirmed-blocked worker target across its `to11y` profiles and stops only when all three are confirmed blocked. The planner and workers skip confirmed-blocked drafter and reviewer targets by the same [Dispatch](#dispatch) rule. A stale reading (exit 0 or 3) still counts as confirmed blocked when `local_activity_since` is `false` and the target's scope in `last_known.scopes` has `"blocked": true` and a future `depleted_until`. Any other stale result isn't treated as blocked, but the [planner](#planning) and a [worker](#worker) then look for the limit in T3 Code, and go on from a drafter or a review that never starts. A worker that hits a limit updates its status and stops. Dispatch retries after the reset |
| GitHub rate limit | API error | Fall back to REST, and wait for the reset |
| A handed-over PR isn't proven | Its `xtask/gate` status, and a gate of `main` | The [refresh](#refresh) gives the issue back when the change is at fault. Otherwise the PR keeps its place, and the next run proves it again |
| The refresh stops | Its timer | The next run takes the PRs up in the same order, which is on GitHub |
| No progress | Attempt or time limit | The worker parks the issue |
| PR growth | Review round limit | Extra work becomes new issues |
| Weakened check | Review, the removed-check floor, and mutation testing | The gate fails, or an issue opens |
| Spec and code diverge | Quote mismatch | The gate fails |
| Worker collision | `Touches` overlap, and rebase conflict | Not dispatched together. On conflict, the worker reassesses |
| Broken `main` | Nightly job | Bisect and revert PR |
| A gate failure only a GitHub runner shows | [Runner gate](#runner-gate) | An issue opens |
| A test failure only macOS shows | [Mac check](#mac-check) | An issue opens |
| Noisy timing | Band and activity lock | Interleaved runs are repeated |
| Disk exhaustion | Free-space check | Dispatch stops |
| Stale VM | VM timeout | The VM exits, and the check fails |

## Owner actions

- Do what each open `action-needed` issue says, check it as the issue says,
  and close it. An action that a change adds gets such an issue, as
  [Owner actions](AGENTS.md#owner-actions) in AGENTS.md says. Only you close
  one or remove its label.
- Add `auto:*` labels to top-level issues. The triage comment on `Roadmap
  details` says which unlabeled issues are ready, which need an answer, and
  which parents are ready to close.
- Merge each PR that [waits for the owner](#what-waits-for-the-owner) by
  arming its auto-merge, or by clicking Merge, which arms it. A PR comment
  says why it waits. A worker doesn't prove it, so the [refresh](#refresh)
  proves it, and merges it.
- Merge `auto:pr` PRs, revert PRs, and any PR that lowers a hill, the same way.
  A PR comment says what merging a lowered count or a revert accepts.
- If the PR is behind `main`, arm auto-merge on it, or click Merge, which
  arms it. That is the approval. The [refresh](#refresh) then proves the PR
  on the newest `main` and merges it. Nothing proves a waiting PR before it.
- Don't use Update branch. It adds a commit with no ledger record at the tip
  and no `xtask/gate` status, so the ruleset blocks the PR until a refresh
  proves it again, with its bench.
- Or run `cargo xtask land <pr>`, which proves the PR and squashes it. The
  refresh proves the `land-needed` PRs that you approved, and the PRs that
  workers [handed over](#issue-and-status-comment). So `land` is the right tool
  for a PR that is neither, for one whose refresh failed, or when a budget needs
  a new bench. It stops at a PR with a comment saying what merging accepts, so
  the owner reads that and uses a merge button.
- Turn the scheduled tasks on.
- Turn the [refresh](#refresh) on, once, on the Linux machine whose repository
  the workers' worktrees come from. Replace `<repository>` with the path of
  its main checkout:

  ```sh
  git -C <repository> fetch origin main
  git -C <repository> worktree add --detach ~/agent-plus-refresh origin/main
  cd ~/agent-plus-refresh/harness/refresh
  systemctl --user link "$PWD/agent-plus-refresh.service"
  systemctl --user enable --now "$PWD/agent-plus-refresh.timer"
  ```

  It merges with your `gh` sign-in, and commits its records as your git user.
  The service names `git` and `cargo` with no directory, so systemd looks for
  them in `/usr/local/bin` and `/usr/bin`. The refresh finds `gh` on the path
  that `systemctl --user show-environment` prints.
  It runs while your user's systemd does, so `loginctl enable-linger` keeps it
  running when you are signed out. After a change to its units on `main`, run
  `systemctl --user daemon-reload`.
- Set up the [paid checks](#check-tiers): create the Claude Console workspace
  and its monthly spend limit, a service account scoped to it, and a key with
  an expiry. Do the same with an OpenAI project. Make a Gemini API key in
  Google AI Studio, in a Google Cloud project of its own, and set that
  project's monthly spend cap. Put the keys in
  `~/.config/agent-plus/paid-checks/anthropic-api-key`,
  `~/.config/agent-plus/paid-checks/openai-api-key`, and
  `~/.config/agent-plus/paid-checks/google-api-key` on the machine that runs
  the nightly job, readable only by you. Never commit or paste them.
- Keep `boat`, boat.dev's CLI, signed in on the Linux machine, with `boat
  login`, to the account whose sandboxes workers fork. `boat status --check`
  exits 0 when it is. Until it is, the nightly `sandbox` check fails, and
  workers wait for places, as they do without `--sandbox`. To turn sandbox
  checks off on the Linux machine, run `boat logout`; every `--sandbox`
  command then runs locally at once (the nightly `sandbox` check still fails
  until `boat` is signed in again or `harness/sandbox/setup.sh` is removed).
- If you have a second Linux machine that can run workers' checks, write its
  SSH name to `sandbox-host` in the shared `xtask` directory, and make SSH to
  it work without a password. It needs QEMU, `qemu-img`, `curl`, `zstd`, `ssh`,
  and `ip`, a user who can open `/dev/kvm`, and a systemd that gives the user's
  manager the `io` controller. Then run `cargo xtask warm`. To stop its checks,
  run `~/agent-plus-checks/checks off` on it, and `checks on` to go on. To
  end them for good, remove `sandbox-host`, and that directory.
- Answer `answer-needed` issues. The owner can set or clear `land-needed` and
  `answer-needed` on the issue or on the open PR that closes it. A workflow
  runs `cargo xtask mirror` to copy the change to the other side, and only the
  issue's label decides whether it can be claimed. A change on a PR that
  conflicts with `main` doesn't start the workflow, so change the label on the
  issue instead. When the PR merges, the same workflow removes `land-needed`
  from both.
- Publish releases.

## Build stages

The harness is built before product features.

| Stage | Delivers | Acceptance |
|---|---|---|
| H0 | Workspace, `xtask gate`, T0, and floors | Passes on an empty workspace, and fails on a planted C dependency |
| H1 | Spec score, quotes, and waivers | The score prints, and editing a quoted sentence fails the gate |
| H2 | Fake harness, fake VM, and lane seams | One promise is proven through the real parser |
| H3 | Activity lock, journey runner, ledger, and bench | Step 1 passes and writes a record, and a planted slowdown fails |
| H4 | `xtask next`, `xtask claim`, merge slot, and the dispatcher and planner tasks | A planted issue merges unattended, even when its worker is killed midway |
| H5 | `xtask nightly`, and the nightly task | A planted break on `main` is bisected, and a revert PR opens |

## Open decisions

| Decision | Default until decided |
|---|---|
| Whether the nightly job may merge a pure revert | It opens the PR, and the owner merges |
| Limit on model spend for workers | Workers run no step marked `spend` |
| The binary size target | The binary is left out of the budgets score, and only its band can fail it |
| Whether agents get their own GitHub account. Everyone acts as the owner's account today, so no program can tell an agent from the owner | The guards stop mistakes, not an agent that ignores its rules |
| Running workers inside `ap` agents once step 12 passes, which needs nested KVM | Workers run on the host |
