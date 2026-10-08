---
lat:
  require-code-mention: true
---
# Release Tests

Offline Python tests verify version selection, cancellation, acknowledgment and immutable publication without credentials, GitHub writes or registry uploads.

## Versions And Dependencies

Verify numeric alpha ordering, stable promotion, Cargo-compatible version bumps and exact alpha dependency pins; partial publications consume version numbers but unmerged drafts do not.

## Breaking Change Disclosure

Verify Conventional Commit titles and substantive migration notes; template comments and "None" never satisfy disclosure for a breaking change.

## Candidate Cancellation And Reconciliation

Closing initial promotion restores one alpha candidate; repeated reconciliation is idempotent, ordinary dismissal avoids reopening loops and explicit preparation resumes generation.

Other cases cover stable mode after promotion, changed targets, refreshed approvals, canceled PR reopening, edited automation branches and recovery after a PR creation response is lost.

## Approved Publication And Recovery

Publication uses the exact approved commit, ships core before blob and durably records checksums before upload; matching uploads are skipped on retry and metadata-only failures never republish packages.

CI failure prevents upload. Reviewed successor releases supersede incomplete publication records while retaining the audit trail and reserving consumed versions.

## Registry And Approval Boundaries

Foreign registry names, mismatched package checksums and stale or non-maintainer approvals cannot authorize shipping; hyphen/underscore crate-name collisions are reported rather than treated as SDK baselines.
