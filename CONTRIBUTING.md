# Contributing

Thanks for helping build the Vercel Rust SDKs. Design, conventions and test specs live in [`lat.md/`](lat.md/); [`dev-process.md`](lat.md/dev-process.md) lists the checks and coding conventions.

## Setup

- [rustup](https://rustup.rs): the pinned toolchain installs automatically.
- Docker for the musl/static-binary gate.
- [lat](https://www.npmjs.com/package/lat.md): `npm i -g lat.md`.
- Node 20+ for the small workflow-policy tests (`node --test scripts/pr-policy.test.js`).

No system libraries (OpenSSL etc.) are needed, and none may be added.

## Pull requests

1. Branch from `main` (`feature/…`, `fix/…`, `docs/…`, …).
2. Make focused changes with tests, update `lat.md/`, and run the checks in [`dev-process.md#Commands`](lat.md/dev-process.md#commands).
3. Use a [Conventional Commit](https://www.conventionalcommits.org) PR title (`feat(blob): …`, `fix(core): …`). Squash ordinary PRs with that title; working commits need not be conventional.
4. **Breaking changes need `!` before the colon** (for example `feat(core)!: change retry configuration`) and a migration note under **Breaking changes & migration**: affected API/behavior, old/new usage and required user changes. Say if there is no direct replacement.
5. Preserve that note in a `BREAKING CHANGE:` footer in the squash commit body so it reaches the generated changelog. Write it as one paragraph and make it the last footer: the changelog keeps only the footer's first paragraph, which drops GitHub's list of squashed commits.
6. Scope commits to the crate they change (`fix(blob): …`): each crate's changelog lists its own scoped commits plus unscoped ones. `ci`, `test`, `style`, `build` and `refactor` commits are left out of changelogs. CI validates title/note presence; reviewers check their accuracy.

## Releases

[Release-plz](https://release-plz.dev) handles versions, dependency requirements, changelogs, release PRs and publication. Cargo manifests are the only version/channel source of truth; `release-plz.toml` configures tool policy. No custom controller or state branch is needed.

Your ordinary release flow is:

1. Merge code PRs as usual. On each push to main, the Release workflow prepares or updates a release PR (authored by `github-actions[bot]`) for changes to packaged files.
2. Review the compatibility report and generated notes. Add missing migration instructions and check the **Maintainer review** checkbox, explicitly acknowledging any breaks. **Checking the box starts CI:** the PR is created with the workflow's `GITHUB_TOKEN`, and GitHub starts no workflows for events caused by that token, but a maintainer's edit (`edited`) does. If release-plz later updates the PR, uncheck and recheck the box (or close and reopen the PR) so CI runs on the new head.
3. Approve the current head and **squash-merge** the release PR after required checks pass, keeping the `chore: release` title. Org rules allow only squash merges on main. That is safe here: release-plz recognizes the squash commit's release PR, and the publisher releases exactly the commit whose main CI passed, so a later merge cannot slip into the release.
4. The merge's push runs the publisher, which waits for main CI to pass on that commit. `release_always = false` prevents an ordinary code merge from publishing. The tool publishes dependencies first and creates its standard per-package tags/GitHub releases.

The shared version starts at `0.1.0-alpha.1`; release-plz increments numeric alpha suffixes. `publish = false` keeps the facade unpublished, and new publishable workspace crates are discovered automatically. Exact internal requirement style is preserved by the tool, including on promotion.

API analysis is integrated into release preparation. Stable release PRs also check their actual version bump against a prior SDK tag. Alpha APIs may change with migration notes and acknowledgment; stable releases require Cargo-compatible bumps. Tool errors are not permission to ignore a failed check, and behavioral changes still need human review.

### Promoting to stable

Promotion is rare enough to use the existing tool directly rather than maintain another promotion service:

1. Add **`release-ready`** to the current release PR. Wait for any running preparation job to finish; future automatic updates now leave the PR untouched.
2. Check out that PR and use the pinned CLI to set the target (for example `0.1.0-alpha.N → 0.1.0`, not necessarily `1.0.0`):

   ```bash
   cargo install --locked release-plz --version 0.3.170
   gh pr checkout <release-pr-number>
   release-plz set-version 0.1.0
   git diff
   ```

3. Remove the experimental-alpha notice from every README, crate-root doc and Cargo `description`, and the `@0.1.0-alpha` install requirement; the `release_notice` test fails until you do. Review and commit these with the generated manifest, dependency, lockfile and changelog changes, then push to the existing PR (commits must be signed; your push starts CI). `git add -u` stages tracked changes; check `git status` for any newly generated changelogs too.
4. Review the final migration notes/report, check the review item, and squash-merge with green checks and maintainer approval. GitHub prerelease status follows the version automatically (`git_release_type = "auto"`).

While frozen, new code on main waits for the next release. Closing promotion changes neither main nor the registry: the next preparation can generate an alpha candidate because main is still alpha. Remove `release-ready` only if you want tool-managed regeneration; release-plz may overwrite manual edits or replace the PR. Once promotion merges, subsequent versions remain stable because main's version is stable.

### Cancellation and retries

| Situation | Simple action |
|---|---|
| Close an unmerged alpha or stable candidate | Nothing publishes. The next push to main, six-hour schedule or manual preparation may generate another candidate. Closing is not a persistent pause. |
| Want to pause editing a candidate | Keep it open with `release-ready`. |
| Want to pause automation across runs | Set `RELEASE_ENABLED=false`; enable it again when ready. |
| Need a candidate without merging more code | **Actions → Release → Run workflow**, on `main`, `operation=prepare`. |
| Publication failed or its trigger was missed | Run `operation=publish` with `release_commit=<full original main merge/squash SHA>`. The workflow verifies successful main CI and retries the same source through release-plz. |
| Recovery requires changed package contents | Fix the code and prepare a reviewed successor with a fresh version for any already-published package. Do not reuse a consumed version. |
| Uploads succeeded but release metadata is incomplete | Retry and inspect the result; repair missing tags/releases with git/GitHub if necessary. Do not republish existing versions. |

There are no custom dismissal/supersession records to clear. Do not reopen old release PRs to revive promotion; use the current candidate. Workspace publication is not atomic, and we do not claim custom checksum verification or guaranteed metadata-only finalization. See [`lat.md/releases.md`](lat.md/releases.md) for design boundaries.

### Repository setup

Production automation is **disabled by default**. Before setting `RELEASE_ENABLED=true`:

1. **Confirm registry names.** Every publishable crate must already exist on crates.io and be owned by us: trusted publishing cannot create a crate, so a new name is first claimed by publishing a `0.0.0` placeholder by hand. crates.io treats `-` and `_` as the same name.
2. No GitHub token needs configuring: both jobs use the workflow's own `GITHUB_TOKEN`, with job-level write permissions only where needed (`contents`/`pull-requests` to prepare; `contents` for tags and releases when publishing). Keep **Settings → Actions → General → Allow GitHub Actions to create and approve pull requests** enabled, or preparation cannot open the PR. release-plz commits through the GitHub API, so release-branch commits are verified and satisfy the signed-commit rule.
3. Create the `crates-io` environment; it holds no secrets. On crates.io, add a trusted publisher to each publishable crate (**Settings → Trusted Publishing**): repository `vercel/vercel-rs`, workflow `release.yml`, environment `crates-io` ([Publishing a new crate](#publishing-a-new-crate) has an API command). The publish job exchanges its GitHub OIDC token for a short-lived crates.io token. Environment reviewers are optional; branch protection and release-PR approval are the normal gate.
4. Create the `release-ready` label. Protect main with the existing CI jobs plus **release policy**, **PR policy tests** and **API compatibility**; require maintainer review and stale-approval dismissal. All PRs, including release PRs, are squash-merged (org rules enforce it).
5. Enable `RELEASE_ENABLED`, then manually run `operation=prepare` on main to bootstrap the first candidate. Preparation never uploads packages.

Workflows become available after this stacked PR and its parent merge into the default branch. The privileged workflow uses trusted main/source commits and no upstream workflow artifacts; PR policy checks receive no publishing secrets.

### Publishing a new crate

A crate's first upload cannot use trusted publishing, so a new crate is set up by hand before release-plz can publish it:

1. **Claim the name** with a `0.0.0` placeholder: a crate outside the workspace with only a `lib.rs` doc line, a README and a description saying the name is reserved for vercel-rs. Run `cargo publish` from it with a crates.io token that has the `publish-new` scope. The changelog template treats a `0.0.0` previous version as the crate's first release.
2. **Add a trusted publisher** through the crate's **Settings → Trusted Publishing** page, or the crates.io API. The API needs a token with the `trusted-publishing` scope, used by a user owner of the crate with a verified email. crates.io emails every owner when a config is created.

   ```bash
   TOKEN=...   # crates.io token with the trusted-publishing scope
   for c in vercel-example; do
     curl -sS -X POST https://crates.io/api/v1/trusted_publishing/github_configs \
       -H "Authorization: $TOKEN" -H "Content-Type: application/json" \
       -H "User-Agent: vercel-rs-trusted-publishing-setup" \
       -d "{\"github_config\": {\"crate\": \"$c\", \"repository_owner\": \"vercel\",
            \"repository_name\": \"vercel-rs\", \"workflow_filename\": \"release.yml\",
            \"environment\": \"crates-io\"}}"
   done
   ```

   `GET https://crates.io/api/v1/trusted_publishing/github_configs?crate=<name>` with the same header lists a crate's configs.
3. **Remove `publish = false`** from the crate's `Cargo.toml`. The next release PR includes it.
