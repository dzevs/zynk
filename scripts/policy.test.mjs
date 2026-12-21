import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { inspectEntry, inspectManifest, scanHistory, validateSubject, validateObservation } from './policy.mjs';
import { cleanGitEnvironment } from './git-env.mjs';
import * as policy from './policy.mjs';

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

test('public tree policy refuses force-added runtime evidence', t => {
  const f = fixture(t);
  const path = '.zynk/outputs/report.txt';
  mkdirSync(dirname(join(f.root, path)), { recursive: true });
  writeFileSync(join(f.root, '.gitignore'), '/.zynk/\n');
  writeFileSync(join(f.root, path), 'ordinary text\n');
  assert.equal(f.git('check-ignore', '--', path).trim(), path);
  f.git('add', '-f', '--', path);
  assert.equal(f.git('ls-files', '--cached', '--', path).trim(), path);
  assert.deepEqual(inspectEntry(path, Buffer.from(f.git('show', ':' + path))), [
    { path, rule: 'private-path' },
  ]);
});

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
  mkdirSync(join(root, '.git/info'), { recursive: true });
  const commit = subject => {
    git('add', '-A');
    git('-c', 'commit.gpgsign=false', 'commit', '-m', subject);
  };
  return { root, git, commit };
}

function lineageFixture(t) {
  const f = fixture(t);
  const tree = files => {
    f.git('read-tree', '--empty');
    for (const [path, body] of Object.entries(files)) {
      mkdirSync(dirname(join(f.root, path)), { recursive: true });
      writeFileSync(join(f.root, path), body);
      f.git('add', '--', path);
    }
    const oid = f.git('write-tree').trim();
    // A historical config must not become gitleaks' working-tree config.
    for (const path of Object.keys(files)) rmSync(join(f.root, path));
    return oid;
  };
  const make = (tree, parents, subject) => f.git('commit-tree', tree,
    ...parents.flatMap(parent => ['-p', parent]), '-m', subject).trim();
  const clean = tree({ 'README.md': 'clean v4 fixture\n' });
  const archived = tree({ NOTICE: 'archived tree', 'vendor/old.rs': 'archived source',
    '.pi/state': 'archived state', '.gitleaks.toml': '# historical config\n' });
  const oldRoot = make(archived, [], 'ci: archived root');
  const oldMain = make(archived, [oldRoot], 'ci: archived main');
  const v4Root = make(clean, [], 'docs: v4 root');
  const tip = make(clean, [v4Root], 'docs: v4 tip');
  const reconcile = (second = tip, first = oldMain, value = clean, extra = []) =>
    make(value, [first, second, ...extra], 'chore: reconcile v4');
  const options = { excludeBase: oldMain, expectedRoot: v4Root };
  const scan = head => scanHistory(f.root, head, options);
  return { ...f, tree, make, clean, archived, oldRoot, oldMain, v4Root, tip, reconcile, options, scan };
}

const hasRule = (result, rule) => result.failures.some(failure => failure.rule === rule);

test('og00b policy pins immutable promotion anchors', () => {
  assert.equal(policy.PROMOTION_OLD_MAIN, '590c0f821cfc4e264c92bc911ccd2af35d9575c1');
  assert.equal(policy.V4_ORPHAN_ROOT, 'd4b2ae5fb3b360c9653d3d75ed72952a6c9be1b2');
});

test('og00b policy accepts exact promotion and its ordinary descendants', t => {
  const f = lineageFixture(t);
  const boundary = f.reconcile();
  for (const [head, count] of [[boundary, 3], [f.make(f.clean, [boundary], 'docs: after promotion'), 4]]) {
    const result = f.scan(head);
    assert.deepEqual(result.failures, []);
    assert.equal(result.commits, count);
    assert.equal(result.logOpts, f.oldMain + '..' + head);
    assert.equal(result.promotionBoundary, boundary);
  }
});

