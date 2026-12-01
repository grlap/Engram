---
name: engram-workspace
description: Handle Engram workspace boundaries, retained artifacts, non-interactive shell commands, exact-path cleanup on Windows and POSIX, and cross-project feedback.
---

# Engram workspace safety and cleanup

Keep every file creation, edit, move, and delete inside this repository and its worktrees. Use Git-ignored `target/` for scratch, `.logs/` for logs, and `.evidence/` at the main checkout root for raw evidence that must outlive a worktree. Reading outside the repository is allowed; outside writes belong only to tools (Engram store home, TermAl host state, Cargo caches) or an authorized binary install under [landing authority](../engram-integration/references/landing-authority.md).

Read [workspace safety and cleanup](references/cleanup.md) before removing any worktree, directory, or retained artifact, or when reporting cross-project issues between Engram and TermAl. Codex executes directory and worktree removal for the accountable owner. Use [engram repo](../engram-repo/SKILL.md) for `.evidence/` archival rules before worktree removal.
