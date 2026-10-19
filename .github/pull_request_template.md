## What & why

<!-- One or two sentences. Link issues: Fixes #123 -->

## Breaking changes & migration

<!-- If none, write "None". Otherwise:
- Mark the PR title with ! before the colon: feat(core)!: change retry configuration.
  Keep this title as the final squash commit title.
- Describe the affected API/behavior, old and new usage, and what users must change.
  State explicitly if there is no direct replacement.
Keep this migration note in a BREAKING CHANGE: footer of the squash commit body,
as one paragraph and the last footer, so it reaches the release changelog. Release-plz's own PR template supplies the
maintainer compatibility/migration acknowledgment; failing checks are not waived.
See CONTRIBUTING.md#releases and its repository setup requirements.
-->

## Checklist

- [ ] Tests added/updated; `cargo test --workspace` passes
- [ ] `cargo fmt` + `cargo clippy -- -D warnings` clean
- [ ] Public API is Rusty and documented (`lat.md/api-design.md`)
- [ ] `lat.md/` updated if behaviour/design changed; `lat check` passes
- [ ] Breaking change? PR title and final squash title contain `!`; migration note above describes affected users and required changes (or no breaking changes)