test('og00b policy keeps deleted v4 paths and content before and after promotion', t => {
  const f = lineageFixture(t);
  for (const [path, body, rule] of [['.pi/state', 'ordinary', 'private-path'],
    ['removed.txt', privateValues[0][1], 'private-content']]) {
    const dirty = f.tree({ [path]: body });
    const before = f.make(dirty, [f.v4Root], 'docs: before boundary');
    const cleaned = f.make(f.clean, [before], 'docs: remove fixture');
    assert.ok(hasRule(f.scan(f.reconcile(cleaned)), rule));
    const boundary = f.reconcile();
    const after = f.make(dirty, [boundary], 'docs: after boundary');
    assert.ok(hasRule(f.scan(f.make(f.clean, [after], 'docs: clean again')), rule));
  }
});

test('og00b policy rejects changed reconciliation trees and reversed or extra parents', t => {
  const f = lineageFixture(t);
  const evil = f.tree({ 'README.md': 'clean v4 fixture\n', 'extra.txt': 'unreviewed merge delta' });
  assert.ok(hasRule(f.scan(f.reconcile(f.tip, f.oldMain, evil)), 'promotion-tree-mismatch'));
  const reversed = f.make(f.clean, [f.tip, f.oldMain], 'chore: reversed boundary');
  assert.ok(hasRule(f.scan(reversed), 'promotion-parent-order'));
  const side = f.make(f.clean, [f.v4Root], 'docs: extra branch');
  assert.ok(hasRule(f.scan(f.reconcile(f.tip, f.oldMain, f.clean, [side])), 'promotion-parent-count'));
});

test('og00b policy rejects laundering and a second old-history boundary', t => {
  const f = lineageFixture(t);
  const laundered = scanHistory(f.root, f.tip, { excludeBase: f.v4Root, expectedRoot: f.v4Root });
  assert.ok(hasRule(laundered, 'v4-root-mismatch'));
  assert.ok(hasRule(laundered, 'promotion-parent-count'));
  const boundary = f.reconcile();
  const again = f.make(f.clean, [boundary, f.oldRoot], 'chore: second old boundary');
  assert.ok(hasRule(f.scan(again), 'promotion-boundary-count'));
});

test('og00b policy rejects side roots before and after promotion', t => {
  const f = lineageFixture(t);
  const side = f.make(f.clean, [], 'docs: independent side root');
  const mixed = f.make(f.clean, [f.tip, side], 'chore: add unrelated lineage');
  for (const head of [mixed, f.reconcile(mixed)]) {
    assert.ok(hasRule(f.scan(head), 'v4-root-mismatch'));
  }
});

test('og00b policy rejects an advanced or older promotion first parent', t => {
  const f = lineageFixture(t);
  const advanced = f.make(f.clean, [f.oldMain], 'docs: changed old main');
  assert.ok(hasRule(f.scan(f.reconcile(f.tip, advanced)), 'promotion-parent-count'));
  assert.ok(hasRule(f.scan(f.reconcile(f.tip, f.oldRoot)), 'v4-root-mismatch'));
});

test('og00b policy keeps complete orphan history when the old pin is absent', t => {
  const f = lineageFixture(t);
  f.git('update-ref', 'refs/heads/fixture', f.tip);
  const result = scanHistory(f.root, 'HEAD', { excludeBase: 'a'.repeat(40), expectedRoot: f.v4Root });
  assert.deepEqual(result.failures, []);
  assert.equal(result.commits, 2);
  assert.equal(result.logOpts, 'HEAD');
  assert.equal(result.promotionBoundary, null);
});

test('og00b policy rejects shallow history and invalid or empty-range pins', t => {
  const f = lineageFixture(t);
  f.git('update-ref', 'refs/heads/fixture', f.tip);
  const shallow = join(f.root, 'shallow');
  execFileSync('git', ['clone', '--quiet', '--depth=1', 'file://' + f.root, shallow], {
    cwd: f.root, env: cleanGitEnvironment(process.env), stdio: 'pipe',
  });
  assert.throws(() => scanHistory(shallow), /shallow-history/);
  for (const excludeBase of ['main', '--all', 'HEAD~1', 'a'.repeat(39)]) {
    assert.throws(() => scanHistory(f.root, f.tip, { excludeBase }), /invalid-history-pin/);
  }
  assert.throws(() => scanHistory(f.root, f.tip, { expectedRoot: 'main' }), /invalid-history-pin/);
  assert.throws(() => scanHistory(f.root, f.oldMain, f.options), /promotion-base-is-head/);
});

