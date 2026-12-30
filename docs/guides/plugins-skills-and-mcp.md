---
title: Add plugins, skills, and MCP servers
description: Install plugins, skills, and MCP servers, and try your own.
weight: 6
params:
  spec: [sources, grants, build, run, model, mode, plugin, skill, mcp, auth,
    network, harnesses]
---

An Agentfile installs plugins, skills, and MCP servers into the agent's
image, written for the harness that `AGENT` names. Your own harness
configuration stays as it is, and so does your machine. This guide adds
each kind, reads what `ap build` says about them, and tries a plugin of
your own.

You need:

- `ap`, on a host that
  [Host requirements](../reference/host-requirements.md) lists
- `git` on your host, for sources that come from a repository

## Name a source

`PLUGIN`, `SKILL`, and `MCP` take a source, in one of four forms:

| Form | Example |
|---|---|
| Shorthand, for GitHub | `anthropics/skills/skills/algorithmic-art@main` |
| A directory's page | `https://github.com/anthropics/skills/tree/main/skills/algorithmic-art` |
| Git URL | `https://codeberg.org/forgejo/forgejo` |
| Local path | `./my-plugin` |

`ap build` fetches a remote source with your `git`, and records the commit
it resolved to in `Agentfile.lock`, so later builds use the same one. Run
`ap update` to move to newer commits. A source that needs your git
credentials, because it is private, is a grant, which `ap build` asks you
about before it uses them.

## Add a plugin

Make an agent, and add a plugin to its Agentfile:

```sh
ap init ~/agents/helper
```

```
AGENT claude
AUTH login
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
NETWORK -
POLICY -
```

`PLUGIN` reads a plugin in the Claude Code, Codex, Antigravity, or Agent
Plugins 1.0 format, and writes it for the harness that `AGENT` names. A
plugin's skills, commands, subagents, hooks, and MCP servers all come
along, where that harness has a place for them. OpenCode has no plugin format
of this kind, so for it, `ap` puts each component where OpenCode reads that
kind of file.

A marketplace lists plugins by name. To install from one, name the plugins
after its source, in place of the `PLUGIN` line above, because two plugins
with one name are an error:

```
PLUGIN anthropics/claude-plugins-official context7
```

A marketplace with no names is an error that lists its plugins, which is
one way to see what it has.

## Add skills

`SKILL` installs skills in the Agent Skills format:

```
SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art
SKILL anthropics/skills pdf docx
```

A source that is a skill's own directory, with a `SKILL.md`, installs that
skill. Any other source installs every skill under it, and names after the
source limit which ones.

## Add MCP servers

`MCP` with a name and a URL registers a remote server that speaks MCP over
HTTP:

```
MCP example https://mcp.example.com/mcp
NETWORK +mcp.example.com
```

`MCP` with a source registers the servers in its `.mcp.json` or
`mcp.json`. For a server of your own, in a directory `notes-server` beside
the Agentfile, `notes-server/.mcp.json` names the command that starts it:

```json
{
  "mcpServers": {
    "notes": {
      "command": "node",
      "args": ["./dist/index.js"]
    }
  }
}
```

```
MCP ./notes-server
```

- A server with a command runs inside the guest, never on your host.
  `./dist/index.js` names a file in the source's directory, and `node`
  comes from the OS's toolchains.
- `ap build` captures the directory as `ADD` does, so it leaves out the
  files that the directory's `.gitignore` files ignore. Make sure they
  don't ignore the file the server runs, such as a built `dist/`.
- A server started with `npx` or `uvx` downloads its package at run time,
  so `NETWORK` has to allow the registry, and the package isn't in the
  lockfile.
- `${VAR}` in a server's configuration resolves in the guest, where it can
  name an `ENV` value or a `SECRET`.
  [Give an agent secrets, and sign its harness in](secrets-and-sign-in.md#pass-a-secret-to-an-mcp-server)
  shows a server that sends a token it can't read.
- A server that has to run on your host is reached over the network, as
  `host.ap.internal`, with a `+` rule that names it, as
  [Write network rules](network-rules.md#reach-a-service-on-your-host)
  shows.

## Build, and read what it says

```sh
ap build ~/agents/helper
```

- **Network hints.** `ap build` lists each host that a plugin or MCP
  server declares, on a line such as `host mcp.example.com`. When the
  network policy would deny the host, its line suggests a rule for that
  exact host, such as `NETWORK +mcp.context7.com`. It never adds one. Add
  the rules for hosts you trust, build again, and approve the wider policy.
  A host that a variable stands for, as in `https://${MCP_HOST}/mcp`, isn't
  listed, because only a run knows it.
- **Warnings.** What the harness has no place for, such as a command under
  Codex or Antigravity, or a hook under OpenCode, is a build warning that
  names it. `ap build --strict` makes each warning an error.
- **Errors.** A broken component, such as a skill that breaks the Agent
  Skills specification, is an error that names its file. With
  `AGENT claude`, a skill that Claude Code loads all the same gets a build
  warning instead. Two components that the harness would show by the same
  name are an error too.

A new `PLUGIN`, `SKILL`, or `MCP` line needs no approval of its own,
unless its source is private, or a local path outside the Agentfile's
directory. The rules it needs do, as any wider network policy does.

## Try it in another harness

Change `AGENT claude` to `AGENT codex`, `AGENT antigravity`, or
`AGENT opencode`, and build again. For OpenCode, add a `MODEL` line too, such
as `MODEL anthropic/claude-haiku-5-5`, because under `NETWORK -`, the hosts of
its provider are the ones that stay allowed.

The same lines install the same plugins, skills, and servers, written for
that harness, and the warnings say what didn't carry over. Two plugins' MCP
servers that share a name work under Claude Code and Antigravity, which show
each with its plugin's name, but are an error under Codex and OpenCode, which
show a server by its name alone. So is a plugin's MCP server named `ap`,
because the guest's own server has that name. OpenCode shows a skill by its
name alone too, so there, two skills that share a name are an error as well.

## Try a plugin of your own

A local path installs a plugin you are writing. `ap build` captures it as
it captures a server's directory, without its git-ignored files:

```
AGENT claude
AUTH login
PLUGIN ./my-plugin
NETWORK -
POLICY -
```

Keep the plugin beside the Agentfile, as
`~/agents/plugin-lab/my-plugin`, and run the agent by its path:

```sh
ap run ~/agents/plugin-lab
```

A run by path rebuilds the agent first when anything changed, so each run
tries your latest edit. A local source outside the Agentfile's directory is
a grant, which the build asks you about.

## Know what the code can do

Plugins, skills, and MCP servers bring code that runs in the agent, with
its grants.

- They reach what `NETWORK` allows, and change what the agent's `rw` shares
  and persisted state hold. With `AUTH login`, they can read the harness's
  credential.
- `MODE` governs the harness's own tools, so it doesn't bind hooks and MCP
  servers.
- In a Codex agent, a plugin's hooks run without asking you to review them,
  outside Codex's sandbox, inside the VM.
- The harness also loads the servers it finds on its own, as it does on
  your host, such as those in a project's `.mcp.json`, or for Antigravity,
  its `.agents/mcp_config.json`, or for OpenCode, its `opencode.json`.
  `NETWORK` applies to them too.

## Next steps

- The [Manuals](../manuals/_index.md) cover building agents in depth.
- The [Agentfile reference](../reference/agentfile/_index.md) has the
  `PLUGIN`, `SKILL`, and `MCP` entries, and one for sources.
- SPEC.md's
  [`PLUGIN`](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#plugin)
  section lists the formats `ap` reads, and where each component goes.
