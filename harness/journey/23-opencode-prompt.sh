#!/bin/sh
set -eu

# Runs step 12 under OpenCode, sharing step 13's rewrite of step 12. The
# model is Claude Haiku 5.5, as `anthropic/claude-haiku-5-5`, so the step
# costs what step 12 does, and no other provider's key is spent. The journey
# gives this step the Anthropic paid checks key as `ANTHROPIC_API_KEY`, and
# nothing this step prints may hold the key.

OTHER_HARNESS_HELPERS_ONLY=1
# shellcheck source=harness/journey/13-other-harness.sh
. "$(dirname "$0")/13-other-harness.sh"

run_prompt_for_harness 23 opencode OpenCode anthropic/claude-haiku-5-5 \
  ANTHROPIC_API_KEY