test('og00b gitleaks uses the same scope and still finds deleted v4 secrets', t => {
  const f = lineageFixture(t);
  // Distinct characters make the entropy deterministic; assemble at runtime
  // so the scanner needs no exception for its own regression fixture.
  const token = ['gh', 'p_'].join('') + Array.from({ length: 36 }, (_, i) => {
    const n = i * 17 % 36; // Avoid the default alphabet stopword.
    return String.fromCharCode(n < 26 ? 65 + n : 48 + n - 26);
  }).join('');
  const secret = f.tree({ 'credential.txt': 'credential = "' + token + '"\n' });
  const old = f.make(secret, [], 'ci: historical credential');
  const options = { excludeBase: old, expectedRoot: f.v4Root };
  const head = second => f.make(f.clean, [old, second], 'chore: scoped secret smoke');
  const ignores = join(f.root, 'empty-hooks');
  const env = cleanGitEnvironment(process.env);
  delete env.GITLEAKS_CONFIG; delete env.GITLEAKS_CONFIG_TOML;
  const check = (second, expected) => {
    const value = head(second);
    f.git('update-ref', 'refs/heads/fixture', value);
    const history = scanHistory(f.root, 'HEAD', options);
    const result = spawnSync('gitleaks', ['git', f.root, '--log-opts=' + (history.logOpts ?? 'HEAD'),
      '--no-banner', '--redact', '--ignore-gitleaks-allow', '--gitleaks-ignore-path', ignores],
    { env, encoding: 'utf8', timeout: 30000 });
    assert.ifError(result.error);
    assert.equal(result.status, expected, result.stdout + result.stderr);
  };
  check(f.tip, 0);
  const before = f.make(secret, [f.v4Root], 'docs: fixture credential');
  check(f.make(f.clean, [before], 'docs: remove credential'), 1);
  const boundary = head(f.tip);
  const after = f.make(secret, [boundary], 'docs: later credential');
  const cleaned = f.make(f.clean, [after], 'docs: remove later credential');
  // Scan the ordinary post-promotion descendant, without a second boundary.
  f.git('update-ref', 'refs/heads/fixture', cleaned);
  const history = scanHistory(f.root, 'HEAD', options);
  const result = spawnSync('gitleaks', ['git', f.root, '--log-opts=' + (history.logOpts ?? 'HEAD'),
    '--no-banner', '--redact', '--ignore-gitleaks-allow', '--gitleaks-ignore-path', ignores],
  { env, encoding: 'utf8', timeout: 30000 });
  assert.ifError(result.error);
  assert.equal(result.status, 1, result.stdout + result.stderr);
});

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


function withEnvironment(values, action) {
  const before = Object.fromEntries(Object.keys(values).map(key => [key, process.env[key]]));
  try {
    for (const [key, value] of Object.entries(values)) {
      if (value === undefined) delete process.env[key]; else process.env[key] = value;
    }
    return action();
  } finally {
    for (const [key, value] of Object.entries(before)) {
      if (value === undefined) delete process.env[key]; else process.env[key] = value;
    }
  }
}

function credentialTree(f) {
  const token = ['gh', 'p_'].join('') + Array.from({ length: 36 }, (_, i) => {
    const n = i * 17 % 36;
    return String.fromCharCode(n < 26 ? 65 + n : 48 + n - 26);
  }).join('');
  return f.tree({ 'credential.txt': 'credential = "' + token + '"\n' });
}

function scanFixtureSecrets(f, head) {
  f.git('update-ref', 'refs/heads/fixture', head);
  const history = f.scan('HEAD');
  assert.deepEqual(history.failures, []);
  const empty = join(f.root, 'empty-hooks');
  return policy.scanSecrets(f.root, empty, history.logOpts, empty, history.scannerCommits);
}

