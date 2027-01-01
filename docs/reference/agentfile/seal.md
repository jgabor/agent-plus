---
title: SEAL
description: Encrypt a credential into the image, to hand the agent to someone.
weight: 19
params:
  spec: [grants, ap-secret, env, secret, seal]
---

```
SEAL <name> [@<host>...] [visible]
```

`SEAL` encrypts a credential into the image, so you can hand a working
agent to someone. At run time, it works as a [`SECRET`](secret.md) with
the same arguments does, with the same rules for bound hosts and
`visible`.

| Phase | Repeatable |
|---|---|
| build | yes |

## Example

```
SEAL DEPLOY_TOKEN @deploy.example.com
SEAL AWS_SECRET_ACCESS_KEY visible
```

`DEPLOY_TOKEN` is hidden from the agent, and works only on
`deploy.example.com`. `AWS_SECRET_ACCESS_KEY` is handed to the agent.

## How a value is sealed

- `ap build` reads the value from where a run reads a `SECRET`'s: your
  environment variable `<name>`, or else the command that `ap secret set`
  kept for it. It reads nothing before you approve the grants.
- It encrypts the value with [age](https://age-encryption.org), and keeps
  the ciphertext in a layer of its own. The layer's key is the ciphertext,
  never the value.
- The recipients are the SSH public keys in `~/.config/ap/recipients`, one
  on each line. Blank lines and lines that start with `#` are skipped.
- Without that file, `ap build` asks for a passphrase, twice, and never
  shows it. One passphrase seals every `SEAL` of an image.
- A rebuild reuses the ciphertext while the value and the recipients stay
  the same, so the layer stays cached, and `ap build` asks for no
  passphrase. `ap` checks this against a keyed hash it keeps on your host.
- When a value that a passphrase seals changes, `ap build` asks for a
  passphrase and seals every `SEAL` of the image again. `ap update` always
  does, which is how you change the passphrase.

## How a run opens it

The host decrypts the value at run time, with the matching private key
from `~/.ssh`, or by asking for the passphrase. From there, it works as a
`SECRET` does.

- `ap build --exe` puts the sealed layers in the executable, so whoever
  you hand it to has the secret.
- `ap push` is planned to leave sealed layers out, so a sealed secret
  can't reach a registry. An agent pulled from one reads the secret as it
  reads any other secret.

## Defaults

A sealed secret is hidden, and the names that have default bound hosts
for `SECRET` have them for `SEAL` too.

## Errors

- a name on more than one `SEAL` line, or in both `SECRET` and `SEAL`
- a name that `ap` or the adapter sets, or that the harness reads to sign
  in, and a bound host that is one of the harness's own hosts, as for
  `SECRET`
- each error that `SECRET` has for bound hosts, such as a hidden seal with
  no `@<host>` and no default hosts
- a secret with no value, which fails the build, and the error names the
  secret
- a line in the recipients file that isn't a key that works, or a file with
  no key
- no recipients file, and no terminal to ask for a passphrase on, which
  fails the build
- an empty passphrase, or two that differ
- a run that can't decrypt the value, which fails, and the error names the
  secret

An `ENV` value that reads the host variable of a hidden `SEAL` is an
error too, because on the host that built the agent, that variable
usually holds the sealed value (see [`ENV`](env.md#errors)).

## Grant

Every `SEAL` is a [grant](../../get-started/concepts.md#grants), as every
`SECRET` is. Moving a secret from `SECRET` to `SEAL` widens the grant, so
the build asks again.
