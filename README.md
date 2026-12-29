# delivery-guard

**A free, MIT-licensed guard suite for AI coding agents that must deliver
verifiable work.** Four small, independent Rust CLIs that turn "it should work"
into an isolated run, a scoped diff, a mechanical manifest and a normalized
result.

Free and open source — **no paid tier, no license keys, no telemetry**.

| Tool | One-line job | Package / binary |
|---|---|---|
| [`sandbox-run`](crates/sandbox-run) | Run verification in a clean worktree / jj workspace, never pollute the main tree | `sandbox-run-cli` → `sandbox-run` |
| [`fmtguard`](crates/fmtguard) | Format only the lines you touched, with hard scope/budget gates | `fmtguard` → `fmtguard` |
| [`verify-gate`](crates/verify-gate) | Execute a declarative TOML checklist of assertions, strict `0/1/2` exit | `verify-gate` → `verify-gate` |
| [`unirun`](crates/unirun) | Normalize command execution across macOS / Linux / Windows / SSH | `unirun` → `unirun` |

```
agent edits ─► fmtguard   (format only my hunks, gate scope + budget)
             ─► sandbox-run (verify in an isolated copy, gate pollution)
             ─► verify-gate (assert the delivery contract from a TOML manifest)
             ─► unirun      (run commands/scripts with one JSON result shape)
```

All four tools share the same exit-code contract:

- `0` — pass
- `1` — the thing you asked to verify failed (a real verdict)
- `2` — the tool could not judge (usage / setup / missing command / inconclusive)

Never treat `2` as `1`: "could not judge" is not "drift".

## Install

### Prebuilt binaries (GitHub Releases)

Every release attaches 28 assets — 4 tools × 7 platforms
(`<tool>-<os>-<arch>[-musl][.exe]`): Linux x86_64 and aarch64 (glibc and
static musl), macOS aarch64 and x86_64, and Windows x86_64. See the
[latest release](https://github.com/LosEcher/delivery-guard/releases/latest).

```sh
# pick the asset that matches your machine, e.g. Linux x86_64:
curl -fL -o sandbox-run \
  https://github.com/LosEcher/delivery-guard/releases/latest/download/sandbox-run-linux-x86_64
chmod +x sandbox-run
./sandbox-run --version
```

### Homebrew (macOS and Linux)

```sh
brew install LosEcher/tap/fmtguard
brew install LosEcher/tap/sandbox-run
brew install LosEcher/tap/verify-gate
brew install LosEcher/tap/unirun
```

On Homebrew 7+, third-party taps must be trusted once first:

```sh
brew trust losecher/tap
```

Or use the helper script (installs all four into `~/.local/bin` by default):

```sh
curl -fLsS https://raw.githubusercontent.com/LosEcher/delivery-guard/main/scripts/install.sh | sh
```

### From source (Rust 1.88+, pinned 1.97.0 in `rust-toolchain.toml`)

```sh
git clone https://github.com/LosEcher/delivery-guard.git
cd delivery-guard
cargo build --release
# binaries: target/release/{sandbox-run,fmtguard,verify-gate,unirun}

# or install one tool from the workspace
cargo install --path crates/sandbox-run
cargo install --path crates/fmtguard
cargo install --path crates/verify-gate
cargo install --path crates/unirun
```

### From crates.io

All four tools are published on crates.io (see [docs/CRATES_IO.md](docs/CRATES_IO.md)):

```sh
cargo install sandbox-run-cli   # binary: sandbox-run
cargo install fmtguard
cargo install verify-gate
cargo install unirun
```

## Quick start

```sh
# 1. Isolated verification — main tree stays clean
sandbox-run --scope-from-git -- cargo test

# 2. Scope-safe formatting — only your hunks, gated
fmtguard --scope-from-git --emit patch
fmtguard --scope-from-git --apply

# 3. Declarative acceptance gate — exit 0 only when every check really passes
verify-gate verify.toml

# 4. Cross-platform command result — one JSON shape everywhere
unirun run 'cargo test' --json
```

Run the complete end-to-end demo in a throwaway repo:

```sh
bash scripts/demo.sh
```

It creates a temporary git repository, makes an unformatted edit, then runs
`fmtguard` → `sandbox-run` → `verify-gate` → `unirun` and asserts each verdict.

## Agent integration

Drop [`docs/AGENTS.md.template`](docs/AGENTS.md.template) into your repository
(or merge it into an existing `AGENTS.md`). It gives agents the exact commands
and exit-code rules for each tool. See [`docs/WORKFLOW.md`](docs/WORKFLOW.md)
for the full delivery workflow.

## Documentation

- [`docs/QUICKSTART.md`](docs/QUICKSTART.md) — 5-minute install and first run
- [`docs/WORKFLOW.md`](docs/WORKFLOW.md) — how the four tools fit together
- [`docs/AGENTS.md.template`](docs/AGENTS.md.template) — drop-in agent instructions
- [`docs/MAINTAINING.md`](docs/MAINTAINING.md) — issue intake, periodic review checklist, release steps
- [`docs/CRATES_IO.md`](docs/CRATES_IO.md) — crates.io publishing status and script
- [`examples/demo`](examples/demo) — minimal project used by the demo
- Per-tool docs: [sandbox-run](crates/sandbox-run/README.md),
  [fmtguard](crates/fmtguard/README.md),
  [verify-gate](crates/verify-gate/README.md),
  [unirun](crates/unirun/README.md)

## Status

The four tools are extracted from active daily use in an agent-heavy workspace
and are still improving. Upcoming companion tools (`cargogc`, `rustopt`,
`routeguard`) are tracked separately and are **not** part of this suite yet.

## License

MIT — see [LICENSE](LICENSE). Each crate is also MIT licensed.
