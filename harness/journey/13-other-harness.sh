#!/bin/sh
set -eu

# Runs step 12 under another harness (Codex by default, or another harness
# when sourced with OTHER_HARNESS_HELPERS_ONLY=1). It reads step 12's own
# text, and that of `paid.sh`, which step 12 reads from its own directory, so
# a later change to either reaches each harness step too. In step
# 12's Agentfile, two lines change: `AGENT` names the harness, and `MODEL`
# names the cheapest model that harness lists, because `MODEL` passes a name
# through unchanged, and no name works across harnesses. Its grants change
# only in `AGENT`, which under OpenCode names the provider in `MODEL` too. The
# journey gives each step its provider's paid checks key in the variable that
# harness's `AUTH key` reads, so step 12's checks for its key read that
# variable instead. Nothing this step prints may hold the key.

run_prompt_for_harness() {
  step_id=$1
  harness=$2
  display=$3
  model=$4
  key_var=$5
  # What the grants say after `AGENT`.
  case $harness in
    opencode) granted="$harness ${model%%/*}" ;;
    *) granted=$harness ;;
  esac
  twelve="$(dirname "$0")/12-prompt.sh"
  rewrite() {
    sed -e "s/^AGENT claude\$/AGENT $harness/" \
      -e "s/^printf 'AGENT claude\\\\n/printf 'AGENT $granted\\\\n/" \
      -e "s|^MODEL .*|MODEL $model|" \
      -e "s/ANTHROPIC_API_KEY/$key_var/g" \
      -e "s/Claude Code/$display/g" \
      "$1"
  }
  rewrite "$twelve" >step.sh
  rewrite "$(dirname "$0")/paid.sh" >paid.sh

  # Fails unless step 12's text still has the shape the lines above change,
  # so this step can't quietly run Claude Code, a Claude model, or the
  # harness's default model.
  has() {
    if [ "$(cat step.sh paid.sh | grep -c -e "$1")" -ne "$2" ]; then
      echo "$twelve or paid.sh has changed, so step $step_id can't build on it:" \
        "expected $2 lines matching $1" >&2
      exit 1
    fi
  }
  has "^AGENT $harness\$" 1
  has "^printf 'AGENT $granted\\\\n" 1
  has 'AGENT claude' 0
  has "^MODEL $model\$" 1
  has 'MODEL' 1
  if [ "$key_var" != ANTHROPIC_API_KEY ]; then
    has 'ANTHROPIC_API_KEY' 0
  fi
  has "${key_var}:-" 1

  exec /bin/sh step.sh
}

if [ "${OTHER_HARNESS_HELPERS_ONLY:-0}" = 0 ]; then
  run_prompt_for_harness 13 codex Codex gpt-6-luna CODEX_API_KEY
fi
