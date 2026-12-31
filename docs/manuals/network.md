---
title: The network
description: What an agent can reach, and how ap enforces NETWORK rules.
weight: 4
params:
  spec: [grants, build, run, ap-init, ap-inspect, ap-ps, ap-logs, mcp, secret,
    auth, port, network, policy, harnesses]
---

Every connection an agent makes leaves its VM through `ap`. The guest's only
DNS resolver, and the proxy that its traffic goes through, are part of `ap`
on your host. [`NETWORK`](../reference/agentfile/_index.md) rules decide
which destinations the agent can reach. This manual explains the rules, how
`ap` decides a connection, how it enforces the decision, and what the rules
can't stop.

## Open or closed

A bare rule sets the default:

```
NETWORK -
NETWORK +github.com
```

`NETWORK -` denies every destination that no rule allows, and `NETWORK +`
allows every destination that no rule denies. An Agentfile without a bare
rule is closed, as if it said `NETWORK -`, so with no `NETWORK` line at all,
the agent reaches only the hosts its harness needs for its model and
sign-in. [`ap init`](../reference/cli/_index.md) writes `NETWORK -` into the
Agentfiles it creates anyway, so you see where to add rules.

A bare `NETWORK +` really means everything: your local network, services
on your host's network addresses, and, when your host runs in a cloud, its
metadata service. Without it, a `+` rule allows only what it names.

## Rules

A rule is `+` to allow or `-` to deny, and a destination of one of three
kinds:

| Kind | Examples | Matches |
|---|---|---|
| Host | `+kagi.com`, `+github.com:22` | The host and its subdomains, on any port, or on the port given |
| IP or CIDR | `-1.1.1.1`, `+10.1.0.0/16`, `-[2606:4700::]/32:443` | Connections to those addresses, on any port, or on the port given |
| URL prefix | `+https://github.com/jgabor/agent-plus` | That scheme and that exact host, and the paths under that prefix |

Rules match on boundaries, never on bare text:

- `kagi.com` matches `api.kagi.com`, but not `notkagi.com` or
  `kagi.com.evil.net`.
- A URL rule matches whole path segments on its own host, and not its
  subdomains. `https://github.com/jgabor/agent-plus` matches
  `https://github.com/jgabor/agent-plus/issues`, but not
  `.../agent-plus-evil`, and not `.../agent-plus.git`, which `git clone`
  asks for.
- A download that redirects to another host, as GitHub's release assets do,
  needs a rule for that host too.
- Names match in any case, with or without a final dot.

On a host with URL rules, `ap` normalizes each request's path before it
matches, and denies a path that servers could read in more than one way,
such as one with an encoded slash, a `..` segment, or a backslash.

## Which rule wins

The most specific rule that matches decides, so the order of lines never
matters. For each connection, `ap` makes up to two decisions:

1. **By name.** Among the host and URL rules that match the name, the most
   specific wins. A URL rule beats a host rule, a longer path beats a
   shorter one, and a host with more labels beats one with fewer.
2. **By address.** Among the IP rules that match the address, the longest
   prefix wins.

When both decide and disagree, the connection is denied. When only one
decides, it stands. When neither does, the default decides. Two rules that
are equally specific but have opposite signs resolve to deny, and a rule
with a port beats the same rule without one.

For example, with this Agentfile:

```
AGENT claude
NETWORK -
NETWORK +github.com
NETWORK -gist.github.com
NETWORK +https://codeberg.org/forgejo/forgejo
NETWORK +10.1.0.0/16
```

| Request | Result | Why |
|---|---|---|
| `https://api.github.com/repos/jgabor/agent-plus` | allow | `+github.com` covers its subdomains |
| `https://gist.github.com/x` | deny | `-gist.github.com` has more labels |
| `https://codeberg.org/forgejo/forgejo/pulls` | allow | The URL rule |
| `https://codeberg.org/forgejo/forgejo.git` | deny | `forgejo.git` is another path segment, so the default `-` decides |
| SSH to `10.1.2.3` | allow | `+10.1.0.0/16` |
| `https://api.anthropic.com/v1/messages` | allow | A host Claude Code needs |

## Your harness's hosts

The hosts that the harness needs for its model and its sign-in stay allowed
under `NETWORK -`, so an agent never loses its own model. A `-` rule that
names one still wins.

These hosts follow from [`AGENT`](../reference/agentfile/_index.md), so the
grant you approve names the harness, not its hosts. When a build changes the
harness under `NETWORK -`, it asks again, and names the hosts the new
harness adds, unless your approved rules already allow them.

