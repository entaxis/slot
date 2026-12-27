# slot

Read `../org/docs/rules/agent-rules.md` before you work: org's rules book (`org/.model/rules.spec`)
binds every session and sub-agent (`adr-0206`). This file is an orientation map only.

One shared pool of build slots for every build on a machine: jobserver daemon, queue, live web view
and remote build nodes (`entaxis/slot`, public, `adr-0004`).

## Layout

| Path | What |
|---|---|
| `crates/` | `slot` library, `slot` CLI/daemon binary and docs generators |
| `spec/` | ESS specification of the compute cluster |
| `ui/`, `website/` | Live web view and documentation site |
| `plugin/` | Claude Code and Codex plugin |
| `docs/` | Design, operation, upgrade and `docs/agent-reference.md` |

## Docs

- `docs/agent-reference.md` — full boundary, ESS, UX gate rounds, daemon upgrade, delivery, release and open work reference.

## Commands

Run compilation and tests through `slot` (never `slot --local`):

- `slot task check` — repository gate.
