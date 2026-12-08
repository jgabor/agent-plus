---
title: Security
description: The boundary between an agent and your host, and each grant.
weight: 5
params:
  spec: [grants]
---

Agent+ keeps one promise about security. Every agent runs in its own VM,
and anything that reaches your host from it goes through a grant that you
approved.

## The boundary

- [The boundary](boundary.md) explains what keeps an agent apart from your
  host, what crosses it, and where it stops protecting you.
- [Approving grants](approval.md) explains when `ap` asks you to approve
  grants, and how to approve them without a terminal.

## Grants

A grant is something an Agentfile asks of your host. Each has a page,
which says what it lets through, what `ap build` shows before you approve
it, and how to keep it narrow.

| Grant | Asked for by |
|---|---|
| [Host paths](host-paths.md) | A path outside the Agentfile's directory, in `ADD`, `SHARE`, a local source, or a path in `SYSTEM` or `PROMPT` |
| [Write access](write-access.md) | `SHARE` with `rw` |
| [Host environment variables](environment-variables.md) | `$NAME` in an `ENV` value |
| [Secrets](secrets.md) | `SECRET`, `SEAL`, `AUTH key`, and `AUTH token` |
| [Git credentials](git-credentials.md) | A private source in `REPO`, `PLUGIN`, `SKILL`, or `MCP` |
| [Network policy](network.md) | `NETWORK`, or its default |
| [Agents it may call](agent-calls.md) | `POLICY`, or its default |
