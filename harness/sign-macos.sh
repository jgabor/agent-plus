#!/bin/bash
# On a Mac, Cargo starts each program that it built through this, as
# .cargo/config.toml has it do. macOS lets a program start a VM only when its
# signature has the Hypervisor entitlement, so this signs the program ad hoc,
# and with it the `ap` that Cargo built for a package's tests, which start it.
#
# A program that is signed already isn't signed again. Cargo replaces its copy
# of a binary, such as `target/debug/ap`, each time that it runs, so that one
# is signed once for each run of Cargo. It needs bash, because another shell
# can drop a variable whose name has a hyphen, such as
# CARGO_BIN_EXE_fake-harness. macOS drops each DYLD_ variable when it starts
# bash, and no program here needs one.
set -eu

entitlements=${0%/*}/../crates/ap/ap.entitlements

sign() {
  case $(codesign --display --entitlements - --xml "$1" 2> /dev/null) in
    *com.apple.security.hypervisor*) return ;;
  esac
  # A signed copy takes the program's place in one step, so that another run
  # never starts half of one, and macOS never sees a running program change.
  local copy=$1.signing.$$
  cp -p "$1" "$copy"
  if ! said=$(codesign --force --sign - --identifier "${1##*/}" \
    --entitlements "$entitlements" "$copy" 2>&1); then
    rm -f "$copy"
    echo "error: couldn't sign $1: $said" >&2
    exit 1
  fi
  mv -f "$copy" "$1"
}

sign "$1"
if [ -n "${CARGO_BIN_EXE_ap-}" ]; then
  sign "$CARGO_BIN_EXE_ap"
fi
exec "$@"
