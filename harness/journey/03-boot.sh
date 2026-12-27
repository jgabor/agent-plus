#!/bin/sh
set -eu

# A guest has its host's architecture. The pin has the x86_64 kernel at its top
# level, and the arm64 one in a table.
case $(uname -m) in
  arm64) table='[arm64]' ;;
  *) table= ;;
esac
pinned=$(awk -F '"' -v table="$table" '
  /^\[/ { current = $0 }
  /^version = / && current == table { print $2 }
' "$(dirname "$0")/../../guest/kernel/pin.toml")

release=$(ap boot --timeout 30)
if [ -z "$pinned" ] || [ "$release" != "$pinned" ]; then
  echo "unexpected guest kernel release: $release, not $pinned" >&2
  exit 1
fi
if [ "$release" = "$(uname -r)" ]; then
  echo "the release is the host's: $release" >&2
  exit 1
fi
