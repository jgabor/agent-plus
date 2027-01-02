---
title: PLUGIN
description: Install a plugin, translated for the agent's harness.
weight: 13
params:
  spec: [sources, grants, build, run, plugin, harnesses]
---

```
PLUGIN <source> [<name>...]
```

`PLUGIN` installs a harness plugin. `ap` translates it for the harness
that `AGENT` names, whatever format the plugin was written in.

| Phase | Repeatable |
|---|---|
| build | yes |

## Example

```
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
PLUGIN anthropics/claude-plugins-official context7 github
```

The first line installs one plugin from its page on GitHub. The second
installs two plugins, `context7` and `github`, from a marketplace.

## Plugins and marketplaces

`<source>` is a [source](sources.md).

- With `<name>` arguments, `<source>` must be a marketplace, and the names
  pick the plugins to install from it.
- Without names, `<source>` must be a plugin.

## Formats

`ap` reads these formats:

| Format | Plugin manifest | Marketplace manifest |
|---|---|---|
| Claude Code | `.claude-plugin/plugin.json` | `.claude-plugin/marketplace.json` |
| Agent Plugins 1.0 | `plugin.json` at the plugin's root, with `$schema` set to `https://agent-plugins.org/schemas/1.0.0/plugin.schema.json` | none |
| Codex | The Agent Plugins 1.0 `plugin.json` at the plugin's root, or else `.codex-plugin/plugin.json` | `.agents/plugins/marketplace.json` |
| Antigravity | `.antigravity-plugin/plugin.json`, or else `.gemini-plugin/plugin.json`, or else a `plugin.json` at the plugin's root, with `$schema` set to `https://antigravity.google/schemas/v1/plugin.json` | none |

- A plugin with several manifests is read from the one native to the
  harness, then from Agent Plugins 1.0, then from the others in the
  table's order. No format here is native to OpenCode.
- Without names, a source with no plugin manifest and no marketplace
  manifest is read as a Claude Code plugin, from Claude Code's default
  locations, and is named after its directory.
- A root `plugin.json` in the Agent Plugins 1.0 format is read as Codex
  reads it, whatever the harness. The plugin's name comes from
  `plugin.json`, its skills from `skills/`, and its MCP servers from
  `mcp.json`. It has no hooks, because Codex loads none from it. When the
  plugin names hooks anyway, `ap build` warns and names where: the `hooks`
  key of its `extensions.com.openai` object, or of
  `.codex-plugin/plugin.json` when that object is absent, or else
  `hooks/hooks.json`. `ap` reads none of those hooks.
- An Antigravity plugin's skills come from `skills/` and the folders that
  its manifest's `skills` names, its subagents from the Markdown files
  directly in `agents/`, its hooks from `hooks.json`, and its MCP servers
  from `mcp_config.json`. With no name in its manifest, it is named after
  its directory. `ap` leaves out a hook that sets `enabled` to false.

## How ap translates a plugin

`ap` reads the plugin into a neutral model with five kinds of components:
skills, commands, subagents, hooks, and MCP servers. It then writes the
model as a plugin in the harness's own format, for the harness version in
the lockfile. OpenCode has no such format, so there, `ap` writes each
component where OpenCode reads that kind of file.

| Component | `claude` | `codex` | `antigravity` | `opencode` |
|---|---|---|---|---|
| Skills | `skills/` | `skills/` | `skills/` | `~/.config/opencode/skills/<plugin>/` |
| Commands | `commands/` | none | none | `~/.config/opencode/commands/<plugin>/` |
| Subagents | `agents/` | none | `agents/` | `~/.config/opencode/agents/<plugin>/`, as subagents |
| Hooks | `hooks/hooks.json` | `hooks/hooks.json` | `hooks.json` | none |
| MCP servers | `.mcp.json` | `mcp.json`, or `.mcp.json` with `.codex-plugin/plugin.json` | `mcp_config.json` | `/etc/opencode/opencode.json`, the adapter's file |

- Claude Code gets `.claude-plugin/plugin.json`, and Antigravity gets
  `.antigravity-plugin/plugin.json`. Codex gets a root `plugin.json` in
  the Agent Plugins 1.0 format, unless the plugin has a hook on an event
  Codex fires. Then Codex gets `.codex-plugin/plugin.json`, because Codex
  loads no hooks from a root `plugin.json`. OpenCode gets no manifest.
