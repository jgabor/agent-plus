#!/bin/sh
set -eu

# Checks `ap lint`, `ap lint --strict`, and `ap lint --cost` against a release
# `ap` binary without starting a VM, using the network, or changing files.

pins="$(dirname "$0")/../../crates/t2/harnesses.lock"
store="$HOME/.local/share/ap"
cache="$XDG_CACHE_HOME/ap"

# A PATH holding only `ap` (no `git`, no system utilities).
ap_bin=$(command -v ap)
mkdir -p ap-only
ln -s "$ap_bin" ap-only/ap
ap_only_path="$PWD/ap-only"

if stat -c '%n %i %s %y' . >/dev/null 2>&1; then
  stat_kind=gnu
elif stat -f '%N %i %z %Fm' . >/dev/null 2>&1; then
  stat_kind=bsd
else
  echo "stat supports neither -c nor -f" >&2
  exit 1
fi

snapshot() {
  if [ -d "$1" ]; then
    if [ "$stat_kind" = gnu ]; then
      find "$1" -exec stat -c '%n %i %s %y' {} + >snapshot.tmp
    else
      find "$1" -exec stat -f '%N %i %z %Fm' {} + >snapshot.tmp
    fi
    LC_ALL=C sort snapshot.tmp
    rm -f snapshot.tmp
  fi
}

# Writes a minimal executable stdio MCP server script at `$1`.
write_server() {
  printf '#!/bin/sh\nexit 0\n' >"$1"
  chmod 755 "$1"
}

# Writes a local Claude-format plugin `tools` into `$1` with a skill, a
# command, a subagent, and a stdio MCP server.
write_plugin() {
  mkdir -p "$1/.claude-plugin" "$1/skills/helper" "$1/commands" "$1/agents"
  printf '{"name":"tools"}\n' >"$1/.claude-plugin/plugin.json"
  cat >"$1/skills/helper/SKILL.md" <<'EOF'
---
name: helper
description: Inspect compiled binary sizes and build logs.
---
Check output sizes.
EOF
  cat >"$1/commands/hello.md" <<'EOF'
---
description: Greet the developer.
---
Say hello.
EOF
  cat >"$1/agents/reviewer.md" <<'EOF'
---
name: reviewer
description: Audit diffs for mistakes.
---
Check every diff.
EOF
  cat >"$1/.mcp.json" <<'EOF'
{"mcpServers":{"jot":{"command":"${CLAUDE_PLUGIN_ROOT}/server.sh"}}}
EOF
  write_server "$1/server.sh"
}

# Writes a local stdio MCP source `notes` into `$1`.
write_mcp() {
  mkdir -p "$1"
  printf '{"mcpServers":{"notes":{"command":"./server.sh"}}}\n' \
    >"$1/.mcp.json"
  write_server "$1/server.sh"
}

# Pins `$1` from `$pins` into `$2/Agentfile.lock` and prints its version.
pin_harness() {
  if ! grep "^HARNESS $1 " "$pins" >"$2/Agentfile.lock"; then
    echo "$pins pins no $1" >&2
    exit 1
  fi
  cut -d ' ' -f 3 "$2/Agentfile.lock"
}

