# Changelog

The history of the engine is in [docs/HCOM-CHANGELOG.md](docs/HCOM-CHANGELOG.md).

## 0.1.0 — Unreleased

First version, on top of hcom 0.7.32.

- `claude-duo login a|b`: two Claude Code accounts signed in at once, each in its own `CLAUDE_CONFIG_DIR`.
- `claude-duo start "objective"`: independent analysis, bounded debate, joint plan, dynamic task split, cross review and two-party sign-off, without further instructions.
- Persistent task board, notes and log per repository.
- One git worktree per agent, file reservations, and an integration branch that only takes reviewed work whose checks pass.
- Supervisor that revives dead sessions, reminds idle ones, frees abandoned tasks and stops at the limits.
- `pause`, `resume`, `tell`, `status --json`, `report`, `merge` and `clean`.