OpenCode works with many providers, so its hosts follow from the provider
that [`MODEL`](../reference/agentfile/_index.md) names too. The grant names
that provider beside the harness, and a build that changes the provider asks
again. With no `MODEL`, or with a provider that
[`AUTH key`](../reference/agentfile/auth.md#opencodes-providers) doesn't
know, OpenCode has no such hosts. Then, under `NETWORK -`, it loses its model
unless you add a rule for each host the model needs.

The harness's hosts are a way out for data: code in the agent can send data
to them, with a key it brought along. With
[`AUTH`](../reference/agentfile/_index.md) `key`, the proxy lets through
only requests that carry the key's placeholder on the key's own hosts, and
the harness's other hosts stay a way out.

`ap` never decrypts a harness host's traffic for a rule, because those
connections can carry your subscription's sign-in. So a rule set that would
need it, such as a URL rule for a harness host, is a build error.

## Your host and your cloud

The guest reaches services on your host's loopback interface only as
`host.ap.internal`, and only when a `+` rule names it:

```
NETWORK +host.ap.internal:5432
```

The proxy refuses any other connection to a loopback address, and no IP rule
can allow one. This is also how an agent reaches an MCP server that has to
run on your host, because [`MCP`](../reference/agentfile/_index.md) servers
from the Agentfile run in the guest.

Cloud metadata services hand out credentials, so a host rule, a URL rule, or
a harness host never allows a connection to a cloud metadata address, such
as one in `169.254.0.0/16`. Only an IP rule, or the default, can allow one,
though a `-` host or URL rule still denies it. Under `NETWORK -`, a name you
allow can't lead the agent to your cloud's metadata service unless an IP
rule allows its address.

Local addresses, such as those on your LAN and your host's own, work the same
way. Under `NETWORK -`, a name you allow reaches one only when an IP rule
allows its address, so an internal name needs a rule for its addresses too:

```
NETWORK +git.corp.example
NETWORK +10.20.0.0/16
```

[SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#network)
lists the metadata and local addresses.

## How `ap` enforces the rules

- **Names.** The resolver answers a name only if some rule, or the default,
  could allow a connection to it, and says that any other name doesn't
  exist. It drops HTTPS and SVCB records, so a client can't hide the
  server's name with Encrypted Client Hello. Under `NETWORK -` with only IP
  rules, no name resolves but the harness's hosts.
- **Which name a connection is for.** The resolver gives each name an
  address of its own from a private pool, so `ap` knows the name behind
  every connection, even one that carries no name, such as SSH.
- **Name checks.** When a host or URL rule decides a connection, the name
  must agree with what the protocol shows: the TLS server name, or the
  `Host` header of plain HTTP. The proxy resolves the name itself, and
  connects only to the addresses it gets.
- **Decryption.** The proxy decrypts TLS only where it must, with a
  certificate authority made for each run, which the guest trusts. It
  decrypts on a host with URL rules, because they need the request's path.
  It decrypts under a `+` rule with a narrower `-` rule, such as
  `+github.com` with `-gist.github.com`, because a client can reuse one
  connection for several names. And it decrypts on the hosts where it puts
  in a secret's value. On a decrypted connection, it checks every request,
  and verifies the server's certificate.
- **UDP** follows the same rules, but a host that the proxy decrypts gets no
  UDP on any port, so clients that try QUIC fall back to TCP. **ICMP** isn't
  carried, so `ping` gets no reply.

## What `NETWORK` can't stop

- Under `NETWORK +`, a `-` rule for a name is best effort, because a client
  that connects to an IP address without a name meets only the IP rules.
- On TLS that the proxy doesn't decrypt, it sees the server's name, but not
  the requests. A server you allow can be asked for other sites it serves,
  such as other names on its certificate, or other sites behind the same
  CDN. A URL rule turns decryption on for its host.
- `NETWORK` covers only the agent's own connections. An agent it may call
  through [`POLICY`](../reference/agentfile/_index.md) connects with its own
  rules, as [Running agents](run.md#agents-calling-agents) explains. And a
  harness's hosted tools, such as web search, run on the vendor's servers,
  so a query can carry data out even under `NETWORK -`.

Use URL rules where a server's other names matter.

## Finding the rules an agent needs

`ap` shows you what the rules blocked, and never adds a rule itself.

- [`ap build`](../reference/cli/_index.md) suggests a rule for each host
  that a plugin or MCP server declares and the policy denies.
- When a run ends, `ap` prints the hosts that `NETWORK` blocked, and the
  rule that would allow each one. It never asks during the run.
- [`ap logs`](../reference/cli/_index.md) prints each network decision of a
  run: when, `allow` or `deny`, the destination, and the rule.
- [`ap inspect`](../reference/cli/_index.md) answers for one destination,
  without a run, and exits 0 for allow and 1 for deny:

  ```
  $ ap inspect reviewer --network=https://gist.github.com/x
  - https://gist.github.com/x  NETWORK -gist.github.com
  ```

To try a rule for one run, pass it to
[`ap run`](../reference/cli/_index.md):

```sh
ap run reviewer --network=+docs.rs
```

A bare rule there replaces the Agentfile's default, and a rule there wins a
tie with the Agentfile's. You typed it, so it needs no approval. Once you
trust a host, add its rule to the Agentfile, and build again.

## Approving the network policy

The network policy is a grant, even when the Agentfile has no `NETWORK`
line. The first build asks you to approve it. A later build asks again for
any change but removing a `+` rule or adding a `-` rule, because every other
change can widen what the agent reaches. Removing a `+` rule asks too when it
makes the proxy check less of what goes to a host that stays allowed: when it
was the host's last URL rule, or when it had a narrower `-` rule under it.

## Reaching a server in the guest

[`PORT`](../reference/agentfile/_index.md) works the other way around. It
forwards a TCP port in the guest to your host, so you can open a server that
the agent starts in your own browser:

```
PORT 5173
PORT 8080 9000
```

- Your host's side listens on `127.0.0.1` only. The guest's side connects to
  the guest's loopback, so a server that listens only on `localhost`, as
  Vite does, works.
- With one port, `ap` uses the same number on your host, or the next free
  one, and prints the URL. With two, the second is your host's port, and a
  port that is taken is an error.
- A port that `ap` can't bind for another reason, such as one below 1024
  that your user may not bind, is an error either way.
- `PORT` isn't a grant, so it needs no approval.
  [`ap ps`](../reference/cli/_index.md) shows the ports each run forwards.

## Related

- [`NETWORK`](../reference/agentfile/_index.md) in the Agentfile reference
- [Security](../security/_index.md), for the network as a grant
- [Secrets and sign-in](secrets.md), for how the proxy puts in a secret
