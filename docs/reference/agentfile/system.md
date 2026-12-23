---
title: SYSTEM
description: Set the harness's global instructions.
weight: 6
params:
  spec: [format, text-values, grants, system, harnesses]
---

```
SYSTEM <text>
SYSTEM <path>
SYSTEM
```

The bare form is followed by a fenced block.

`SYSTEM` sets the harness's global instructions, what a global
`AGENTS.md` holds. The adapter writes them where the harness reads them:

| Harness | File |
|---|---|
| `claude` | `~/.claude/CLAUDE.md` |
| `codex` | `~/.codex/AGENTS.md` |
| `antigravity` | `~/.gemini/AGENTS.md` |
| `opencode` | `~/.config/opencode/AGENTS.md` |

| Phase | Repeatable |
|---|---|
| build | yes |

## Example

```
SYSTEM ~/.claude/CLAUDE.md
SYSTEM Never push to main.
```

The first line is a path. `ap build` reads your own Claude Code
instructions from your host, and builds them into the agent. The second
line adds a sentence after them.

## Forms

`SYSTEM` takes any of the three [text values](format.md#text-values):

- a single line of text, as in `SYSTEM Never push to main.`
- a path to a file on your host, as in `SYSTEM ./prompts/system.md`. A
  value of one argument that starts with `./`, `../`, `/`, or `~/` is read
  as a path, so quote it to use it as text.
- a fenced block, for text of more than one line:

  ````
  SYSTEM
  ```
  You are a careful reviewer.

  # Rules
  Prefer small diffs.
  ```
  ````

## Repeating

The values of all the `SYSTEM` lines join in the order the file gives
them, with a blank line between each two. This is the one place where the
order of an Agentfile's lines matters, apart from `AGENT` coming first.

## Defaults

`SYSTEM` has no default. Without it, the Agentfile sets no global
instructions.

## Errors

- a path to a file that doesn't exist
- a bare `SYSTEM` whose next line isn't an opening fence in the first
  column, such as a blank line or an indented fence
- an empty fenced block, or a fence that is never closed

## Grant

A path outside the [build context](paths.md#host-paths), such as
`~/.claude/CLAUDE.md`, is a [grant](../../get-started/concepts.md#grants).
Text, and a path inside the build context, ask for none.
