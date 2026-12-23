---
title: What is Agent+?
description: How Agent+ runs coding agents in disposable microVMs.
weight: 1
params:
  spec: [agentfile-reference, overview, grants, run, agent, os, system, plugin,
    share, network, policy, harnesses]
---

Agent+ runs coding agents in isolated, disposable machines. You describe an
agent in a text file, its Agentfile: which harness it runs, such as Claude
Code, Codex, Antigravity, or OpenCode, what it knows, and what it may reach.
`ap build` turns the Agentfile into an image, and `ap run` starts that image
in a Linux microVM of its own.

## The problem

Trying a new plugin, skill, or MCP server usually means installing it into
the same harness configuration you use for real work. The code you haven't
read then runs with your credentials, your files, and your network, and
undoing it is manual. Every harness also keeps its own configuration
directory and plugin format, so trying the same thing in a second harness
means learning a second format.

## What Agent+ does

- **One file declares the agent.** The Agentfile lists the harness, its
  instructions, plugins, skills, MCP servers, and files, and what the agent
  may reach on your machine.
- **Every run gets its own machine.** `ap run` boots a microVM with its own
  kernel, filesystem, and network policy. When the run ends, the machine
  stops, and what the run wrote in it is gone, apart from the state the
  Agentfile asks to keep. The harness's configuration comes from the
  Agentfile, so your own, such as `~/.claude`, stays out of it.
- **Your machine stays yours.** What an Agentfile asks of your machine is
  a grant, which you approve before `ap` uses it: files outside the
  Agentfile's directory, write access, environment variables, secrets, your
  git credentials, the network, and the other agents it may call. A
  directory you share is copy-on-write by default, so you review what the
  agent changed, and bring it back when you choose.
- **Any harness.** An Agentfile describes intent, and an adapter for each
  harness writes it into that harness's own files. To try the same agent in
  another harness, you change one line. With OpenCode, `AUTH key` also needs
  a `MODEL` line, which names the model's provider. So does a closed network,
  unless a rule allows the model's host.

## An Agentfile

Here is a small one:

```
AGENT claude
SYSTEM You are a careful reviewer. Prefer small diffs.
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
NETWORK -
NETWORK +mcp.context7.com
POLICY -
```

- `AGENT claude` runs Claude Code, at its latest version. `AGENT codex`
  would run Codex, `AGENT antigravity` would run Antigravity, and
  `AGENT opencode` would run OpenCode.
- `SYSTEM` sets the harness's global instructions. For Claude Code, the
  adapter writes them to `~/.claude/CLAUDE.md` in the guest, for Codex to
  `~/.codex/AGENTS.md`, for Antigravity to `~/.gemini/AGENTS.md`, and for
  OpenCode to `~/.config/opencode/AGENTS.md`.
- `PLUGIN` installs a plugin from GitHub, translated for the harness that
  `AGENT` names.
- `NETWORK -` denies every destination that no rule allows, and
  `NETWORK +mcp.context7.com` allows the host the plugin talks to. The
  hosts the harness needs for its model and sign-in stay allowed.
- `POLICY -` lets the agent call no other agent, as no `POLICY` line
  would. `POLICY +` would let it call any agent in your store.

Each instruction acts at one of two times. Build instructions, such as
`SYSTEM` and `PLUGIN`, are resolved when you run `ap build`, and what they
name goes into the image. Run instructions, such as `NETWORK`, are kept in
the image as requests, and apply each time the agent starts. A run
instruction never puts your files or your environment into the image.

## What the agent's machine has

The agent runs as `agent`, a user without root, in a Debian-based Linux.
Its OS comes in three tiers, and the default is `desktop`:

| Tier | Holds |
|---|---|
| `minimal` | the harness, a shell, git, and coreutils |
| `standard` | `minimal`, plus toolchains for Rust, Go, Python, Node.js, and C |
| `desktop` | `standard`, plus a desktop with Chromium, and tools for computer use |

On the desktop, the agent clicks and types inside its own VM, never on
your screen. `ap run --gui` shows the agent's desktop in a window on yours.

## Next steps

[Install ap](install.md) says what your machine needs.
