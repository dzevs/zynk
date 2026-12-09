import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { inspectEntry, inspectManifest, scanHistory, validateSubject, validateObservation } from './policy.mjs';
import { cleanGitEnvironment } from './git-env.mjs';

const privateValues = [
  ['native home', '/' + ['home', 'maintainer', 'project'].join('/')],
  ['another native home', '/' + ['home', 'someone', 'project'].join('/')],
  ['Darwin home', '/' + ['Users', 'maintainer', 'project'].join('/')],
  ['private records', '.zynk-' + 'dev-runtime'],
  ['personal email', 'fixture' + '@gmail.com'],
  ['upstream private email', 'fixture' + '@herdr.dev'],
  ['private project', 'sms' + 'code'],
  ['case variant', ('sms' + 'code').toUpperCase()],
  ['wrong fork', ['ogulcancelik', 'zynk'].join('/')],
];
for (const [name, value] of privateValues) {
  test(`private-content refusal: ${name}`, () => {
    assert.ok(inspectEntry('README.md', Buffer.from(value)).length, name);
  });
}

const privatePaths = [
  'CLAUDE.local.md', '.codex/state.json', '.pi/agent.json', '.local/state',
  '.zed/settings.json', 'backlog/task.md', 'website/index.html', 'docs/next/plan.md',
  'docs/superpowers/plan.md', 'docs/zynk/plans/item.md', 'docs/zynk/dev-ux.md',
  'docs/zynk/release-3.0.0-prep.md', 'docs/zynk/cutover-readiness.md',
  '.claude/settings.local.json', 'pkg/__pycache__/x.pyc', 'target/a',
  'NOTICE', 'vendor/upstream.rs', '.gitleaksignore', '.gitleaks.toml',
];
for (const path of privatePaths) {
  test(`private-path refusal: ${path}`, () => {
    assert.ok(inspectEntry(path, Buffer.from('ordinary text')).length, path);
  });
}

test('uncontrolled symlinks and gitlinks are refused', () => {
  for (const mode of ['120000', '160000']) {
    assert.ok(inspectEntry('link', Buffer.from('ordinary'), mode).length);
  }
});

test('ordinary code, fixture home placeholders and public provenance are allowed', () => {
  for (const [path, body] of [
    ['src/core/header.rs', '/home/user /home/user2 /home/userer'],
    ['docs/PROVENANCE.tsv', 'Zevs <hi@zevs.gg>'],
    ['scripts/gates.mjs', 'private gate implementation'],
    ['LICENSE', 'Apache License\nVersion 2.0'],
  ]) assert.deepEqual(inspectEntry(path, Buffer.from(body)), []);
});

test('commit subjects are lowercase conventional changes, never bypass labels', () => {
  assert.deepEqual(validateSubject('fix(v4): preserve unknown outcomes'), []);
  for (const value of ['fix', 'Update things', 'feat: ', 'build!: rewrite', 'chore: x\nprivate']) {
    assert.ok(validateSubject(value).length, value);
  }
});

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'zv4-gate-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const hooks = join(root, 'empty-hooks');
  mkdirSync(hooks);
  const git = (...args) => execFileSync('git', [
    '--git-dir=' + join(root, '.git'), '--work-tree=' + root,
    '-c', 'user.name=Fixture', '-c', 'user.email=hi@zevs.gg',
    '-c', 'commit.gpgsign=false', '-c', 'core.hooksPath=' + hooks, ...args,
  ], {
    cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
    env: cleanGitEnvironment(process.env),
  });
  git('init', '-b', 'fixture', '--template=' + hooks);
  const commit = subject => {
    git('add', '-A');
    git('-c', 'commit.gpgsign=false', 'commit', '-m', subject);
  };
  return { root, git, commit };
}

test('history includes content removed from the current tree and commit messages', t => {
  const { root, commit } = fixture(t);
  writeFileSync(join(root, 'README.md'), privateValues[4][1]);
  commit('docs: fixture');
  writeFileSync(join(root, 'README.md'), 'now clean\n');
  commit('docs: ' + privateValues[6][1]);
  const result = scanHistory(root);
  assert.equal(result.commits, 2);
  assert.ok(result.failures.some(f => f.rule === 'private-content' && f.path === 'README.md'));
  assert.ok(result.failures.some(f => f.path === '<commit-message>'));
});

test('history includes a removed forbidden path, not just present blobs', t => {
  const { root, commit } = fixture(t);
  mkdirSync(join(root, '.pi'));
  writeFileSync(join(root, '.pi', 'state'), 'not a secret');
  commit('docs: fixture');
  rmSync(join(root, '.pi'), { recursive: true });
  writeFileSync(join(root, 'README.md'), 'clean');
  commit('docs: fixture cleanup');
  assert.ok(scanHistory(root).failures.some(f => f.path === '.pi/state'));
});

test('public git author identity does not cause a private-content failure', t => {
  const { root, commit } = fixture(t);
  writeFileSync(join(root, 'README.md'), 'clean');
  commit('docs: fixture');
  assert.equal(scanHistory(root).commits, 1);
  assert.deepEqual(scanHistory(root).failures, []);
});

function observation() {
  return {
    platform: 'darwin', arch: 'arm64', version: 'zynk 4.0.0-dev.0', expectedVersion: 'zynk 4.0.0-dev.0',
    standalone: true, macho: 'arm64', minos: '15.0', defaultEmbedding: 'off',
    fakeRejected: true, noStateChange: true, noLegacyConnection: true,
    server: { exit: 1, result: 'failed', command: 'zynk server run', code: 'backend_unsupported' },
    send: { exit: 1, result: 'failed', command: 'zynk send', code: 'local_zynk_unavailable',
      effect: 'not_submitted', proofAbsent: true, statusAbsent: true },
  };
}

test('artifact harness requires actual platform, isolation and refusal evidence', () => {
  assert.deepEqual(validateObservation(observation()), []);
  for (const change of [
    { version: 'zynk 3.2.0' }, { version: 'zynk 4.1.0' }, { standalone: false }, { macho: null }, { minos: '27.0' },
    { defaultEmbedding: 'fake' }, { fakeRejected: false }, { noStateChange: false },
    { noLegacyConnection: false },
    { server: { ...observation().server, result: 'ok' } },
    { send: { ...observation().send, effect: 'unknown' } },
    { send: { ...observation().send, proofAbsent: false } },
    { send: { ...observation().send, command: 'other exchange' } },
  ]) assert.ok(validateObservation({ ...observation(), ...change }).length, JSON.stringify(change));
});

test('carry manifest requires per-symbol history, hashes and an explicit disposition', () => {
  const header = ['source_sha', 'source_file', 'source_symbol', 'source_fragment_sha256',
    'destination', 'classification', 'first_commit', 'first_author', 'blame', 'approved_change'];
  const row = ['a'.repeat(40), 'src/zynk/message.rs', 'body_hash', 'b'.repeat(64),
    'src/core/message.rs', 'CARRIED_OWNER_CODE', 'c'.repeat(40), 'Author', '{"commit":1}', 'boundary edit'];
  const text = values => header.join('\t') + '\n' + values.join('\t') + '\n';
  assert.deepEqual(inspectManifest(text(row)), []);
  for (const [index, value] of [[0, 'missing'], [3, 'short'], [5, 'HERDR_HELPER'],
    [6, ''], [7, ''], [8, '{}'], [8, 'not-json'], [9, '']]) {
    const bad = [...row]; bad[index] = value;
    assert.ok(inspectManifest(text(bad)).length, `${index}: ${value}`);
  }
  assert.ok(inspectManifest('wrong\theader\n').length);
});
