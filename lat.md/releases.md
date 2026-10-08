# Releases

Releases use reviewed release PRs to keep shipping lightweight while preserving explicit approval of breaking changes and stable promotion.

## Status And Scope

Release preparation, policy checks and resumable publishing are implemented, but production automation is opt-in and requires repository credentials and available crate names.

Existing CI runs the checks in [[build-speed#CI And Release]], including Conventional Commit PR-title validation and cargo-semver-checks 0.51.0. Contributor-facing instructions live in `CONTRIBUTING.md` and the PR template.

An explicit Python controller replaces the initially proposed release-plz integration: cancellation, dismissal, PR-scoped promotion and reviewed partial-publication recovery require state transitions we control and test. No third-party Python packages are needed; Python 3.11+ and the pinned Rust toolchain are used in CI. See [[release-tests]].

Initially publish only [[architecture#Crates#vercel-core]] and [[architecture#Crates#vercel-blob]], using the shared workspace version; the facade has `publish = false`. Alpha is a SemVer prerelease suffix, not a crates.io dist-tag.

## Repository Setup

Automation is disabled unless `RELEASE_ENABLED=true`; credentials, merge policy and registry ownership must be configured before turning it on.

- Configure `RELEASE_BOT_TOKEN` as a dedicated bot/App installation token or fine-grained PAT with contents, pull requests and issues write plus actions read. Bot-created PRs need to trigger CI, so the controller does not fall back to GITHUB_TOKEN. The built-in workflow token stays read-only.
- Add `CARGO_REGISTRY_TOKEN` in the `crates-io` environment with publish rights for both names. Release PR review supplies the normal approval gate; environment reviewers are optional defense in depth, not necessary for everyday preparation.
- Protect main with the CI jobs named by the controller, disallow stale approvals and require squash merges for code PRs. The publisher independently requires all named jobs from CI on the exact merged release commit and a maintainer review of the recorded candidate head.
- The controller checks out trusted main for metadata-only pull_request_target events and successful main CI workflow_run events. It never checks out PR code or reads workflow artifacts in this privileged path; the dangerous-trigger audit suppression is scoped to these documented trust boundaries.
- Registry preflight found `vercel_blob` 0.1.0 from `https://github.com/lancedb/lance`; crates.io treats it as colliding with `vercel-blob`. Resolve ownership/naming before enabling preparation. That foreign package is never a semver baseline. A transfer also needs a valid next alpha base newer than any consumed stable version, such as 0.2.0, and confirmed publishing rights.
- Run `python3 -m unittest discover -s scripts/tests -v` locally with Python 3.11+; checks and state-machine cases are documented in [[release-tests]]. No live upload is required to validate the controller.

## Developer Flow

Developers merge ordinary PRs; automation prepares versions and changelogs, and a maintainer merges one release PR when ready to ship.

[[scripts/release.py#reconcile]] prepares and reconciles candidates; [[scripts/release.py#publish]] resumes approved publication. [[scripts/release_policy.py#choose_version]] and [[scripts/release_policy.py#closure_action]] define the pure version and cancellation rules.

- Use Conventional Commit PR titles and squash merges; individual working commits need not follow that format. See [[standards#Commits And Branches]].
- Eligible changes on main create or update one accumulating release PR. Docs, test and CI-only changes do not request a release unless they change the shipped package.
- Automation updates the workspace version, internal dependency requirements, lockfile and per-crate changelogs together. Developers do not run cargo publish or create release tags manually.
- During the initial alpha cycle, increment `0.1.0-alpha.N` numerically. Keep both published crates in lockstep and use exact internal prerelease requirements so blob uses the tested core release.
- Publish only after the approved release commit passes required checks: core first, wait for registry resolution, then verify and publish blob. Create the matching Git tag and GitHub release after both succeed; alpha releases are GitHub prereleases.
- Publication is serialized and resumable: if core succeeds and blob fails, a retry verifies the existing release and resumes the incomplete step. Registry publication is not atomic across crates.

## Breaking Changes

Breaking changes require a visible PR-title marker, migration instructions and maintainer acknowledgment; compatibility checks are evidence, not a substitute for review.

- Use `!` immediately before the colon, for example `feat(core)!: change retry configuration`, in the PR title and final squash commit.
- Add a migration note in the PR body: affected API or behavior, the old and new usage, and what users must change. State explicitly if there is no direct replacement.
- CI compares APIs against an explicit previous published baseline with a checksum matching our durable publication records, and checks that detected breaks are marked. Transferred foreign versions consume numbers but are never SDK API baselines. The first publication has no prior SDK baseline; behavioral changes still require human review.
- Carry migration notes into the release PR and published changelog. The release PR must include a maintainer acknowledgment of the listed breaking changes before merge; the bot must not pre-acknowledge them. A maintainer must also approve the current candidate head, checked through GitHub reviews rather than trusting a checkbox alone.
- Alpha releases may intentionally break APIs, with acknowledgment. Stable releases must use a compatible version bump for breaks; acknowledgment never bypasses that version requirement or unrelated failing checks.

## Stable Promotion

Stable promotion is an explicit maintainer request that prepares a reviewed release PR; removing the prerelease suffix never happens automatically.

The GitHub Actions entry point is `Prepare release`: run it on main with `operation=prepare`, `channel=stable` and an explicit `target_version`, initially `0.1.0`. Preparation never publishes directly.

- Validate that the requested version is valid SemVer without a prerelease or build suffix, is newer than published versions, is unpublished for both crates, and satisfies compatibility policy. Promotion from `0.1.0-alpha.N` targets `0.1.0`; this is not a request for `1.0.0`.
- Create or update the single release PR instead of competing with an open alpha release PR. Record the stable target in durable release configuration on the PR branch so later bot updates cannot revert it to alpha. Preparation never changes main's default channel; merging promotion changes that default to stable.
- Update shared versions, internal dependency requirements, lockfile and changelogs. Exact internal prerelease pins are replaced with stable Cargo-compatible requirements at promotion.
- Require green CI, a compatibility report, resolved release blockers, reviewed API/docs and migration notes, and maintainer approval of the stable target. Stable promotion is an SDK readiness decision, not evidence that tools can prove all behavior compatible.
- Merging that PR authorizes the ordinary dependency-ordered publisher. On success, create `v0.1.0` and a GitHub release not marked prerelease. Closing without merging cancels the PR-scoped promotion override, restores an alpha candidate for remaining eligible changes while main is in alpha mode, and never publishes. See [[releases#Cancellation And Recovery]].
- Subsequent stable releases follow Cargo compatibility: before 1.0, compatible changes bump patch and breaking changes bump minor; after 1.0, fixes bump patch, compatible features bump minor and breaking changes bump major. Check against the prior stable release where available, not just the latest alpha.

## Release State

A durable default channel, a temporary PR-scoped target and an approved publication record keep cancellation separate from shipping and make reconciliation repeatable.

- `.github/release.json` on main records the default channel, initially alpha. A stable preparation request is only an override on the open candidate PR. Once promotion merges, main defaults to stable; closing later stable PRs does not return to alpha.
- At most one candidate PR is active. The `automation/release-state` branch holds `.github/release-state.json`, and candidate metadata is generated in `.github/release-candidate.json`. A merged candidate creates a durable publication record with exact commit, version, expected package identities and per-crate completion. A publisher never substitutes current main for that approved commit.
- Preparation, close events and main updates run the same serialized reconciliation. Duplicate events and repeated requests update existing state rather than creating competing candidates. Scheduled reconciliation and a manual `Prepare release` run recover missed events; event wiring must account for GitHub's restrictions on bot-token-triggered workflows.
- An incomplete approved publication takes priority over selecting another version. Ordinary code PRs can still merge; their changes remain queued. Automation never cancels an in-progress publisher because a newer commit or preparation request arrives.
- Alpha numbering uses the highest consumed suffix for that base across both registries and approved publication records, including partial publications. An unmerged draft does not consume a version. Stable targets already published are rejected for new preparation; retries of the matching approved publication are allowed.
- Target overrides are consumed or canceled with their candidate; they cannot force future releases to reuse a target. Cancellation records are keyed to the candidate and represented changes, so periodic reconciliation cannot resurrect an intentionally dismissed candidate forever.

## Cancellation And Recovery

Closing an unmerged promotion restores the ordinary release path; a merged or partially published release instead requires explicit recovery, never an automatic channel downgrade.

| Situation | Required behavior |
|---|---|
| Close initial stable promotion without merging | Cancel its override. If main still defaults to alpha and eligible changes remain, create one replacement alpha PR immediately; link it from the closed PR. No publication occurs. |
| Close promotion with no eligible changes remaining | Cancel the override and leave no candidate; do not create an empty alpha release. A later eligible merge or explicit request can prepare the next release. |
| Close that replacement alpha PR, or any ordinary candidate | Treat closure as dismissal for the current represented changes. Do not reopen it on every scheduled run. A new eligible merge or explicit preparation request resumes generation. |
| Request stable again after canceling | Prepare a new stable candidate or convert the current alpha candidate. Ignore canceled overrides and revalidate the requested target. |
| Run preparation twice or request a different target | Update the one candidate under the same lock. A validated new target replaces the old override; invalid input leaves the existing candidate intact with an actionable error. |
| Reopen an old canceled or superseded PR | Do not restore its override or permit release through it. Mark it superseded, close it and link the current candidate or preparation entry point. Promotion must be requested again. |
| More changes merge while promotion is open | Refresh the same stable PR, preserving its target. Rerun checks and invalidate breaking-change acknowledgment and approvals when release contents change. |
| Candidate has failed checks or the version bump is too small | Keep it editable and report the exact cause. Fix on main, request a valid target, or cancel promotion to restore alpha while in alpha mode. Cancellation never waives checks. |
| Promotion merges and publishing is interrupted before any upload | Retry the exact approved commit. If maintainers decide not to ship it, explicitly supersede its publication record through reviewed recovery; closing a PR already merged cannot cancel it. |
| Core publishes but blob fails | Retry blob after verifying core's registry package matches the approved release. Never reuse that version for changed core contents. If a code fix is required, prepare a reviewed successor version and explicitly supersede the failed record; do not leave an unrecoverable record blocking forever. |
| Prepare then close a recovery PR | Preparation pauses the original publisher; closing recovery does not unexpectedly resume an upload. Explicitly run operation=publish to resume the old approved commit, or prepare recovery again. Merging recovery supersedes the old record. |
| Both crates publish but tag or GitHub release creation fails | Retry metadata finalization only. Check existing tag targets and release identities; never overwrite a conflicting tag or upload again. |
| Close an ordinary stable release PR after promotion | Dismiss that candidate; retain stable mode. The next eligible merge or explicit request prepares a semver-appropriate stable release, not an alpha. |
| Registry outage, credentials failure or missing event | Use bounded retries and surface an actionable workflow summary; rerun publication for shipping failures or preparation for candidate failures. Scheduled reconciliation repairs missed preparation/close events. |

Recovery uses `Prepare release` with `operation=prepare` and `supersedes=<pending version>`. The old record remains pending but its publisher is paused until the approved recovery PR merges, then becomes superseded. Closing recovery requires an explicit manual publication request to resume the original approved release. To resume an unchanged approved release, run with `operation=publish`. Candidate generation checks ownership metadata before touching release branches.

Published versions are immutable and yanking does not free their numbers. If a matching version has unexpected contents, stop with a conflict rather than pretending success. Recovery must explicitly supersede the old publication record, retain the audit trail and choose a fresh compatible version. Already published stable artifacts are never silently treated as if promotion did not happen.
