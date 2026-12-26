---
title: MCP
description: Register Model Context Protocol servers with the harness.
weight: 15
params:
  spec: [sources, grants, build, plugin, mcp, network,
    agents-calling-agents, harnesses]
---

```
MCP <source>
MCP <name> <url>
```

`MCP` registers Model Context Protocol servers with the harness.

| Phase | Repeatable |
|---|---|
| build | yes |

## Example

```
MCP https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/github
MCP example https://mcp.example.com/mcp
```

The first line registers the servers that the source declares. The second
registers one remote server, named `example`.

## Two forms

- `MCP <source>` registers the servers declared in the
  [source's](sources.md) `.mcp.json` or `mcp.json`. When the source has
  both, `ap` reads `.mcp.json` for `claude`, and `mcp.json` for any other
  harness. A `.mcp.json` with no `mcpServers` key is read as the servers
  themselves.
- `MCP <name> <url>` registers a remote server that speaks MCP over HTTP.
  A server that needs a header goes in a `.mcp.json` instead, where the
  header's value can name a [`SECRET`](secret.md) as `${VAR}`.

## Where servers run

- Every server runs in the guest, never on your host. To reach a server
  that has to live on your host, connect to `host.ap.internal`, which a
  `NETWORK` rule must allow (see [`NETWORK`](network.md#your-host)).
- Commands such as `npx` and `uvx` use the OS's toolchains. The packages
  they download at run time need `NETWORK` to allow the registry, and
  aren't in the lockfile. Locking them at build time is planned for
  after v0.1.0.
- The proxy carries the connections to a remote server, under `NETWORK`.
  `ap build` suggests a rule for each remote server whose host the policy
  denies.
- The adapter writes the servers from `MCP`, and `ap`'s own, into a file
  it manages. It points the harness at the file, as with `--mcp-config` for
  Claude Code, or writes it where the harness reads it, as with
  `~/.gemini/config/mcp_config.json` for Antigravity and
  `/etc/opencode/opencode.json` for OpenCode. So a rebuild's changes reach a
  persisted home. When `ap`'s own server would offer no tool, the adapter
  leaves it out.
- The harness also loads the servers it finds on its own, as it does on
  your host: a plugin's, a project's `.mcp.json`, Codex project
  configuration, `.agents/mcp_config.json` for Antigravity, or
  `opencode.json` and `.opencode` for OpenCode, those kept in Claude Code's
  `.claude.json`, and claude.ai connectors under a claude.ai sign-in.
  `NETWORK` applies to all of them.
- When a project's server in OpenCode has the name of one that the adapter
  wrote, OpenCode takes the adapter's.
- With OpenCode, the adapter turns OAuth off for a remote server, and has
  OpenCode offer each server's tools to the model as tools of their own, and
  not through its `execute` tool.
- A headless run holds its prompt, and a [session](../cli/api.md#sessions) its
  first, until every server has started or failed, for 15 seconds or more. After
  that, the run goes on without a server that is still starting:

  | Harness | Holds the prompt for at most |
  |---|---|
  | Claude Code | 15 seconds, or 30 when a server is from `MCP` or is `ap`'s own. `ENV CLAUDE_CODE_MCP_STARTUP_WAIT_MS` sets another limit, in milliseconds |
  | Codex | 15 seconds from 0.151.0. `mcp_optional_startup_grace_ms` in a project's `.codex/config.toml` sets another limit |
  | Antigravity | 15 seconds in a session, where only the servers from `MCP`, from plugins, and from the `.agents` of the project and of each `SHARE` and `REPO` directory hold the prompt. In a headless run, Antigravity waits as long as 10 minutes |
  | OpenCode | 15 seconds |

`ap`'s own server lets the agent call other agents, as
[`POLICY`](policy.md) allows, and gives it computer-use tools in the
`desktop` tier.

## Variables in a server

- A `${VAR}` in a server's configuration resolves against the guest's
  environment, which holds the `ENV` values and the `SECRET` placeholders.
- Codex expands no `${VAR}`, so the adapter gives Codex the variable's
  name where Codex reads one from the environment: a stdio server's `env`
  entry `X` whose value is `${X}`, a header whose value is `${VAR}`, and
  a server's one `Authorization` header when it is `Bearer ${VAR}`. The
  name is a letter or `_`, then letters, digits, and `_`. Any other
  `${VAR}` gets a build warning, and stays as it is.
- Antigravity expands no `${VAR}` in its `mcp_config.json`, so the adapter
  writes the variable's value in its place as each run starts. One that
  isn't set becomes nothing, and `${VAR:-default}` becomes the default when
  the variable isn't set or is empty.
- For OpenCode, the adapter writes each `${VAR}` as OpenCode's own
  `{env:VAR}`, which becomes nothing when the variable isn't set. OpenCode has
  no default, so `${VAR:-default}` gets a build warning, and stays as it is.
- Keys outside what `ap` models, such as Claude Code's `headersHelper` and
  `oauth`, are dropped, for Claude Code too.

## A source's directory

`ap build` captures the source's directory, without the files of a remote
source's submodules, and these refer to files in it:

- A stdio server's `command` with a `/` that starts with neither `/` nor
  `$` names a file in the directory. A bare name is looked up on `PATH`,
  as the harness does.
- An argument that is a relative path to a file in the directory names
  that file, as in `"args": ["./dist/index.js"]`. Every other value is
  written as it is, so `.` in `args` names the harness's working
  directory.
- A relative `cwd`, or one that starts with `${PLUGIN_ROOT}`, names a
  directory in the source's directory, and the server starts there on every
  harness. Claude Code ignores a `cwd`, so the adapter starts such a server
  through `/bin/sh`, which changes to the directory first.
- `${CLAUDE_PLUGIN_ROOT}` in a stdio server's `command`, `args`, or `env`
  names the source's directory on every harness.

Each `MCP` line with a source has a data directory,
`~/.local/share/ap/mcp/<id>`, where `<id>` is the first 16 hex digits of
the SHA-256 of a local source as written. For a remote source, it is of the
URL of its repository, followed by `/` and its subdirectory if it names
one. A shorthand's URL is `https://github.com/<owner>/<repo>`. So moving
the line, or moving to another commit, tag, or branch, keeps the directory,
and another source gets another one.

- `ap build` makes it in the image, empty, and the agent owns it.
- `${PLUGIN_DATA}` in a stdio server's `args`, `env`, or `cwd` names it on
  every harness, and the adapter sets `PLUGIN_DATA` to it in the
  server's environment. `ap build` makes a `cwd` inside it too.
- It is in the agent's home, so [`PERSIST home`](persist.md) keeps what
  the servers write there, through a rebuild too.

## Defaults

`MCP` has no default. Without it, the harness still has `ap`'s own server
when it offers a tool, and the servers the harness finds on its own.

## Errors

- a server named `ap`, in any tier, because `ap`'s own server has that
  name. The error names the server and its line.
- a server that breaks its file's format. The error names the file and
  the server.
- a file with a key twice in one object, even a key `ap` doesn't read.
  The error names the file and the key.
- a relative `command` that leaves the source's directory, such as
  `../tools/server`. The error names the server.
- a subdirectory that the source's commit doesn't have. The error names
  it.
- two components that the harness shows by the same name, from any
  `PLUGIN`, `SKILL`, or `MCP` (see [`PLUGIN`](plugin.md#names))
- with Codex, a server whose name the locked version of Codex won't start.
  From Codex 0.152.0, a name is ASCII letters, digits, and `_-:@/.`.
  Before it, a name is ASCII letters, digits, and `_-`.

A remote source fails the build, with an error that names it, when:

- one of its objects or pack indexes is larger than 512 MiB, or its pack
  indexes are larger than 512 MiB in all
- its directory would take more than 4 GiB in its layer. Each file,
  directory, and symlink counts its size in whole blocks of 4 KiB, and at
  least one block.
- listing its files would read more than 1 GiB of the tree below its
  subdirectory. Each entry read counts its path's length in whole blocks
  of 4 KiB, and at least one block.

These are warnings, and errors with `ap build --strict`:

- a server whose transport the harness doesn't have, `sse` or `ws` on
  Codex, Antigravity, and OpenCode. It isn't registered.
- with Codex, a `${VAR}` that the adapter can't hand to Codex
- with OpenCode, a server with a `${VAR:-default}`

## Grant

`MCP` asks for no grant of its own. A private source needs your git
credentials, and a local source outside the
[build context](paths.md#host-paths) needs your approval, as
[Sources](sources.md) says. Both are
[grants](../../get-started/concepts.md#grants).

The agent reaches a remote server only where `NETWORK` allows.
`NETWORK` is a grant, and a change that widens it makes a build ask
again.