# Verifies that `$1` is a valid `ap lint --cost` table whose header has
# `START`, `ON USE`, `LINE`, `WHAT`, whose total row equals the sum of numeric
# `START` cells, and whose body rows match the expected rows file `$2`
# (lines of `<start-kind> <on-use-kind> <line> <what>` where kind is `num` or
# `-`).
check_cost_table() {
  table_file=$1
  expected_rows=$2
  if ! awk '
    function fail(msg) {
      failed = 1
      print msg > "/dev/stderr"
      exit 1
    }
    NR == 1 {
      if ($1 != "START" || $2 != "ON" || $3 != "USE" || $4 != "LINE" || $5 != "WHAT" || NF != 5) {
        fail("unexpected cost header: " $0)
      }
      next
    }
    { lines[NR] = $0; last = NR }
    END {
      if (failed) {
        exit 1
      }
      if (last < 2) {
        fail("cost table has no total row")
      }
      sum = 0
      for (i = 2; i < last; i++) {
        row = lines[i]
        n = split(row, f)
        if (n < 4) {
          fail("malformed cost row: " row)
        }
        s = f[1]; u = f[2]; l = f[3]
        if (s == "-") {
          sk = "-"
        } else if (s ~ /^[1-9][0-9]*$/) {
          sk = "num"
          sum += s + 0
        } else {
          fail("bad START cell: " row)
        }
        if (u == "-") {
          uk = "-"
        } else if (u ~ /^[1-9][0-9]*$/) {
          uk = "num"
        } else {
          fail("bad ON USE cell: " row)
        }
        if (l != "-" && l !~ /^[1-9][0-9]*$/) {
          fail("bad LINE cell: " row)
        }
        what = row
        sub(/^[[:space:]]*[^[:space:]]+[[:space:]]+[^[:space:]]+[[:space:]]+[^[:space:]]+[[:space:]]+/, "", what)
        printf "%s %s %s %s\n", sk, uk, l, what
      }
      tot = lines[last]
      sub(/^[[:space:]]+/, "", tot)
      if (split(tot, tf) < 2 || tf[1] !~ /^[0-9]+$/) {
        fail("bad total row: " lines[last])
      }
      if ((tf[1] + 0) != sum) {
        fail("total " tf[1] " does not equal sum of START rows " sum)
      }
      note = tot
      sub(/^[0-9]+[[:space:]]+/, "", note)
      if (note != "total at start, estimated, without the harness'\''s own prompt and tools") {
        fail("total row did not hold only the total and its note: " lines[last])
      }
    }
  ' "$table_file" >actual.rows; then
    echo "invalid cost table:" >&2
    cat "$table_file" >&2
    exit 1
  fi
  if ! cmp -s "$expected_rows" actual.rows; then
    echo "cost table rows did not match expected:" >&2
    diff -u "$expected_rows" actual.rows >&2 || true
    echo "--- full table ---" >&2
    cat "$table_file" >&2
    exit 1
  fi
}

# 1. Local-sources directory on the fake harness (as in step 5) triggering all
# five local lint rules plus a plugin with a command and a local MCP source.
mkdir -p agent/skills/pdf agent/skills/pdf-forms agent/skills/long-guide
cat >agent/Agentfile <<'EOF'
AGENT claude
OS minimal
SYSTEM ./system.md
PROMPT Review the notes.
SKILL ./skills/pdf
SKILL ./skills/pdf-forms
SKILL ./skills/long-guide
PLUGIN ./plugin
MCP ./mcp
EOF

{
  printf 'Always use tabs.\n\n'
  printf 'Keep every module small and focused so future readers can inspect each function quickly without tracing state across unrelated files in the repository.\n\n'
  printf 'Keep every module small and focused so future readers can inspect each function\n'
  printf 'quickly without tracing state across unrelated files in the repository.\n\n'
  awk 'BEGIN { for (i = 1; i <= 200; i++) printf "Note %d.\n", i }'
} >agent/system.md

cat >agent/skills/pdf/SKILL.md <<'EOF'
---
name: pdf
description: Read and edit PDF forms and tables for reports.
---
Handle PDF files carefully.
EOF

cat >agent/skills/pdf-forms/SKILL.md <<'EOF'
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
} >agent/skills/long-guide/SKILL.md

write_plugin agent/plugin
write_mcp agent/mcp

# Cache the fake harness and pin it in Agentfile.lock, as in step 5.
fake=$(command -v fake-harness)
if command -v sha256sum >/dev/null; then
  digest=$(sha256sum "$fake" | cut -d ' ' -f 1)
else
  digest=$(shasum -a 256 "$fake" | cut -d ' ' -f 1)
fi
mkdir -p "$cache"
cp "$fake" "$cache/$digest"
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >agent/Agentfile.lock

cat >expected.err <<'EOF'
agent/Agentfile:3: warning: duplicate-text: lines 5 to 6 of ./system.md repeat line 3
agent/Agentfile:3: warning: system-size: SYSTEM has 207 lines, over 200
agent/Agentfile:6: warning: rule-conflict: line 5 of skill pdf-forms contradicts line 1 of ./system.md
agent/Agentfile:6: warning: trigger-overlap: skills pdf and pdf-forms share 6 of 8 words
agent/Agentfile:7: warning: skill-size: skill long-guide has 505 lines, over 500
EOF