- A component with no equivalent in the harness, such as a command for
  Codex or Antigravity, a subagent for Codex, any hook for OpenCode, or a
  hook on an event the harness never fires, gets a build warning that names
  it.
- `ap` installs a plugin in the harness's own format as it is. It warns about
  a component there that the harness wouldn't load or run as written, and
  keeps it.
- With `AGENT claude`, a command or a subagent whose file is over 1 MiB gets a
  build warning, because Claude Code never loads it. In a plugin that `ap`
  translates, the translated file counts, and `ap` leaves the subagent out.
- For Codex and Antigravity, a hook handler of a type the harness doesn't
  run, such as `http` or `prompt`, is left out with a warning that names it.
  A hook left with no handler is left out too.
- A plugin that `ap` translates keeps its other files, so a script that a
  server or a hook runs is still there. `ap` replaces only the files and
  folders the harness reads components from.
- Except as this section says for Antigravity and OpenCode, `ap` writes each
  component's own settings as the plugin sets them, such as a command's model
  and allowed tools, or an MCP server's `env`.
  `MODEL`, `EFFORT`, `MODE`, `ENV`, and `SECRET` don't change them.
- In an MCP server, `${CLAUDE_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_DATA}`
  become `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` for Codex and Antigravity,
  and the other way around for Claude Code. A `${VAR}` in a server resolves
  as [`MCP`](mcp.md) says, apart from what this section says about Codex,
  Antigravity, and OpenCode.
- Codex starts a plugin's stdio server only by a bare command or a path
  in the plugin. A server with another command gets a warning, and isn't
  installed. A server with a `${VAR}` that Codex doesn't set gets a
  warning, and keeps the text as it is.

In a Codex agent, a plugin's hooks run without asking you to review them,
in a headless and an interactive run, and outside Codex's sandbox. The
adapter passes `--dangerously-bypass-hook-trust` to Codex.

With Antigravity:

- A subagent keeps its name, its description, and its tools, and nothing
  else. Each tool becomes Antigravity's own, such as `read_file` for `Read`
  and `run_command` for `Bash`. One that Antigravity has no tool for is
  left out with a warning that names it.
- Antigravity gives each subagent the tools of every MCP server, whatever
  its `tools` says. A server's tool in its `disallowedTools` gets a warning
  that the subagent keeps it.
- A subagent is left out, with a warning that names it, when it has a name
  that Antigravity keeps for its own, `self`, `deepagent`, `review-agent`,
  or `teamwork`. So is the second of two in different folders that have one
  name, or whose files do.
- A `SessionStart` hook runs only when a conversation starts. So one whose
  matcher leaves that out, such as `resume`, is left out with a warning
  that names it.
- An MCP server's `command` that names a file in the plugin, such as
  `${CLAUDE_PLUGIN_ROOT}/server`, becomes the file's path in the guest. Any
  other `${VAR}` in a server gets a warning, and stays as it is, unless it
  is `${PLUGIN_ROOT}` or `${PLUGIN_DATA}` in a stdio server's `args`, `env`,
  or `cwd`.

Antigravity runs a hook's command in its plugin's folder. So a hook from an
Antigravity plugin runs there under Claude Code and Codex too. OpenCode runs
no hooks of this kind.

Antigravity runs a `PostToolUse` hook after a tool that failed too, so one
from an Antigravity plugin also goes on `PostToolUseFailure` for Claude Code.
Codex runs one after a command that fails, but not after any other tool that
fails, so one kept on any tool but `run_command` gets a warning.

So a Codex plugin's `PostToolUse` hook that runs for `Bash` also goes on
`PostToolUseFailure` for Claude Code, for `Bash` alone. After a command that
fails, its script gets the output in `error`, and not in `tool_response`. To
give the model context then, it has to answer with that event's name in
`hookEventName`.

Claude Code and Codex name some tools differently. So for Codex, `ap` adds
Codex's names to the matcher of a Claude Code plugin's hook, such as
`spawn_agent` for `Task`. For Claude Code, it adds `Edit` and `Write` to a
Codex plugin's hook on `apply_patch`. A hook on a tool that `ap` knows no
name for in the harness, such as `Read` for Codex, may never run, and gets a
warning that names the tool.