test('og00b g3 policy reads canonical blobs despite replace refs', t => {
  const f = lineageFixture(t);
  const dirty = f.make(f.tree({ 'README.md': privateValues[0][1] }), [f.v4Root], 'docs: private fixture');
  const original = f.git('rev-parse', dirty + ':README.md').trim();
  const substitute = f.git('rev-parse', f.tip + ':README.md').trim();
  assert.ok(hasRule(f.scan(dirty), 'private-content'));
  f.git('replace', original, substitute);
  const env = cleanGitEnvironment(process.env); delete env.GIT_NO_REPLACE_OBJECTS;
  assert.equal(execFileSync('git', ['-C', f.root, 'cat-file', 'blob', original], {env}).toString(),
    'clean v4 fixture\n', 'the replacement must actually be active outside the gate');
  for (const head of [dirty, f.reconcile(dirty)]) assert.ok(hasRule(f.scan(head), 'private-content'));
  f.git('replace', '-d', original);
  f.git('replace', substitute, original);
  assert.deepEqual(f.scan(f.tip).failures, [], 'a dirty replacement must not create a canonical finding either');
});

test('og00b g3 legacy grafts refuse before history certification', t => {
  const f = lineageFixture(t);
  writeFileSync(join(f.root, '.git/info/grafts'), f.tip + '\n');
  assert.throws(() => f.scan(f.tip), /legacy-grafts/);
});

test('og00b g3 gitleaks detects deleted merge-resolution-only secrets', t => {
  const f = lineageFixture(t);
  scanFixtureSecrets(f, f.tip);
  const side = f.make(f.clean, [f.v4Root], 'docs: same-lineage side');
  const merged = f.make(credentialTree(f), [f.tip, side], 'chore: merge-only credential');
  const cleaned = f.make(f.clean, [merged], 'docs: remove merge credential');
  assert.throws(() => scanFixtureSecrets(f, cleaned), /gitleaks gate failed: 1/);
});

for (const name of ['.gitleaks.toml', '.gitleaksignore']) {
  test('og00b g3 refuses ignored untracked scanner input ' + name, t => {
    const f = lineageFixture(t);
    scanFixtureSecrets(f, f.tip);
    f.git('read-tree', f.tip);
    writeFileSync(join(f.root, '.git/info/exclude'), name + '\n');
    writeFileSync(join(f.root, name), name.endsWith('.toml')
      ? '[allowlist]\ndescription = "owned all-file fixture"\nregexes = [".*"]\n' : '# owned ignored fixture\n');
    assert.equal(f.git('check-ignore', name).trim(), name);
    assert.equal(f.git('ls-files', '--', name).trim(), '');
    assert.throws(() => scanFixtureSecrets(f, f.tip), /scanner-input/);
  });
}

test('og00b g3 ambient Git selectors cannot redirect the scanner', t => {
  const f = lineageFixture(t), other = fixture(t);
  writeFileSync(join(other.root, 'README.md'), 'another repository\n'); other.commit('docs: unrelated fixture');
  const dirty = f.make(credentialTree(f), [f.v4Root], 'docs: scanner target credential');
  const cleaned = f.make(f.clean, [dirty], 'docs: remove target credential');
  withEnvironment({ GIT_DIR: join(other.root, '.git'), GIT_WORK_TREE: other.root,
    GIT_INDEX_FILE: join(other.root, '.git/index') }, () => {
    assert.throws(() => scanFixtureSecrets(f, cleaned), /gitleaks gate failed: 1/);
  });
});

test('og00b g3 gitleaks reads canonical blobs despite replace refs', t => {
  const f = lineageFixture(t);
  const dirty = f.make(credentialTree(f), [f.v4Root], 'docs: credential fixture');
  const cleaned = f.make(f.clean, [dirty], 'docs: remove credential');
  const blob = f.git('rev-parse', dirty + ':credential.txt').trim();
  const replacement = f.git('rev-parse', f.tip + ':README.md').trim();
  f.git('replace', blob, replacement);
  withEnvironment({ GIT_NO_REPLACE_OBJECTS: undefined }, () => {
    assert.throws(() => scanFixtureSecrets(f, cleaned), /gitleaks gate failed: 1/);
  });
});


