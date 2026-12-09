---
title: COMPRESSION
description: Set the zstd level for the layers this Agentfile builds.
weight: 16
params:
  spec: [build, compression]
---

```
COMPRESSION <level>
```

`COMPRESSION` sets the zstd level that `ap build` compresses this
Agentfile's layers with.

| Phase | Repeatable |
|---|---|
| build | no |

## Example

```
COMPRESSION 19
```

This compresses the layers at zstd's level 19. A negative level chooses
one of zstd's fast modes instead:

```
COMPRESSION -3
```

## Levels

- Levels `1` to `22` are zstd's levels.
- Levels `-1` to `-7` choose zstd's fast modes, as `zstd --fast=N` does.
- The base layers, the OS and the harness, keep the level their publisher
  chose.
- A layer is addressed by its content before compression, so a new level
  compresses the layers again, and changes nothing inside them.

## Defaults

Without `COMPRESSION`, the level is `3`.

## Errors

- a second `COMPRESSION` line

## Grant

`COMPRESSION` asks for no grant.
