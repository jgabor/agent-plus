---
title: EFFORT
description: Set how much the model reasons before it answers.
weight: 9
params:
  spec: [build, effort, harnesses]
---

```
EFFORT low | medium | high | xhigh | max
```

`EFFORT` sets how much the model reasons before it answers. The adapter
maps the level to the harness's own setting.

| Phase | Repeatable |
|---|---|
| build | no |

## Example

```
MODEL opus
EFFORT high
```

`EFFORT` works with or without `MODEL`, except with OpenCode, which needs
one.

## How the level maps

- The adapter knows which levels each version of the harness takes. For a
  level the harness doesn't take, `ap build` warns, and the adapter uses
  the nearest lower level, or the harness's lowest level when none is
  lower.
- `ap` doesn't know which levels each model supports, because `MODEL`
  passes through unchecked. A level the model doesn't support is left to
  the harness, at run time.

With Codex:

- The adapter also sets the effort of plan mode
  (`plan_mode_reasoning_effort`), so plan mode uses the same level, and a
  project's settings can't pick another.
- From Codex 0.145.0, the adapter also sets the effort a subagent starts
  with (`agents.default_subagent_reasoning_effort`), so a project can't
  use that key to pick another. Codex then refuses to start a subagent at
  a level that the model's metadata doesn't list, and a model Codex
  doesn't know lists none.
- A subagent can still run at another effort when the model asks for one
  as it starts the subagent. When the working directory is a share, an
  agent role that the share's `.codex` defines can set one too.

With Antigravity, some model names end in a hyphen and a level, in any
case, such as `gemini-3.8-flash-medium`. When `MODEL` gives such a name:

- an `EFFORT` with another level is a build error that names both lines
- an `EFFORT` with the same level sets it for every run and session, if the
  model has it

With OpenCode, the level is a variant of the model that `MODEL` names, as in
`anthropic/claude-haiku-5-5#high`:

- A variant belongs to a model, so `EFFORT` with no `MODEL` is a build error.
  So is `EFFORT` with a `MODEL` that names a variant already, after a `#`.
- OpenCode takes any level as a variant's name, so none gets a warning. In a
  headless run, a variant that the model doesn't have is OpenCode's error. An
  interactive OpenCode shows no error for it, and uses the model with no
  variant.

## Defaults

Without `EFFORT`, the harness uses its default effort.

## Errors

- a second `EFFORT` line
- with Antigravity, a level other than the one that the name in `MODEL`
  ends in
- with OpenCode, no `MODEL`, or a `MODEL` that names a variant after a `#`
- with `ap build --strict`, a level the harness doesn't take, which is
  otherwise a warning

## Grant

`EFFORT` asks for no grant.
