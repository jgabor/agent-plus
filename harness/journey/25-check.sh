#!/bin/sh
set -eu

# Checks `ap check` and `ap check --strict` against a release `ap` binary
# without starting a VM, using the network, or changing the project directory,
# store, or download cache.

pins="$(dirname "$0")/../../crates/t2/harnesses.lock"
store="$HOME/.local/share/ap"
cache="$XDG_CACHE_HOME/ap"

# A PATH holding only `ap` (no `git`, no system utilities).
ap_bin=$(command -v ap)
mkdir -p ap-only
ln -s "$ap_bin" ap-only/ap
ap_only_path="$PWD/ap-only"

hash_file() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | cut -d ' ' -f 1
  else
    shasum -a 256 "$1" | cut -d ' ' -f 1
  fi
}

# Captures every directory, symlink target, and regular file's exact bytes
# (via SHA-256) under `$1`.
snapshot_dir() {
  if [ -d "$1" ]; then
    find "$1" -type d | sed 's/^/D /'
    find "$1" -type l -exec sh -c '
      for p; do
        printf "L %s -> %s\n" "$p" "$(readlink "$p")"
      done
    ' _ {} +
    if command -v sha256sum >/dev/null; then
      find "$1" -type f -exec sha256sum {} +
    else
      find "$1" -type f -exec shasum -a 256 {} +
    fi
  fi | LC_ALL=C sort
}

snapshot_meta() {
  if [ -d "$1" ]; then
    find "$1" -exec stat -c '%n %i %s %y' {} + | LC_ALL=C sort
  fi
}

# Looks up the version pinned for `$1` in `$pins` without writing a lockfile.
harness_version() {
  ver=$(awk -v h="$1" '$1 == "HARNESS" && $2 == h { print $3; exit }' "$pins")
  if [ -z "$ver" ]; then
    echo "$pins pins no $1" >&2
    exit 1
  fi
  printf '%s\n' "$ver"
}

# The tool name `$1` exposes for tool `ping` of server `jot` in plugin `tools`.
plugin_tool() {
  case "$1" in
    claude) printf 'mcp__plugin_tools_jot__ping\n' ;;
    codex) printf 'mcp__jot__ping\n' ;;
    antigravity) printf 'mcp_tools_jot_ping\n' ;;
    opencode) printf 'jot_ping\n' ;;
    *)
      echo "unknown harness $1" >&2
      exit 1
      ;;
  esac
}

# An unregistered MCP server tool reference in `$1`'s form.
unreg_tool() {
  case "$1" in
    claude|codex) printf 'mcp__ghost__run\n' ;;
    antigravity) printf 'mcp_ghost_run\n' ;;
    opencode) printf 'ghost_run\n' ;;
    *)
      echo "unknown harness $1" >&2
      exit 1
      ;;
  esac
}

# An unoffered `ap` MCP tool reference in `$1`'s form (when no `POLICY` allows
# calling an agent).
ap_tool() {
  case "$1" in
    claude|codex) printf 'mcp__ap__list_agents\n' ;;
    antigravity) printf 'mcp_ap_list_agents\n' ;;
    opencode) printf 'ap_list_agents\n' ;;
    *)
      echo "unknown harness $1" >&2
      exit 1
      ;;
  esac
}

write_server() {
  printf '#!/bin/sh\nexit 0\n' >"$1"
  chmod 755 "$1"
}

