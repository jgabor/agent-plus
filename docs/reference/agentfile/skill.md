---
title: SKILL
description: Install skills in the Agent Skills format.
weight: 14
params:
  spec: [sources, grants, plugin, skill, harnesses]
---

```
SKILL <source> [<name>...]
```

`SKILL` installs skills in the [Agent Skills](https://agentskills.io)
format. The adapter writes them to the harness's skills directory.

| Phase | Repeatable |
|---|---|
| build | yes |

## Example

```
SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art
SKILL anthropics/skills pdf docx
SKILL ./skills/my-skill
```

- The first line installs one skill, from its page on GitHub.
- The second installs the skills `pdf` and `docx` from a repository of
  skills.
- The third installs a skill from a directory on your host, so you can
  try it in a sandbox while you write it.

## Which skills it installs

`<source>` is a [source](sources.md).

- When `<source>` is a directory with a `SKILL.md`, `ap` installs that
  skill.
- Otherwise, `ap` installs every skill it finds under `<source>`, and the
  names you give limit the set.
- With `AGENT claude`, a skill named `synced` gets a build warning,
  because Claude Code skips it. It is installed all the same.
- With `AGENT claude`, a skill whose `SKILL.md` is over 1,000,000 bytes, or
  over 1 MiB in a [plugin](plugin.md), gets a build warning, because Claude
  Code never loads it. It is installed all the same.
- With `AGENT claude`, a skill that breaks the Agent Skills specification
  gets a build warning, and is installed under its folder's name, because
  Claude Code loads it.
- With `AGENT codex`, each `SKILL.md` inside a skill, no more than 6
  folders below the skills directory and in no hidden folder, is checked
  as a skill of its own, because Codex lists it as one.
- With `AGENT opencode`, a skill goes in `~/.config/opencode/skills`. It wins
  over one with its name in `~/.claude/skills` or `~/.agents/skills`, and one
  in a project's `.opencode/skills` wins over it.

## Defaults

Without names, `SKILL` installs every skill under `<source>`.

## Errors

- a subdirectory that the source's commit doesn't have. The error names
  it.
- two skills, or a skill and another component, that the harness shows by
  the same name, from any `PLUGIN`, `SKILL`, or `MCP` (see
  [`PLUGIN`](plugin.md#names))
- a skill that breaks the Agent Skills specification. The error names its
  `SKILL.md`. With `AGENT claude`, it is an error only when Claude Code
  loads no skill from a folder with that name, such as `Synced`, or one with
  two spaces in a row.
- with `AGENT codex`, an invalid `SKILL.md` inside a skill
- with `AGENT opencode`, a skill with the name of a plugin that has skills,
  because its folder would hide that plugin's skills
- with `AGENT claude` and `ap build --strict`, a skill named `synced`, or
  any that gets a warning because it breaks the specification or is too long

A remote source fails the build, with an error that names it, when:

- one of its objects or pack indexes is larger than 512 MiB, or its pack
  indexes are larger than 512 MiB in all
- it would install more than 256 skills. With `AGENT codex`, each
  `SKILL.md` inside a skill counts toward them.
- its skills would take more than 4 GiB in their layer. Each file,
  directory, and symlink counts its size in whole blocks of 4 KiB, and at
  least one block.
- finding its skills would read more than 4 GiB of the tree below the
  source's subdirectory. Each entry read counts its path's length in whole
  blocks of 4 KiB, and at least one block.

## Grant

`SKILL` asks for no grant of its own. A private source needs your git
credentials, and a local source outside the
[build context](paths.md#host-paths) needs your approval, as
[Sources](sources.md) says. Both are
[grants](../../get-started/concepts.md#grants).
