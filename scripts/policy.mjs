import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cleanGitEnvironment } from './git-env.mjs';
import { rustDeclarations } from './rust-declarations.mjs';

const privatePaths = [
  'CLAUDE.local.md', '.codex', '.pi', '.local', '.zed', 'backlog', 'website',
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

export function scanHistory(root, ref = 'HEAD') {
  const commits = git(root, 'rev-list', '--reverse', '--end-of-options', ref)
    .toString('utf8').trim().split('\n').filter(Boolean);
  const seen = new Set();
  const failures = [];
  for (const commit of commits) {
    const message = git(root, 'show', '-s', '--format=%B', commit);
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
  return { commits: commits.length, blobs: seen.size, failures };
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
