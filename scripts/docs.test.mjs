import assert from 'node:assert/strict';
import {existsSync, readFileSync} from 'node:fs';
import test from 'node:test';

const at = path => new URL('../' + path, import.meta.url);
const read = path => readFileSync(at(path), 'utf8');
const required = ['README.md', 'WORKFLOW.md', 'AGENTS.md', 'CLAUDE.md', 'CHANGELOG.md',
  'SECURITY.md', 'CONTRIBUTING.md', 'CODE_OF_CONDUCT.md', '.github/ISSUE_TEMPLATE/bug.yml',
  '.github/ISSUE_TEMPLATE/feature.yml', '.github/PULL_REQUEST_TEMPLATE.md', '.github/dependabot.yml',
  'docs/adr/0016-addendum-promotion-history-scope.md'];

test('v4 public guides and community entry points exist without retired repository directories', () => {
  for (const path of required) assert.ok(existsSync(at(path)), 'missing ' + path);
  for (const path of ['DEVELOPMENT.md', '.agents', '.claude']) assert.equal(existsSync(at(path)), false, path);
});

test('v4 README keeps current pane identity and operational caveats', () => {
  const text = read('README.md');
  for (const pattern of [/4\.0\.0-dev\.0/, /Rex CLI must report\s+API31 or newer/,
    /Rex server must support API31 and provide the required\s+methods and fields/,
    /claude/i, /codex/i, /\bpi\b/i,
    /\bagy\b/, /program_status/, /current PID, birth and UID/, /historical generation continuity/,
    /skill-only/, /hook=not_required/, /codex-session-start/, /--no-daemon/,
    /incompatible feature settings/, /refuses multiline input/, /target_bracketed_paste_required/,
    /peer revision 3/, /who --linked/, /NAME::<short>/, /--retry-request/,
    /synchronous=NORMAL/]) assert.match(text, pattern);
  assert.doesNotMatch(text, /G05|PreInvocation|OSC 7577|program_resume_records/);
});

test('v4 contributor and agent workflow agree on review, isolation and operator gates', () => {
  for (const path of ['WORKFLOW.md', 'AGENTS.md', 'CLAUDE.md', 'CONTRIBUTING.md']) {
    const text = read(path);
    assert.match(text, /CARGO_TARGET_DIR/, path);
    assert.match(text, /just check/, path);
    assert.match(text, /just gate/, path);
    assert.match(text, /operator/i, path);
  }
  const workflow = read('WORKFLOW.md');
  for (const value of ['Light', 'Standard', 'Major', 'Gate-1', 'Gate-2', 'Gate-3']) assert.ok(workflow.includes(value));
  assert.doesNotMatch(workflow, /# V4 Development and Evidence: M2|No cross-host work in M2/);
  assert.match(read('CHANGELOG.md'), /Unreleased/);
  assert.match(read('CHANGELOG.md'), /v3\.2\.0/);
  assert.match(read('CHANGELOG.md'), /v3\/maintenance/);
});

test('new public docs contain no personal contacts, machine homes or model tuning', () => {
  for (const path of required) {
    const text = read(path);
    assert.doesNotMatch(text, /[\w.+-]+@[\w.-]+\.[a-z]{2,}/i, path);
    assert.doesNotMatch(text, /\/(?:home|Users)\/(?!user(?:\d+|er)?(?:\/|\s|$))[\w.-]+/, path);
    assert.doesNotMatch(text, /reasoning_effort|ultrathink/i, path);
  }
});

test('promotion history addendum retains unchanged CI and exact-root constraints', () => {
  const text = read('docs/adr/0016-addendum-promotion-history-scope.md');
  assert.match(text, /590c0f821cfc4e264c92bc911ccd2af35d9575c1/);
  assert.match(text, /d4b2ae5fb3b360c9653d3d75ed72952a6c9be1b2/);
  assert.match(text, /exactly one root/);
  assert.match(text, /pull_request/);
  assert.match(text, /synthetic merge/);
  assert.match(text, /unchanged/);
});


test('og00b g3 docs pin the supported direct or exec launch boundary', () => {
  const text = read('SECURITY.md');
  assert.match(text, /foreground owner when it reports/);
  assert.match(text, /directly|direct/);
  assert.match(text, /exec/);
  assert.match(text, /wrapper/);
});

test('og00b g3 docs describe the actual current-tree selection', () => {
  for (const path of ['WORKFLOW.md', 'docs/adr/0016-addendum-promotion-history-scope.md']) {
    const text = read(path);
    assert.match(text, /tracked\/indexed/, path);
    assert.match(text, /non-ignored untracked/, path);
    assert.match(text, /working bytes/, path);
  }
});

test('og00b g3 docs name the effective socket-fixture temp setting', () => {
  for (const path of ['AGENTS.md', 'CLAUDE.md', 'CONTRIBUTING.md', 'WORKFLOW.md']) {
    const text = read(path);
    assert.doesNotMatch(text, /ZYNK_TEST_ROOT/, path);
    assert.match(text, /short owned TMPDIR/, path);
    assert.match(text, /native HOME and TMPDIR/, path);
  }
});
