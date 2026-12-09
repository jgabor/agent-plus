---
title: Agentfile reference
description: An entry for each instruction you can use in an Agentfile.
weight: 1
params:
  spec: [overview, example]
---

An Agentfile is a text file that declares an agent: which harness it
runs, what it knows, what it can reach on your host, and what it keeps
between runs. Its default name is `Agentfile`. `ap build` reads it and
builds the agent's image.

Each instruction has an entry here, with its syntax, what it does, its
defaults and errors, the grant it asks for, if any, and an example.

## Rules for every instruction

- [Format](format.md): lines, comments, arguments, text values, and
  variables.
- [Paths](paths.md): how host and guest paths resolve, and where files
  land when you give no destination.
- [Sources](sources.md): where `REPO`, `PLUGIN`, `SKILL`, and `MCP` get
  what they install.

## Instructions

| Instruction | Phase | Repeatable | What it does |
|---|---|---|---|
| [`AGENT`](agent.md) | build | no | Sets the harness and its version. It comes first, and every Agentfile has one |
| [`OS`](os.md) | build | no | Chooses the OS tier: `minimal`, `standard`, or `desktop` |
| [`SYSTEM`](system.md) | build | yes | Sets the harness's global instructions |
| [`PROMPT`](prompt.md) | build | no | Builds a prompt into the agent, which makes its runs headless |
| [`MODEL`](model.md) | build | no | Sets the model |
| [`EFFORT`](effort.md) | build | no | Sets how much the model reasons |
| [`MODE`](mode.md) | build | no | Sets how much the harness does without asking |
| [`ADD`](add.md) | build | yes | Copies files from your host into the image |
| [`REPO`](repo.md) | build | yes | Clones a git repository into the image |
| [`PLUGIN`](plugin.md) | build | yes | Installs a plugin, translated for the harness |
| [`SKILL`](skill.md) | build | yes | Installs Agent Skills |
| [`MCP`](mcp.md) | build | yes | Registers MCP servers |
| [`COMPRESSION`](compression.md) | build | no | Sets the zstd level of this Agentfile's layers |
| [`ENV`](env.md) | run | yes | Sets an environment variable the agent can read |
| [`SECRET`](secret.md) | run | yes | Gives the agent a credential it can use without reading it |
| [`SEAL`](seal.md) | build | yes | Encrypts a credential into the image, to hand a working agent to someone |
| [`AUTH`](auth.md) | run | no | Chooses how the harness signs in |
| [`SHARE`](share.md) | run | yes | Shares a file or directory from your host with the agent |
| [`WORKDIR`](workdir.md) | run | no | Chooses where the harness starts |
| [`PERSIST`](persist.md) | run | yes | Names the state that survives between runs |
| [`PERMISSIONS`](permissions.md) | run | yes | Allows or denies reads and writes of files in shares and persisted state |
| [`PORT`](port.md) | run | yes | Forwards a port in the guest to your host |
| [`NETWORK`](network.md) | run | yes | Allows or denies network destinations |
| [`POLICY`](policy.md) | run | yes | Chooses which other agents this agent may call |

## Build and run instructions

Each instruction has a phase, which says when `ap` reads what it names.

- A **build** instruction is resolved when you run `ap build`. What it
  names, such as a file, a repository, or a plugin, is captured into the
  image.
- A **run** instruction is kept in the image as a declaration, and is
  bound each time the agent starts. It never puts content from your disk
  or your environment into the image.

`ap build` reports every error it can find in the Agentfile itself. An
error that depends on your host at run time, such as a missing secret or
an unset variable, fails the run instead.

## Example

This Agentfile uses most of the instructions. Each entry explains its own
lines.

````
AGENT claude:2.1.319
OS standard

SYSTEM
```
You are a helpful assistant that can do many things.

You are particularly good at developing Rust applications that are simple
to use, even when they are very complex underneath.
```

MODEL opus
EFFORT high
AUTH login

SECRET GITHUB_PERSONAL_ACCESS_TOKEN @api.githubcopilot.com
ENV LOG_LEVEL debug

REPO jgabor/agent-plus
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art
MCP https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/github
ADD ./fixtures/database.sqlite
SHARE ./references
SHARE /var/log/output.log rw
WORKDIR ~/git/agent-plus

NETWORK -
NETWORK +kagi.com
NETWORK +github.com
NETWORK +mcp.context7.com
NETWORK +api.githubcopilot.com
NETWORK +https://codeberg.org/forgejo/forgejo
POLICY -
PORT 5173

COMPRESSION 3
````

The GitHub MCP server sends its token as `Bearer
${GITHUB_PERSONAL_ACCESS_TOKEN}`. In the guest, that variable holds a
placeholder, and the proxy puts the real token in its place only on
connections to `api.githubcopilot.com`.

The harness starts in `~/git/agent-plus`, because `WORKDIR` says so.
Without it, the harness would start in `/home/agent`, because the
Agentfile has two directories: the repository and `./references`.

The first `ap build` asks you to approve the Agentfile's
[grants](../../get-started/concepts.md#grants):

- the secret `GITHUB_PERSONAL_ACCESS_TOKEN`, hidden from the agent, and
  bound to `api.githubcopilot.com`
- write access to `/var/log/output.log`, which is also outside the
  Agentfile's directory
- the network policy: everything is denied, except `kagi.com`,
  `github.com`, `mcp.context7.com`, `api.githubcopilot.com`, one
  repository on Codeberg, and the hosts Claude Code needs for its model and
  sign-in
- the other agents it may call, which are none
