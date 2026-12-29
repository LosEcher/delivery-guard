# How the four tools fit together

`delivery-guard` answers four separate questions. Each answer is an exit code
from a small CLI, so an agent (or CI) can act on it without parsing prose.

| Question | Tool | Command |
|---|---|---|
| *Where* should verification run? | `sandbox-run` | `sandbox-run --scope-from-git -- cargo test` |
| *What* may the formatter change? | `fmtguard` | `fmtguard --scope-from-git --apply` |
| *What counts as done?* | `verify-gate` | `verify-gate verify.toml` |
| *What happened* on this OS/shell? | `unirun` | `unirun run '<cmd>' --json` |

## Delivery loop

```text
1. Agent edits files
2. fmtguard     → format only changed hunks; gates: scope containment, line
                  budget, diff ratio, whitespace, formatter idempotency
3. sandbox-run  → replay the verification command inside a fresh worktree or
                  jj workspace that mirrors the working state (main tree is
                  never modified; a pass proves a clean tree passes)
4. verify-gate  → run the repository's verify.toml (file/cmd/http/git/json
                  assertions) and emit the ledger entry
5. unirun       → when a check must run across macOS/Linux/Windows or SSH,
                  run it through unirun to get one normalized JSON result
6. Ship only when every gate exited 0; exit 1 = failed check; exit 2 = could
   not judge (environment/usage) and must be fixed before claiming success
```

## Why the exit code contract matters

All four tools use `0 pass / 1 fail / 2 could not judge`. The distinction
between `1` and `2` is the main defence against *false green*:

- a missing binary (`exit 127` on the command) is `2`, not `1`;
- an inconclusive child (`exceeded` / `inconclusive` verdict) is `2`;
- a stale formatter install (`fmtguard --require-version`) is `2`.

## Minimal working repository

See [`examples/demo`](../examples/demo) and [`scripts/demo.sh`](../scripts/demo.sh)
for a runnable end-to-end example that creates a throwaway git repository and
asserts all four verdicts.

## Suggested CI sequence

```sh
cargo build --release -p sandbox-run-cli -p fmtguard -p verify-gate -p unirun
./target/release/fmtguard --scope-from-git --base origin/main --verify-fmt-check --emit json
./target/release/sandbox-run --scope-from-git --base origin/main -- cargo test --workspace
./target/release/verify-gate verify.toml
```
