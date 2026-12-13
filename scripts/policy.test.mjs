import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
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
    server: { exit: 1, result: 'failed', command: 'zynk server run', code: 'backend_unavailable' },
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
    { server: { ...observation().server, code: 'backend_unsupported' } },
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

test('carry destinations must exist and declare the scoped symbol, not merely name it', () => {
  const header = 'source_sha\tsource_file\tsource_symbol\tsource_fragment_sha256\tdestination\tclassification\tfirst_commit\tfirst_author\tblame\tapproved_change';
  const path = 'src/destination.rs';
  const text = (symbol, justification = 'boundary edit') => `${header}\n${[
    'a'.repeat(40), 'src/original.rs', symbol, 'b'.repeat(64), path,
    'CARRIED_OWNER_CODE', 'c'.repeat(40), 'Author', '{"commit":1}', justification,
  ].join('\t')}\n`;
  const contents = Buffer.from([
    'pub struct TheType;',
    'impl std::fmt::Display for TheType { fn fmt(&self) {} }',
    'impl OtherType { fn absent(&self) {} }',
    'mod tests { fn selected() { static LOCK: usize = 0; } }',
    'mod other { fn outside() {} }',
    '// fn comment_only() {}',
    '/* nested /* fn commented() {} */ fn commented_again() {} */',
    'const EXAMPLE: &str = r##"fn raw_only() {}"##;',
    'const ESCAPED: &str = "quoted \\" fn quoted_only() {}";',
  ].join('\n'));
  const file = name => name === path ? contents : undefined;
  assert.deepEqual(inspectManifest(text('impl TheType as std :: fmt :: Display::fmt'), false, file), []);
  assert.deepEqual(inspectManifest(text('tests::selected::LOCK'), false, file), []);
  assert.deepEqual(inspectManifest(text('old', 'destination_symbol=tests::selected; renamed helper'), false, file), []);
  assert.ok(inspectManifest(text('TheType'), false, () => undefined).length, 'missing file');
  for (const invalid of ['impl TheType::absent', 'tests::outside', 'selected', 'comment_only',
    'commented', 'commented_again', 'raw_only', 'quoted_only']) {
    assert.ok(inspectManifest(text(invalid), false, file).length, invalid);
  }
  assert.ok(inspectManifest(text('old', 'destination_symbol=tests::other; false alias'), false, file).length);
});

test('M2 archive carry validates the approved M0 archive without pretending it is a Git commit', () => {
  const archive = '47c0a8e0d8b0f77f3e3f3c502ff0e213a420c86c77c308f92b568e30dce2249c';
  const approval = 'msg_ce1a672c91e8caf0';
  const header = ['source_sha', 'source_file', 'source_symbol', 'source_fragment_sha256',
    'destination', 'classification', 'first_commit', 'first_author', 'blame', 'approved_change'];
  const row = [archive, 'src/principal.rs', 'place_process_in_tree', 'b'.repeat(64),
    'src/authority/principal.rs', 'CARRIED_M0', 'M0 archive (unborn branch)', 'Zynk M0',
    '{"lines":"35-95","lineage":"owner provenance"}', approval + ': approved carry'];
  const text = (fields, values) => fields.join('\t') + '\n' + values.join('\t') + '\n';
  assert.deepEqual(inspectManifest(text(header, row)), []);
  for (const [i, value] of [[0, 'b'.repeat(64)], [4, '-'], [5, 'CARRIED_OWNER_CODE'],
    [6, 'c'.repeat(40)], [8, '{"lines":"95-35","lineage":"not a range"}'], [9, 'no approval']]) {
    const bad = [...row]; bad[i] = value;
    assert.ok(inspectManifest(text(header, bad)).length, value);
  }
  const argv = [...row]; argv[1] = 'src/arguments.rs';
  assert.ok(inspectManifest(text(header, argv)).length);
  argv[4] = '-'; argv[5] = 'NOT_SELECTED_M2';
  assert.deepEqual(inspectManifest(text(header, argv)), []);

  const artifacts = ['source_sha', 'source_artifact', 'source_sha256', 'destination',
    'classification', 'history', 'change'];
  const fact = [archive, 'native/proc_facts.c', '87eb6ed16efc0850da1a8e0153363ba821d264b8a26e67128afedda3184f7b07',
    'native/proc_facts.c', 'CARRIED_M0_ARTIFACT', JSON.stringify({ archive: 'M0-SOURCE-V1.tar', approval }),
    'exact SDK-typed shim'];
  assert.deepEqual(inspectManifest(text(artifacts, fact), true), []);
  fact[2] = 'b'.repeat(64);
  assert.ok(inspectManifest(text(artifacts, fact), true).length);
});

