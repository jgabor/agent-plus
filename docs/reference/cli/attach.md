---
title: ap attach
description: Connect your terminal to an active run.
weight: 11
params:
  spec: [run, ap-attach, ap-logs, ap-api]
---

`ap attach` connects your terminal to a run that is already going, such as
one you started in another terminal.

## Synopsis

```
ap attach [--gui] <run>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<run>` | The run's name, as [`ap ps`](ps.md) lists it |

## Options

| Option | Meaning |
|---|---|
| `--gui` | Also open the run's desktop in a window, as `ap run --gui` does |

## What you get

What `ap attach` does depends on the kind of run:

| Run | `ap attach` |
|---|---|
| Interactive | Shows the same screen as `ap run`'s terminal. Keys from either terminal reach the harness |
| Headless | Streams the run's output from then on, and sends no input |
| A session of the control API | Prints the session's log from then on, as [`ap logs`](logs.md) prints it, and sends no input |

For an interactive run:

- Your terminal also takes the modes that the harness has set, such as its
  keyboard protocol and scroll region, so your keys and later output work as
  in `ap run`'s terminal.
- `Ctrl-]` in `ap attach`'s terminal detaches: `ap attach` exits with
  status 0, and the run goes on. In `ap run`'s terminal, `Ctrl-]` reaches
  the harness, as any other key does.
- The harness's terminal keeps the size of `ap run`'s terminal, whatever
  the size of yours.
- When the guest asks to open a URL, only `ap run`'s terminal asks you.
  Keys from `ap attach` still reach the harness while it asks.
- When `ap attach` ends, your terminal leaves the alternate screen, shows
  its cursor, and turns off mouse and focus reports, bracketed paste, and
  the application cursor keys and keypad. It also turns off the
  harness's keyboard protocol, insert mode, reverse screen, and reports of
  a color scheme, and resets the text's color and style, the scroll region,
  and the cursor's shape. If the harness changed your terminal's palette or
  default colors, they go back to the ones in your terminal's settings. If
  it changed alternate scroll or the tab stops, those are put back too, with
  a tab stop every 8 columns.

Ending `ap attach` in any way, such as by closing its terminal, leaves the
run running.

With `--gui`:

- If the window can't open, `ap attach` says why, and stays attached.
- Closing the window leaves the run running, and `ap attach` attached.
  Ending `ap attach` closes its window, and the run goes on.
- The window of `ap run --gui` and the window of each `ap attach --gui`
  can be open at once. Each shows the same screen, and your pointer and
  keys in each reach the desktop.

## Output

`ap attach` shows the run's screen or output, as the table above says.
When it falls too far behind the run's output, or the run has finished or
doesn't exist, it says so on standard error.

## Exit status

| Status | When |
|---|---|
| the run's | The run ended while `ap attach` was connected |
| 0 | You typed `Ctrl-]` in an interactive run |
| 125 | The run has finished or doesn't exist, `ap attach` fell too far behind the run's output, or `--gui` failed where `ap run --gui` fails |
| 141 | What reads the output of `ap attach` went away, as `head` does once it has its lines |

When `ap attach` falls behind, the run goes on.

## Examples

Watch a headless run that a script started:

```sh
ap ps
ap attach k3x9q2mf
```

Join an interactive run from a second terminal, and leave with `Ctrl-]`:

```sh
ap attach k3x9q2mf
```

## See also

- [`ap logs`](logs.md) prints a run's output from its start.
- [`ap exec`](exec.md) runs a command inside a run.
- [`ap attach` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-attach)
