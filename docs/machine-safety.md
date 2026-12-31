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

## Project knowledge (STRM-674) — safety contract

- **Read-only Git checks.** The product may read Git state (for example
  `git check-ignore`) to decide whether a knowledge note is safe to list in the
  shared `INDEX.md`. It must not edit `.gitignore`, `.git/info/exclude`, Git
  config, hooks, or attributes.
- **Fail closed.** If shareability cannot be verified (git unavailable, error,
  or ambiguous result), keep the existing shared `INDEX.md` untouched, do not
  create a new shared file, and report that the index was not updated because
  shareability could not be verified.
- **User-owned rules.** Topic files in `.chaos/knowledge/` are meant to be shared
  through the repository; local runtime state under `.chaos/` (DB, caches,
  worktrees, staging files) stays local via user-owned ignore rules. If a rule
  is missing, show the exact snippet for the user to apply.
