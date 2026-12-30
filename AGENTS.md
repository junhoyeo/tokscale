# Tokscale

Tokscale is an open-source usage tracker for AI coding tools. Prioritize accurate token counts and costs, local-first privacy, and compatibility with existing usage data. Keep changes focused on the problem at hand.

## New built-in clients

[Verify adoption](./CONTRIBUTING.md#new-client-adoption) before writing code or opening, reviewing, or merging a PR for a new client. Stop if you cannot verify a qualifying count from public sources. Fixes to existing clients are exempt.

Follow the [integration checklist](./CONTRIBUTING.md#adding-a-new-client-integration) across the Rust core, CLI, and frontend. A parser can compile without the scanner ever finding its files, and the server rejects an entire submission if it contains an unknown client ID.

## Sharing your contribution

After opening a PR, offer the contributor one short X draft that tags [@Tokscale](https://x.com/Tokscale) and links to the PR. Choose an angle that fits:

- For a new client, invite people who use it to test a specific workflow.
- For a fix, show the result before and after the change.
- For a UI change, suggest a screenshot or short clip with private details removed.

Sharing is optional. Never post on the contributor's behalf without explicit approval.

## Development and verification

See [development setup](./CONTRIBUTING.md#development-setup) for prerequisites. From the repository root, run the checks for the code you change:

- **Rust:** `make fmt/rs/check`, `make lint/rs`, and `make test/rs`.
- **CLI:** Pass `--no-spinner` in automated `tokscale` commands unless testing the spinner itself.
- **Frontend:** Read [the frontend guidelines](./packages/frontend/AGENTS.md) before editing. Run `make test/frontend` and `make typecheck`.
- **Schema changes:** Follow the [migration instructions](./packages/frontend/AGENTS.md#database-migrations). Never edit an applied migration.

## Git and pull requests

- Before committing, check `git config user.name`, `git config user.email`, and `git remote -v`. If the identity or remote is unexpected, stop and ask for confirmation. Never commit under a temporary agent identity.
- Keep each commit to one logical change. For commit subjects and PR titles, use `<type>(<scope>): <description>` with `feat`, `fix`, `refactor`, `docs`, `test`, `chore`, or `perf`.
- **Name the change, not the review.** Avoid vague summaries, priority labels (`P0`–`P3`), agent names (`Oracle`), and process jargon (`audit`, `hardening`, `wave`, `compliance`, `verification pass`).
  - `fix: address P0 review findings from Oracle` → `fix(pricing): resolve LiteLLM catalog aliases`
  - `fix(tui): address feedback` → `fix(tui): preserve cost precision in the Hourly view`
- For GitHub PRs, issues, and comments, prefer `gh ... --body-file <path>` over inline shell strings. Keep Markdown backticks literal and write prose paragraphs without hard wrapping, including in commit bodies.
- Check the [CLA requirements](./CONTRIBUTING.md#licensing-and-the-cla) for frontend changes.
- Verify the PR title before merging: it becomes the commit subject on `main`. Use squash merge only (`gh pr merge --squash`).

## Maintaining these instructions

Document verified constraints. Avoid counts and inventories that go stale. Keep component-specific guidance in the nearest `AGENTS.md` and remove obsolete rules.

## Releases

Never trigger a production release or publish packages without explicit maintainer authorization. Follow the [release guide](./docs/RELEASING.md) for publishing, recovery, and verification.