test('the approved Darwin snapshot adaptation pins both the archive and the destination', () => {
  const header = 'source_sha\tsource_artifact\tsource_sha256\tdestination\tclassification\thistory\tchange';
  const path = 'native/proc_facts.c';
  const row = ['47c0a8e0d8b0f77f3e3f3c502ff0e213a420c86c77c308f92b568e30dce2249c', path,
    '87eb6ed16efc0850da1a8e0153363ba821d264b8a26e67128afedda3184f7b07', path,
    'CARRIED_M0_ARTIFACT_BOUNDARY'];
  const history = { archive: 'M0-SOURCE-V1.tar', approval: 'msg_ce1a672c91e8caf0',
    change_approval: 'msg_66f90ef677eb4d69',
    destination_sha256: 'db0b19764d16fad7cfedf5330a4f94188f807b508211f32fb32b032dbb996e72' };
  const manifest = (fields, disposition) => `${header}\n${[...fields, JSON.stringify(disposition), 'SDK UID check'].join('\t')}\n`;
  const bytes = readFileSync(new URL('../' + path, import.meta.url));
  const carried = manifest(row, history);
  const correct = name => name === path ? bytes : undefined;
  assert.deepEqual(inspectManifest(carried, true, correct), [], 'approved Darwin boundary edit must pass');
  assert.ok(inspectManifest(carried, true, () => undefined).length);
  assert.ok(inspectManifest(carried, true, () => Buffer.concat([bytes, Buffer.from('\n')])).length);
  assert.ok(inspectManifest(manifest(row, { ...history, change_approval: 'other' }), true, correct).length);
  assert.ok(inspectManifest(manifest(row, { ...history, destination_sha256: 'b'.repeat(64) }), true, correct).length);
  assert.ok(inspectManifest(manifest(row.with(2, history.destination_sha256), history), true, correct).length);
  assert.ok(inspectManifest(manifest(row.with(3, 'native/other.c'), history), true, correct).length);
  const exact = manifest(row.with(4, 'CARRIED_M0_ARTIFACT'), { archive: history.archive, approval: history.approval });
  assert.ok(inspectManifest(exact, true, correct).length, 'exact-carry still refuses changed bytes');
});

test('pane identity retires only the two approved M0 resume symbols', () => {
  const header = 'source_sha\tsource_file\tsource_symbol\tsource_fragment_sha256\tdestination\tclassification\tfirst_commit\tfirst_author\tblame\tapproved_change';
  for (const symbol of ['Session', 'reported_session']) {
    const row = ['47c0a8e0d8b0f77f3e3f3c502ff0e213a420c86c77c308f92b568e30dce2249c',
      'src/backend_owner.rs', symbol, 'b'.repeat(64), '-', 'REMOVED_PANE_IDENTITY',
      'M0 archive (unborn branch)', 'Zynk M0',
      '{"lines":"15-81","lineage":"approved M0 prototype"}',
      'msg_ce1a672c91e8caf0: original carry; msg_bdf3d3613286d7dd: session identity removed'];
    const text = values => header + '\n' + values.join('\t') + '\n';
    assert.deepEqual(inspectManifest(text(row)), []);
    for (const [index, value] of [[1, 'src/principal.rs'], [2, 'Owner'],
      [4, 'src/authority/rex_owner.rs'], [9, 'msg_ce1a672c91e8caf0: original carry']]) {
      assert.ok(inspectManifest(text(row.with(index, value))).length, value);
    }
  }
});
