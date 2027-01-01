#!/bin/sh
set -eu

# Judges the newest record of a Mac's run on `main`: it passes when the record
# is less than 36 hours old, and the Mac's tests and every step before Release's
# passed in it. The nightly job gives the record's path as `MAC_RECORD`. The
# file is empty when there is no record, and the variable isn't set when nothing
# could look for one.

limit=36

if [ -z "${MAC_RECORD:-}" ]; then
  echo "MAC_RECORD is empty, so nothing could look for a Mac's record" >&2
  exit 1
fi
if [ ! -s "$MAC_RECORD" ]; then
  echo "found no record of a Mac's run on main" >&2
  exit 1
fi

# The value of the key `$1`, without its quotes.
value() {
  sed -n "s/^$1 = //p" "$MAC_RECORD" | tr -d '"'
}

status=0
lacks() {
  echo "$1" >&2
  status=1
}

hours=$((($(date +%s) - $(value ended)) / 3600))
if [ "$hours" -ge "$limit" ]; then
  lacks "the Mac's record is $hours hours old, and the limit is $limit hours"
fi
if [ "$(value tests)" != pass ]; then
  lacks "the Mac's tests didn't pass"
fi

# The id of each step that isn't Release's own.
steps=$(awk '
  function done() {
    if (step && (id == "" || milestone == "")) bad = 1
    if (step && milestone != "\"Release\"") print id
  }
  /^\[\[/ { done(); step = $0 == "[[step]]"; id = milestone = "" }
  /^id = / { id = $3 }
  /^milestone = / { milestone = $3 }
  END { done(); exit bad }
' "$(dirname "$0")/../journey.toml") || {
  echo "couldn't read a step's id and milestone in harness/journey.toml" >&2
  exit 1
}
for step in $steps; do
  state=$(value "$step")
  if [ "$state" != pass ]; then
    lacks "step $step didn't pass on the Mac: ${state:-not in its record}"
  fi
done

exit "$status"
