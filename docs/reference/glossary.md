---
title: Glossary
description: What the words in these pages mean, and where each is explained.
weight: 5
params:
  spec: [overview, format, paths, sources, grants, build, run, ap-acp,
    ap-api, sessions, turns, agent, os, system, secret, seal, auth, share,
    persist, network, guest-environment, agents-calling-agents, harnesses]
---

These pages use some everyday words in a sense of their own. Each entry
says what the word means here, and links to the page that explains it.

## ACP

The Agent Client Protocol, which editors use to talk to coding agents.
`ap acp` serves an agent to an editor over it, and the control API is ACP
too. See [`ap` commands](cli/_index.md).

## Adapter

The part of `ap` that writes an Agentfile into one harness's own files,
such as `~/.claude/CLAUDE.md` for Claude Code. Each harness has one. See
[Agents and harnesses](../get-started/concepts.md#agents-and-harnesses).

## Agent

What `ap build` makes from an Agentfile: a harness, and what it knows and
may reach. It is named after the Agentfile's directory, unless you name it
with `-t`. See
[Agents and harnesses](../get-started/concepts.md#agents-and-harnesses).

## Agentfile

The text file that declares an agent, with an instruction on each line.
Its first instruction, `AGENT`, picks the harness. See the
[Agentfile reference](agentfile/_index.md).

## ap MCP server

The MCP server that `ap` puts in every guest, named `ap`. Through it, an
agent calls the agents that its `POLICY` allows, and in the `desktop` tier,
uses the computer-use tools. See
[The ap MCP server](guest-environment.md#the-ap-mcp-server).

## Bound host

A host that a hidden secret's value may be sent to. The egress proxy puts
the value in only on TLS connections to the secret's bound hosts. See the
`SECRET` entry in the [Agentfile reference](agentfile/_index.md).

## Build context

The directory that holds the Agentfile, or, when the Agentfile is a
symlink, the directory of the file it links to. A relative host path
resolves against it, and a host path outside it is a grant. See the paths
entry in the [Agentfile reference](agentfile/_index.md).

## Build instruction

An instruction that `ap build` resolves, such as `PLUGIN` or `ADD`. What
it names goes into the image. See
[Images and layers](../get-started/concepts.md#images-and-layers).

## Called run

A run that another agent started, through the `ap` MCP server. It starts
from its agent's stored image, takes prompts only from the run that
started it, and stops when that run ends. See
[Called runs](guest-environment.md#called-runs).

## Chain

A run that you started, the runs it calls, and the runs those call. An
agent can't call one already in its chain. See
[Which agents it can call](guest-environment.md#which-agents-it-can-call).

## Computer use

An agent working a desktop as a person would, through screenshots, the
pointer, and keys. In the `desktop` tier, it does this on its own desktop,
inside its guest, never on yours. See the `OS` entry in the
[Agentfile reference](agentfile/_index.md).

## Control API

The interface that a program on your host uses to start and drive agents.
`ap api` serves it on a local socket, and `ap acp` on its standard input
and output. It is ACP, with a few methods of `ap`'s own. See
[`ap` commands](cli/_index.md).

## Copy-on-write

The default mode of a share. What the agent writes is kept apart from your
files, as pending changes, until you apply it. See
[Shares](../get-started/concepts.md#shares).

## Egress proxy

The part of `ap` that the guest's network connections go through. It
applies the network policy, and swaps a hidden secret's placeholder for
its value where the secret may go. See the
`NETWORK` entry in the [Agentfile reference](agentfile/_index.md).

## Grant

Something an Agentfile asks of your host, such as your files, a secret, or
the network. `ap` asks you to approve a grant before it uses it. See
[Grants](../get-started/concepts.md#grants).

## Guest

The Linux microVM that an agent runs in. Every run gets a new one. See
[The host and the guest](../get-started/concepts.md#the-host-and-the-guest),
and [The guest environment](guest-environment.md) for what it holds.

## Guest path

A path inside the guest, such as where `ADD` or `SHARE` puts a file.
`~/` in a guest path is `/home/agent`. See the paths entry in the
[Agentfile reference](agentfile/_index.md).

## Harness

The coding agent program that runs in the guest, such as Claude Code, Codex,
Antigravity, or OpenCode. An Agentfile's `AGENT` line picks it. See
[Agents and harnesses](../get-started/concepts.md#agents-and-harnesses).

## Harness hosts

The hosts that a harness needs for its model and its sign-in. They stay
allowed under `NETWORK -`, unless a `-` rule names one. OpenCode's follow from
the provider that `MODEL` names. See
[Harness hosts](agentfile/network.md#harness-hosts).

## Headless run

A run with a prompt that isn't empty, from `PROMPT` or `ap run -p`. It
streams the harness's output, and exits with the harness's status. See
[`ap` commands](cli/_index.md).

## Host

Your machine, where `ap` runs. See
[The host and the guest](../get-started/concepts.md#the-host-and-the-guest),
and [Host requirements](host-requirements.md) for what it needs.

## Host path

A path on your host, such as a file that `ADD` copies or a directory that
`SHARE` shares. See the paths entry in the
[Agentfile reference](agentfile/_index.md).

## Image

What `ap build` writes into your store: the agent's layers, and its run
instructions, kept as requests. Every run starts from it. See
[Images and layers](../get-started/concepts.md#images-and-layers).

## Interactive run

A run without a prompt, which opens the harness's own interface in your
terminal. `ap run -i` makes a run with a prompt interactive too. See
[`ap` commands](cli/_index.md).

## Layer

One part of an image. `AGENT` makes a layer, and so does each `ADD`,
`REPO`, `SKILL`, `PLUGIN`, and `MCP <source>`. The store keeps each layer
once, by its content, and every agent that needs it shares it. See
[Images and layers](../get-started/concepts.md#images-and-layers).

## Lockfile

`Agentfile.lock`, beside the Agentfile. It records what each version and
source resolved to, so that later builds resolve them the same way until
you run `ap update`. See
[Images and layers](../get-started/concepts.md#images-and-layers).

## Mirror rule

The rule that picks a guest path for `ADD` or `SHARE` when the line names
none, such as `~/data` for `./data`. See
[Paths](guest-environment.md#paths).

## Network policy

What an agent may reach on the network, from its `NETWORK` lines and
their default. It is a grant. See the `NETWORK` entry in the
[Agentfile reference](agentfile/_index.md).

## Pending changes

What an agent wrote in a copy-on-write share, which waits for you.
`ap diff` shows it, `ap apply` brings it back, and `ap discard` throws it
away. See [Shares](../get-started/concepts.md#shares).

## Persisted state

What an agent keeps from one run to the next, in your store: the sign-in
that `AUTH login` keeps, and the state that `PERSIST` names, such as the
harness's conversation history. A run throws away the rest of what it
writes outside its shares. See the `PERSIST` entry in the
[Agentfile reference](agentfile/_index.md).

## Phase

When an instruction acts: build, for one that `ap build` resolves, or
run, for one that `ap` binds each time the agent starts. See
[Images and layers](../get-started/concepts.md#images-and-layers).

## Placeholder

What the agent reads in place of a hidden secret: 32 random hexadecimal
characters, new on each run. The egress proxy swaps in the real value only
where the secret may go. See
[Environment variables](guest-environment.md#environment-variables).

## Run

One start of an agent, in a guest of its own. A run has a name, and
commands such as `ap logs` and `ap stop` take it. See
[The host and the guest](../get-started/concepts.md#the-host-and-the-guest).

## Run instruction

An instruction that the image keeps as a request, and that `ap` binds each
time the agent starts, such as `SHARE` or `NETWORK`. It never puts your
files or your environment into the image. See
[Images and layers](../get-started/concepts.md#images-and-layers).

## Run name

The 8 characters that name a run, such as `k3x9q2mf`. `ap ps` lists them.
See
[The host and the guest](../get-started/concepts.md#the-host-and-the-guest).

## Seal

A secret that `ap build` encrypts into the image, so that you can hand a
working agent to someone. At run time, it works as a secret does. See the
`SEAL` entry in the [Agentfile reference](agentfile/_index.md).

## Secret

A credential from your host that the agent can use without reading it.
A secret is hidden by default, so the agent reads a placeholder in its
place. A `visible` secret hands the agent the real value. See the `SECRET`
entry in the [Agentfile reference](agentfile/_index.md).

## Session

A run that a client of the control API, such as an editor, starts and
drives. It takes one prompt after another, and stays open between turns.
It is neither headless nor interactive. A called run is a session too.
See [`ap` commands](cli/_index.md).

## Share

A file or directory on your host that the agent sees live while it runs.
It is copy-on-write unless its mode is `rw` or `ro`. See
[Shares](../get-started/concepts.md#shares).

## Source

Where `REPO`, `PLUGIN`, `SKILL`, or `MCP` gets its content: a GitHub
shorthand, a forge or git URL, or a local path. `ap build` resolves each
remote source to a commit, and the lockfile records it. See the sources
entry in the [Agentfile reference](agentfile/_index.md).

## Store

The place on your host where `ap` keeps images, their layers, and each
agent's persisted state. See
[Images and layers](../get-started/concepts.md#images-and-layers).

## Tier

One of the three OS images that `OS` picks: `minimal`, `standard`, or
`desktop`, the default. See
[The operating system](guest-environment.md#the-operating-system).

## Turn

One prompt, and the agent's work on it until it stops. A turn ends with a
stop reason, such as `end_turn`. See [`ap` commands](cli/_index.md).

## Working directory

The directory that the harness starts in, where it reads a project's
instructions and settings. See
[The working directory](guest-environment.md#the-working-directory).
