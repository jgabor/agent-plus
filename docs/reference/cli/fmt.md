---
title: ap fmt
description: Rewrite an Agentfile in its standard layout.
weight: 2
params:
  spec: [text-values, ap-fmt]
---

`ap fmt` rewrites an Agentfile in place, in a standard layout. It changes
how the file looks, and never what it means.

## Synopsis

```
ap fmt [--check] [dir]
```

## Arguments

| Argument | Meaning |
|---|---|
| `dir` | The directory that holds the Agentfile. The default is the current directory |

## Options

| Option | Meaning |
|---|---|
| `--check` | Write nothing, and exit 1 if the file would change |

## What it changes

- Instruction names become uppercase.
- One space separates an instruction from its arguments.
- Trailing whitespace goes, outside fenced blocks.
- Line endings become LF, and the file ends with exactly one newline.
- Outside fenced blocks, a run of blank lines becomes one blank line, and
  blank lines at the start of the file go.
- A fenced block that opens at the end of the instruction's line moves to
  open on the next line.

It never changes an argument, a quote, a text value, what a fenced block
holds, a comment's text, or the order of lines. Formatting a file that is
already formatted changes nothing.

## Output

When the Agentfile has errors, `ap fmt` prints them, and leaves the file
as it is. It reads no other file, so it doesn't report an error that depends
on one, such as a missing `SYSTEM` file. `ap build` does.

## Exit status

| Status | When |
|---|---|
| 0 | The file is formatted. With `--check`, it was already |
| 1 | The file has errors. With `--check`, also when the file would change |

## Examples

Given this Agentfile:

````


agent claude
system   You are a careful reviewer.


network  -
PROMPT ```
Review the last commit.
```
````

`ap fmt` rewrites it as:

````
AGENT claude
SYSTEM You are a careful reviewer.

NETWORK -
PROMPT
```
Review the last commit.
```
````

In CI, fail when an Agentfile isn't formatted:

```sh
ap fmt --check
```

## See also

- [`ap build`](build.md) reports the errors in an Agentfile too.
- [`ap fmt` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-fmt)