# Creates a clean directory at `$1` for harness `$2` at version `$3`, with a
# local PLUGIN (allowing a tool of the plugin's own server: in the plugin's
# skill on Claude Code, Codex, and Antigravity, and in both the plugin's
# subagent and the standalone skill on OpenCode because OpenCode warns that it
# ignores `allowed-tools` in a plugin's `SKILL.md`), a local SKILL, a local
# MCP source, and a `docs/readme.md` file ready for SHARE tests.
setup_clean() {
  dir=$1
  harness=$2
  ver=$3
  ptool=$(plugin_tool "$harness")

  rm -rf "$dir"
  mkdir -p "$dir/plugin/.claude-plugin" "$dir/plugin/skills/helper" \
    "$dir/skills/standalone" "$dir/mcp" "$dir/docs"

  cat >"$dir/Agentfile" <<EOF
AGENT $harness:$ver
OS minimal
SYSTEM ./system.md
PROMPT Review the notes.
PLUGIN ./plugin
SKILL ./skills/standalone
MCP ./mcp
EOF
  printf 'Be clear and concise.\n' >"$dir/system.md"
  printf '{"name":"tools"}\n' >"$dir/plugin/.claude-plugin/plugin.json"
  printf '{"mcpServers":{"jot":{"command":"./server.sh"}}}\n' \
    >"$dir/plugin/.mcp.json"
  write_server "$dir/plugin/server.sh"
  if [ "$harness" = opencode ]; then
    cat >"$dir/plugin/skills/helper/SKILL.md" <<'EOF'
---
name: helper
description: Inspect compiled binary sizes and build logs.
---
Check output sizes.
EOF
    mkdir -p "$dir/plugin/agents"
    cat >"$dir/plugin/agents/worker.md" <<'EOF'
---
name: worker
description: Run jot queries for the plugin.
tools: mcp__plugin_tools_jot__ping
---
Query jot.
EOF
    cat >"$dir/skills/standalone/SKILL.md" <<EOF
---
name: standalone
description: Check standalone documentation formatting.
allowed-tools: $ptool
---
Verify headings.
EOF
  else
    cat >"$dir/plugin/skills/helper/SKILL.md" <<EOF
---
name: helper
description: Inspect compiled binary sizes and build logs.
allowed-tools: $ptool
---
Check output sizes.
EOF
    cat >"$dir/skills/standalone/SKILL.md" <<'EOF'
---
name: standalone
description: Check standalone documentation formatting.
---
Verify headings.
EOF
  fi
  printf '{"mcpServers":{"notes":{"command":"./server.sh"}}}\n' \
    >"$dir/mcp/.mcp.json"
  write_server "$dir/mcp/server.sh"
  printf 'Read-only documentation.\n' >"$dir/docs/readme.md"
}

begin_check() {
  snapshot_dir "$1" >dir.before
  snapshot_meta "$store" >store.before
  snapshot_meta "$cache" >cache.before
}

# Verifies `$1` still holds the exact bytes it held before, no `Agentfile.lock`
# exists in `$1`, `ap ls` lists no agent, and `$store` and `$cache` are
# unchanged.
assert_unchanged() {
  dir=$1
  label=$2
  snapshot_dir "$dir" >dir.after
  snapshot_meta "$store" >store.after
  snapshot_meta "$cache" >cache.after
  if ! cmp -s dir.before dir.after; then
    echo "$label: project directory changed:" >&2
    diff -u dir.before dir.after >&2 || true
    exit 1
  fi
  if [ -e "$dir/Agentfile.lock" ]; then
    echo "$label: Agentfile.lock was created" >&2
    exit 1
  fi
  if ! cmp -s store.before store.after; then
    echo "$label: store changed:" >&2
    diff -u store.before store.after >&2 || true
    exit 1
  fi
  ap ls >ls.out 2>ls.err
  if [ -s ls.out ] || [ -s ls.err ]; then
    echo "$label: ap ls was not empty:" >&2
    cat ls.out ls.err >&2
    exit 1
  fi
  if ! cmp -s cache.before cache.after; then
    echo "$label: download cache changed:" >&2
    diff -u cache.before cache.after >&2 || true
    exit 1
  fi
}

# Runs `ap check` and `ap check --strict` with minimal PATH (only `ap`, no
# `git`) on `$1`, checking exit codes `$2` and `$3`, empty stdout, matching
# stderr, and that nothing on disk changed. Leaves stderr in `check.err`.
run_check_pair() {
  dir=$1
  want_plain=$2
  want_strict=$3
  label=$4

  begin_check "$dir"
  status=0
  PATH="$ap_only_path" ap check "$dir" >check.out 2>check.err || status=$?
  if [ "$status" -ne "$want_plain" ]; then
    echo "$label: ap check exited $status, expected $want_plain" >&2
    cat check.out check.err >&2
    exit 1
  fi
  if [ -s check.out ]; then
    echo "$label: ap check printed on stdout:" >&2
    cat check.out >&2
    exit 1
  fi
  assert_unchanged "$dir" "$label (plain)"

  begin_check "$dir"
  status=0
  PATH="$ap_only_path" ap check --strict "$dir" >strict.out 2>strict.err || status=$?
  if [ "$status" -ne "$want_strict" ]; then
    echo "$label: ap check --strict exited $status, expected $want_strict" >&2
    cat strict.out strict.err >&2
    exit 1
  fi
  if [ -s strict.out ]; then
    echo "$label: ap check --strict printed on stdout:" >&2
    cat strict.out >&2
    exit 1
  fi
  if ! cmp -s check.err strict.err; then
    echo "$label: ap check --strict stderr differed from ap check:" >&2
    diff -u check.err strict.err >&2 || true
    exit 1
  fi
  assert_unchanged "$dir" "$label (strict)"
}

