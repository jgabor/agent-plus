---
title: MODEL
description: Set the model the harness uses.
weight: 8
params:
  spec: [grants, build, sessions, agent, model, network, harnesses]
---

```
MODEL <model>
```

`MODEL` sets the model the harness uses. `ap` passes `<model>` to the
harness as you wrote it, so it takes any name or alias the harness takes. For
OpenCode, it names a provider too (see [With OpenCode](#with-opencode)).

| Phase | Repeatable |
|---|---|
| build | no |

## Example

```
MODEL opus
```

## With OpenCode

OpenCode works with many providers, so `<model>` is
`<provider>/<model>`:

```
AGENT opencode
MODEL anthropic/claude-haiku-5-5
```

- The provider is the part before the first `/`. So
  `openrouter/anthropic/claude-haiku-5-5` names the provider `openrouter`.
- The provider decides which key [`AUTH key`](auth.md#opencodes-providers)
  reads, and which hosts stay allowed under
  [`NETWORK -`](network.md#harness-hosts).
- A `#` and a name after the model pick a variant of it, which is what
  [`EFFORT`](effort.md) sets.
- `MODEL` wins over the model that a project's `opencode.json` names, for
  the agent that OpenCode starts with. Any other agent that a project gives a
  model keeps it.
- In an interactive run, the prompt that `ap run` gives a new session goes to
  `MODEL`. OpenCode picks the model for a slash command, and for a prompt that
  you type.
- With any provider but `opencode` and `opencode-go`, the adapter turns
  OpenCode's own free models off, so no prompt goes to one of them.
- In a headless run, a model that OpenCode doesn't offer is OpenCode's error.
  An interactive OpenCode shows no error for it, and uses another model.

## How ap records the model

An alias such as `opus`, or the harness's default model, can move to
another model over time. So a session records the model that its harness
reports as the session starts, and tells you when that model changes.
Sessions are runs started through `ap`'s control API, such as by an editor
or by another agent (see the [`ap` commands](../cli/_index.md)).

- When `Agentfile.lock` has no `MODEL` line, the session adds one, such as
  `MODEL opus claude-opus-5-5`, and says so in one line on standard error.
  The line holds the name the Agentfile's `MODEL` gives, or `-` for an
  Agentfile with none, and then the model the harness reported.
- The lockfile is the one in the directory the agent was built from.
  Where that directory has no lockfile, `ap` writes nothing. For a run
  that another agent started, the `ap` of the first run in the chain
  writes it.
- When the harness reports the model that the lockfile holds, `ap` says
  nothing.
- When the harness reports another model, the run goes on, and `ap`
  prints one line on standard error that names the run, both models, and
  `ap update`. The lockfile stays as it is.
- `ap` records or compares once for each run, when the harness first
  reports its model. A model the harness switches to later, such as for a
  fallback, a subagent, or one turn, isn't a difference.
- The session reads the lockfile when the harness reports, so it compares
  with the lockfile as it is then, such as after a `git pull`, with no
  rebuild.
- A recorded model changes nothing that a run passes to the harness.
- An interactive or a headless `ap run` neither records nor compares a
  model. That is planned after v0.1.0.

Each harness reports its model in its own way:

| Harness | Where the model comes from |
|---|---|
| `claude` | The `model` of the first `system/init` event that `stream-json` writes, as the session's first turn starts |
| `codex` | The `model` in the result of `thread/start` |
| `antigravity` and `opencode`, which speak ACP themselves | The current value of the harness's configuration option in the category `model`, once the adapter has set the session's options, before the first prompt |

### When nothing is recorded

A session neither records nor compares a model:

- when the lockfile doesn't name the agent's harness
- when the lockfile's `MODEL` line doesn't hold the name the agent was
  built with, or `-` for an agent with none
- when the reported name isn't 1 to 256 bytes of printable ASCII with no
  space. `ap` says so on standard error, and escapes the name it shows.
- when `ap` can't read the lockfile or write the line. It says so on
  standard error, and the run goes on.
- when a symlink has taken the place of the directory the agent was built
  from, or of one above it. `ap` says on standard error that the path
  changed, and the run goes on.

When another directory has taken the place of the one the agent was built
from, and its lockfile has no `MODEL` line, `ap` adds none, and says so on
standard error. The session still compares the model with a line that is
already there. A directory you made again, such as by cloning its repository
again, is another one until you build the agent again.

### The line and builds

A lockfile holds one `MODEL` line at most, and a build records no model.

- A build after a session adds the line builds a layer again only when the
  layer captures the lockfile, such as one from `ADD .`.
- A build keeps the line while its name is the one the Agentfile's
  `MODEL` gives, or `-` for none, and while the lockfile's harness is the
  one `AGENT` names, at any version. Otherwise, the build drops it.
- `ap update` drops it too, so the next session records the model again.

## Defaults

Without `MODEL`, the harness uses its default model.

With OpenCode, no `MODEL`, and no provider signed in, that is a free model of
OpenCode's own provider, at `opencode.ai`, which needs no sign-in. Under
`NETWORK -`, OpenCode reaches it only when a rule allows that host. Without
one, OpenCode retries a turn for up to an hour before the turn fails. A
headless run then ends with status 1.

## Errors

- a second `MODEL` line
- with OpenCode, a name with no `/`, with nothing before its first `/`, or
  with nothing between that `/` and a `#` or the end
- with OpenCode, a `#` before the first `/`, a second `#`, or a `#` with
  nothing after it
- with Antigravity, a name that ends in a level other than the one in
  [`EFFORT`](effort.md)

`ap` doesn't check that `<model>` exists. A name the harness doesn't take is
left to the harness.

## Grant

`MODEL` asks for no grant of its own. With OpenCode, a build that changes the
provider can ask you again, because the provider decides the hosts that stay
allowed under `NETWORK -`, and the key that `AUTH key` reads.