cat >expected-agent.rows <<'EOF'
num - 3 SYSTEM
num - 4 PROMPT
num num 5 skill pdf
num num 6 skill pdf-forms
num num 7 skill long-guide
- - 8 MCP plugin:tools:jot, tools not counted
num num 8 command tools:hello
num num 8 skill tools:helper
num num 8 subagent tools:reviewer
- - 9 MCP notes, tools not counted
EOF

snapshot agent >agent.before
snapshot "$store" >store-prebuild.before
snapshot "$cache" >cache.before

# `ap lint`: five warnings in line-then-message order, empty stdout, exit 0.
ap lint agent >lint.out 2>lint.err
if [ -s lint.out ]; then
  echo "ap lint printed on stdout:" >&2
  cat lint.out >&2
  exit 1
fi
if ! cmp -s expected.err lint.err; then
  echo "ap lint stderr did not match expected:" >&2
  diff -u expected.err lint.err >&2 || true
  exit 1
fi

# `ap lint --strict`: same stderr, empty stdout, exit 1.
status=0
ap lint --strict agent >strict.out 2>strict.err || status=$?
if [ "$status" -ne 1 ]; then
  echo "ap lint --strict exited $status, expected 1" >&2
  exit 1
fi
if [ -s strict.out ]; then
  echo "ap lint --strict printed on stdout:" >&2
  cat strict.out >&2
  exit 1
fi
if ! cmp -s lint.err strict.err; then
  echo "ap lint --strict stderr differed from ap lint:" >&2
  diff -u lint.err strict.err >&2 || true
  exit 1
fi

# `ap lint --cost`: cost table on stdout, no lint findings on stderr, exit 0.
ap lint --cost agent >cost.out 2>cost.err
if [ -s cost.err ]; then
  echo "ap lint --cost printed on stderr:" >&2
  cat cost.err >&2
  exit 1
fi
check_cost_table cost.out expected-agent.rows

# `ap lint --cost --strict` is bad usage (exit 2).
status=0
ap lint --cost --strict agent >bad.out 2>bad.err || status=$?
if [ "$status" -ne 2 ] || [ -s bad.out ] || [ ! -s bad.err ]; then
  echo "ap lint --cost --strict expected exit 2 with stderr only, got $status" >&2
  exit 1
fi

# Run all three commands with PATH containing only `ap` (no `git`).
PATH="$ap_only_path" ap lint agent >lint-min.out 2>lint-min.err
if [ -s lint-min.out ] || ! cmp -s lint.err lint-min.err; then
  echo "ap lint with minimal PATH differed" >&2
  exit 1
fi
status=0
PATH="$ap_only_path" ap lint --strict agent >strict-min.out 2>strict-min.err || status=$?
if [ "$status" -ne 1 ] || [ -s strict-min.out ] || ! cmp -s strict.err strict-min.err; then
  echo "ap lint --strict with minimal PATH differed (status $status)" >&2
  exit 1
fi
PATH="$ap_only_path" ap lint --cost agent >cost-min.out 2>cost-min.err
if [ -s cost-min.err ] || ! cmp -s cost.out cost-min.out; then
  echo "ap lint --cost with minimal PATH differed" >&2
  exit 1
fi

snapshot agent >agent.after
snapshot "$store" >store-prebuild.after
snapshot "$cache" >cache.after
if ! cmp -s agent.before agent.after; then
  echo "ap lint changed the project directory:" >&2
  diff -u agent.before agent.after >&2 || true
  exit 1
fi
if ! cmp -s store-prebuild.before store-prebuild.after; then
  echo "ap lint changed the store before build:" >&2
  diff -u store-prebuild.before store-prebuild.after >&2 || true
  exit 1
fi
if ! cmp -s cache.before cache.after; then
  echo "ap lint changed the download cache:" >&2
  diff -u cache.before cache.after >&2 || true
  exit 1
fi