# 1. For every harness pinned in crates/t2/harnesses.lock at its exact version,
# check clean trees, format errors, lint rules, duplicate manifest keys, every
# contract rule, unpinned remote sources, combined part ordering, and parse
# errors, all with minimal PATH and no filesystem or cache mutations.
for harness in claude codex antigravity opencode; do
  ver=$(harness_version "$harness")
  dir="check-$harness"

  # 1a. Clean directory: `ap check` and `ap check --strict` print nothing and
  # exit 0, both with `[dir]` and in the directory itself.
  setup_clean "$dir" "$harness" "$ver"
  run_check_pair "$dir" 0 0 "$harness clean"
  if [ -s check.err ]; then
    echo "$harness clean: unexpected stderr:" >&2
    cat check.err >&2
    exit 1
  fi
  begin_check "$dir"
  (cd "$dir" && PATH="$ap_only_path" ap check) >cwd.out 2>cwd.err
  if [ -s cwd.out ] || [ -s cwd.err ]; then
    echo "$harness clean cwd: unexpected output:" >&2
    cat cwd.out cwd.err >&2
    exit 1
  fi
  assert_unchanged "$dir" "$harness clean (cwd)"
  begin_check "$dir"
  (cd "$dir" && PATH="$ap_only_path" ap check --strict) >cwd.out 2>cwd.err
  if [ -s cwd.out ] || [ -s cwd.err ]; then
    echo "$harness clean cwd --strict: unexpected output:" >&2
    cat cwd.out cwd.err >&2
    exit 1
  fi
  assert_unchanged "$dir" "$harness clean (cwd strict)"

  # 1b. Badly formatted Agentfile: prints what `ap fmt --check` prints on
  # stderr, empty stdout, exit 1.
  setup_clean "$dir" "$harness" "$ver"
  cat >"$dir/Agentfile" <<EOF
agent $harness:$ver
OS minimal
SYSTEM ./system.md
PROMPT Review the notes.
PLUGIN ./plugin
SKILL ./skills/standalone
MCP ./mcp
EOF
  fmt_status=0
  ap fmt --check "$dir" >fmt.out 2>fmt.err || fmt_status=$?
  if [ "$fmt_status" -ne 1 ] || [ -s fmt.out ] || [ ! -s fmt.err ]; then
    echo "$harness unformatted: unexpected ap fmt --check result ($fmt_status)" >&2
    cat fmt.out fmt.err >&2
    exit 1
  fi
  run_check_pair "$dir" 1 1 "$harness unformatted"
  if ! cmp -s fmt.err check.err; then
    echo "$harness unformatted: ap check stderr differed from ap fmt --check:" >&2
    diff -u fmt.err check.err >&2 || true
    exit 1
  fi

  # 1c. Lint mistakes (`system-size`, `duplicate-text`, `trigger-overlap`,
  # `skill-size`, `rule-conflict`): matches `ap lint`, exit 0 (`--strict` 1).
  setup_clean "$dir" "$harness" "$ver"
  mkdir -p "$dir/skills/pdf" "$dir/skills/pdf-forms" "$dir/skills/long-guide"
  cat >"$dir/Agentfile" <<EOF
AGENT $harness:$ver
OS minimal
SYSTEM ./system.md
PROMPT Review the notes.
PLUGIN ./plugin
SKILL ./skills/standalone
SKILL ./skills/pdf
SKILL ./skills/pdf-forms
SKILL ./skills/long-guide
MCP ./mcp
EOF
  {
    printf 'Always use tabs.\n\n'
    printf 'Keep every module small and focused so future readers can inspect each function quickly without tracing state across unrelated files in the repository.\n\n'
    printf 'Keep every module small and focused so future readers can inspect each function\n'
    printf 'quickly without tracing state across unrelated files in the repository.\n\n'
    awk 'BEGIN { for (i = 1; i <= 200; i++) printf "Note %d.\n", i }'
  } >"$dir/system.md"
  cat >"$dir/skills/pdf/SKILL.md" <<'EOF'
