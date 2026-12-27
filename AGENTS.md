## Agent skills

### Issue tracker

Issues and specs are tracked in GitHub Issues for `altqx/libbitsub` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Uses the five default triage labels (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.

## Code comments

Make code self-explanatory through clear names, types, and small helpers instead of prose. Omit inline narration, section banners, commented-out code, and comments explaining our own workarounds; reshape the code instead.

Only write or keep comments that fall into one of these categories:

- Public API doc comments defining a contract.
- Non-obvious behavior forced by an external dependency, platform quirk, or wire protocol we cannot change.
- Issue or RFC links for constraints code cannot express.
- License headers, `// prettier-ignore`, or style-only lint suppressions (fix the underlying code instead of suppressing type or correctness checks).
