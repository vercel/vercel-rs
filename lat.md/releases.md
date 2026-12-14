# Releases

Reviewed release PRs keep shipping lightweight; release-plz owns versioning, changelogs, dependency ordering, publishing and release metadata.

## Tooling And Scope

Release-plz replaces the custom controller so release policy does not require another version parser, state store or publishing implementation.

`.github/workflows/release.yml` pins release-plz 0.3.170 through its official action. `release-plz.toml` contains tool policy, while Cargo manifests are the only version/channel source of truth. No release JSON files, upload receipts or controller state branch are used.

Publishable packages are discovered from Cargo metadata: `publish = false` excludes the [[architecture#Crates#vercel facade]]. The shared workspace version starts at `0.1.0-alpha.1`, with exact internal dependency requirements that release-plz updates while preserving their style. Alpha numbers advance numerically, including for breaking changes.

## Repository Setup

Publishing remains opt-in until maintainers configure credentials, branch protection and crate ownership; the operational checklist lives in `CONTRIBUTING.md`.

The repository variable `RELEASE_ENABLED` controls automation. Publication uses crates.io trusted publishing from the `crates-io` environment; no crates.io token is stored.

### Workflow Token

Both release jobs use the workflow's own `GITHUB_TOKEN`, so the repository stores no GitHub credential to rotate or leak.

- The workflow default stays `contents: read`. Preparation gets `contents`/`pull-requests: write` for the release branch and PR. Publication gets `contents: write` for tags and releases, `pull-requests: read` for `release_always`, and `id-token: write` for trusted publishing.
- release-plz commits through GitHub's API, so release-branch commits are verified under the org's signed-commit rule.
- GitHub starts no workflows for events caused by this token, so opening or updating the release PR runs no CI. CI also listens for `edited`, and the required acknowledgment is an edit: ticking the [[pr-policy-tests#Release Acknowledgment]] box runs every check on the current head. After a tool update, re-tick (or close and reopen) for fresh checks.
- Tags and releases it creates trigger nothing either; no workflow depends on them.

### Crate Names

The Blob SDK publishes as `vercel-blob`, matching its directory and its `vercel_blob` import path; the core crate publishes as `vercel-core`.

`vercel_blob` used to be another project's crate (lancedb/lance), which briefly pushed us to an interim `vercel-blob-rs`. It was deleted from crates.io, so both names start without foreign history, and the first release is `0.1.0-alpha.1`. vercel-drives, vercel-sandbox, vercel-oidc and vercel-jwt publish under their directory names too. Names for planned crates are claimed early with `0.0.0` placeholders, since crates.io cannot create a crate through trusted publishing.

## Experimental Notice

Until stable promotion, every user-facing page states that the SDK is an experimental alpha, so users learn it before depending on it rather than from a breaking alpha update.

- Each README (the crates.io page) and crate-root doc (docs.rs, inside a rustdoc `warning` block) opens with the same notice: alpha prereleases only, breaking changes in any release, not yet for production, pin an exact `=0.1.0-alpha.N` version.
- Cargo `description`s start with "Experimental alpha" because crates.io search results show only the description and version.
- Install instructions name the channel (`cargo add vercel-blob@0.1.0-alpha`); the `-alpha.N` version suffix itself marks crates.io and GitHub releases as prereleases.

[[tests#Release notices#Prerelease docs carry the experimental notice]] fails while the notice and the workspace version disagree, so stable promotion cannot ship the notice and alpha releases cannot drop it.

## Developer Flow

Developers merge ordinary PRs; release-plz maintains a release candidate and a maintainer reviews its notes and merges it to authorize publication.

- Squash-merge every PR, including release PRs, using [[standards#Commits And Branches]]; org rules on main allow only squash merges and linear history.
- Each push to main runs publication first, then preparation. Publication waits for main CI to succeed on the pushed commit; it is not triggered by `workflow_run` because crates.io trusted publishing rejects that event. `release_always = false` prevents ordinary main commits from authorizing a release.
- The publisher selects the successful CI commit, verifies it is a main ancestor and never substitutes moving main for a retry. release-plz identifies a squash commit's release PR through GitHub's commit-to-PR association and releases that commit, so a code PR merged right after it is not published by its run.
- Release-plz updates the shared version, dependency requirements, lockfile and changelogs. Git tags and GitHub releases use its standard per-package names; `git_release_type = "auto"` derives prerelease designation from SemVer.
- A six-hour schedule and manual `Release` workflow (`operation=prepare`) recover missed preparation events. Publication runs are serialized and not canceled mid-upload.
- The `release-ready` label freezes automatic PR updates. This lets maintainers edit a target or migration notes without a custom promotion state machine; remove the label to resume tool-managed updates.

## Changelogs

Each crate's `CHANGELOG.md` (also its GitHub release text) lists only changes that matter to that crate's users; `release-plz.toml`'s `[changelog]` encodes the rules.

- A crate's first release (nothing on crates.io, or only the `0.0.0` name placeholder) says "Initial release." Its development history is not a change for users, including `!` commits from before anything shipped.
- Later releases keep a commit only if its scope names this crate (`blob` → `vercel-blob`, per [[standards#Commits And Branches]]) or it has no scope; release-plz alone would list every commit touching the crate's files. A crate left with nothing says it was released to keep the workspace version aligned.
- `ci`, `test`, `style`, `build` and `refactor` commits and release-plz's own `chore: release` commits are skipped, except breaking ones (`protect_breaking_commits`). The rest are grouped Added, Fixed, Performance, Documentation, Other.
- A breaking entry carries the first paragraph of its `BREAKING CHANGE:` footer as the migration note, which drops GitHub's squash commit list after it.
- Entries are dated and link the release tag. The release PR body lists versions and API-check outcomes (not "skipped"), then each crate's changelog.

Changelog templates use git-cliff's Tera 1 and the PR body uses Tera 2, and release-plz has no PR dry run, so check template edits with the pinned binary (`release-plz update --allow-dirty` in a scratch worktree) before merging; a template error fails release preparation.

## Breaking Changes

Breaking PRs disclose migration requirements, and release PRs require explicit human review rather than silently accepting an API report.

CI uses action-semantic-pull-request for Conventional Commit titles. The small inline body check requires migration notes for `!` titles and a checked item under `Maintainer review` on release-plz PRs; [[pr-policy-tests]] covers that check.

Include the migration note in the squash commit's `BREAKING CHANGE:` footer, as its last footer and a single paragraph, so it reaches the changelog ([[releases#Changelogs]]). Reviewers must add or correct missing migration instructions before merging the release PR. The release template shows compatibility results and requires acknowledgment for every release; branch protection supplies maintainer approval and stale-review dismissal.

Release-plz integrates cargo-semver-checks while preparing versions. A stable release PR additionally runs the pinned checker over publishable workspace packages with all features against a prior SDK git tag (prefer stable, otherwise alpha), enforcing the actual version bump. First publication has no SDK baseline; alpha API changes are reviewed through the tool's report rather than prohibited. No tool catches every behavioral break.

## Stable Promotion

Stable promotion is an edit to the existing release PR using release-plz's set-version command, not a second channel configuration or an immediate upload.

Add `release-ready` first and wait for any active preparation run to finish. On the release PR branch, run `release-plz set-version <stable version>`, remove the [[releases#Experimental Notice]] and the alpha install requirement, review the manifests, lockfile and changelogs, commit and push. The tool preserves workspace inheritance and updates local requirements. Required checks and maintainer review must pass before merge.

Main stays alpha until this PR merges. Later code merges while the PR is frozen belong to the next release, not this promotion. Remove the freeze label only if the maintainer wants automatic regeneration, which may replace manual changes or the PR according to release-plz's native behavior.

## Cancellation And Recovery

Cancellation and retry use Cargo, GitHub PRs and registry state rather than custom dismissal records or publication journals.

- Closing an unmerged promotion leaves main's alpha version unchanged and uploads nothing. The next push to main, scheduled run or manual preparation can create an alpha candidate; there is no immediate close-event handler.
- Closing any candidate does not permanently pause regeneration. Disable `RELEASE_ENABLED` for a pause across runs, or keep an open candidate frozen with `release-ready`. Do not reopen old candidates to restore promotion; use the tool's current PR.
- After stable promotion merges, closing later candidates cannot downgrade main to alpha. Main's Cargo version remains the channel source of truth.
- Retry publication with `operation=publish` and the full original main merge/squash SHA. The workflow verifies successful main CI; release-plz skips already-published versions and handles dependency order. Missed/coalesced workflow events can be retried the same way.
- If changed code is needed, use a new reviewed release PR and a fresh version wherever a package is already published. Versions are immutable and yanking does not free their numbers. There is no custom pending record to unblock.
- If packages uploaded but tags or GitHub releases are incomplete, inspect the tool's output and repair missing metadata with git/GitHub if a retry does not finalize it. Do not assume an atomic workspace upload, checksum-receipt verification or an automatic metadata-only recovery guarantee.

These tool-native semantics deliberately replace the stronger bespoke guarantees of the earlier controller. See `CONTRIBUTING.md` for commands and setup, and [release-plz documentation](https://release-plz.dev) for upstream behavior.