---
name: pdf
description: Read and edit PDF forms and tables for reports.
---
Handle PDF files carefully.
EOF
  cat >"$dir/skills/pdf-forms/SKILL.md" <<'EOF'
---
name: pdf-forms
description: Read and edit PDF forms and tables.
---
Never use tabs.
EOF
  {
    cat <<'EOF'
---
name: long-guide
description: Comprehensive archive handbook for cataloging museum records.
---
EOF
    awk 'BEGIN { for (i = 1; i <= 501; i++) printf "Step %d.\n", i }'
  } >"$dir/skills/long-guide/SKILL.md"

  ap lint "$dir" >lint.out 2>lint.err
  if [ -s lint.out ]; then
    echo "$harness lint: ap lint printed on stdout:" >&2
    cat lint.out >&2
    exit 1
  fi
  for rule in system-size duplicate-text trigger-overlap skill-size rule-conflict; do
    if ! grep -q "warning: $rule:" lint.err; then
      echo "$harness lint: ap lint missed $rule:" >&2
      cat lint.err >&2
      exit 1
    fi
  done
  run_check_pair "$dir" 0 1 "$harness lint"
  if ! cmp -s lint.err check.err; then
    echo "$harness lint: ap check stderr differed from ap lint:" >&2
    diff -u lint.err check.err >&2 || true
    exit 1
  fi

  # 1d. Manifest with a key twice: prints an error naming the file on stderr
  # and exits 1.
  setup_clean "$dir" "$harness" "$ver"
  printf '{"mcpServers":{"notes":{"command":"./server.sh","command":"./server.sh"}}}\n' \
    >"$dir/mcp/.mcp.json"
  run_check_pair "$dir" 1 1 "$harness duplicate-key"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:7: .*\\.mcp\\.json.*appears twice" check.err ||
    grep -q 'warning:' check.err; then
    echo "$harness duplicate-key: expected one error naming .mcp.json at line 7:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1e-1. Contract rule: unregistered MCP server tool reference.
  setup_clean "$dir" "$harness" "$ver"
  bad_tool=$(unreg_tool "$harness")
  cat >"$dir/skills/standalone/SKILL.md" <<EOF
---
name: standalone
description: Check standalone documentation formatting.
allowed-tools: $bad_tool
---
Verify headings.
EOF
  run_check_pair "$dir" 0 1 "$harness unregistered-tool"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:6: warning: .*SKILL\\.md.*ghost" check.err; then
    echo "$harness unregistered-tool: unexpected warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1e-2. Contract rule: unoffered `ap` MCP tool reference.
  setup_clean "$dir" "$harness" "$ver"
  bad_ap=$(ap_tool "$harness")
  cat >"$dir/skills/standalone/SKILL.md" <<EOF
