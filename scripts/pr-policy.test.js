const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { test } = require('node:test');
const path = require('node:path');

// Exercise the actual inline workflow policy, not a second implementation.
const workflow = readFileSync(path.join(__dirname, '../.github/workflows/ci.yml'), 'utf8');
const match = workflow.match(/script: \|\n((?: {12}[^\n]*\n|\n)+)/);
assert.ok(match, 'CI must contain the inline PR body policy');
const script = match[1].split('\n').map(line => line.slice(12)).join('\n');
const policy = new Function('context', 'core', script);

function failures(title, body = '', ref = 'feature/sdk') {
  const errors = [];
  policy({ payload: { pull_request: { title, body, head: { ref } } } },
    { setFailed: message => errors.push(message) });
  return errors;
}

// @lat: [[pr-policy-tests#PR Policy Tests#Migration Notes]]
test('breaking PRs need real notes; template comments and None are insufficient', () => {
  const title = 'feat(core)!: change retry configuration';
  assert.equal(failures('fix(blob): fix upload').length, 0);
  for (const note of ['', 'None', 'N/A', 'no breaking changes.', '<!-- Explain old/new usage -->']) {
    assert.equal(failures(title, `## Breaking changes & migration\n\n${note}\n\n## Checklist\n`).length, 1);
  }
  const note = '## Breaking changes & migration\r\n\r\nReplace RetryConfig with RetryPolicy.\r\n';
  assert.equal(failures(title, note).length, 0);
  assert.equal(failures(title, '<!--\n## Breaking changes & migration\nPretend migration\n-->').length, 1);
});

// @lat: [[pr-policy-tests#PR Policy Tests#Release Acknowledgment]]
test('release PRs require a checked review item in the correct section', () => {
  const ref = 'release-plz-2026-01-01';
  const title = 'chore: release';
  assert.equal(failures(title, '', ref).length, 1);
  assert.equal(failures(title, '## Maintainer review\n- [ ] Reviewed', ref).length, 1);
  assert.equal(failures(title, '## Maintainer review\n- [x] Reviewed', ref).length, 0);
  assert.equal(failures(title, '## Maintainer review\n- [X] Reviewed', ref).length, 0);
  assert.equal(failures(title, '- [x] Unrelated checkbox\n## Maintainer review\n- [ ] Reviewed', ref).length, 1);
  assert.equal(failures(title, '## Maintainer review\n<!-- - [x] Reviewed -->', ref).length, 1);
  assert.equal(failures(title, '## Maintainer review\n- [ ] Reviewed\n## Other\n- [x] Unrelated', ref).length, 1);
  assert.equal(failures(title, '## Maintainer review\n- [x] Copied changelog text\n## Maintainer review\n- [ ] Actual review', ref).length, 1);
});
