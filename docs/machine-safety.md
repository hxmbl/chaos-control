# Machine safety

Standards for what the Chaos Control product may change on a user's machine.
This is about product behavior at runtime, not our development workflow
(agents may create branches and open PRs for assigned work; a human reviews
and merges).

## Rule

**Leave the user's Git setup alone.**

- Chaos Control may **read** Git state (for example `git check-ignore`,
  repository/worktree discovery, branch/status inspection) when a feature
  needs to understand the repo.
- Chaos Control must **not** automatically edit or migrate ignore rules, change
  Git config, or decide what gets staged, tracked, or shared.
- If a feature needs a Git change, explain why, show the exact change, and let
  the user make it.
- Chaos Control may check what Git ignores, but it must not change ignore rules.
  If a rule is missing, show the exact rule/snippet to add and let the user
  apply it. No auto-written `.gitignore` (nested or otherwise), no
  `.git/info/exclude` edits.
- If the feature cannot verify what's safe to share, **don't share it**. Fail
  closed: leave shared/repo-visible output untouched and report the problem.

The same boundary applies beyond Git: product code should not silently mutate a
user's environment, repo policy, or shared project state as a side effect. The
product never selects what to publish — it only withholds output it cannot
prove safe. When in doubt, prefer read-only observation and explicit user
action.

## Ownership

| Area | Product owns (automatic) | User owns (explicit) |
| --- | --- | --- |
| Git ignore rules (`.gitignore`, `.git/info/exclude`) | Read/inspect only. | Deciding and applying any ignore rule change. |
| Git config / hooks / attributes | Read/inspect only. | Any config, hook, or attributes change. |
| Staging / tracking / sharing | Read status only; never stage, unstage, track, or choose what becomes shared. | `git add`/commit/push and deciding what is shareable. |
| Repo-visible generated files (e.g. shared indexes) | Generate/update only when the share-safety check proves the result is safe to publish. | Accepting the risk/policy for publishing shared artifacts. |
| Chaos Control local state (`.chaos/` runtime DB, caches, worktrees it created) | Creating/managing its own local state inside `.chaos/` as documented; detect missing ignore coverage read-only and report the exact rule to add. | The repo, its Git policy, and any committed/shared files (including applying ignore rules). |

## When a check fails

When a safety/shareability check fails, is unavailable, or returns an ambiguous
result:

1. **Do not guess.** Treat "cannot verify" as unsafe.
2. **Do not write/migrate/fix Git setup automatically.** No silent exclude edits,
   no config changes, no fallback that makes data shareable.
3. **Leave shared output untouched.** Keep the previous safe state: do not
   overwrite a shared/generated file with potentially unsafe content, and do not
   create a new shared file on failure.
4. **Report the exact blocker.** Say what check failed, what was not changed,
   and what the user can do next.
5. **Offer the user-owned change.** If a Git change would help, show the exact
   proposed rule/command and why; the user applies it.

## Review checklist

Use this on any change that reads repo state, writes project files, or affects
what may be committed/shared.

- [ ] Does the product only **read** Git state, with no automatic edits to
      `.gitignore`, `.git/info/exclude`, Git config, hooks, or attributes?
- [ ] Does the change avoid deciding what gets staged/tracked/shared? (No
      `git add`, no automatic publish/share side effects; the product never
      selects what to publish, only withholds output it can't prove safe.)
- [ ] If it generates a repo-visible/shared file, does it write only after a
      successful safety check? On check failure/error/ambiguity, does it leave
      the previous shared output untouched and not create a new shared file?
- [ ] Is "cannot verify" treated as unsafe (fail closed), with no "include
      everything" / best-effort sharing fallback?
- [ ] Are any needed Git changes explained with the exact diff/command for the
      user to apply manually?
- [ ] Are local `.chaos/` runtime files kept local by documented user-owned
      policy? If a rule is missing, does the product show the exact rule/snippet
      for the user to apply (no auto-written `.gitignore`, nested or otherwise)?
- [ ] Do docs/tests describe the user-owned/manual flow, not an automatic one?

## PR #171 (STRM-674, project knowledge) — required changes

Applied against the rule above (review only; no fixes in this pass).

- **Auto-edits/migrates Git exclude rules (must remove).**
  `crates/app/src/project.rs` (`exclude_from_git` / `exclude_from_git_inner`,
  plus its `scheme_upgrade` / `atomic_rewrite` / legacy-block migration and
  staging-rule upgrade helpers) creates/rewrites `.git/info/exclude`
  automatically on project open; `crates/app/src/agents.rs` invokes it
  (`project::exclude_from_git`, around line 1111). The product must not edit or
  migrate ignore rules. Replace this with read-only detection plus a
  user-facing message that shows the exact recommended rules and tells the user
  to apply them.
- **Shares when safety cannot be verified (must fail closed).**
  `crates/core/src/knowledge.rs` (`git_ignored_file_names` /
  `shareable_metas`) treats git unavailable/error as "include everything" and
  regenerates `INDEX.md` from that result. If the ignore check fails, the
  shared `INDEX.md` must be left untouched (no overwrite, no new shared file),
  and the result/report must say the index was not updated because shareability
  could not be verified.
- **Shared `INDEX.md` is regenerated on writes/deletes.** Regeneration is only
  acceptable once shareability is verified safe; otherwise keep the prior index.
  The "best-effort, fail-open" index behavior needs to become "safe-or-skip".
- **Docs encode the automatic behavior.** `ARCHITECTURE.md`, `docs/agents.md`,
  and the PR's `.gitignore` comment describe/install the auto-exclude scheme.
  Reword to document the recommended user-owned rules and the fail-closed
  behavior (product reads Git state; user owns Git changes).
- **Tests lock in the old behavior.** `crates/app/src/project.rs` exclude tests
  (e.g. `exclude_is_appended_once_and_gitignore_is_untouched`,
  `exclude_creates_info_and_respects_an_existing_entry`) and knowledge tests
  that expect ignore-check failure to include/share notes must be updated to the
  manual/fail-closed contract.
- **What is fine to keep (read-only / local).** Reading Git state via
  `git check-ignore` to *decide not to share* is allowed. Topic files in
  `.chaos/knowledge/` are meant to be shared through the repository; they may
  stay local only when shareability cannot be verified, and in that case the
  shared `INDEX.md` must remain unchanged. Other `.chaos/` runtime state
  (DB, caches, worktrees) stays local. Refusing to follow symlinks / confining
  paths is consistent with the rule. The problem is the automatic Git mutation
  and the fail-open sharing.