---
name: standalone
description: Check standalone documentation formatting.
allowed-tools: $bad_ap
---
Verify headings.
EOF
  run_check_pair "$dir" 0 1 "$harness unoffered-ap-tool"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:6: warning: .*SKILL\\.md.*list_agents" check.err; then
    echo "$harness unoffered-ap-tool: unexpected warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1e-3. Contract rule: remote MCP server denied by `NETWORK`.
  setup_clean "$dir" "$harness" "$ver"
  printf 'MCP remote https://denied.example.com/mcp\n' >>"$dir/Agentfile"
  run_check_pair "$dir" 0 1 "$harness denied-network"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:8: warning: .*\`remote\`.*\`NETWORK\` denies" check.err; then
    echo "$harness denied-network: unexpected warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1e-4a. Contract rule: hidden `SECRET` in an MCP header to an unbound host.
  setup_clean "$dir" "$harness" "$ver"
  mkdir -p "$dir/mcp-secret"
  cat >"$dir/Agentfile" <<EOF
AGENT $harness:$ver
OS minimal
SYSTEM ./system.md
PROMPT Review the notes.
NETWORK +https://allowed.example.com
NETWORK +https://other.example.com
SECRET API_TOKEN @allowed.example.com
PLUGIN ./plugin
SKILL ./skills/standalone
MCP ./mcp
MCP ./mcp-secret
EOF
  cat >"$dir/mcp-secret/.mcp.json" <<'EOF'
{"mcpServers":{"bad_host":{"type":"http","url":"https://other.example.com/mcp","headers":{"Authorization":"Bearer ${API_TOKEN}"}}}}
EOF
  run_check_pair "$dir" 0 1 "$harness secret-unbound-host"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:11: warning: .*\`bad_host\`.*\`API_TOKEN\`.*\`Authorization\`.*bound hosts" check.err; then
    echo "$harness secret-unbound-host: missing expected warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1e-4b. Contract rule: hidden `SECRET` in an MCP header to a disallowed header.
  cat >"$dir/mcp-secret/.mcp.json" <<'EOF'
{"mcpServers":{"bad_header":{"type":"http","url":"https://allowed.example.com/mcp","headers":{"X-Custom":"${API_TOKEN}"}}}}
EOF
  run_check_pair "$dir" 0 1 "$harness secret-disallowed-header"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:11: warning: .*\`bad_header\`.*\`API_TOKEN\`.*\`X-Custom\`.*allowlist" check.err; then
    echo "$harness secret-disallowed-header: missing expected warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1e-5. Contract rule: unbound `${VAR}` in an MCP server. On Codex, a stdio
  # arg containing `${VAR}` also gets Codex's unexpanded warning.
  want_unbound_lines=1
  if [ "$harness" = codex ]; then
    want_unbound_lines=2
  fi
  setup_clean "$dir" "$harness" "$ver"
  cat >"$dir/mcp/.mcp.json" <<'EOF'
{"mcpServers":{"notes":{"command":"./server.sh","args":["--root","${UNSET_ROOT}"]}}}
EOF
  run_check_pair "$dir" 0 1 "$harness unbound-var"
  if [ "$(wc -l <check.err)" -ne "$want_unbound_lines" ] ||
    ! grep -qE "^$dir/Agentfile:7: warning: .*\`notes\`.*UNSET_ROOT" check.err; then
    echo "$harness unbound-var: missing expected warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1e-6. Contract rule: `PERMISSIONS +write` on a read-only share path.
  setup_clean "$dir" "$harness" "$ver"
  cat >>"$dir/Agentfile" <<'EOF'
SHARE ./docs ro
PERMISSIONS +write:~/docs/readme.md
EOF
  run_check_pair "$dir" 0 1 "$harness ro-share-write"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:9: warning: .*\+write:~/docs/readme\\.md.*ro\` share" check.err; then
    echo "$harness ro-share-write: unexpected warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1f. Remote source not pinned in `Agentfile.lock`: one `not checked` warning.
  setup_clean "$dir" "$harness" "$ver"
  printf 'SKILL https://github.com/example/unpinned/tree/main/skills/alpha\n' \
    >>"$dir/Agentfile"
  run_check_pair "$dir" 0 1 "$harness unpinned-remote"
  if [ "$(wc -l <check.err)" -ne 1 ] ||
    ! grep -qE "^$dir/Agentfile:8: warning: not checked:.*ap build" check.err; then
    echo "$harness unpinned-remote: expected one not checked warning:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1g. Format, lint, contract, and `not checked` issues at once: printed once
  # each in format -> lint -> contract order, even when a contract line is
  # earlier than a lint line, exiting 1.
  setup_clean "$dir" "$harness" "$ver"
  cat >"$dir/Agentfile" <<EOF
agent $harness:$ver
OS minimal
MCP remote https://denied.example.com/mcp
SYSTEM ./system.md
SKILL https://github.com/example/unpinned/tree/main/skills/alpha
PLUGIN ./plugin
SKILL ./skills/standalone
MCP ./mcp
SHARE ./docs ro
PERMISSIONS +write:~/docs/readme.md
EOF
  awk 'BEGIN { for (i = 1; i <= 201; i++) printf "Note %d.\n", i }' \
    >"$dir/system.md"
  fmt_status=0
  ap fmt --check "$dir" >c-fmt.out 2>c-fmt.err || fmt_status=$?
  ap lint "$dir" >c-lint.out 2>c-lint.err
  if [ "$fmt_status" -ne 1 ] || [ -s c-fmt.out ] || [ -s c-lint.out ]; then
    echo "$harness combined: unexpected fmt/lint setup" >&2
    exit 1
  fi
  run_check_pair "$dir" 1 1 "$harness combined"
  if [ "$(wc -l <check.err)" -ne 5 ] ||
    [ "$(sort -u check.err | wc -l)" -ne 5 ]; then
    echo "$harness combined: expected 5 unique lines:" >&2
    cat check.err >&2
    exit 1
  fi
  head -n 1 check.err >got-fmt.err
  sed -n '2,3p' check.err >got-lint.err
  sed -n '4p' check.err >got-c1.err
  sed -n '5p' check.err >got-c2.err
  if ! cmp -s c-fmt.err got-fmt.err ||
    ! cmp -s c-lint.err got-lint.err ||
    ! grep -qE "^$dir/Agentfile:3: warning: .*\`remote\`" got-c1.err ||
    ! grep -qE "^$dir/Agentfile:10: warning: .*\+write:~/docs/readme\\.md" got-c2.err; then
    echo "$harness combined: findings were not in format, lint, contract order:" >&2
    cat check.err >&2
    exit 1
  fi

  # 1h. Parse error in the Agentfile: prints what `ap fmt` prints once and
  # exits 1 without running lint or contract checks.
  setup_clean "$dir" "$harness" "$ver"
  cat >"$dir/Agentfile" <<EOF
agent $harness:$ver
BOGUS x
SYSTEM ./system.md
MCP remote https://denied.example.com/mcp
EOF
  awk 'BEGIN { for (i = 1; i <= 201; i++) printf "Note %d.\n", i }' \
    >"$dir/system.md"
  fmt_status=0
  ap fmt "$dir" >p-fmt.out 2>p-fmt.err || fmt_status=$?
  if [ "$fmt_status" -ne 1 ] || [ -s p-fmt.out ] || [ ! -s p-fmt.err ]; then
    echo "$harness parse-error: unexpected ap fmt result ($fmt_status)" >&2
    cat p-fmt.out p-fmt.err >&2
    exit 1
  fi
  run_check_pair "$dir" 1 1 "$harness parse-error"
  if ! cmp -s p-fmt.err check.err; then
    echo "$harness parse-error: ap check differed from ap fmt:" >&2
    diff -u p-fmt.err check.err >&2 || true
    exit 1
  fi
  if grep -qE "isn't formatted|system-size|\`remote\`" check.err; then
    echo "$harness parse-error: ran lint or contract checks after parse error:" >&2
    cat check.err >&2
    exit 1
  fi
done

# 2. On the fake harness (cached as in step 5), `ap build` prints the contract
# warnings that `ap check` printed for the same directory, and `ap build
# --strict` fails with them and stores no agent.
fake=$(command -v fake-harness)
digest=$(hash_file "$fake")
mkdir -p "$cache"
cp "$fake" "$cache/$digest"