# 2. After `ap build` (using the cached fake harness), `ap lint` prints the
# same warnings and changes nothing in the store or project directory.
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >grants
ap build --approve=grants agent >build.out 2>build.err
if [ ! -f "$store/agents/agent" ]; then
  echo "ap build did not store agent" >&2
  cat build.out build.err >&2
  exit 1
fi

snapshot "$store" >store.before
snapshot agent >agent.postbuild.before
PATH="$ap_only_path" ap lint agent >postbuild.out 2>postbuild.err
if [ -s postbuild.out ] || ! cmp -s lint.err postbuild.err; then
  echo "ap lint after ap build differed:" >&2
  diff -u lint.err postbuild.err >&2 || true
  exit 1
fi
snapshot "$store" >store.after
snapshot agent >agent.postbuild.after
if ! cmp -s store.before store.after; then
  echo "ap lint changed the store:" >&2
  diff -u store.before store.after >&2 || true
  exit 1
fi
if ! cmp -s agent.postbuild.before agent.postbuild.after; then
  echo "ap lint after build changed the project directory:" >&2
  diff -u agent.postbuild.before agent.postbuild.after >&2 || true
  exit 1
fi

# 3. Every harness pinned in crates/t2/harnesses.lock (`claude`, `codex`,
# `antigravity`, `opencode`) at its pinned version prints a row for each
# component that harness takes, and omits components it does not take (such as
# commands under `AGENT codex`).
mkdir -p harnesses/skills/standalone
printf 'Be brief.\n' >harnesses/system.md
cat >harnesses/skills/standalone/SKILL.md <<'EOF'
---
name: standalone
description: Check standalone documentation formatting.
---
Verify headings.
EOF
write_plugin harnesses/plugin
write_mcp harnesses/mcp

cat >expected-claude.rows <<'EOF'
num - 3 SYSTEM
num - 4 PROMPT
num num 5 skill standalone
- - 6 MCP plugin:tools:jot, tools not counted
num num 6 command tools:hello
num num 6 skill tools:helper
num num 6 subagent tools:reviewer
- - 7 MCP notes, tools not counted
EOF

cat >expected-codex.rows <<'EOF'
num - 3 SYSTEM
num - 4 PROMPT
num num 5 skill standalone
- - 6 MCP jot, tools not counted
num num 6 skill tools:helper
- - 7 MCP notes, tools not counted
EOF

cat >expected-antigravity.rows <<'EOF'
num - 3 SYSTEM
num - 4 PROMPT
num num 5 skill standalone
- - 6 MCP tools_jot, tools not counted
num num 6 skill tools:helper
num num 6 subagent reviewer
- - 7 MCP notes, tools not counted
EOF

cat >expected-opencode.rows <<'EOF'
num - 3 SYSTEM
num - 4 PROMPT
num num 5 skill standalone
- - 6 MCP jot, tools not counted
- num 6 command tools/hello
num num 6 skill helper
num num 6 subagent tools/reviewer
- - 7 MCP notes, tools not counted
EOF

for harness in claude codex antigravity opencode; do
  ver=$(pin_harness "$harness" harnesses)
  cat >harnesses/Agentfile <<EOF
AGENT $harness:$ver
OS minimal
SYSTEM ./system.md
PROMPT Review the notes.
SKILL ./skills/standalone
PLUGIN ./plugin
MCP ./mcp
EOF
  PATH="$ap_only_path" ap lint --cost harnesses >"cost-$harness.out" 2>"cost-$harness.err"
  if [ -s "cost-$harness.err" ]; then
    echo "ap lint --cost for $harness printed on stderr:" >&2
    cat "cost-$harness.err" >&2
    exit 1
  fi
  check_cost_table "cost-$harness.out" "expected-$harness.rows"
done

# Confirm `ap's own tools` appears when `POLICY` allows calling an agent.
cat >harnesses/Agentfile <<EOF
AGENT claude
OS minimal
POLICY +helper
SYSTEM ./system.md
EOF
rm -f harnesses/Agentfile.lock
cat >expected-ap-tools.rows <<'EOF'
num - 4 SYSTEM
num - - ap's own tools
EOF
PATH="$ap_only_path" ap lint --cost harnesses >cost-tools.out 2>cost-tools.err
if [ -s cost-tools.err ]; then
  echo "ap lint --cost with POLICY printed on stderr:" >&2
  cat cost-tools.err >&2
  exit 1
