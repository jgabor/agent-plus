---
title: PROMPT
description: Build a prompt into the agent, so its runs are headless.
weight: 7
params:
  spec: [text-values, grants, run, sessions, prompt, auth, persist,
    agents-calling-agents]
---

```
PROMPT <text>
PROMPT <path>
PROMPT
```

The bare form is followed by a fenced block.

`PROMPT` builds your instructions into the agent, so the same task can
run again, or on a schedule, without you typing it each time.

An agent with a `PROMPT` runs headless. `ap run <agent>` gives the prompt
to the harness, streams the harness's output, and exits with the
harness's status.

| Phase | Repeatable |
|---|---|
| build | no |

## Example

```
PROMPT Review the diff on the current branch and list risks.
```

Built as `reviewer`, the agent does the review each time you run
`ap run reviewer`.

A prompt that starts with `/`, such as a slash command, must be quoted, or
`ap build` reads it as a path:

```
PROMPT "/review"
```

`PROMPT` takes any of the three [text values](format.md#text-values): a
single line, a path to a file on your host, or a fenced block.

## On the command line

`ap run` can change the prompt for one run:

| Command | What the run does |
|---|---|
| `ap run reviewer -p "Review only the tests."` | Uses that prompt in place of `PROMPT`, and runs headless |
| `ap run reviewer -p ""` | Clears `PROMPT`, and opens the harness's interactive interface with nothing submitted |
| `ap run reviewer -i` | Opens the interactive interface, and submits the prompt as its first message |

- `-p` works without a `PROMPT` too, so you can leave `PROMPT` out and
  give the prompt at run time.
- A headless run can't sign the harness in through its login flow. To
  sign in an agent with a `PROMPT`, run it with `-p ""` (see
  [`AUTH`](auth.md)).
- `ap run --resume` doesn't submit `PROMPT` again (see
  [`PERSIST`](persist.md#resuming)).
- A session, which an editor or another agent starts through `ap`'s
  control API, never sends `PROMPT`. Each turn's prompt is the one its
  client sent.

## Defaults

`PROMPT` has no default. Without a `PROMPT` or a `-p`, a run opens the
harness's interactive interface in your terminal.

## Errors

- a second `PROMPT` line
- a path to a file that doesn't exist, such as an unquoted `/review`
- a bare `PROMPT` whose next line isn't an opening fence in the first
  column
- an empty fenced block, or a fence that is never closed

## Grant

A path outside the [build context](paths.md#host-paths) is a
[grant](../../get-started/concepts.md#grants). Text, and a path inside
the build context, ask for none.