setup_clean fake-agent claude 0.0.0
mkdir -p fake-agent/skills/unreg fake-agent/skills/unoffered \
  fake-agent/mcp-host fake-agent/mcp-header
cat >fake-agent/Agentfile <<'EOF'
AGENT claude
OS minimal
SYSTEM ./system.md
PROMPT Review the notes.
NETWORK +https://allowed.example.com
NETWORK +https://other.example.com
SECRET API_TOKEN @allowed.example.com
PLUGIN ./plugin
SKILL ./skills/unreg
SKILL ./skills/unoffered
MCP ./mcp
MCP ./mcp-host
MCP ./mcp-header
MCP remote https://denied.example.com/mcp
SHARE ./docs ro
PERMISSIONS +write:~/docs/readme.md
EOF
cat >fake-agent/skills/unreg/SKILL.md <<'EOF'
---
name: unreg
description: Inspect archived ledger tables and balances.
allowed-tools: mcp__ghost__run
---
Check ledgers.
EOF
cat >fake-agent/skills/unoffered/SKILL.md <<'EOF'
---
name: unoffered
description: Format changelog entries for release notes.
allowed-tools: mcp__ap__list_agents
---
Draft notes.
EOF
cat >fake-agent/mcp/.mcp.json <<'EOF'
{"mcpServers":{"notes":{"command":"./server.sh","args":["--root","${UNSET_ROOT}"]}}}
EOF
cat >fake-agent/mcp-host/.mcp.json <<'EOF'
{"mcpServers":{"bad_host":{"type":"http","url":"https://other.example.com/mcp","headers":{"Authorization":"Bearer ${API_TOKEN}"}}}}
EOF
cat >fake-agent/mcp-header/.mcp.json <<'EOF'
{"mcpServers":{"bad_header":{"type":"http","url":"https://allowed.example.com/mcp","headers":{"X-Custom":"${API_TOKEN}"}}}}
EOF
printf 'HARNESS claude 0.0.0 %s\n' "$digest" >fake-agent/Agentfile.lock

