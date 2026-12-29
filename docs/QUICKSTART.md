# Quick start

Requires either a prebuilt binary from
[Releases](https://github.com/LosEcher/delivery-guard/releases/latest) or a
Rust toolchain (1.88+, 1.97.0 pinned in the repo).

## 1. Install

```sh
# Option A — build all four binaries from source
git clone https://github.com/LosEcher/delivery-guard.git
cd delivery-guard
cargo build --release
export PATH="$PWD/target/release:$PATH"

# Option B — prebuilt binaries (Linux x86_64 shown; swap the asset name)
for tool in sandbox-run fmtguard verify-gate unirun; do
  curl -fL -o "$tool" \
    "https://github.com/LosEcher/delivery-guard/releases/latest/download/${tool}-linux-x86_64"
  chmod +x "$tool"
done
```

Verify the binaries:

```sh
sandbox-run --version
fmtguard --version
verify-gate --version
unirun --version
```

## 2. First run in your own repo

```sh
# Isolated verification: never runs cargo test in your dirty tree
sandbox-run --scope-from-git -- cargo test

# Format only your changed hunks (dry run first)
fmtguard --scope-from-git --emit patch

# Acceptance manifest
cat > verify.toml <<'TOML'
[meta]
name = "my delivery contract"

[[check]]
name = "tests pass"
type = "cmd"
cmd = "cargo test --quiet"
exit = 0
TOML
verify-gate verify.toml

# Normalized command result (JSON, same keys on every OS)
unirun run 'cargo test' --json
```

## 3. Run the bundled demo

```sh
cd delivery-guard
bash scripts/demo.sh
```

Expected last lines:

```
[demo] fmtguard  ok
[demo] sandbox-run ok
[demo] verify-gate ok (exit 0)
[demo] unirun ok (exit_code=0)
[demo] all four tools passed end to end
```

## Exit codes (all four tools)

| Code | Meaning | What an agent should do |
|---|---|---|
| `0` | Pass | Continue |
| `1` | The verified thing failed | Fix the code, not the gate |
| `2` | The tool could not judge | Fix the environment / invocation; do **not** report as a code failure |

If a tool exits `2`, treat the delivery as unverified and surface the error —
never rewrite `2` into `1` or `0`.
