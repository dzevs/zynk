import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { lstatSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { git, inspectEntry, inspectManifest, scanHistory, validateSubject } from './policy.mjs';

const root = process.cwd();
const [mode, argument] = process.argv.slice(2);
if (mode === '--commit-message' || mode === '--subject') {
  const text = mode === '--subject' ? argument : readFileSync(argument, 'utf8');
  const failures = [...validateSubject(text.split('\n')[0]),
    ...inspectEntry('<commit-message>', Buffer.from(text))];
  if (failures.length) throw new Error(JSON.stringify(failures));
} else {
  if (mode) throw new Error('usage: node scripts/gate.mjs [--commit-message FILE | --subject SUBJECT]');
  const files = git(root, 'ls-files', '-z', '--cached', '--others', '--exclude-standard')
    .toString('utf8').split('\0').filter(Boolean);
  const failures = [];
  const contents = new Map();
  for (const path of files) {
    const stat = lstatSync(path);
    const mode = stat.isFile() ? '100644' : '120000';
    const bytes = stat.isFile() ? readFileSync(path) : Buffer.alloc(0);
    failures.push(...inspectEntry(path, bytes, mode));
    contents.set(path, bytes);
  }
  const history = scanHistory(root);
  failures.push(...history.failures);
  for (const [path, artifact] of [['docs/EXTRACTION.tsv', false], ['docs/EXTRACTION-ARTIFACTS.tsv', true]]) {
    failures.push(...inspectManifest(readFileSync(path, 'utf8'), artifact).map(rule => ({ path, rule })));
  }
  for (const row of readFileSync('docs/EXTRACTION-ARTIFACTS.tsv', 'utf8').trimEnd().split('\n').slice(1)) {
    const fields = row.split('\t');
    if (createHash('sha256').update(readFileSync(fields[3])).digest('hex') !== fields[2]) {
      failures.push({ path: fields[3], rule: 'carried-artifact-hash' });
    }
  }
  if (!readFileSync('LICENSE', 'utf8').includes('Apache License')) failures.push({ rule: 'app-license' });
  if (failures.length) throw new Error(JSON.stringify(failures, null, 2));
  console.log(JSON.stringify({ tree_files: files.length, history_commits: history.commits,
    history_blobs: history.blobs, private_content: 'PASS', provenance_shape: 'PASS' }));

  const temp = mkdtempSync(join(tmpdir(), 'zv4-public-'));
  try {
    const tree = join(temp, 'tree');
    const ignores = join(temp, 'no-ignores');
    mkdirSync(tree); mkdirSync(ignores);
    for (const [path, bytes] of contents) {
      const destination = join(tree, path);
      mkdirSync(dirname(destination), { recursive: true });
      writeFileSync(destination, bytes);
    }
    const env = { ...process.env };
    delete env.GITLEAKS_CONFIG; delete env.GITLEAKS_CONFIG_TOML;
    const common = ['--no-banner', '--redact', '--ignore-gitleaks-allow', '--gitleaks-ignore-path', ignores];
    run('gitleaks', ['dir', tree, ...common], env);
    // HEAD includes the complete orphan lineage, including removed files.
    run('gitleaks', ['git', root, '--log-opts=HEAD', ...common], env);
  } finally { rmSync(temp, { recursive: true, force: true }); }
  const metadata = JSON.parse(capture('cargo', ['metadata', '--locked', '--offline', '--format-version=1']));
  const app = metadata.packages.find(p => p.name === 'zynk');
  if (app?.license !== 'Apache-2.0') throw new Error('wrong application license');
  if (metadata.packages.some(p => /^(?:portable-pty|vte|vt100|herdr|ghostty|alacritty)/.test(p.name))) {
    throw new Error('multiplexer dependency in message-service graph');
  }
  for (const target of ['x86_64-unknown-linux-gnu', 'aarch64-apple-darwin']) {
    run('cargo', ['deny', '--locked', '--all-features', '--target', target, 'check', 'licenses', 'sources']);
  }
}

function run(binary, args, env = process.env) {
  const result = spawnSync(binary, args, { env, stdio: 'inherit', timeout: 300000 });
  if (result.error || result.status !== 0) throw new Error(`${binary} gate failed: ${result.status}, ${result.error ?? ''}`);
}
function capture(binary, args) {
  const result = spawnSync(binary, args, { encoding: 'utf8', timeout: 30000, maxBuffer: 32 * 1024 * 1024 });
  if (result.error || result.status !== 0) throw new Error(`${binary} gate failed: ${result.stderr}`);
  return result.stdout;
}
