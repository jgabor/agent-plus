---
title: Agent+ documentation
description: Learn Agent+, run your first agent, and look up how it works.
params:
  spec: []
---

Agent+ runs coding agents, such as Claude Code, Codex, Antigravity, and
OpenCode, in isolated, disposable microVMs. You describe an agent in one
file, its Agentfile. `ap`, a single binary, builds the agent from it and runs
it.

Agent+ is in development. v0.1.0 isn't out yet, and a preview may come
before it, on the
[releases page](https://github.com/jgabor/agent-plus/releases).
[Install ap](get-started/install.md#what-a-preview-lacks) says what a preview
lacks.

These pages describe the product as
[SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md) specifies
it. The [roadmap](https://github.com/jgabor/agent-plus/issues/158) shows what
works today.

## Start here

[Get started](get-started/_index.md) explains what Agent+ is and what your
machine needs. Then it walks you through a first agent, from its Agentfile
to bringing its changes back to your project.

## Sections

- [Get started](get-started/_index.md): what Agent+ is, installing `ap`, a
  first agent, and the concepts behind it.
- [Guides](guides/_index.md): walk-throughs of common tasks.
- [Manuals](manuals/_index.md): one manual for each area of the product.
- [Reference](reference/_index.md): each Agentfile instruction, each `ap`
  command, the guest environment, the host requirements, and a glossary.
- [Security](security/_index.md): the boundary between an agent and your
  machine, and what each grant lets through it.
