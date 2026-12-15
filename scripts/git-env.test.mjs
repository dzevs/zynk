import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { cleanGitEnvironment } from './git-env.mjs';

test('hook and Git fixture environments remove every inherited GIT selector', () => {
  const env = { PATH: '/usr/bin:/bin', CARGO_TARGET_DIR: '/isolated/target' };
  for (const key of ['DIR', 'INDEX_FILE', 'WORK_TREE', 'OBJECT_DIRECTORY', 'COMMON_DIR',
    'NO_REPLACE_OBJECTS', 'ALTERNATE_OBJECT_DIRECTORIES', 'CONFIG_COUNT', 'CONFIG_KEY_0', 'PREFIX', 'FUTURE_SELECTOR']) env['GIT_' + key] = 'must not survive';
  assert.deepEqual(cleanGitEnvironment(env), { PATH: '/usr/bin:/bin', CARGO_TARGET_DIR: '/isolated/target',
    GIT_NO_REPLACE_OBJECTS: '1' });
});

test('an actual owned outer hook cannot redirect nested Git fixtures into its repository', t => {
  const root = mkdtempSync(join(tmpdir(), 'zv4-hook-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  // Bootstrap this disposable regression independently of the code under test.
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('GIT_')));
  delete env.NODE_TEST_CONTEXT;
  const empty = join(root, 'empty-template');
  mkdirSync(empty); mkdirSync(join(root, '.githooks'));
  const args = ['--git-dir=' + join(root, '.git'), '--work-tree=' + root,
    '-c', 'user.name=HookFixture', '-c', 'user.email=fixture@example.invalid', '-c', 'commit.gpgsign=false'];
  const git = (...command) => execFileSync('git', [...args, ...command], { cwd: root, env,
    encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  git('init', '-b', 'fixture', '--template=' + empty);
  writeFileSync(join(root, 'README.md'), 'initial outer bytes\n');
  git('add', 'README.md'); git('commit', '-m', 'docs: initial outer commit');
  git('config', 'core.hooksPath', '.githooks');
  const scripts = dirname(fileURLToPath(import.meta.url));
  // Linked-worktree hooks carry absolute selectors, unlike a plain .git hook.
  const selectors = { GIT_DIR: join(root, '.git'), GIT_INDEX_FILE: join(root, '.git/index') };
  const marker = join(root, '.git/hook-ran');
  const hook = `#!${process.execPath}\nrequire('node:fs').writeFileSync(${JSON.stringify(marker)},'hook ran');\n(async()=>{const m=await import(${JSON.stringify(new URL('./hook.mjs', import.meta.url).href)});const r=m.runHookCommand(process.execPath,${JSON.stringify(['--test', '--test-name-pattern=public git author identity', join(scripts, 'policy.test.mjs')])},{env:{...process.env,...${JSON.stringify(selectors)}}});process.exitCode=r.status??1;})().catch(e=>{console.error(e);process.exitCode=1;});\n`;
  writeFileSync(join(root, '.githooks/pre-commit'), hook, { mode: 0o700 });
  writeFileSync(join(root, 'README.md'), 'one intentional outer change\n');
  git('add', 'README.md');
  const parent = git('rev-parse', 'HEAD').trim();
  const expectedTree = git('write-tree').trim();
  const config = readFileSync(join(root, '.git/config'));
  const index = git('ls-files', '--stage');
  const result = spawnSync('git', [...args, 'commit', '-m', 'docs: intentional outer commit'],
    { cwd: root, env, encoding: 'utf8', timeout: 10000, maxBuffer: 2 * 1024 * 1024 });
  assert.ok(existsSync(marker), 'the regression must actually execute its owned hook:\n' + result.stdout + result.stderr);
  assert.match(result.stdout + result.stderr, /public git author identity does not cause a private-content failure/,
    'the nested test runner must execute the fixture, not suppress recursive tests');
  assert.equal(result.status, 0, 'owned hook/fixture isolation failed:\n' + result.stdout + result.stderr);
  assert.equal(git('rev-parse', 'HEAD^').trim(), parent, 'nested fixtures must not create an outer commit');
  assert.equal(git('rev-parse', 'HEAD^{tree}').trim(), expectedTree);
  assert.equal(git('ls-files', '--stage'), index);
  assert.deepEqual(readFileSync(join(root, '.git/config')), config);
  assert.equal(readFileSync(join(root, 'README.md'), 'utf8'), 'one intentional outer change\n');
  assert.equal(git('rev-list', '--count', 'HEAD').trim(), '2');
});

test('og00b g3 canonical environment drops scanner configuration overrides', () => {
  const env = cleanGitEnvironment({ PATH: '/usr/bin:/bin', GIT_NO_REPLACE_OBJECTS: '0',
    GITLEAKS_CONFIG: '/fixture/allow-all', GITLEAKS_CONFIG_TOML: '[allowlist]' });
  assert.deepEqual(env, { PATH: '/usr/bin:/bin', GIT_NO_REPLACE_OBJECTS: '1' });
});
