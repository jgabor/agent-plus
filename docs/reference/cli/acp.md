---
title: ap acp
description: Serve an agent to an editor over the Agent Client Protocol.
weight: 19
params:
  spec: [ap-acp, ap-api, sessions, turns, questions, harnesses]
---

`ap acp` lets an editor that speaks the
[Agent Client Protocol](https://agentclientprotocol.com) (ACP) use an
agent, as it uses any ACP agent. The editor starts `ap acp`, and each
session it opens is a new run of the agent, in its own VM.

## Synopsis

```
ap acp <agent>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | The agent's name, as [`ap ls`](ls.md) lists it |

## What it does

`ap acp` is the server of [`ap api`](api.md), on its standard input and
output, for one agent. Everything that page says about messages,
sessions, turns, and questions holds here too. The differences:

- It speaks on standard input and output, which is ACP's own transport:
  one JSON-RPC message per line, in UTF-8.
- Each session is a run of `<agent>`. A `session/new` whose `_meta` names
  another agent is an error.
- When its standard input closes, `ap acp` ends, and every run it started
  ends with it. So an editor that quits leaves no VM running.
- A signal ends `ap acp` at once. Each run it started then ends as
  [`ap stop`](stop.md) would end it. That holds for a Ctrl-C at your
  terminal too, which reaches each process of the job.

## What a turn reports

In a session, the adapter drives the harness through the harness's own
structured mode, and turns what the harness writes into ACP's messages.
For Claude Code, that is `claude -p` with `stream-json` for its input and
output. For Codex, it is `codex app-server`. Antigravity and OpenCode need no
such translation, because they speak ACP themselves, through `agy acp` and
`opencode acp`.

Each harness reports the agent's text, and each tool call's start and
result. The rest differs:

| What a turn reports | `claude` | `codex` | `antigravity` | `opencode` |
|---|---|---|---|---|
| The model's reasoning, as `agent_thought_chunk` | A summary of it | A summary of it | A summary of it | What the model's provider sends of it |
| A plan, as `plan` | From its `TodoWrite`, `TaskCreate`, and `TaskUpdate` tools, which only some models get | From its `update_plan` tool, which a model gets only when a setting turns it on | Nothing. Its `update_steps` tool comes as a tool call | Nothing |
| A tool call's output while it runs | Nothing, until the call ends | A command's output, and an MCP server's progress messages | Nothing, until the call ends | Nothing, until the call ends |
| A file that a tool call changed, as a `diff` | Only from `Edit`, `Write`, and `NotebookEdit` | Only from `apply_patch` | Only from `write_file` and `edit_file` | Only from `edit` and `patch` |
| A turn's stop reason | `end_turn`, `max_tokens`, `refusal`, or `cancelled` | `end_turn` or `cancelled` | `end_turn` or `cancelled` | `end_turn`, `refusal`, or `cancelled` |
| The options of a question | `allow_once` and `reject_once`, and `allow_always` when Claude Code suggests a rule, unless it says not to offer one | `allow_once` and `reject_once`, and `allow_always` when Codex offers to remember the answer for the session, or suggests a rule | `allow_once` and `reject_once` | `allow_once` and `reject_once`, and `allow_always` when OpenCode offers to save a rule |
| The harness's commands, as `available_commands_update` | Its commands and skills, without those that it marks as only for a terminal | Its enabled skills. Its app server lists no slash commands, and gives one such as `/compact` to the model as text | The commands that it lists | The commands that it lists |

- You get the harness's commands, such as Antigravity's `/plan`, as
  `available_commands_update`, before you send a prompt. With Claude Code and
  Codex, the whole list comes again each time that it changes.
- To run a command, start a prompt with `/` and its name, such as
  `/deploy staging`. With Codex, `ap` then gives Codex the skill of that name
  beside your prompt's text.
- The adapter turns on no harness's plan tool. Each entry of a plan has the
  priority `medium`, because no harness gives one.
- A file that a shell command changes, such as with `sed -i`, is in no
  `diff`.
- When the harness ends a turn with an error, and goes on running, the
  answer to `session/prompt` is an error with the harness's message. The
  session takes the next prompt, except with OpenCode when the model's
  provider refuses the credentials, which ends the run.
- When you answer a question with `reject_once`, the harness refuses that
  one tool call, and the turn goes on, except with Antigravity or OpenCode,
  whose turn ends there.
- With Antigravity and `MODE read`, `ap` answers each of the harness's
  questions with `reject_once` itself, and none reaches you.
- `ap` asks for a yes or a no, and nothing else. So a harness's question
  that wants another answer is declined: Claude Code's `AskUserQuestion`,
  Codex's `request_user_input`, and an MCP server's form to fill in or link
  to open. Antigravity writes the question of its `ask_question` tool as
  text in the turn, which then ends, and your next prompt answers it.

## Output

`ap acp` writes only ACP's messages to standard output. Its own messages,
such as a warning, go to standard error.

## Exit status

| Status | When |
|---|---|
| 0 | Its standard input closed, and every run it started has ended |
| 125 | The store has no such agent. `ap acp` says so on standard error, before it reads a message |
| 125 | `ap acp` can't serve for any other reason. The message says why |

## Examples

An editor that speaks ACP starts `ap acp` as it starts any ACP agent.
Give it this command, for an agent named `reviewer`:

```sh
ap acp reviewer
```

Each session the editor opens then runs `reviewer` in a new VM. Unless
the Agentfile already shares it, the session's working directory, which is
usually your project, is shared with the run copy-on-write, as
`ap run --share` shares one. Review and apply what the agent changed with
[`ap diff`](diff.md) and [`ap apply`](apply.md).

## See also

- [`ap api`](api.md) serves every agent on a local socket, and describes
  the protocol.
- [`ap acp` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-acp)