fi
check_cost_table cost-tools.out expected-ap-tools.rows

# 4. Harnesses with a SYSTEM byte limit below 1 MiB flag `system-unread`:
# Antigravity past 24,000 bytes and OpenCode 2.4.4+ past 512 KiB.
mkdir -p unread-agy unread-oc
agy_ver=$(pin_harness antigravity unread-agy)
cat >unread-agy/Agentfile <<EOF
AGENT antigravity:$agy_ver
OS minimal
SYSTEM ./system.md
EOF
# 100 unique lines of 250 bytes each = 25,000 bytes (> 24,000, <= 200 lines).
awk 'BEGIN {
  pad = sprintf("%238s", "")
  gsub(/ /, "a", pad)
  for (i = 1; i <= 100; i++) printf "Rule %04d: %s\n", i, pad
}' >unread-agy/system.md

PATH="$ap_only_path" ap lint unread-agy >unread-agy.out 2>unread-agy.err
if [ -s unread-agy.out ]; then
  echo "ap lint on unread-agy printed on stdout" >&2
  exit 1
fi
printf 'unread-agy/Agentfile:3: warning: system-unread: SYSTEM has 25000 bytes, over 24000\n' \
  >expected-unread-agy.err
if ! cmp -s expected-unread-agy.err unread-agy.err; then
  echo "ap lint on unread-agy did not flag expected system-unread:" >&2
  diff -u expected-unread-agy.err unread-agy.err >&2 || true
  exit 1
fi
status=0
PATH="$ap_only_path" ap lint --strict unread-agy >unread-agy-s.out 2>unread-agy-s.err || status=$?
if [ "$status" -ne 1 ] || [ -s unread-agy-s.out ] || ! cmp -s unread-agy.err unread-agy-s.err; then
  echo "ap lint --strict on unread-agy failed unexpectedly (status $status)" >&2
  exit 1
fi

oc_ver=$(pin_harness opencode unread-oc)
cat >unread-oc/Agentfile <<EOF
AGENT opencode:$oc_ver
OS minimal
SYSTEM ./system.md
EOF
# 100 unique lines of 5,300 bytes each = 530,000 bytes (> 524,288, <= 200 lines).
awk 'BEGIN {
  pad = sprintf("%5288s", "")
  gsub(/ /, "b", pad)
  for (i = 1; i <= 100; i++) printf "Item %04d: %s\n", i, pad
}' >unread-oc/system.md

PATH="$ap_only_path" ap lint unread-oc >unread-oc.out 2>unread-oc.err
if [ -s unread-oc.out ]; then
  echo "ap lint on unread-oc printed on stdout" >&2
  exit 1
fi
printf 'unread-oc/Agentfile:3: warning: system-unread: SYSTEM has 530000 bytes, over 524288\n' \
  >expected-unread-oc.err
if ! cmp -s expected-unread-oc.err unread-oc.err; then
  echo "ap lint on unread-oc did not flag expected system-unread:" >&2
  diff -u expected-unread-oc.err unread-oc.err >&2 || true
  exit 1
fi

# 5. Remote source not pinned in Agentfile.lock -> one `not checked` warning
# naming `ap build`, exit 0 (`--strict` exits 1), and no cache or dir changes.
mkdir -p unpinned
cat >unpinned/Agentfile <<'EOF'
AGENT claude
OS minimal
SKILL https://github.com/example/unpinned/tree/main/skills/alpha
EOF
snapshot unpinned >unpinned.before
snapshot "$cache" >unpinned-cache.before

PATH="$ap_only_path" ap lint unpinned >unpinned.out 2>unpinned.err
if [ -s unpinned.out ]; then
  echo "ap lint on unpinned printed on stdout" >&2
  exit 1
