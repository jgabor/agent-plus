---
title: Building agents
description: How ap build makes an image from an Agentfile, and pins its inputs.
weight: 1
params:
  spec: [overview, format, arguments, text-values, paths, sources, grants,
    build, ap-build, ap-update, ap-fmt, agent, os, system, prompt, model,
    effort, mode, add, repo, plugin, skill, mcp, compression, seal,
    harnesses]
---

[`ap build`](../reference/cli/_index.md) reads an Agentfile and writes an
image of the agent into your local [store](store.md). This manual explains
what happens on the way: which instructions go into the image, how their
inputs are fetched and pinned, how the adapter writes them for the harness,
and when the build asks you to approve something.

```sh
ap build ./reviewer
```

The build reads `./reviewer/Agentfile`, and names the image `reviewer`.

## Build instructions and run instructions

Each Agentfile instruction belongs to one of two phases.

- **Build instructions** are resolved by `ap build`, and what they resolve
  to goes into the image. A `REPO` is cloned, a `PLUGIN` is fetched and
  translated, and the file that `ADD` names is copied.
- **Run instructions** are kept in the image as requests, and `ap` binds
  them each time the agent starts. `SHARE` stores a path, not your files,
  and `ENV` stores a value or the name of a host variable, not what the
  variable holds.

| Phase | Instructions |
|---|---|
| Build | [`AGENT`](../reference/agentfile/_index.md), [`OS`](../reference/agentfile/_index.md), [`SYSTEM`](../reference/agentfile/_index.md), [`PROMPT`](../reference/agentfile/_index.md), [`MODEL`](../reference/agentfile/_index.md), [`EFFORT`](../reference/agentfile/_index.md), [`MODE`](../reference/agentfile/_index.md), [`ADD`](../reference/agentfile/_index.md), [`REPO`](../reference/agentfile/_index.md), [`PLUGIN`](../reference/agentfile/_index.md), [`SKILL`](../reference/agentfile/_index.md), [`MCP`](../reference/agentfile/_index.md), [`COMPRESSION`](../reference/agentfile/_index.md), [`SEAL`](../reference/agentfile/_index.md) |
| Run | [`ENV`](../reference/agentfile/_index.md), [`SECRET`](../reference/agentfile/_index.md), [`AUTH`](../reference/agentfile/_index.md), [`SHARE`](../reference/agentfile/_index.md), [`WORKDIR`](../reference/agentfile/_index.md), [`PERSIST`](../reference/agentfile/_index.md), [`PERMISSIONS`](../reference/agentfile/_index.md), [`PORT`](../reference/agentfile/_index.md), [`NETWORK`](../reference/agentfile/_index.md), [`POLICY`](../reference/agentfile/_index.md) |

This split is why an image never holds your files or your environment by
accident. Only a build instruction can put content in the image, and you can
read every one of them in the Agentfile.

## Writing an Agentfile

An Agentfile is a text file named `Agentfile`, with one instruction on each
line:

````
AGENT claude:latest
OS standard
MODEL opus
EFFORT high

SYSTEM
```
You review pull requests.
Prefer small, concrete suggestions.
```

REPO jgabor/agent-plus
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
NETWORK -
NETWORK +mcp.context7.com
````

- [`AGENT`](../reference/agentfile/_index.md) comes first, once. Apart from
  that, order matters only for repeated
  [`SYSTEM`](../reference/agentfile/_index.md) lines, which join in file
  order.
- A line that starts with `#` is a comment. A `#` anywhere else is part of
  the argument, because URLs and prompts contain `#`.
- Double quotes group words into one argument, as in `SHARE "./My Notes"`.
- `SYSTEM` and [`PROMPT`](../reference/agentfile/_index.md) take a line of
  text, a path to a file that the build reads, or a fenced block for several
  lines, as above.
- An unknown instruction, or a second copy of one that can't repeat, is an
  error.

[`ap fmt`](../reference/cli/_index.md) tidies the file's case, spacing, and
blank lines, and never changes an argument or the order of lines.
`ap fmt --check` changes nothing, and exits 1 if the file would change,
which suits CI.

## What goes into the image