They also give a hook's script some calls in different forms. Claude Code
gives an `Edit` as a `file_path` and the text to change, and Codex gives an
`apply_patch` as one patch. So a hook that runs for a tool that edits files,
starts a subagent, or reads the web gets a warning, because a script written
for only one of the two can't read such a call in the other.

With OpenCode:

- The plugin's other files stay in a directory of the plugin's own. An MCP
  server gets that directory's path in the guest in place of
  `${CLAUDE_PLUGIN_ROOT}` and `${PLUGIN_ROOT}`. In place of
  `${CLAUDE_PLUGIN_DATA}` and `${PLUGIN_DATA}`, it gets the plugin's data
  directory, `~/.local/share/ap/plugins/<plugin>`.
- A command keeps its `description` and `model`, and a subagent its
  `description`, `model`, `tools`, and `disallowedTools`. A field that
  OpenCode can't take, such as a `model` with no provider or a command's
  allowed tools, is left out with a warning that names the file and the
  field. A `model` of `inherit` gets no warning.
- A field of a skill's `SKILL.md` that Claude Code acts on and OpenCode
  ignores, such as its allowed tools, gets a warning.
- In a command, a subagent, and a skill's `SKILL.md`, `${CLAUDE_PLUGIN_ROOT}`
  becomes the path in the guest of the plugin's directory, and
  `${CLAUDE_PLUGIN_DATA}` that of its data directory. Any other variable stays
  as it is, such as `${PLUGIN_ROOT}`, or `$CLAUDE_PLUGIN_ROOT` with no braces.
- In a skill's `SKILL.md`, a path that starts with `../` becomes its path in
  the guest when it names a file or a folder of the plugin, or goes through a
  symlink in it. Such a path holds only letters, digits, and `/._-+@%~`, so in
  `../../scripts/*.sh`, it is `../../scripts/`. A path of only `..` parts, such
  as `../..`, stays as it is, because it can be about your project. So does any
  other relative path, and each one in a command or a subagent.
- A symlink in a skill's folder that leads out of the folder but not out of the
  plugin, such as `scripts -> ../../scripts`, leads to the same place in the
  plugin's directory in the guest.
- Nothing else in a skill's folder changes, so variables and paths in its other
  files stay as they are.
- A subagent's tools become permission rules, which the adapter writes with
  those of [`MODE`](mode.md). So a tool that the plugin allows still asks, or
  is refused, as the mode says.
- One permission covers every tool that edits files. So a subagent that may
  use one of them may use each, and one that may not use one of them may use
  none.
- A tool in `tools` that OpenCode doesn't have is left out with a warning. In
  `tools` and `disallowedTools`, so are `mcp__*` and a tool of another
  plugin's MCP server.
- A shell command in a plugin's command, `!` and then text in backticks, runs
  without asking in any mode. With `MODE read`, `ask`, or `edit`, it gets a
  warning.
- A command or a subagent whose name can't be a file's, such as one with a
  `/`, is left out with a warning that names it.

## Names

Two components that the harness shows by the same name are an error,
whether they come from `PLUGIN`, `SKILL`, or `MCP`. These don't count as
the same name:

- a plugin's skill, and one with its name from another plugin or from
  `SKILL`, because the harness shows it as `<plugin>:<name>`. With
  `AGENT claude`, the same goes for a plugin's command or subagent. With
  `AGENT opencode`, two skills with one name are an error, because OpenCode
  shows a skill by its name alone. It shows a command as `/<plugin>/<name>`
  and a subagent as `<plugin>/<name>`, so those don't collide with another
  plugin's.
- with `AGENT claude` or `AGENT antigravity`, a plugin's MCP server and one
  with its name from another plugin or from `MCP`. Claude Code shows it as
  `plugin:<plugin>:<name>`, and Antigravity as `<plugin>_<name>`.
  Antigravity writes a `_` for each character of the plugin's name but an
  ASCII letter or digit, `_`, and `-`, so the server `x` of a plugin `a.b`
  does collide with the server `x` of a plugin `a_b`. With `AGENT codex` or
  `AGENT opencode`, two servers with one name are an error, because the
  harness shows a server by its name alone.
