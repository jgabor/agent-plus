---
title: Your first agent
description: Build an agent, run it on a project, and bring its changes back.
weight: 3
params:
  spec: [sources, grants, build, run, ap-init, agent, plugin, auth, share,
    network, policy]
---

This page walks you through one agent, from its Agentfile to bringing its
work back to your project. The agent runs Claude Code with the Context7
plugin, which looks up current documentation for libraries.

You need:

- `ap`, on a host that
  [Host requirements](../reference/host-requirements.md) lists
- `git` on your host, because the plugin comes from GitHub
- an account that Claude Code can sign in with

## Write the Agentfile

Create the agent's directory and its Agentfile:

```sh
ap init try-context7
```

This writes `try-context7/Agentfile`. The new Agentfile signs the harness
in through its own login flow, and starts closed: the network is denied,
except for the hosts the harness needs for its model and sign-in, and the
agent may call no other agent.

Open the Agentfile, and add the plugin and the host its server lives at.
It then reads:

```
AGENT claude:latest
AUTH login
NETWORK -
NETWORK +mcp.context7.com
POLICY -

PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
```

- `AGENT claude:latest` runs the latest version of Claude Code. `AGENT`
  always comes first.
- `AUTH login` signs in through Claude Code's own login flow, and keeps the
  sign-in between runs.
- `NETWORK -` denies every destination that no rule allows.
  `NETWORK +mcp.context7.com` allows that host and its subdomains.
- `POLICY -` lets the agent call no other agent.
- `PLUGIN` installs the plugin from its GitHub page, translated for the
  harness that `AGENT` names.

## Build it

```sh
ap build ./try-context7
```

`ap build` reads the Agentfile and writes an image into your local store.
The image is named `try-context7`, after its directory. The first build
also fetches the plugin with your `git`, and downloads Claude Code and the
OS image.

The first build lists the agent's grants, which are what it asks of your
host, and asks you to approve them. `ap` uses a grant only after you
approve it. For this Agentfile, there are two:

- the network policy: deny by default, and allow `mcp.context7.com` and
  the hosts Claude Code needs for its model and sign-in
- the agents it may call: none

The approval belongs to this Agentfile, by its path on your host. A later
build asks again when a grant widens, such as for a new host. A change that
narrows a grant, or touches none, such as another plugin, doesn't ask.

The build also writes `Agentfile.lock` beside the Agentfile. It records the
exact version of Claude Code, the OS image, and the plugin's commit, so the
next build uses the same ones. Commit it with the Agentfile, and run
`ap update` when you want newer ones.

If you had left out `NETWORK +mcp.context7.com`, `ap build` would suggest
that rule, because the plugin declares that its server lives at that host.
`ap` never adds a rule itself.

## Run it

```sh
ap run try-context7
```

`ap run` boots a microVM from the image, and opens Claude Code in your
terminal.

Sign in once, with `/login` in Claude Code. When Claude Code asks to open
its sign-in page, `ap` asks you first, on the bottom line of your terminal.
Say yes, and the page opens in your browser. When you finish there, the
page sends you back to Claude Code inside the VM. `AUTH login` keeps the
sign-in, so the next run starts signed in.

Ask Claude Code about a library you use, and it can look the library up
through the plugin.

When you exit Claude Code, the run ends, and its VM stops. What the run
wrote inside the VM is gone, apart from the sign-in. Your own `~/.claude`
was never involved.

## Point it at a project

Go to a project of yours, and share it with a run:

```sh
cd ~/code/my-project
ap run try-context7 --share .
```

`--share .` shares your current directory with this one run, at
`~/my-project` in the guest, and Claude Code starts there. You typed it, so
it needs no approval.

The share is copy-on-write. The agent can read your files and change them,
but its changes are kept apart, as the run's pending changes, and your
files stay as they are. Ask the agent for a change, for example to add a
section to the README that lists the dependencies, and then exit.

## Review the changes

```sh
ap diff try-context7
```

`ap diff` prints what the run changed, as a diff against your files as they
are now, in the form `git diff` prints. When the share's root holds a
`.git` directory, its first line says how many commits the agent's branch
would carry.

`ap diff` works while a run goes on, too. Pending changes outlast the run,
so you can review them later. A new run starts from your files as they
are, not from earlier changes that you haven't applied.

## Bring them back

```sh
ap apply try-context7
```

When the share's root holds a `.git` directory, as the main working tree of
a git repository does, `ap apply` brings the agent's work back as a new
branch, `ap/try-context7/<run>`. `<run>` is the run's name, eight
characters such as `k3x9q2mf`. The branch holds the agent's commits, and,
if it left files uncommitted, one more commit with them. Your working tree,
your `HEAD`, your index, your hooks, and your config stay as they were.

Review the branch as you would a stranger's pull request, then merge it if
you want it:

```sh
git log -p HEAD..ap/try-context7/k3x9q2mf
git merge ap/try-context7/k3x9q2mf
```

Otherwise, `ap apply` writes the agent's changes into your files, and
removes the files it deleted. That includes a linked worktree, whose `.git`
is a file, not a directory. A file that you changed after the agent first
wrote it isn't applied. `ap apply` reports it, and it stays pending.

Either way, `ap apply` leaves your git hooks and config alone, and applies
no file inside a `.git` directory, because hooks and config can run
commands on your host.

To throw the changes away instead:

```sh
ap discard try-context7
```

`ap apply` and `ap discard` refuse while the run is still going, so exit
the agent first. Given an agent's name, they act on its one run with
pending changes. When several runs have pending changes, they list the
runs, and you pass the name of the one you mean.

## Give it a prompt

```sh
ap run try-context7 --share . -p "Find unused dependencies and explain them."
```

With a prompt, the run is headless. It streams Claude Code's output, and
exits with Claude Code's status. A headless run can't complete a login
flow, so sign in with an interactive run first.

## When the network says no

Under `NETWORK -`, the agent reaches only the hosts you allowed, and its
harness's own. When a run ends, `ap` prints the hosts that `NETWORK`
blocked, and the rule that would allow each one. It never asks during the
run. To allow a host you trust, add its rule to the Agentfile:

```
NETWORK +docs.rs
```

Then build the agent again, and approve the wider network policy it asks
you about. A run that names the agent by its path, as in
`ap run ./try-context7`, rebuilds it first when its Agentfile changed.

## Next steps

- [Concepts](concepts.md) explains the ideas this page used: agents and
  harnesses, the host and the guest, images and layers, grants, and
  shares.
- The [Agentfile reference](../reference/agentfile/_index.md) and the
  [`ap` commands](../reference/cli/_index.md) cover each instruction and
  command.
