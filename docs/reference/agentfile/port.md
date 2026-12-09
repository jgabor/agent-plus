---
title: PORT
description: Forward a TCP port in the guest to your host.
weight: 25
params:
  spec: [port]
---

```
PORT <guest port> [<host port>]
```

`PORT` forwards a TCP port from the guest to your host, so you can open a
server that the agent starts in your own browser.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
PORT 5173
PORT 8080 9000
```

The first line makes the agent's server on port 5173 reachable on your
host at port 5173, or at the next free port when 5173 is taken. The second
makes its port 8080 reachable at port 9000.

## How it forwards

- On your host, the port listens on `127.0.0.1` only.
- In the guest, the forward connects to the loopback interface, so a
  server that listens only on `localhost`, as Vite does by default, works.
- Without `<host port>`, `ap` prints the URL it chose.

## Defaults

Without `<host port>`, the host port has the guest port's number, or is
the next free port when that is taken.

## Errors

- a `<host port>` that is taken
- a port that `ap` can't bind for another reason, such as one below 1024
  that your user may not bind, with or without `<host port>`

## Grant

`PORT` isn't a [grant](../../get-started/concepts.md#grants), so it needs
no approval.
