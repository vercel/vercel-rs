---
lat:
  require-code-mention: true
---
# PR Policy Tests

Small Node tests execute the real inline workflow body policy; versioning, publication and PR lifecycle behavior belong to the existing release tools, not local reimplementations.

## Migration Notes

Breaking titles require a substantive migration section. Missing notes, "None", hidden template comments and notes outside the section are rejected; real notes also work with CRLF bodies.

## Release Acknowledgment

Release-plz PRs require a checked item in the final maintainer section. Unchecked, hidden, unrelated or copied earlier-section checkboxes do not acknowledge compatibility and migration review.
