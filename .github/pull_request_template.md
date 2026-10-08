## What & why

<!-- One or two sentences. Link issues: Fixes #123 -->

## Breaking changes & migration

<!-- If none, write "None". Otherwise:
- Mark the PR title with ! before the colon: feat(core)!: change retry configuration.
  Keep this title as the final squash commit title.
- Describe the affected API/behavior, old and new usage, and what users must change.
  State explicitly if there is no direct replacement.
Migration notes must carry into the release changelog. Release PRs require explicit
maintainer acknowledgment of listed breaks, never a silent compatibility bypass.
See CONTRIBUTING.md#releases and its repository setup requirements.
-->

## Checklist

- [ ] Tests added/updated; `cargo test --workspace` passes
- [ ] `cargo fmt` + `cargo clippy -- -D warnings` clean
- [ ] Public API is Rusty and documented (`lat.md/api-design.md`)
- [ ] `lat.md/` updated if behaviour/design changed; `lat check` passes
- [ ] Breaking change? PR title and final squash title contain `!`; migration note above describes affected users and required changes (or no breaking changes)

<!-- For release PRs with breaking changes only: the bot leaves this unchecked;
a maintainer must check it after review. Stable breaks still require the correct
incompatible version bump; this does not waive failing checks. -->
- [ ] Release PR with breaking changes only: maintainer reviewed and explicitly acknowledges the listed breaks and migration notes