An image is built up from a few kinds of content.

**The harness.** `AGENT` names it, `claude` for Claude Code, `codex` for
Codex, `antigravity` for Antigravity, or `opencode` for OpenCode, with a
version or a channel such as `latest`. The build resolves a channel to an
exact version. The harness can't update itself inside the guest, so its
version changes only when the Agentfile or the lockfile does. Claude Code and
Antigravity are proprietary, so each is downloaded from its vendor on your
machine, and `ap` never redistributes it. Codex and OpenCode are open source,
and ship inside the image.

**The OS.** [`OS`](../reference/agentfile/_index.md) picks one of three
images: `minimal`, `standard`, or `desktop`, which is the default. Each is
built from Debian 13, with a kernel and an init of Agent+'s own, and none
can be customized. [The desktop](desktop.md) explains the tiers.

**How the harness behaves.** [`MODEL`](../reference/agentfile/_index.md)
names the model, and is passed to the harness as you wrote it.
[`EFFORT`](../reference/agentfile/_index.md) sets how much the model
reasons. For OpenCode, `MODEL` names a provider too, as in
`MODEL anthropic/claude-haiku-5-5`, and `EFFORT` needs a `MODEL`.
[`MODE`](../reference/agentfile/_index.md) sets how much the harness does
without asking, from `read` to `full`, and is `auto` by default. The adapter
sets the mode each time the harness starts, so a project's settings can't
pick another one, though a project's Claude Code settings can still turn a
mode off, and an agent that a project defines for OpenCode can have looser
rules of its own.

**What the agent knows.** `SYSTEM` becomes the harness's global
instructions, such as `~/.claude/CLAUDE.md` for Claude Code. `PROMPT` embeds
a task, which makes the agent's runs headless unless you override it, as
[Running agents](run.md) explains.

**Files and repositories.** [`ADD`](../reference/agentfile/_index.md) copies
a host file or directory into the image, and skips what a `.gitignore`
inside it ignores. [`REPO`](../reference/agentfile/_index.md) clones a
repository at a pinned commit into `~/git/<name>`, with only that commit
unless you add `history`. Both are image content, so what the agent changes
in them is gone when the run ends, unless `PERSIST home` keeps it. To bring
work back to your files, use a share instead, as
[Shares and `ap apply`](shares.md) explains.

**Extensions.** [`PLUGIN`](../reference/agentfile/_index.md) installs a
plugin, [`SKILL`](../reference/agentfile/_index.md) installs skills in the
Agent Skills format, and [`MCP`](../reference/agentfile/_index.md) registers
MCP servers. An MCP server always runs in the guest, never on your host.

## Sources

`REPO`, `PLUGIN`, `SKILL`, and `MCP` take a source, in one of four forms:

```
SKILL anthropics/skills/skills/pdf@main
SKILL https://github.com/anthropics/skills/tree/main/skills/pdf
REPO https://codeberg.org/forgejo/forgejo@release/v1
PLUGIN ./my-plugin
```

- A shorthand names a GitHub repository as `owner/repo`, with an optional
  subdirectory and an optional `@ref`.
- A forge URL is the page of a directory in a repository, and the build reads
  the ref and the subdirectory from it.
- A git URL names a repository at its default branch, or at an `@ref`.
- A local path is a directory on your host, which the build copies as `ADD`
  would. Use one to try a plugin or a skill you are writing.

