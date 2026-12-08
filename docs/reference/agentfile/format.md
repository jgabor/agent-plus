---
title: Format
description: How ap reads an Agentfile's lines, arguments, text, and variables.
weight: 1
params:
  spec: [format, arguments, text-values, variables, grants, ap-fmt,
    agents-calling-agents]
---

An Agentfile is a UTF-8 text file. Its default name is `Agentfile`. Each
line holds an instruction, a comment, or nothing.

```
# Comment
INSTRUCTION arguments
```

## Lines

- An instruction's name isn't case-sensitive. By convention, and after
  `ap fmt`, it is uppercase.
- An instruction takes one line, and there is no line continuation. Put
  long text in a [fenced block](#fenced-block), or repeat the instruction
  where it can repeat.
- A line whose first character, after any whitespace, is `#` is a
  comment. A `#` anywhere else is part of the argument, because prompts,
  URLs, and paths can hold one. So a comment can't follow an instruction
  on its line.
- Blank lines are ignored, except inside a fenced block.
- `ap` reads every line ending as LF.

## Order

`AGENT` is the first instruction, and an Agentfile has exactly one. After
it, the order of the lines matters only for text: repeated `SYSTEM`
values join in the order the file gives them.

These are errors:

- an instruction `ap` doesn't know
- an instruction that can't repeat, given twice. The
  [index](_index.md#instructions) says which instructions can repeat.
- an Agentfile whose first instruction isn't `AGENT`, or that has two
  `AGENT` lines

## Arguments

Whitespace separates the arguments. Double quotes group characters into
one argument, spaces included. Inside the quotes, `\"` is a quote, and
`\\` is a backslash.

```
SHARE "./My Notes"
```

The values of `SYSTEM`, `PROMPT`, and `ENV` are read another way, as
[Text values](#text-values) says.

An Agentfile has no flags. An unquoted argument that starts with `--` is
an error, so that later versions of `ap` can add flags.

### Mode words

A few instructions end in an optional word that sets a mode: `rw` or `ro`
for `SHARE`, `history` for `REPO`, and `visible` for `SECRET` and `SEAL`.

```
SHARE ./out rw
REPO jgabor/agent-plus history
SECRET AWS_SECRET_ACCESS_KEY visible
```

The word must be the last argument, and is matched exactly. To use one of
these words as a destination, write it as a path, such as `./rw`.

## Text values

`SYSTEM` and `PROMPT` take text in one of three forms: a single line, a
path, or a fenced block. `ENV` takes a value in the single-line form.

### Single-line text

When the rest of the line is one quoted string, and nothing else, the
value is what is inside the quotes. Otherwise, the value is the rest of
the line as you wrote it, quotes included. Whitespace at either end of the
rest of the line isn't part of the value.

```
SYSTEM You are a careful reviewer.
SYSTEM "Be concise."
SYSTEM Say "hello" first.
```

| Line | Value |
|---|---|
| `SYSTEM You are a careful reviewer.` | `You are a careful reviewer.` |
| `SYSTEM "Be concise."` | `Be concise.` |
| `SYSTEM Say "hello" first.` | `Say "hello" first.`, because the rest of the line is more than one quoted string |

### A path

A value that is one argument, and starts with an unquoted `./`, `../`,
`/`, or `~/`, is a path to a file on your host. `ap build` reads the file,
and captures its content into the image. A missing file is an error. `ap`
never falls back to reading the path as text. To use such text, quote the
whole value.

```
SYSTEM ./prompts/system.md
PROMPT "/review"
```

`/review` is a slash command, so it is quoted. Without the quotes,
`ap build` would look for a file named `/review`, and fail.

When a path has spaces, quote only the part that has them. The path stays
one argument, and `ap` removes the quotes.

```
SYSTEM ./"My Prompts"/system.md
```

[Paths](paths.md) says how a host path resolves. A path outside the
[build context](paths.md#host-paths) is a grant.

### Fenced block

For text of more than one line, use a code fence, as in CommonMark.

````
SYSTEM
```
You are a careful reviewer.

# Rules
Prefer small diffs.
```
````

- The opening fence is the line right after the bare `SYSTEM` or `PROMPT`,
  and starts in the first column. A blank line or an indented fence
  between them is an error.
- The fence can also be the instruction's whole argument, as in
  ``SYSTEM ``` ``. `ap fmt` moves it to the next line.
- Text and then backticks on the instruction's line are single-line text,
  not a fence.
- An opening fence is three or more backticks, and can have an info
  string after them. `ap` ignores the info string, so ` ```markdown `
  works.
- The block ends at the first line that starts in the first column and
  holds only backticks, at least as many as the opening fence had, and
  perhaps whitespace after them.
- Lines inside the block are kept as they are, indentation included. A
  line that starts with `#` is text, not a comment, and `$` is never
  expanded.
- The value is the lines between the fences, joined with newlines, and
  ending with a newline.
- An empty block is an error, and so is a fence that is never closed.

To put a code block inside the text, open the block with four backticks:

`````
SYSTEM
````
Answer in this format:

```json
{"verdict": "approve"}
```
````
`````

## Variables

`$NAME` and `${NAME}` expand only in `ENV` values. Everywhere else, `$` is
an ordinary character.

```
ENV AWS_REGION $AWS_REGION
ENV EDITOR ${EDITOR:-vi}
```

- A variable expands at run time, from the environment of the `ap`
  process that starts the run. When another agent starts the run, that is
  the `ap` process of the first run in the chain.
- `${NAME:-default}` gives `default` when `NAME` is unset or empty.
- An unset variable without a default fails the run, and the error names
  the variable.
- Quotes don't stop expansion. In `ENV GREETING "Hello, $USER"`, `$USER`
  expands.
- `\$` is a literal dollar sign.
- Reading a variable from your host is a grant, and a new variable widens
  it.

A variable is read from your host each time the agent runs, and its value
is never baked into the image. [`ENV`](env.md) says which variables a
value may read.
