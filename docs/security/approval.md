---
title: Approving grants
description: When ap asks for approval, and what to do without a terminal.
weight: 2
params:
  spec: [grants, run, ap-build, ap-inspect, questions, ap-pull, share,
    permissions, port, agents-calling-agents]
---

A grant is something an Agentfile asks of your host. `ap` asks you to
approve an Agentfile's grants before it uses them, and remembers what you
approved. This page explains when it asks, and what you can do instead of
answering on a terminal.

## The first build

The first `ap build` of an Agentfile lists all its grants, and asks you to
approve them. Each grant's page says what the list shows for it.

`ap` keeps the approval with the Agentfile's canonical path on your host,
not with the agent's name. So an Agentfile in another directory never
inherits it.

## Later builds

A later build asks again when a grant widens, and shows what changed. It
doesn't matter who changed the Agentfile. A wider grant that arrives with
`git pull`, or with an agent's change that you applied, is caught at your
next build.

A build that only narrows grants doesn't ask, and neither does a change
that touches no grant, such as a new `PLUGIN`. Each grant's page lists
what widens it.

## Every run

A share's source resolves again at every run. If it now leads somewhere
you haven't approved, for example because `data` became a symlink to
`~/.ssh`, the run asks you again before the VM starts. What you approve
then is added to the Agentfile's approval, so the next run doesn't ask.
[Host paths](host-paths.md#at-every-run) explains the other checks
that a run makes.

## What needs no approval

Options that you type on the command line, such as `ap run --share .`,
need no approval, and neither does `PORT`.
[The boundary](boundary.md#what-crosses) says why. `PERMISSIONS` needs
none either, because it grants nothing on your host.

## Without a terminal

Without a terminal, a build or a run that needs approval fails, and
`ap run` exits with status 125. Two things approve instead:

- **A file.** `--approve=<file>`, on `ap build` and `ap run`, approves
  exactly the grants that `<file>` lists, and fails if the Agentfile asks
  for more. The file has the form that `ap inspect <agent> --grants`
  prints. In CI, keep it where the code under test can't change it, or
  that code could approve its own grants.
- **A control API client.** A session asks its client, such as an editor,
  in place of a terminal. The question about a grant offers to allow it
  always, or to reject it. A no ends the session's run.

## Prompts show names as they are

An approval prompt escapes control characters and bidirectional overrides
in paths, names, and hosts. So a grant shows as it is, and a path can't
pass for another one in the list that you approve. `ap diff` and
`ap logs` escape the names that an agent chose in the same way.

## Runs that another agent starts

A run that another agent starts never rebuilds the agent it runs. When it
needs approval, such as for a share that now leads somewhere new, `ap`
asks you, on the terminal or control API client that started the first
run of the chain. It never asks the agent that made the call. When that
first run is a headless `ap run`, which reads none of your keys, the
question is denied. The calling agent can pass a prompt, but no options.

## Images you didn't build

An image that wasn't built from a local Agentfile has no build context.
Such an image is one that `ap build --exe` exported, or, once `ap pull`
exists, one pulled from a registry.

- It asks for approval on its first run, and `ap` keeps the approval with
  the image's digest, which the question shows. It asks only for what a run
  uses, so what only its build read isn't listed.
- Every `SHARE` in it is a grant, approved by the path it leads to. A
  relative `SHARE` resolves against the directory you start it from.
- Its persisted state is kept under its digest, never under a local
  agent's name, so it never sees a local agent's sign-in. A new version of
  the image starts with empty state.

## What you approved

`ap inspect <agent>` shows the grants you approved for an agent.
`--grants` prints them in the form that `--approve=<file>` reads, and
`--network=<destination>` says whether the agent may reach a destination,
and which rule decides. The [`ap` commands](../reference/cli/_index.md)
section will have a page for each command.

## See also

- [Grants in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#grants)
- [Questions in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#questions),
  for the questions that a session asks its client.
