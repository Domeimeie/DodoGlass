# DodoGlass

## Agent skills

### Issue tracker

Issues live in GitHub Issues on Domeimeie/DodoGlass, used through the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

The five default labels: needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.

## Documentation

- Every change updates the docs it affects (`docs/architecture/`, READMEs, `GLOSSARY.md`, ADRs) in the same piece of work.
- When an agent reports back, bring the docs up to date before anything else: check that its change is fully described (and nothing described that changed), and give a new component its own page.
- Keep docs concise: state what is true now and why, once. No history of how it got there (that is git's and the ADRs' job), no restating what another page already says (link it), no padding. Prefer a short table or list over paragraphs.
- Diagrams: small and narrow (the docs page is narrow); one question per diagram.

## Git

- Work lands on `main` directly (no PRs unless asked). Agent branches are fast-forwarded into `main`.
- In an agent worktree, **rebase onto the current `main` before every commit** (`git rebase --autostash main`) and once more before reporting; never merge `main` into the branch. The branch stays a linear series on top of `main`.