fi
if [ "$(wc -l <unpinned.err)" -ne 1 ] ||
  ! grep -qE '^unpinned/Agentfile:3: warning: not checked:.*ap build' unpinned.err; then
  echo "ap lint on unpinned did not print one not checked warning naming ap build:" >&2
  cat unpinned.err >&2
  exit 1
fi

status=0
PATH="$ap_only_path" ap lint --strict unpinned >unpinned-s.out 2>unpinned-s.err || status=$?
if [ "$status" -ne 1 ] || [ -s unpinned-s.out ] || ! cmp -s unpinned.err unpinned-s.err; then
  echo "ap lint --strict on unpinned did not exit 1 with same warning (status $status)" >&2
  exit 1
fi

PATH="$ap_only_path" ap lint --cost unpinned >unpinned-c.out 2>unpinned-c.err
if ! cmp -s unpinned.err unpinned-c.err; then
  echo "ap lint --cost on unpinned stderr differed from ap lint:" >&2
  diff -u unpinned.err unpinned-c.err >&2 || true
  exit 1
fi
cat >expected-unpinned.rows <<'EOF'
- - 3 SKILL https://github.com/example/unpinned/skills/alpha@main, not checked
EOF
check_cost_table unpinned-c.out expected-unpinned.rows

snapshot unpinned >unpinned.after
snapshot "$cache" >unpinned-cache.after
if ! cmp -s unpinned.before unpinned.after || ! cmp -s unpinned-cache.before unpinned-cache.after; then
  echo "ap lint on unpinned changed directory or download cache" >&2
  exit 1
fi

# 6. Agentfile with a parse or validation error prints the same errors as
# `ap fmt` and exits 1.
mkdir -p broken
printf 'AGENT claude\nNOPE x\nMODEL opus\nMODEL sonnet\n' >broken/Agentfile
fmt_status=0
ap fmt broken >fmt.out 2>fmt.err || fmt_status=$?
lint_status=0
PATH="$ap_only_path" ap lint broken >broken.out 2>broken.err || lint_status=$?
if [ "$fmt_status" -ne 1 ] || [ "$lint_status" -ne 1 ]; then
  echo "expected exit 1 from both ap fmt ($fmt_status) and ap lint ($lint_status)" >&2
  exit 1
fi
if [ -s broken.out ] || [ ! -s broken.err ] || ! cmp -s fmt.err broken.err; then
  echo "ap lint on broken Agentfile did not match ap fmt errors:" >&2
  diff -u fmt.err broken.err >&2 || true
  exit 1
fi

# 7. Once the main directory is fixed, `ap lint --strict` prints nothing and
# exits 0, leaving the directory, store, and cache unchanged.
printf 'Be clear and concise.\n' >agent/system.md
cat >agent/skills/pdf-forms/SKILL.md <<'EOF'
---
name: pdf-forms
description: Fill out tax worksheets and export CSV summaries.
---
Keep columns aligned.
EOF
cat >agent/skills/long-guide/SKILL.md <<'EOF'
---
name: long-guide
description: Comprehensive archive handbook for cataloging museum records.
---
Follow the catalog order.
EOF

snapshot agent >clean-agent.before
snapshot "$store" >clean-store.before
snapshot "$cache" >clean-cache.before

PATH="$ap_only_path" ap lint --strict agent >clean.out 2>clean.err
if [ -s clean.out ] || [ -s clean.err ]; then
  echo "ap lint --strict on fixed directory printed output:" >&2
  cat clean.out clean.err >&2
  exit 1
fi
(cd agent && PATH="$ap_only_path" ap lint --strict) >clean-cwd.out 2>clean-cwd.err
if [ -s clean-cwd.out ] || [ -s clean-cwd.err ]; then
  echo "ap lint --strict in fixed directory printed output:" >&2
  cat clean-cwd.out clean-cwd.err >&2
  exit 1
fi

snapshot agent >clean-agent.after
snapshot "$store" >clean-store.after
snapshot "$cache" >clean-cache.after
if ! cmp -s clean-agent.before clean-agent.after ||
  ! cmp -s clean-store.before clean-store.after ||
  ! cmp -s clean-cache.before clean-cache.after; then
  echo "ap lint --strict on fixed directory changed files" >&2
  exit 1
fi
