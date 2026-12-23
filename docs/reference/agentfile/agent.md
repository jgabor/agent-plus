---
title: AGENT
description: Set the harness the agent runs, and its version.
weight: 4
params:
  spec: [grants, build, run, agent, network, harnesses]
---

```
AGENT <harness>[:<version>]
```

`AGENT` sets the harness, the coding agent program that runs in the VM,
and the version of it that `ap build` installs. It is the first
instruction of every Agentfile.

| Phase | Repeatable |
|---|---|
| build | no |

## Example

```
AGENT claude:2.1.319
```

This runs Claude Code, at version 2.1.319. Each of these lines would work
in its place:

```
AGENT claude:stable
AGENT codex:latest
AGENT codex
AGENT antigravity
AGENT opencode
```

## Harnesses

| Harness | Runs |
|---|---|
| `claude` | Claude Code |
| `codex` | OpenAI Codex CLI |
| `antigravity` | Google Antigravity CLI |
| `opencode` | OpenCode |

After v0.1.0, `claude-desktop` is planned, to run Claude Desktop's Linux
build in the agent's VM. It will need `OS desktop`, and it won't take
`PROMPT`, because it has no headless mode. `ap` doesn't support ChatGPT
Desktop's Linux app yet, and that comes after Claude Desktop.

## Versions

`<version>` is an exact version, or a channel that the harness publishes,
such as `latest` or `stable`. The only channel of Antigravity, and of
OpenCode, is `latest`.

- `ap build` resolves a channel to an exact version, and records it in
  `Agentfile.lock`. Later builds reuse what the lockfile records, and
  `ap update` resolves the channel again.
- An exact version keeps the digest the lockfile records for it.
- The harness can't update itself. Its version changes only through the
  Agentfile and the lockfile.

## Adapters

Each harness has an adapter, which turns the Agentfile into the harness's
own files and flags. The adapter decides:

- where the configuration goes
- which files `AUTH login` and each `PERSIST` name map to
- how each `AUTH` method signs the harness in
- which permission settings `MODE` sets
- how a headless run starts
- which first-run state it prepares, so a new VM doesn't repeat the
  harness's setup
- which request headers a secret's value can be put in
- which network hosts the harness needs
- how the harness reports the model it uses (see [`MODEL`](model.md))

So an Agentfile says what you want, and the adapter says how each harness
does it.

## How the harness is installed

Claude Code and Antigravity are proprietary. `ap build` downloads the one
that `AGENT` names from its vendor on your machine, checks it against the
lockfile, and never redistributes it.

- `ap build --exe` leaves it out of the executable, which downloads it on
  its first run.
- `--include-proprietary` puts it in the executable instead, for your own
  use offline, with a notice that the file must not be shared.
- `ap push` is planned to replace it with a reference, which the machine
  that receives the agent downloads from the vendor, pinned by its digest.

Open-source harnesses, such as Codex and OpenCode, ship in the image as they
are.

- When a Codex release publishes a code-mode host, which Codex runs its
  tools through, `ap` installs it beside Codex.
- When a Codex release publishes bubblewrap, which Codex's sandbox runs
  commands in, `ap` installs it where Codex looks for its own.

The lockfile records the digest of each.

## Defaults

Without a version, `ap` uses `latest`. There is no default harness.

## Errors

- an Agentfile with no `AGENT` line
- an Agentfile whose first instruction isn't `AGENT`
- a second `AGENT` line

## Grant

`AGENT` asks for no grant of its own. Under `NETWORK -`, the hosts the
harness needs for its model and sign-in stay allowed, and they follow from
`AGENT`. So a build that changes the harness under `NETWORK -` asks you
again, and names the hosts the new harness adds, unless your approved
rules already allow them (see [`NETWORK`](network.md#grant)). For OpenCode,
the hosts follow from the provider that [`MODEL`](model.md) names too.

With `AUTH key`, a change to or from OpenCode can make `ap` read another
variable on your host, and then the build asks you again too (see
[`AUTH`](auth.md#grant)).
