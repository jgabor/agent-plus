#!/bin/sh
set -eu

# Builds an Antigravity agent with no `NETWORK` or `POLICY` line, signed in
# with `AUTH key`, with step 14's local `PLUGIN` written for Claude Code,
# local `SKILL`, and local `MCP` source. Then it starts `agy` with a made-up
# key, and reads what `agy` lists: the skill, the plugin's skill, and each
# server. Antigravity is built at the version that
# `crates/t2/harnesses.lock` pins, which step 19 downloaded already.

EXTENSIONS_HELPERS_ONLY=1
agent_lines='AUTH key'
agent_grants='AUTH key
'
# shellcheck source=harness/journey/14-extensions.sh
. "$(dirname "$0")/14-extensions.sh"

# Antigravity has no commands, so the command of a plugin written for
# Claude Code is left out, and the build warns.
# shellcheck disable=SC2016
build antigravity claude 'command `hello`'

# `agy` waits in its terminal, which keeps the run open for `ap exec`. The
# key is made up, so no model call can succeed.
GEMINI_API_KEY=AIzaSyNotARealKeyForTheJourney000000000
export GEMINI_API_KEY
start antigravity

# `/skills` needs no model, and shows the plugin's skill under the plugin's
# name.
timeout -k 10 120 ap exec "$run" agy -p /skills </dev/null \
  >antigravity.skills 2>&1 || true
says antigravity.skills tidy-notes
says antigravity.skills tools:tidy-plugin
# The server from `MCP` is in Antigravity's own configuration, and the
# plugin's is in the plugin, with its skill.
timeout -k 10 120 ap exec "$run" agy mcp list </dev/null \
  >antigravity.servers 2>&1 || true
says antigravity.servers notes
timeout -k 10 120 ap exec "$run" agy plugin list --json </dev/null \
  >antigravity.plugins 2>&1 || true
says antigravity.plugins '"name": "tools"'
says antigravity.plugins '"tidy-plugin"'
says antigravity.plugins '"jot"'
timeout -k 5 30 ap stop "$run"
