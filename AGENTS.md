# ptpsim Agent Guidelines

Project-specific override layer for all CLI agents. Read environment-level
instructions too; this file takes precedence on ptpsim-specific policy. If
`.local/AGENTS.md` exists and is readable, read it after this file.

@.local/AGENTS.md

## What ptpsim is

A scriptable, open-source PTP/IP camera-protocol simulator (MIT OR Apache-2.0).
One generic engine handles all vendors; cameras live as manifest data in
`packages/camera-config-data/` authored via the in-repo generator intake.
Key docs: [`DESIGN.md`](DESIGN.md) (architecture),
[`docs/INTEGRATION.md`](docs/INTEGRATION.md) (FFI and verb grammar),
[`docs/MANIFEST_SCHEMA.md`](docs/MANIFEST_SCHEMA.md) (schema tiebreaker), and
[`CONTRIBUTING.md`](CONTRIBUTING.md) (contribution and evidence-gate rules).

## Working conventions

### Open-source hygiene

Tracked files and public issues must stand alone on an outside contributor's
laptop. Exclude private hostnames, IPs, internal endpoints, user-specific
paths, consumer internals, and load-bearing private issue links (one neutral
supporting link is allowed in a public issue only when the issue stands on its
own). Check with `scripts/lint-public.sh`.

### Prose register

Write short declarative sentences and factual titles for new or edited docs, PR
bodies, issues, and code comments. Skip copywriting tics (epigram headlines,
rhetorical antithesis frames, tricolons, mirror-clause endings) and em dashes
(use commas, colons, parentheses, or two sentences; `scripts/lint-docs.sh`
rejects em dashes in tracked Markdown).

### Work tracking

Track multi-session work, follow-ups, and deferred PR threads in GitHub issues
(`gh issue list`); in-process task lists hold current-turn memory only and do
not survive session or model switches.

Labels: `priority:P1` (critical path), `priority:P2` (near-term consumer
impact), `ready` (implementable now), `needs:protocol-evidence` (blocked on
protocol evidence), unlabeled (backlog). Keep `ready` and
`needs:protocol-evidence` mutually exclusive by splitting nonblocking unknowns
into separate evidence issues.

### SDLC

- **Worktree:** Use one dedicated linked worktree per session on a branch off
  `main` before editing (via your environment's worktree helper if provided);
  remove it when done.
- **Hooks:** Run `git config core.hooksPath scripts/git-hooks` once per clone
  (`pre-commit` blocks `main`/primary commits; `commit-msg` checks messages).
- **Issues and PRs:** Precede non-trivial PRs with an issue (`Closes #N`). Open
  a draft PR from the first commit. Explain what changed and why in concise
  human prose.
- **Delegation:** Follow your environment's subagent policy and any local
  override in `.local/AGENTS.md`.
- **Commits:** Single-line imperative (`Add logging for X`), 72 chars max, no
  body, no `and`, no auto-close keywords, no AI trailers; put rationale in the
  PR description or durable `docs/*.md`.
- **Docs, review, and merge:** Update docs before code. Run *Build + test* and
  complete [`docs/CODE_REVIEW_WORKFLOW.md`](docs/CODE_REVIEW_WORKFLOW.md) before
  marking ready. Auto-merge is disabled; the owning agent merges once gates and
  checks pass. Preserve published history and fix failing hooks (avoid
  force-push, hard-resetting shared refs, amending pushed commits, `--no-verify`).

### Private evidence and operator tooling

Search this repo and public issues before requesting external evidence. Follow
any private operator system externally and bring back only the scoped
conclusion and public-safe reduced evidence needed for review (omit provider
hostnames, paths, commands, role names, raw captures, fact IDs, and internal
narrative). When evidence is missing, file an evidence-gated issue per
[`CONTRIBUTING.md`](CONTRIBUTING.md) and
[`docs/consults/README.md`](docs/consults/README.md) rather than guessing;
GitHub issues are the evidence queue, and `docs/consults/` is the public
consumer-contract trail.

### Schema and manifest changes

ptpsim is pre-production: prefer clean schema fixes over workarounds that leave
semantic debt in manifests (for example, splitting `bleNotify` into
`bleSubscribe` and `bleNotify`).

### Where things live

- **Manifest data (`packages/camera-config-data/`):** Bulk changes go through
  `camera-config-generate` ([`CONTRIBUTING.md`](CONTRIBUTING.md)); small
  curated edits are fine directly. Regenerate
  `packages/camera-config-data/fuji/gfx100ii/gfx100ii.consolidated.yaml` only
  via `scripts/regenerate-gfx100ii-consolidated.sh` (`--check` catches drift).
- **Private analyses and raw captures:** Stay in their owning systems; commit
  only public-safe reduced evidence, fixtures, or scoped conclusions.
- **FFI surface (`crates/camera-protocol-ffi/src/mfg_index.rs`):** Hand-written;
  pair every `camera-config` schema add with FFI variants, `From` impls, and a
  seam test.
- **Engine (`crates/camera-sim`, `crates/protocol-primitives`):** Keep one
  generic engine and shared primitives; vendor specifics live in manifest data
  rather than per-brand crates.

### Information precedence

1. **Live wire captures win:** `camera-initiator` observations and btsnoop logs
   are ground truth.
2. **Reference-app labels outrank firmware strings:** Human-written client
   symbols (Java names, Apple `NSString` constants) beat firmware RAM dumps.
3. **Verify the enforcing layer:** Trace which layer enforces protocol gating
   instead of inferring it from a constant name.

## Clean-start bootstrap

1. Start in a dedicated linked worktree on a branch off `main` (see *SDLC*).
2. Detect host OS, paths, and tools from the environment rather than docs.
3. Read environment-provided memory if present; keep durable rules in this repo.
4. Check `gh issue list`, skim `git log --oneline -n 10`, and verify any resume
   file against current repo state before relying on it.

## Scope boundaries

- **Client UI and app lifecycle:** Owned by the consumer; ptpsim ends at FFI.
- **Private protocol investigation and capture tooling:** Stays in its owning
  system; surfaces here only as public-safe manifests, reduced evidence, and
  cited public docs.
- **Orchestration and lifecycle policy:** ptpsim exposes health, shutdown, and
  control endpoints and honors `SIGTERM`; leasing and pooling live in the
  consumer.

## Build + test

Run workspace checks in CI order (`.cargo/config.toml` denies warnings):

```sh
scripts/test-rustc-wrapper.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace
```

For doc or public-content edits, run `scripts/lint-docs.sh` and
`scripts/lint-public.sh`. See [`docs/CI.md`](docs/CI.md) for Actions, `[ALL]`,
`actionlint`, `.github/workflows/oci-image.yml`, failure diagnosis, and wait
helpers.
