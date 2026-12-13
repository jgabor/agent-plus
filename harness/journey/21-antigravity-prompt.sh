#!/bin/sh
set -eu

# Runs step 12 under Antigravity, sharing step 13's rewrite of step 12.
# The model is Gemini 3.8 Flash (Low), `gemini-3.8-flash-low`, the cheapest
# non-deprecated model that `agy` lists with a Gemini API key. The journey
# gives this step the Google paid checks key as `GEMINI_API_KEY`, and
# nothing this step prints may hold the key.

OTHER_HARNESS_HELPERS_ONLY=1
# shellcheck source=harness/journey/13-other-harness.sh
. "$(dirname "$0")/13-other-harness.sh"

run_prompt_for_harness 21 antigravity Antigravity gemini-3.8-flash-low GEMINI_API_KEY