The build fetches every remote source with the `git` on your host, and resolves
each ref to a commit. It fetches without credentials first. When that fails,
`ap` asks you before it fetches again with your git credentials: your ssh-agent
and your git credential helpers. They are used on your host, during the build,
and never reach the guest. With them, `git` also reads your system and global
git configuration and your `~/.netrc`, as it always does. Using them is a
[grant](#approving-grants), because an Agentfile could otherwise copy your
private code into its agent. The lockfile records that the source needs them, so
a later build asks before it fetches.

## Paths

A relative host path, as in `ADD ./fixtures`, resolves against the directory
that holds the Agentfile, which is the build context. `~/` is your home
directory. The build follows symlinks before it checks a path, so a link
inside the build context that points outside it counts as outside, and a
path outside the build context is a grant.

Without a destination, `ADD` and `SHARE` put a path at the same place under
the agent's home, `/home/agent`:

| Host path | Guest path |
|---|---|
| `./data` | `~/data` |
| `.` | `~/<name of the Agentfile's directory>` |
| `~/notes` | `~/notes` |
| `/var/log/output.log` | `/var/log/output.log` |
| `../shared` | an error, so give a destination |

Two destinations can't overlap, whichever instructions they come from.
System directories, such as `/usr` and `/etc`, and the harness's own
configuration directories, such as `~/.claude`, are reserved. To change the
harness's configuration, use `PLUGIN`, `SKILL`, `MCP`,
[`AUTH`](../reference/agentfile/_index.md), and
[`PERSIST`](../reference/agentfile/_index.md).

## Layers

An image's lowest layers are those of its tier's OS image. Above them,
`AGENT` makes one layer, and so does each `ADD`, `REPO`, `SKILL`, `PLUGIN`,
and `MCP <source>`. A harness or OS layer is keyed by its name and the digests
of what `ap` downloads for it. Any other layer is keyed by its instruction, its
arguments, and what they resolved to, such as a commit or a file's hash.
`SYSTEM`, `PROMPT`, `MODEL`, `EFFORT`, `MODE`, and `COMPRESSION` make no layer
of their own.

One last, small layer holds the harness's configuration. The adapter writes
it from `SYSTEM`, `PROMPT`, and `MCP`, and from other instructions where the
harness needs them, such as `MODE` for Claude Code and `PLUGIN` for Codex.

A change rebuilds only the layers made from what changed, and the others come
from the store. A new `SYSTEM` rebuilds the configuration layer. A new
`PLUGIN` under Codex rebuilds that layer and the plugin's own. A change to an
`MCP <source>` rebuilds its own layer, and can rebuild the configuration layer
too.

[`COMPRESSION`](../reference/agentfile/_index.md) sets the zstd level of the
layers this Agentfile builds, 3 by default. The store keys a layer by its
content before compression, so a new level compresses the layers again
without changing what is in them.

`ap build` assembles layers, and never runs a compiler. An Agentfile with no
remote source needs nothing but `ap` to build.

## The adapter

Each harness has an adapter, which writes the Agentfile into the harness's
own files. That is what lets one Agentfile run under different harnesses:

| Agentfile | Claude Code | Codex | Antigravity | OpenCode |
|---|---|---|---|---|
| `SYSTEM` | `~/.claude/CLAUDE.md` | `~/.codex/AGENTS.md` | `~/.gemini/AGENTS.md` | `~/.config/opencode/AGENTS.md` |
| `MODE auto` | permission mode `auto` | `workspace-write` sandbox, with its reviewer | permission mode `auto`, or the settings of `MODE edit` where Antigravity refuses it with your `AUTH` method | OpenCode's own default rules, with no reviewer and no sandbox |
| `PERSIST sessions` | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |

A plugin is read in whichever format it was written in, Claude Code's,
Codex's, Antigravity's, or Agent Plugins 1.0, into its skills, commands,
subagents, hooks, and MCP servers. The adapter then writes it as a plugin in
the harness's own format. OpenCode has no format for such a plugin, so its
adapter puts each component where OpenCode reads that kind of file.

Some things don't translate, such as a plugin's commands under Codex and
Antigravity, which have none, its subagents under Codex, or its hooks under
OpenCode. Each one is a build warning that names it.
`ap build --strict` turns the warnings into errors, so a build fails rather
than lose part of a plugin.

## Approving grants

A grant is something an Agentfile asks of your host, such as a file outside
the build context, a secret, or the network policy. The first build of an
Agentfile lists its grants, and asks you to approve them. `ap` stores the
approval with the Agentfile's path, not with the agent's name, so another
directory never inherits it.

A later build asks again only when a grant widens, such as a new host in a
`+` rule, or a share that becomes `rw`. It doesn't matter who edited the
Agentfile, so a wider grant that arrives with `git pull` is caught too. A
build that narrows grants, or touches none, such as a new `PLUGIN`, doesn't
ask.

A build that needs approval fails without a terminal to ask on. In CI, pass
`--approve=<file>`, with the grants written as
[`ap inspect`](../reference/cli/_index.md) `--grants` prints them. The build
approves exactly those, and fails if the Agentfile asks for more. Keep that
file where the code under test can't change it.

The [Security](../security/_index.md) section explains each grant, and
[Grants](../get-started/concepts.md#grants) gives the overview.

## Network hints

Plugins and MCP servers can declare the hosts they need, such as a remote
MCP server's URL. On standard output, after a line for each layer,
`ap build` lists each declared host, in alphabetical order. For a host that
the network policy would deny, the line gives the rule that would allow that
exact host:

```
host mcp.context7.com, which NETWORK denies. Allow it with NETWORK +mcp.context7.com
host mcp.example.com
```

Where no rule for the host alone would allow it, as under
`NETWORK -mcp.context7.com`, the line says so. A host on the guest's own
loopback, `localhost` or a loopback or unspecified address such as
`127.0.0.1` or `0.0.0.0`, gets no rule, because a connection to it never
leaves the guest. Two kinds of host aren't listed: one that a variable
stands for, as in `https://${MCP_HOST}/mcp`, because only a run knows it,
and the host of a server that the harness doesn't register, such as an
`sse` server on Codex.

`ap build` never adds a rule itself. [The network](network.md) explains the
rules.

## Errors

`ap build` reports every error it can find in the Agentfile itself, not just
the first one. Errors that depend on your host when the agent runs, such as
a secret with no value or an unset variable, fail the run instead.

The build also checks that every share's source exists, and records whether
it is a file or a directory, because that can decide where the harness
starts.

## Names

An image is named after the directory that holds its Agentfile. A name is 1
to 63 lowercase letters, digits, and `-`, and starts and ends with a letter
or digit, so it can be part of a git branch name. For a directory whose name
doesn't fit, or to pick another name, pass `-t`:

```sh
ap build -t reviewer ./Reviewer
```

The store remembers which directory each name was built from, so building
another directory under the same name is an error. If you moved the
directory, `ap build --replace` takes the name over. The agent keeps its
persisted state, and the history and pending changes for paths under the old
directory move to the new one.

## The lockfile

`ap build` writes `Agentfile.lock` beside the Agentfile. It records what the
build resolved: the harness's exact version and its digest, the OS image,
each source's commit, and the digest of each file `ap` downloaded. Later
builds reuse those, so the agent stays the same until you ask for newer
ones. The digests of the harness and the OS image are there for x86_64 and
for arm64, so one lockfile serves Linux and a Mac. Commit the lockfile with
the Agentfile.

[`ap update`](../reference/cli/_index.md) resolves everything again, and
rebuilds the agent. An `AGENT` line with an exact version keeps the digest
that the lockfile records for it.

OS images are versioned with `ap`'s releases, so security fixes in the OS,
including Chromium's, reach an agent when you update it.

A [session](run.md#runs-that-a-program-drives) can add one line to the
lockfile: the model that the harness reported, as in
`MODEL opus claude-opus-5-5`, and `ap` says so on standard error. When a
later session's harness reports another model, `ap` prints a line that names
both models and `ap update`, and the lockfile stays as it is. `ap update`
drops the line, so the next session records the model again. An interactive
or headless [`ap run`](../reference/cli/_index.md) records nothing.

Apart from that line, the lockfile covers what `ap` installs at build time.
What the agent downloads while it runs, such as an `npx` package, isn't in
it.

## Exporting an agent

`ap build --exe` exports an agent as a standalone executable. It includes
the layers of [`SEAL`](../reference/agentfile/_index.md), so the executable
keeps its sealed secrets, and leaves out proprietary layers such as Claude
Code's, which it downloads on its first run. `--include-proprietary` embeds
them for your own offline use, and the file must not be shared.

## Related

- [`ap build`](../reference/cli/_index.md),
  [`ap update`](../reference/cli/_index.md), and
  [`ap fmt`](../reference/cli/_index.md) in the command reference
- The [Agentfile reference](../reference/agentfile/_index.md), for each
  instruction
- [The store](store.md), for where images and layers live
