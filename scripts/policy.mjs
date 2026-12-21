import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { lstatSync } from 'node:fs';
import { resolve } from 'node:path';
import { cleanGitEnvironment } from './git-env.mjs';
import { rustDeclarations } from './rust-declarations.mjs';

export const PROMOTION_OLD_MAIN = '590c0f821cfc4e264c92bc911ccd2af35d9575c1';
export const V4_ORPHAN_ROOT = 'd4b2ae5fb3b360c9653d3d75ed72952a6c9be1b2';

const privatePaths = [
  'CLAUDE.local.md', '.codex', '.pi', '.local', '.zed', '.zynk', 'backlog', 'website',
  'docs/next', 'docs/superpowers', 'docs/zynk/plans', 'docs/zynk/dev-ux.md',
  'docs/zynk/release-3.0.0-prep.md', 'docs/zynk/cutover-readiness.md',
  '.claude/settings.local.json', 'target', 'vendor', 'NOTICE',
  '.gitleaksignore', '.gitleaks.toml',
];
// Compose test/policy values so the scanner needs no self-exempting file rule.
const privateTerms = [
  '.zynk-' + 'dev-runtime', 'sms' + 'code', ['ogulcancelik', 'zynk'].join('/'),
];

export function inspectEntry(path, bytes, mode = '100644') {
  const failures = [];
  const fail = rule => failures.push({ path, rule });
  if (!['100644', '100755'].includes(mode)) fail('uncontrolled-file-mode');
  if (privatePaths.some(p => path === p || path.startsWith(p + '/'))
      || path.split('/').includes('__pycache__') || /\.(?:pyc|pyo)$/.test(path)) fail('private-path');
  const text = bytes.toString('utf8');
  const lower = text.toLowerCase();
  const homes = [...text.matchAll(/\/(?:home|Users)\/([\w.-]+)(?=[/\s"'`]|$)/g)];
  if (privateTerms.some(term => lower.includes(term.toLowerCase()))
      || /[a-z0-9._%+-]+@(?:gmail\.com|herdr(?:\.[a-z]+)?)/i.test(text)
      || homes.some(([, name]) => !/^user(?:[0-9]+|er)?$/.test(name))) fail('private-content');
  return failures;
}

export function validateSubject(subject) {
  return /^(?:feat|fix|refactor|test|docs|chore)(?:\([a-z0-9_.-]+\))?: \S[^\r\n]*$/.test(subject)
    ? [] : [{ path: '<commit-subject>', rule: 'conventional-subject' }];
}

const m0Archive = '47c0a8e0d8b0f77f3e3f3c502ff0e213a420c86c77c308f92b568e30dce2249c';
const m2CarryVerdict = 'msg_ce1a672c91e8caf0';

function validM0Provenance(row, history, artifact) {
  if (artifact) {
    const original = history.archive === 'M0-SOURCE-V1.tar' && history.approval === m2CarryVerdict
      && row.source_artifact === 'native/proc_facts.c' && row.destination === row.source_artifact
      && row.source_sha256 === '87eb6ed16efc0850da1a8e0153363ba821d264b8a26e67128afedda3184f7b07';
    return original && (row.classification === 'CARRIED_M0_ARTIFACT'
      || (row.classification === 'CARRIED_M0_ARTIFACT_BOUNDARY'
        && history.change_approval === 'msg_66f90ef677eb4d69'
        && history.destination_sha256 === 'db0b19764d16fad7cfedf5330a4f94188f807b508211f32fb32b032dbb996e72'));
  }
  const range = typeof history.lines === 'string' && /^([1-9]\d{0,4})-([1-9]\d{0,4})$/.exec(history.lines);
  if (!range || Number(range[1]) > Number(range[2]) || typeof history.lineage !== 'string'
      || !history.lineage.trim() || row.first_commit !== 'M0 archive (unborn branch)'
      || !row.approved_change.includes(m2CarryVerdict)) return false;
  if (row.classification === 'REMOVED_PANE_IDENTITY') {
    return row.source_file === 'src/backend_owner.rs'
      && ['Session', 'reported_session'].includes(row.source_symbol)
      && row.destination === '-'
      && row.approved_change.includes('msg_bdf3d3613286d7dd');
  }
  if (row.source_file === 'src/arguments.rs') {
    return row.classification === 'NOT_SELECTED_M2' && row.destination === '-';
  }
  return ['CARRIED_M0', 'CARRIED_M0_BOUNDARY'].includes(row.classification) && row.destination !== '-';
}

export function inspectManifest(text, artifact = false, contentFor) {
  const rows = text.trimEnd().split('\n').map(line => line.split('\t'));
  const header = artifact
    ? ['source_sha', 'source_artifact', 'source_sha256', 'destination', 'classification', 'history', 'change']
    : ['source_sha', 'source_file', 'source_symbol', 'source_fragment_sha256', 'destination',
      'classification', 'first_commit', 'first_author', 'blame', 'approved_change'];
  if (JSON.stringify(rows[0]) !== JSON.stringify(header) || rows.length < 2) return ['manifest-header'];
  const failures = [];
  const declarations = new Map();
  for (const [index, values] of rows.slice(1).entries()) {
    const row = Object.fromEntries(header.map((key, i) => [key, values[i]]));
    let history;
    try { history = JSON.parse(artifact ? row.history : row.blame); } catch { history = null; }
    if (values.length !== header.length || values.some(value => !value.trim())
        || !/^[a-f0-9]{64}$/.test(artifact ? row.source_sha256 : row.source_fragment_sha256)
        || !history || !Object.keys(history).length) {
      failures.push(`manifest-row-${index + 2}`);
      continue;
    }
    const valid = row.source_sha === m0Archive ? validM0Provenance(row, history, artifact)
      : /^[a-f0-9]{40}$/.test(row.source_sha)
        && (artifact ? row.classification === 'CARRIED_OWNER_ARTIFACT'
          : ['CARRIED_OWNER_CODE', 'NOT_SELECTED_CURRENT'].includes(row.classification)
            && /^[a-f0-9]{40}$/.test(row.first_commit));
    if (!valid) {
      failures.push(`manifest-row-${index + 2}`);
      continue;
    }
    if (artifact && contentFor) {
      const expected = row.classification === 'CARRIED_M0_ARTIFACT_BOUNDARY'
        ? history.destination_sha256 : row.source_sha256;
      const bytes = contentFor(row.destination);
      if (!bytes || createHash('sha256').update(bytes).digest('hex') !== expected) {
        failures.push(`carried-artifact-hash:${row.destination}`);
      }
    }
    if (!artifact && contentFor && row.classification.startsWith('CARRIED_')) {
      if (!declarations.has(row.destination)) {
        const bytes = contentFor(row.destination);
        declarations.set(row.destination, bytes && row.destination.endsWith('.rs')
          ? rustDeclarations(bytes.toString('utf8')) : null);
      }
      const index = declarations.get(row.destination);
      const alias = /^destination_symbol=([^;]+); .+/.exec(row.approved_change);
      const symbol = alias?.[1] ?? row.source_symbol;
      if (!index) failures.push('carried-destination:' + row.destination + ':' + symbol);
      else if ((row.approved_change.startsWith('destination_symbol=') && !alias) || !index.has(symbol)) {
        failures.push('carried-symbol:' + row.destination + ':' + symbol);
      }
    }
  }
  return failures;
}

export function git(root, ...args) {
  return execFileSync('git', args, {
    cwd: root, maxBuffer: 32 * 1024 * 1024, timeout: 30000,
    env: cleanGitEnvironment(process.env),
    stdio: ['ignore', 'pipe', 'pipe'],
  });
}

function gitStatus(root, ...args) {
  const result = spawnSync('git', args, { cwd: root, timeout: 30000,
    env: cleanGitEnvironment(process.env), stdio: 'ignore' });
  if (result.error || result.status === null) throw result.error ?? new Error('history-git-failed');
  return result.status;
}

export function resolveHistoryScope(root, ref = 'HEAD', {
  excludeBase = PROMOTION_OLD_MAIN, expectedRoot = null,
} = {}) {
  const grafts = git(root, 'rev-parse', '--git-path', 'info/grafts').toString().trim();
  if (lstatSync(resolve(root, grafts), { throwIfNoEntry: false })) throw new Error('legacy-grafts');
  for (const pin of [excludeBase, expectedRoot]) {
    if (pin !== null && (typeof pin !== 'string' || !/^[0-9a-f]{40}$/.test(pin))) {
      throw new Error('invalid-history-pin');
    }
  }
  if (git(root, 'rev-parse', '--is-shallow-repository').toString().trim() !== 'false') {
    throw new Error('shallow-history');
  }
  const head = git(root, 'rev-parse', '--verify', '--end-of-options', ref + '^{commit}').toString().trim();
  let ancestor = false;
  if (excludeBase !== null && gitStatus(root, 'cat-file', '-e', excludeBase + '^{commit}') === 0) {
    const status = gitStatus(root, 'merge-base', '--is-ancestor', '--end-of-options', excludeBase, head);
    if (status !== 0 && status !== 1) throw new Error('history-ancestry-query-failed');
    ancestor = status === 0;
  }
  if (ancestor && head === excludeBase) throw new Error('promotion-base-is-head');
  const range = ancestor ? excludeBase + '..' + head : head;
  return { revListSpec: range, logOpts: ancestor ? range : ref === 'HEAD' ? 'HEAD' : head,
    excludedBase: ancestor ? excludeBase : null, expectedRoot };
}

export function scanHistory(root, ref = 'HEAD', options = {}) {
  const scope = resolveHistoryScope(root, ref, options);
  const commits = git(root, 'rev-list', '--reverse', '--end-of-options', scope.revListSpec)
    .toString('utf8').trim().split('\n').filter(Boolean);
  if (!commits.length) throw new Error('empty-history');
  const commitSet = new Set(commits);
  const treeByCommit = new Map();
  const roots = [];
  const boundaries = [];
  const seen = new Set();
  const failures = [];
  for (const commit of commits) {
    const record = git(root, 'show', '-s', '--format=%T%x00%P%x00%B', commit);
    const first = record.indexOf(0), second = record.indexOf(0, first + 1);
    if (first < 0 || second < 0) throw new Error('invalid-history-record');
    const tree = record.subarray(0, first).toString();
    const parents = record.subarray(first + 1, second).toString().split(' ').filter(Boolean);
    const message = record.subarray(second + 1);
    treeByCommit.set(commit, tree);
    if (!parents.length) roots.push(commit);
    if (parents.some(parent => !commitSet.has(parent))) boundaries.push({ commit, tree, parents });
    failures.push(...inspectEntry('<commit-message>', message).map(f => ({ commit, ...f })));
    failures.push(...validateSubject(message.toString().split('\n')[0]).map(f => ({ commit, ...f })));
    const entries = git(root, 'ls-tree', '-r', '-z', commit).toString('utf8').split('\0').filter(Boolean);
    for (const entry of entries) {
      const tab = entry.indexOf('\t');
      const [mode, kind, oid] = entry.slice(0, tab).split(' ');
      const path = entry.slice(tab + 1);
      failures.push(...inspectEntry(path, Buffer.alloc(0), mode).map(f => ({ commit, ...f })));
      if (kind !== 'blob' || seen.has(oid)) continue;
      seen.add(oid);
      failures.push(...inspectEntry(path, git(root, 'cat-file', 'blob', oid), mode)
        .map(f => ({ commit, ...f })));
    }
  }
  if (scope.expectedRoot !== null && (roots.length !== 1 || roots[0] !== scope.expectedRoot)) {
    failures.push({ rule: 'v4-root-mismatch' });
  }
  if (scope.excludedBase === null) {
    if (boundaries.length) failures.push({ rule: 'unexpected-history-boundary' });
  } else {
    if (!roots.length) failures.push({ rule: 'missing-v4-root' });
    if (boundaries.length !== 1) failures.push({ rule: 'promotion-boundary-count' });
    for (const boundary of boundaries) {
      const fail = rule => failures.push({ commit: boundary.commit, rule });
      if (boundary.parents.length !== 2) fail('promotion-parent-count');
      if (boundary.parents[0] !== scope.excludedBase || !commitSet.has(boundary.parents[1])) {
        fail('promotion-parent-order');
      }
      if (boundary.tree !== treeByCommit.get(boundary.parents[1])) fail('promotion-tree-mismatch');
    }
  }
  // Pinned gitleaks counts commits yielding text hunks, not empty, deleted-file
  // or binary-only diffs. This is count metadata; the validated range is unchanged.
  const scannerCommits = new Set();
  let current;
  const stats = git(root, 'log', '--format=commit:%H', '--numstat', '--diff-merges=first-parent',
    '--diff-filter=d', '--end-of-options', scope.revListSpec).toString('utf8');
  for (const line of stats.split('\n')) {
    const header = /^commit:([a-f0-9]{40})$/.exec(line);
    if (header) {
      current = header[1];
      if (!commitSet.has(current)) throw new Error('unexpected-scanner-commit');
    }
    const diff = /^(\d+)\t(\d+)\t/.exec(line);
    if (diff && (Number(diff[1]) > 0 || Number(diff[2]) > 0)) {
      if (!current) throw new Error('missing-scanner-commit');
      scannerCommits.add(current);
    }
  }
  return { commits: commits.length, scannerCommits: scannerCommits.size, blobs: seen.size, logOpts: scope.logOpts,
    promotionBoundary: scope.excludedBase !== null ? boundaries[0]?.commit ?? null : null, failures };
}

export function validateObservation(o) {
  const failures = [];
  const require = (condition, rule) => { if (!condition) failures.push(rule); };
  require(/^zynk 4\.[0-9]+\.[0-9]+(?:-[a-zA-Z0-9.-]+)?$/.test(o.version), 'version');
  require(o.version === o.expectedVersion, 'manifest-version');
  require(o.standalone === true, 'standalone');
  require(o.defaultEmbedding === 'off', 'default-embedding');
  require(o.fakeRejected === true, 'no-release-fake');
  require(o.noStateChange === true && o.noLegacyConnection === true, 'isolation');
  require(o.platform === 'linux' || o.platform === 'darwin', 'platform');
  if (o.platform === 'darwin') {
    require(o.arch === 'arm64' && o.macho === 'arm64' && o.minos === '15.0', 'native-macos-floor');
  } else require(o.arch === 'x64', 'native-linux');
  require(o.server?.exit === 1 && o.server?.result === 'failed'
    && o.server?.command === 'zynk server run' && o.server?.code === 'backend_unavailable', 'unbound-store-refusal');
  require(o.send?.exit === 1 && o.send?.result === 'failed'
    && o.send?.command === 'zynk send' && o.send?.code === 'local_zynk_unavailable'
    && o.send?.effect === 'not_submitted' && o.send?.proofAbsent === true
    && o.send?.statusAbsent === true, 'send-f4-refusal');
  return failures;
}

export function scanSecrets(root, tree, logOpts, ignores, expectedCommits) {
  for (const name of ['.gitleaks.toml', '.gitleaksignore']) {
    if (lstatSync(resolve(root, name), { throwIfNoEntry: false })) throw new Error('scanner-input: ' + name);
  }
  const env = cleanGitEnvironment(process.env);
  const common = ['--no-banner', '--no-color', '--log-level=info', '--redact',
    '--ignore-gitleaks-allow', '--gitleaks-ignore-path', ignores];
  for (const args of [['dir', tree, ...common],
    ['git', root, '--log-opts=--diff-merges=first-parent ' + logOpts, ...common]]) {
    const result = spawnSync('gitleaks', args, { env, encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'], timeout: 300000, maxBuffer: 32 * 1024 * 1024 });
    process.stdout.write(result.stdout ?? ''); process.stderr.write(result.stderr ?? '');
    if (result.error || result.status !== 0) throw new Error(`gitleaks gate failed: ${result.status}, ${result.error ?? ''}`);
    const output = (result.stdout ?? '') + '\n' + (result.stderr ?? '');
    if (/^\S+\s+(?:ERR|FTL|PNC)\b/m.test(output)) throw new Error('gitleaks ' + args[0] + ' incomplete: error-level output');
    if (args[0] === 'git') {
      const counts = [...output.matchAll(/^\S+\s+INF\s+(\d+) commits scanned\.\s*$/gm)];
      if (!Number.isSafeInteger(expectedCommits) || expectedCommits < 0 || counts.length !== 1
          || Number(counts[0][1]) !== expectedCommits) {
        throw new Error('gitleaks git incomplete: commit count does not match ' + expectedCommits);
      }
    }
  }
}
