---
title: Concepts
description: The ideas that the rest of the documentation builds on.
weight: 4
params:
  spec: [overview, grants, build, run, agent, system, share, persist, network,
    policy, guest-environment, harnesses]
---

This page explains agents and harnesses, the host and the guest, images
and layers, grants, and shares. The rest of the documentation builds on
them.

## Agents and harnesses

A **harness** is the coding agent program that runs in the guest, such as
Claude Code, Codex, Antigravity, or OpenCode. An Agentfile picks one with its
`AGENT` line, which always comes first.

An **agent** is what `ap build` makes from an Agentfile: the harness, plus
what the agent knows, such as instructions, plugins, skills, MCP servers,
and files, and what it may reach on your host. An agent is named after the
directory its Agentfile is in, unless you give it a name with `-t`.

Each harness has an **adapter**, which writes the Agentfile into that
harness's own files. For example, `SYSTEM` becomes `~/.claude/CLAUDE.md`
for Claude Code, `~/.codex/AGENTS.md` for Codex, `~/.gemini/AGENTS.md` for
Antigravity, and `~/.config/opencode/AGENTS.md` for OpenCode. A plugin
written for one harness is translated for the others. So you can try an
Agentfile in another harness by changing its `AGENT` line. With OpenCode,
`AUTH key` also needs a `MODEL` line, which names the model's provider. So
does a closed network, unless a rule allows the model's host. When the adapter
can't translate something, `ap build` warns you.

## The host and the guest

The **host** is your machine, where `ap` runs. The **guest** is the Linux
microVM an agent runs in. Every run gets a new guest, with its own kernel,
filesystem, and network.

In the guest, the harness runs as `agent`, a user without root, whose home
is `/home/agent`:

| Path in the guest | What it holds |
|---|---|
| `/home/agent` | The agent's home, and where the harness starts when nothing else says |
| `~/git/<repo>` | A repository that `REPO` cloned |
| `~/<path>` | Files and directories that `ADD` copied or `SHARE` shares |
| `~/.claude`, `~/.codex`, `~/.gemini`, `~/.config/opencode`, `/etc/opencode`, `~/.agents/skills` | The harness's configuration, which the adapter wrote |
| `~/.claude.json` | Claude Code's first-launch state, which the adapter wrote |

A **run** is one start of an agent. Each has a name of eight characters,
such as `k3x9q2mf`, which commands like `ap logs` and `ap stop` take.

Runs are disposable. Each starts from the agent's image, and what the run
writes goes to scratch space on top of it, which is discarded when the run
ends. Three things outlast a run:

- the state that the Agentfile keeps, through `AUTH login` and `PERSIST`
- the changes in a share that you haven't applied yet
- the run's log, which `ap logs` shows

## Images and layers

`ap build` turns an Agentfile into an **image** in your local **store**.

An image is made of **layers**. `AGENT` makes one layer, and so does each
`ADD`, `REPO`, `SKILL`, `PLUGIN`, and `MCP <source>`. A harness or OS layer
is keyed by its name and the digests of what `ap` downloads for it. Any other
layer is keyed by its instruction, its arguments, and what they resolved to,
such as a commit or a file's hash. Build instructions such as `PROMPT` and
`MODEL` make no layer of their own. One last, small layer holds the harness's
configuration.

A change rebuilds only the layers made from what changed. A new `PLUGIN`
under Codex rebuilds the configuration layer and the plugin's own. A change
to an `MCP <source>` rebuilds its own layer, and can rebuild the
configuration layer too.

The store keeps each layer once, by the digest of its content, and every
agent that needs it shares it. That is why the OS image and a harness
download only once.

The other instructions, such as `SHARE`, `NETWORK`, and `SECRET`, are run
instructions. The image keeps them as requests, and `ap` binds them each
time the agent starts, so a run instruction never puts your files or your
environment into the image.

`ap build` also writes `Agentfile.lock` beside the Agentfile. It records
what each version and source resolved to, so later builds resolve them the
same way, until you run `ap update`.

## Grants

A **grant** is something an Agentfile asks of your host. `ap` asks you to
approve a grant before it uses it.

| Grant | Asked for by |
|---|---|
| Files outside the Agentfile's directory | `ADD`, `SHARE`, a local source, or a path in `SYSTEM` or `PROMPT` |
| Write access to your files | `SHARE` with `rw` |
| Your environment variables | `$NAME` in an `ENV` value |
| Secrets | `SECRET`, `SEAL`, `AUTH key`, and `AUTH token` |
| Your git credentials | a private source in `REPO`, `PLUGIN`, `SKILL`, or `MCP` |
| The network policy | `NETWORK`, or its default |
| The other agents it may call | `POLICY`, or its default |

The first build of an Agentfile lists its grants, and asks you to approve
them. A later build asks again whenever a grant widens, whoever changed the
Agentfile, so a wider grant that comes in with `git pull` is caught too. A
build that only narrows grants, or touches none, doesn't ask. What you type
on the command line, such as `ap run --share .`, is already your choice,
and needs no approval. `ap inspect <agent>` shows the grants you approved.

Both defaults are closed:

- Without a `NETWORK` line, the agent reaches only the hosts its harness
  needs for its model and sign-in. For OpenCode, those come from the
  provider that `MODEL` names. `NETWORK +` opens the network, including your
  local network and services on your host's network addresses.
- Without a `POLICY` line, the agent may call no other agent. `POLICY +`
  lets it call any agent in your store, and that agent acts with its own
  grants.

`ap init` writes `NETWORK -` and `POLICY -` into the Agentfiles it creates.
Read the `NETWORK` and `POLICY` lines of any Agentfile you didn't write.

## Shares

A **share** puts a file or directory from your host into the guest while
the agent runs. The agent sees it live, not a copy made at build time.
`SHARE` in the Agentfile declares one, and
`ap run --share <directory>` adds one for a single run, which also becomes
the harness's working directory.

| Mode | When the agent writes | Your files |
|---|---|---|
| copy-on-write, the default | The change is kept apart, as the run's pending changes | Unchanged until you run `ap apply` |
| `rw` | The change is made | Changed at once |
| `ro` | The write fails | Unchanged |

With copy-on-write, you decide what comes back. `ap diff` shows the
pending changes, `ap apply` brings them back, and `ap discard` throws them
away. When the share's root holds a `.git` directory, `ap apply` brings the
agent's work back as a new branch, and leaves your working tree alone.

The agent can't see past the share's root. A symlink in the share is
followed inside the guest, never on your host, so it can't reach your files
outside the share.

## Next steps

- The [Security](../security/_index.md) section covers the boundary and
  each grant in depth.
- The [Manuals](../manuals/_index.md) cover each area of the product.