function scannerProcess(f, history) {
  const empty = join(f.root, 'empty-hooks');
  const args = [f.root, empty, history.logOpts, empty, history.scannerCommits];
  const code = 'import {scanSecrets} from ' + JSON.stringify(new URL('./policy.mjs', import.meta.url).href)
    + '; try { scanSecrets(...' + JSON.stringify(args) + '); } catch(error) { console.error(error.message); process.exitCode=1; }';
  const result = spawnSync(process.execPath, ['--input-type=module', '-e', code], {
    env: cleanGitEnvironment(process.env), encoding: 'utf8', timeout: 30000,
  });
  assert.ifError(result.error);
  const output = (result.stdout + result.stderr).replace(/\x1b\[[0-9;]*m/g, '');
  return { ...result, output };
}

function missingCredential(t, boundary) {
  const f = lineageFixture(t);
  const key = ['AK', 'IA'].join('') + 'Q7W2E9R4T6Y8U3I5';
  const secret = f.tree({ 'credential.txt': 'aws_access_key_id = "' + key + '"\n' });
  let head, options = f.options, owner;
  if (boundary) {
    owner = f.make(secret, [], 'docs: excluded old credential');
    options = {excludeBase: owner, expectedRoot: f.v4Root};
    head = f.make(f.clean, [owner, f.tip], 'chore: promotion missing old blob');
  } else {
    owner = f.make(secret, [f.tip], 'docs: credential before damage');
    head = f.make(f.clean, [owner], 'docs: remove credential');
  }
  f.git('update-ref', 'refs/heads/fixture', head);
  const history = scanHistory(f.root, 'HEAD', options);
  assert.deepEqual(history.failures, []);
  const blob = f.git('rev-parse', owner + ':credential.txt').trim();
  // This loose object was created by this fixture and is not borrowed from another repository.
  rmSync(join(f.root, '.git/objects', blob.slice(0, 2), blob.slice(2)));
  return {f, history};
}

test('og00b d1 complete empty binary mode-only and merge history has the pinned fragment count', t => {
  const f = lineageFixture(t);
  const left = f.make(f.tree({'README.md':'left\n'}), [f.tip], 'docs: left text');
  const right = f.make(f.tree({'README.md':'right\n'}), [f.tip], 'docs: right text');
  const mergedTree = f.tree({'README.md':'resolved text\n'});
  const merged = f.make(mergedTree, [left, right], 'chore: ordinary merge result');
  const empty = f.make(mergedTree, [merged], 'docs: empty after merge');
  const binaryTree = f.tree({'README.md':'resolved text\n', 'fixture.bin':Buffer.from([0, 1, 2, 3])});
  const binary = f.make(binaryTree, [empty], 'test: binary-only content');
  f.git('read-tree', binaryTree);
  f.git('update-index', '--cacheinfo', '100755', f.git('rev-parse', binaryTree + ':README.md').trim(), 'README.md');
  const head = f.make(f.git('write-tree').trim(), [binary], 'test: executable mode only');
  assert.equal(f.git('diff', '--numstat', empty, binary), '-\t-\tfixture.bin\n');
  assert.equal(f.git('diff', '--numstat', binary, head), '0\t0\tREADME.md\n');
  f.git('update-ref', 'refs/heads/fixture', head);
  const history = f.scan('HEAD');
  assert.deepEqual(history.failures, []);
  assert.equal(history.commits, 8); // Root, empty tip, branches, merge, empty tail, binary, mode.
  assert.equal(history.scannerCommits, 4); // Only the root, branches and merge have text hunks.
  const result = scannerProcess(f, history);
  assert.equal(result.status, 0, result.output);
  assert.match(result.output, /4 commits scanned\./);
});

test('og00b d1 scanner refuses an invalid range despite exit zero and no findings', t => {
  const f = lineageFixture(t);
  f.git('update-ref', 'refs/heads/fixture', f.tip);
  const history = {...f.scan('HEAD'), logOpts: 'f'.repeat(40) + '..HEAD'};
  const result = scannerProcess(f, history);
  assert.match(result.output, /ERR.*[Ii]nvalid revision range/);
  assert.match(result.output, /0 commits scanned/);
  assert.match(result.output, /no leaks found/);
  assert.doesNotMatch(result.output, /leaks found:\s*[1-9]/);
  assert.equal(result.status, 1, result.output);
});

for (const [name, boundary] of [['missing secret blob', false], ['missing excluded promotion-boundary blob', true]]) {
  test('og00b d1 scanner refuses ' + name + ' without findings', t => {
    const {f, history} = missingCredential(t, boundary);
    const result = scannerProcess(f, history);
    assert.match(result.output, /ERR.*unable to read/);
    assert.match(result.output, /no leaks found/);
    assert.doesNotMatch(result.output, /leaks found:\s*[1-9]/);
    assert.equal(result.status, 1, result.output);
  });
}

function fakeScanner(f, dirError, count, summaries = 1) {
  const bin = join(f.root, 'scanner-bin'); mkdirSync(bin);
  const journal = join(bin, 'calls');
  const source = '#!' + process.execPath + '\n'
    + 'const fs=require("node:fs"); const mode=process.argv[2]; fs.appendFileSync(' + JSON.stringify(journal) + ',mode+"\\n");'
    + 'process.stderr.write(mode==="dir" ? ' + JSON.stringify(dirError ? '5:00PM ERR owned directory source error\n' : '5:00PM INF no leaks found\n')
    + ' : ' + JSON.stringify((count === null ? '' : ('5:00PM INF ' + count + ' commits scanned.\n').repeat(summaries)) + '5:00PM INF no leaks found\n') + ');';
  writeFileSync(join(bin, 'gitleaks'), source, {mode:0o700});
  return {bin, journal};
}

test('og00b d1 directory error-level output refuses even with exit zero', t => {
  const f = lineageFixture(t);
  f.git('update-ref', 'refs/heads/fixture', f.tip);
  const history = f.scan('HEAD');
  const {bin, journal} = fakeScanner(f, true, 1);
  withEnvironment({PATH:bin + ':' + process.env.PATH}, () => {
    const result = scannerProcess(f, history);
    assert.match(result.output, /ERR owned directory source error/);
    assert.equal(result.status, 1, result.output);
    assert.equal(readFileSync(journal,'utf8'), 'dir\n', 'no git scan starts after an incomplete dir scan');
  });
});

for (const [name, count] of [['missing', null], ['under', 0], ['over', 2]]) {
  test('og00b d1 refuses ' + name + ' reported commit count without an error log', t => {
    const f = lineageFixture(t);
    f.git('update-ref', 'refs/heads/fixture', f.tip);
    const history = f.scan('HEAD');
    const {bin} = fakeScanner(f, false, count);
    withEnvironment({PATH:bin + ':' + process.env.PATH}, () => {
      const result = scannerProcess(f, history);
      assert.doesNotMatch(result.output, /\bERR\b/);
      assert.equal(result.status, 1, result.output);
    });
  });
}

test('og00b p4 duplicate scanner summaries refuse even when both counts match', t => {
  const f = lineageFixture(t);
  f.git('update-ref', 'refs/heads/fixture', f.tip);
  const history = f.scan('HEAD');
  const {bin, journal} = fakeScanner(f, false, history.scannerCommits, 2);
  withEnvironment({PATH:bin + ':' + process.env.PATH}, () => {
    const result = scannerProcess(f, history);
    assert.doesNotMatch(result.output, /\bERR\b/);
    assert.equal([...result.output.matchAll(/1 commits scanned\./g)].length, 2);
    assert.equal(result.status, 1, result.output);
    assert.match(result.output, /commit count does not match 1/);
    assert.equal(readFileSync(journal, 'utf8'), 'dir\ngit\n');
  });
});
