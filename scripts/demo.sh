#!/usr/bin/env bash
# End-to-end demo for the delivery-guard suite.
#
# Builds (or reuses) the four binaries, creates a throwaway git repository from
# examples/demo, makes an unformatted edit, and walks the real delivery loop:
#   fmtguard -> sandbox-run -> verify-gate -> unirun
# Every step asserts its exit code; any failure stops the script non-zero.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [ -n "${DELIVERY_GUARD_BIN:-}" ]; then
    BIN="$DELIVERY_GUARD_BIN"
elif [ -x "$ROOT/target/release/fmtguard" ]; then
    BIN="$ROOT/target/release"
else
    echo "[demo] building workspace (debug)…"
    cargo build --workspace --quiet
    BIN="$ROOT/target/debug"
fi

for tool in sandbox-run fmtguard verify-gate unirun; do
    [ -x "$BIN/$tool" ] || { echo "[demo] missing binary: $BIN/$tool" >&2; exit 2; }
done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
REPO="$WORK/demo"
cp -R "$ROOT/examples/demo" "$REPO"
cd "$REPO"
git init -q
git config user.email "demo@example.invalid"
git config user.name "delivery-guard demo"
git add -A
git commit -qm "demo baseline"

# An agent edit: add a function with deliberately unformatted spacing.
python3 - <<'PY'
from pathlib import Path
p = Path("src/lib.rs")
t = p.read_text()
t = t.replace("}\n\n#[cfg(test)]", "}\n\npub fn multiply( a:i32 , b:i32 )->i32{ a*b }\n\n#[cfg(test)]")
p.write_text(t)
PY

echo "[demo] initial edit planted in $REPO"

# ---- 1. fmtguard: format only the changed hunks -------------------------
"$BIN/fmtguard" --scope-from-git --apply >/dev/null 2>&1 || {
    echo "[demo] fmtguard failed" >&2; exit 1; }
grep -q "pub fn multiply(a: i32, b: i32) -> i32 {" src/lib.rs || {
    echo "[demo] fmtguard did not format the new function" >&2; exit 1; }
echo "[demo] fmtguard  ok"

# ---- 2. sandbox-run: verify inside an isolated worktree -----------------
"$BIN/sandbox-run" --scope-from-git -- cargo test --quiet >/dev/null 2>&1 || {
    echo "[demo] sandbox-run failed" >&2; exit 1; }
echo "[demo] sandbox-run ok"

# ---- 3. verify-gate: declarative delivery contract ----------------------
"$BIN/verify-gate" verify.toml --no-log >/dev/null 2>&1 || {
    rc=$?; echo "[demo] verify-gate failed (exit $rc)" >&2; exit 1; }
echo "[demo] verify-gate ok (exit 0)"

# ---- 4. unirun: normalized cross-platform JSON result -------------------
json="$("$BIN/unirun" run 'cargo test --quiet' --json)" || {
    echo "[demo] unirun failed" >&2; exit 1; }
printf '%s' "$json" | grep -q '"exit_code":0' || {
    echo "[demo] unirun result was not exit_code 0: $json" >&2; exit 1; }
echo "[demo] unirun ok (exit_code=0)"

echo "[demo] all four tools passed end to end"
