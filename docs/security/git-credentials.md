---
title: Git credentials
description: Your git credentials, for a private source that a build fetches.
weight: 7
params:
  spec: [sources, grants, build, repo, plugin, skill, mcp]
---

`ap build` fetches a remote source with the `git` on your host, and tries
without credentials first. A private source then needs your own git
credentials. Using them is a grant, because otherwise an Agentfile could
copy your private code into its agent.

## What asks for it

A remote source in `REPO`, `PLUGIN`, `SKILL`, or `MCP` that can't be
fetched without credentials:

```
REPO my-org/private-app
PLUGIN my-org/private-plugins/reviewer@main
```

A local path, such as `PLUGIN ./my-plugin`, isn't fetched with `git`, so
it needs no credentials. Outside the Agentfile's directory, it is a
[host path](host-paths.md).

The [Agentfile reference](../reference/agentfile/_index.md) will have an
entry for each instruction.

## What it lets through

Your credentials are your ssh-agent, and the credential helpers in your
system and global git configuration. `ap build` uses them on your host,
and only during the build, and they never reach the VM. What reaches the
agent is what they fetch: the private source's files, in the image.

With your credentials, `git` also reads the rest of your system and global
configuration, and your `~/.netrc`, as it always does. `ssh` signs in only
with your ssh-agent, and reads none of your ssh configuration.

Whether or not it uses credentials, `ap build` lets `git` use only the
`https` and `ssh` transports, and `git` checks nothing out and runs no
hook.

## What `ap build` shows

A build can't know that a source is private until its fetch without
credentials fails. Then it asks you to approve your credentials for that
source, before it uses them. The lockfile records that the source needs
them, so a later build asks before it fetches.

The list names each source that needs your credentials. A later build
asks again for a source that newly needs them.

## Keeping it narrow

- Use public sources where you can, because they need no credentials.
- Read the sources of an Agentfile you didn't write before you approve
  your credentials for one. The agent gets whatever they fetch.
- Commit `Agentfile.lock`, so a build knows which sources need your
  credentials, and asks before it fetches.
- These credentials can't push from the VM. To let an agent push, give it
  a [secret](secrets.md), such as `GITHUB_TOKEN` bound to `github.com`.

## See also

- [Sources in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#sources)
- [`REPO` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#repo)
- [`PLUGIN` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#plugin)
- [`SKILL` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#skill)
- [`MCP` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#mcp)
