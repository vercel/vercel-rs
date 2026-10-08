# Contributing

Thanks for helping build the Vercel Rust SDKs. Project knowledge (design, conventions, test specs) lives in the [`lat.md/`](lat.md/) knowledge graph; [`lat.md/dev-process.md`](lat.md/dev-process.md) covers the workflow, the checks to run and the coding conventions.

## Setup

- [rustup](https://rustup.rs). The pinned toolchain in `rust-toolchain.toml` installs itself.
- Docker, for the musl/static-binary gate.
- [lat](https://www.npmjs.com/package/lat.md): `npm i -g lat.md`.

No system libraries (OpenSSL etc.) are needed, and none may be added.

## Pull requests

1. Branch from `main` (`feature/…`, `fix/…`, `docs/…`, …).
2. Make focused changes with tests, update `lat.md/`, and run the checks in [`dev-process.md#Commands`](lat.md/dev-process.md#commands).
3. Use a [Conventional Commit](https://www.conventionalcommits.org) PR title (`feat(blob): …`, `fix(core): …`) and squash merge with that title. Individual working commits need not follow this format.
4. For breaking changes, put `!` before the colon in the PR title (for example `feat(core)!: change retry configuration`) and add a migration note: affected API/behavior, old and new usage, and what users must change. Say if there is no direct replacement.
5. Open a PR; CI must be green. Breaking changes require explicit maintainer acknowledgment in the release PR and migration notes in the published changelog.

## Releases

Release preparation and publishing are automated once maintainers enable the repository setup below. CI validates PR titles, migration notes and API compatibility. The policy is documented in [`lat.md/releases.md`](lat.md/releases.md).

Ordinary development needs no manual version edits, changelog generation, tagging or `cargo publish`:

1. Merge your code PR. The bot creates or updates one accumulating release PR for eligible changes on `main`.
2. When ready to ship, a maintainer reviews its generated notes, explicitly acknowledges listed breaking changes, and merges it after checks pass.
3. CI publishes `vercel-core`, waits for registry availability, then verifies and publishes `vercel-blob`. It creates the tag and GitHub release after both succeed. A failed publication can be rerun to resume incomplete steps.

Initially both crates share `0.1.0-alpha.N`; the bot chooses the next alpha number. The `vercel` facade is not published yet. Docs/test/CI-only changes do not request releases unless they change the shipped package.

API checks flag breaks against a previous published baseline (default features plus blob's blocking API); reviewers must also catch behavioral breaks. Alpha breaks need migration notes and acknowledgment. Stable breaks require the correct incompatible version bump; acknowledgment is not permission to bypass that requirement or other failing checks.

### Requesting stable promotion

The maintainer flow is **Actions → Prepare release → Run workflow**, on `main`, with `operation=prepare`, `channel=stable` and `target_version=0.1.0` for the first stable release (or the stable target corresponding to the configured alpha base).

- The action validates the target and opens or updates the release PR with stable versions, dependency requirements, lockfile and changelogs. It does **not** publish.
- The stable target stays attached to that PR so subsequent bot updates cannot turn it back into an alpha release. An existing alpha release PR is updated rather than creating competing release PRs.
- Review API readiness, documentation, migration notes and compatibility results; resolve release blockers and approve the stable target. Merge only with green required checks and explicit acknowledgment of listed breaks.
- Merging publishes both crates through the normal release pipeline, then creates `v0.1.0` and a GitHub release **not** marked prerelease. Future releases default to stable.
- Close the **unmerged** promotion PR to cancel it. While the project still defaults to alpha, the bot immediately prepares one replacement alpha PR for remaining eligible changes. If none remain, no release PR is needed. Nothing publishes on close.

`0.1.0-alpha.N → 0.1.0` promotes to stable; it does not mean jumping to `1.0.0`. Later stable releases use Cargo-compatible bumps: before 1.0, patch for compatible changes and minor for breaks; after 1.0, patch for fixes, minor for compatible features and major for breaks.

### Canceling and recovering releases

The automation keeps one candidate PR and separates it from any already-approved publication:

| What you do or encounter | What happens |
|---|---|
| Close unmerged initial stable promotion | Cancel promotion; receive an alpha PR if eligible changes remain. |
| Close an ordinary release PR, including the replacement alpha | Dismiss it for now; it does not immediately reopen. A new eligible merge or manual preparation request resumes releases. |
| Request stable again | Update the current candidate, or create one if absent. No manual cleanup of old branches or labels is needed. |
| Reopen an old canceled PR | It stays superseded; use the current candidate or request preparation again. |
| Merge more code while stable promotion is open | The same PR updates, keeping its stable target; checks and approvals must cover the refreshed contents. |
| Close a stable PR after the project has promoted | Remain in stable mode; subsequent candidates are stable, not alpha. |
| Publishing fails after merge | Rerun publication of the approved commit, even if main has advanced. Code development can continue. |
| Failure needs changed package contents | Use reviewed recovery to supersede the failed release and prepare a fresh version; published versions cannot be overwritten or reused. Preparation pauses the original publisher. |
| Close a recovery PR | Leave the original publication paused. Explicitly run `operation=publish` to resume it, or request another recovery. |
| Packages published but tag/release creation failed | Rerun finalization; do not republish the packages. |
| A bot event was missed | Scheduled reconciliation or a manual preparation run repairs candidate state. |

Closing an already merged PR is not cancellation. Incomplete publication is resumed or explicitly superseded, never silently converted to alpha. To retry, run **Prepare release** with `operation=publish`. For a code-changing recovery, run `operation=prepare` with `supersedes=<failed version>` (and a fresh stable target if needed); review and merge the successor PR. The failed record is only superseded when the recovery PR merges. While recovery is open, even a manual publication request cannot resume the original; close recovery first if you want to retry the original commit.

Full invariants and recovery cases are in [`lat.md/releases.md`](lat.md/releases.md#cancellation-and-recovery).

### Repository setup

Production automation is **disabled by default**. Before setting the repository variable `RELEASE_ENABLED=true`:

1. Resolve crate-name ownership. Registry preflight found **`vercel_blob` already published by another project** (`https://github.com/lancedb/lance`). Hyphens and underscores collide on crates.io, so this occupies `vercel-blob` too. Transfer the name with publishing rights or rename the crate; do not enable releases hoping to overwrite it. If transferred, choose an alpha base newer than the consumed `0.1.0`, for example `0.2.0`, in `.github/release.json`.
2. Configure `RELEASE_BOT_TOKEN` as a dedicated bot/App installation token or fine-grained PAT with repository contents, pull requests and issues write, plus actions read. It must be able to create PRs that trigger CI; the workflow deliberately does not fall back to `GITHUB_TOKEN`. An App token must be supplied/refreshed by your organization's credential mechanism, not saved as a permanently valid token.
3. Create the `crates-io` environment and add its `CARGO_REGISTRY_TOKEN`, scoped to publishing both crate names. Environment reviewers are optional; approving the bot's release PR is the normal shipping gate.
4. Require the existing CI jobs plus **release policy** and **release controller tests** on `main`; enable stale-review dismissal and use squash merges for ordinary code PRs. Release PRs require a maintainer approval of the current head, even without breaking changes. Breaking release PRs additionally require the acknowledgment checkbox.
5. Enable `RELEASE_ENABLED`, then run **Prepare release** with `operation=prepare`, `channel=auto` on `main` to bootstrap the first candidate. Preparation does not publish.

Use Python 3.11+ to run the offline automation tests:

```bash
python3 -m unittest discover -s scripts/tests -v
```

The controller keeps its audit/retry state in the `automation/release-state` branch. Do not delete or edit that branch manually. A six-hour reconciliation schedule repairs missed events; closing promotion also triggers immediate reconciliation. The workflows become available on the default branch after this stacked PR and its parent merge.
