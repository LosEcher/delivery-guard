# Maintaining delivery-guard

This suite is developed from real daily agent use. The goal of this document is
to keep that feedback loop explicit and cheap.

## 1. Collecting issues from real use

When a tool misbehaves or slows an agent down during normal work, capture four
things before it is forgotten:

1. **What ran** — the exact command line.
2. **What was expected** vs what happened, including the exit code.
3. **Environment** — OS, shell, tool version (`<tool> --version`), and whether
   it ran locally or over SSH.
4. **Evidence** — the relevant JSON report / ledger line (redact secrets and
   personal paths).

File it as a GitHub issue using the templates in
[`.github/ISSUE_TEMPLATE`](../.github/ISSUE_TEMPLATE) or add a row to the
weekly notes below. Do not include tokens, private hostnames or absolute home
paths — replace them with `<redacted>`.

Suggested triage labels: `bug`, `false-green` (a gate passed when it should
not have), `false-red` (a gate failed for an environment reason), `ergonomics`,
`docs`.

## 2. Periodic review checklist

Run this monthly (or before each release):

- [ ] **CI is green** on `main` for Linux, macOS and Windows.
- [ ] **Test suites and gate scripts pass locally**:
  - `cargo test --workspace --locked`
  - `cargo build --workspace --locked`
  - `bash scripts/demo.sh`
- [ ] **Review open issues**, grouping duplicates and moving accepted work into
  a milestone.
- [ ] **Scan recent usage friction** — commands that repeatedly needed extra
  flags, exits of `2` caused by environment rather than code, and false greens
  discovered after the fact.
- [ ] **Check exit-code contract** — any new check must return `2` for
  "could not judge", never fold it into `1`.
- [ ] **Check for sensitive content** before any public push:
  - no personal paths (`/Users/...`, `/home/<name>`), private hostnames/IPs,
    Forgejo URLs, tokens or credentials in docs, fixtures or tests;
  - no internal-only planning docs added to the snapshot.
- [ ] **Dependency and toolchain freshness** — review `Cargo.lock` changes and
  `rust-toolchain.toml`; bump the pinned toolchain together with CI.
- [ ] **Update `CHANGELOG.md`** with user-visible changes.
- [ ] **Decide whether the version bump is patch/minor/major** and whether a
  release tag is due.

## 3. Making a release

1. Ensure the tree is clean and on `main`, with CI green.
2. Update versions in the affected `crates/*/Cargo.toml` (use the same version
   across the suite when shipping together) and add a `CHANGELOG.md` entry.
3. Commit:

   ```sh
   git add crates/*/Cargo.toml CHANGELOG.md Cargo.lock
   git commit -m "release: v0.1.x"
   git push origin main
   ```

4. Tag and push the tag (the release workflow builds 12 assets and creates the
   GitHub Release):

   ```sh
   git tag -a v0.1.x -m "delivery-guard v0.1.x"
   git push origin v0.1.x
   ```

5. Watch `.github/workflows/release.yml`; confirm all 12 assets exist and the
   smoke checks passed.
6. Optionally publish crates (see [CRATES_IO.md](CRATES_IO.md)). Publishing needs
   a `CARGO_REGISTRY_TOKEN` held by a maintainer — never commit it.
7. Verify from a clean machine (anonymous, no private network):

   ```sh
   curl -fLsS https://raw.githubusercontent.com/LosEcher/delivery-guard/main/scripts/install.sh | DESTDIR=/tmp/dg sh
   /tmp/dg/verify-gate --version
   ```

8. Record the release URL and any unresolved items in the workspace launch log.

## 4. Issue / PR flow

- Issues: use the templates; a bug report should include the exact command and
  exit code.
- Pull requests: keep one concern per PR, run `cargo test --workspace --locked`
  and `bash scripts/demo.sh`, and keep docs aligned with behaviour.
- A PR that changes a public exit code or CLI flag must update the tool README
  and, if relevant, `docs/AGENTS.md.template`.