cat >fake.grants <<'EOF'
AGENT claude
SECRET API_TOKEN @allowed.example.com
NETWORK -
NETWORK +https://allowed.example.com
NETWORK +https://other.example.com
POLICY -
EOF

snapshot_dir fake-agent >fake-dir.before
snapshot_meta "$store" >fake-store.before
snapshot_meta "$cache" >fake-cache.before

PATH="$ap_only_path" ap check fake-agent >fake-check.out 2>fake-check.err
if [ -s fake-check.out ] || [ "$(wc -l <fake-check.err)" -ne 7 ]; then
  echo "fake-agent: ap check expected 7 contract warnings with empty stdout:" >&2
  cat fake-check.out fake-check.err >&2
  exit 1
fi
status=0
PATH="$ap_only_path" ap check --strict fake-agent >fake-cs.out 2>fake-cs.err || status=$?
if [ "$status" -ne 1 ] || [ -s fake-cs.out ] || ! cmp -s fake-check.err fake-cs.err; then
  echo "fake-agent: ap check --strict differed from ap check (status $status)" >&2
  diff -u fake-check.err fake-cs.err >&2 || true
  exit 1
fi
snapshot_dir fake-agent >fake-dir.after
snapshot_meta "$store" >fake-store.after
snapshot_meta "$cache" >fake-cache.after
if ! cmp -s fake-dir.before fake-dir.after ||
  ! cmp -s fake-store.before fake-store.after ||
  ! cmp -s fake-cache.before fake-cache.after; then
  echo "fake-agent: ap check changed directory, store, or cache" >&2
  exit 1
fi

# `ap build --strict` fails with the same contract findings (as errors) and
# stores no agent.
sed 's/: warning: /: /' fake-check.err >expected-build-strict.err
status=0
ap build --strict --approve=fake.grants fake-agent </dev/null >bs.out 2>bs.err || status=$?
if [ "$status" -ne 1 ] || [ -s bs.out ]; then
  echo "fake-agent: ap build --strict expected exit 1 and empty stdout (got $status)" >&2
  cat bs.out bs.err >&2
  exit 1
fi
if ! cmp -s expected-build-strict.err bs.err; then
  echo "fake-agent: ap build --strict stderr differed from ap check warnings:" >&2
  diff -u expected-build-strict.err bs.err >&2 || true
  exit 1
fi
if [ -e "$store/agents/fake-agent" ]; then
  echo "fake-agent: ap build --strict stored an agent" >&2
  exit 1
fi
ap ls >ls.out 2>ls.err
if [ -s ls.out ] || [ -s ls.err ]; then
  echo "fake-agent: ap ls was not empty after failed ap build --strict:" >&2
  cat ls.out ls.err >&2
  exit 1
fi

# `ap build` prints the exact contract warnings `ap check` printed and builds
# the agent.
ap build --approve=fake.grants fake-agent </dev/null >b.out 2>b.err
if ! cmp -s fake-check.err b.err; then
  echo "fake-agent: ap build stderr differed from ap check warnings:" >&2
  diff -u fake-check.err b.err >&2 || true
  exit 1
fi
if [ ! -f "$store/agents/fake-agent" ] || ! grep -qx 'agent fake-agent' b.out; then
  echo "fake-agent: ap build did not store fake-agent:" >&2
  cat b.out b.err >&2
  exit 1
fi
ap ls >ls.out 2>ls.err
if [ -s ls.err ] || ! grep -q '^fake-agent ' ls.out; then
  echo "fake-agent: ap ls did not list fake-agent after ap build:" >&2
  cat ls.out ls.err >&2
  exit 1
fi