- a subagent, or an MCP server, and a component of another kind, because
  subagents and MCP servers each have names of their own. A skill and a
  command with one name do collide, because Claude Code runs both as
  `/<plugin>:<name>`.

## Defaults

Without names, the source is one plugin. A plugin with no manifest is
read as a Claude Code plugin.

## Errors

- a source that is only a marketplace, with no names. The error lists its
  plugins.
- a source with nothing where Claude Code would look, and no manifest
- a root `plugin.json` with neither the Agent Plugins 1.0 `$schema` nor
  Antigravity's, in a plugin with no other manifest. The error names the
  `$schema` it has, if any.
- a manifest that is a symlink, or is in a folder that is one, such as
  `.antigravity-plugin -> x`, when it is the first in the order above, or is
  the `.codex-plugin/plugin.json` that `ap` reads with a root `plugin.json`.
  The error names it. A root `plugin.json` that is a symlink counts as one
  with either `$schema`.
- a broken component, such as a skill that breaks the Agent Skills
  specification, a hooks file that isn't one, or an MCP server that breaks
  its file's format. The error names the component's file. With
  `AGENT claude`, such a skill gets a warning instead, and is installed,
  because Claude Code loads it. It stays an error when its name and the
  plugin's take more than 255 characters together.
- a manifest, hooks file, or MCP file with a key twice in one object. The
  error names the key.
- a manifest's `name`, or a key that `ap` reads components from, that is
  `null` or of a kind the format doesn't take. The error names it.
- a path to a component that doesn't start with `./`, has a `..` part, or
  names nothing in the plugin. The error names it. The plugin's root, `./`
  or `.`, is a path only in a Claude Code manifest's `skills`.
- a `hooks` list that Codex loads, which mixes paths and hooks objects
- in a plugin in the harness's own format, a symlink at or above a place
  where the format keeps a component, such as `hooks -> elsewhere`, or in
  such a folder. The error names it. A symlink inside a skill's folder is
  a file of the skill, and is fine.
- two components with one name, as [Names](#names) says
- with `AGENT opencode`, a [`SKILL`](skill.md) with the name of a plugin that
  has skills, because its folder would hide that plugin's skills
- with `AGENT opencode`, a plugin whose folder OpenCode wouldn't read, such as
  one named `.tools` or `node_modules`. The error names it.
- with `AGENT codex` or `AGENT opencode`, a plugin's MCP server named `ap`, in
  any tier, because `ap`'s own server has that name. The error names the server,
  its plugin, and its line. With `AGENT claude` or `AGENT antigravity`, the
  server is installed, because the harness shows it with its plugin's name.
- an MCP server in both `.mcp.json` and a Claude Code manifest's
  `mcpServers`
- two plugins with the same name
- a plugin for Codex whose name a root `plugin.json` can't have. The error
  names it.
- a plugin for Antigravity, or in its format, whose name can't be the name
  of a folder, such as `..`. The error names it.
- a subagent of an Antigravity plugin with no `name` in its front matter.
  The error names its file.
- for Codex, with `.codex-plugin/plugin.json`, an invalid `SKILL.md` inside
  a skill, no more than 6 folders below `skills/` and in no hidden folder,
  because Codex lists it as a skill of its own. Its name counts toward
  two components with one name too.
- with `ap build --strict`, any of the warnings above

A file that a manifest reaches twice is read once, as the first component
that reached it. Except in `.codex-plugin/plugin.json`, a skill inside a
skill read before it belongs to that skill. So in a Claude Code manifest,
`"skills": ["./extra/a", "./extra/a/sub"]` gives the skill `a`, and
`["./extra/a/sub", "./extra/a"]` gives `sub` and `a`.

## Grant

`PLUGIN` asks for no grant of its own, so adding one doesn't make a build
ask again, unless its source needs a grant. A private source needs your
git credentials, and a local source outside the
[build context](paths.md#host-paths) needs your approval, as
[Sources](sources.md) says. Both are
[grants](../../get-started/concepts.md#grants).

`ap build` lists the hosts that plugins and MCP servers declare. For each
one the network policy would deny, it suggests a rule for that host, such
as `NETWORK +mcp.context7.com`. It never adds a rule itself.
