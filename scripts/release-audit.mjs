import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, lstatSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { isAbsolute, join, normalize } from 'node:path';
import { pathToFileURL } from 'node:url';
import { validateObservation } from './policy.mjs';

export function run(binary, args, options) {
  return new Promise((resolve, reject) => {
    const child = spawn(binary, args, { ...options, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '', stderr = '', size = 0, failure;
    const stop = reason => { failure ??= new Error(reason); child.kill('SIGKILL'); };
    const timer = setTimeout(() => stop('artifact command exceeded 5 s'), 5000);
    for (const [stream, append] of [[child.stdout, text => { stdout += text; }], [child.stderr, text => { stderr += text; }]]) {
      stream.on('data', bytes => {
        size += bytes.length;
        if (size > 1024 * 1024) stop('artifact command exceeded output cap');
        else append(bytes.toString('utf8'));
      });
    }
    child.on('error', error => { clearTimeout(timer); reject(error); });
    child.on('close', (code, signal) => {
      clearTimeout(timer);
      if (failure) reject(failure);
      else resolve({ exit: code, signal, stdout, stderr });
    });
  });
}

function snapshot(root) {
  const rows = [];
  function walk(path) {
    const stat = lstatSync(path);
    rows.push([path.slice(root.length), stat.mode,
      stat.isFile() ? createHash('sha256').update(readFileSync(path)).digest('hex') : stat.isDirectory() ? 'dir' : 'other']);
    if (stat.isDirectory()) for (const name of readdirSync(path).sort()) walk(join(path, name));
  }
  walk(root);
  return JSON.stringify(rows);
}

const forbiddenDependency = /(?:libsqlite|onnxruntime|target\/|cargo\/)/i;
function systemLibrary(path, roots) {
  return roots.some(root => path.startsWith(root)) && normalize(path) === path
    && !path.endsWith('/') && !forbiddenDependency.test(path);
}

function standaloneDependencies(platform, binary, { exit, stdout }) {
  if (exit !== 0) return false;
  const lines = stdout.trimEnd().split(/\r?\n/);
  if (platform === 'darwin') {
    // otool labels the dependency list with the executable, not a library.
    if (lines.shift() !== `${binary}:` || lines.length === 0) return false;
    return lines.every(line => {
      const row = line.match(/^[ \t]+(.+) \(compatibility version [\d.]+, current version [\d.]+(?:, [^()]*)?\)$/);
      return row !== null && systemLibrary(row[1], ['/usr/lib/', '/System/Library/']);
    });
  }
  if (platform !== 'linux') return false;
  return lines.every(line => {
    const row = line.trim().match(/^(?:(\S+)[ \t]+=>[ \t]+)?(\S+)[ \t]+\(0x[\da-f]+\)$/i);
    if (row === null) return false;
    const [, name, path] = row;
    if (name === undefined && path === 'linux-vdso.so.1') return true;
    return !forbiddenDependency.test(name ?? '')
      && systemLibrary(path, ['/lib/', '/lib64/', '/usr/lib/', '/usr/lib64/']);
  });
}

export async function observeArtifact(binary, expectedVersion, execute = run, platform = process.platform) {
  if (!isAbsolute(binary)) throw new Error('artifact must be an absolute path');
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'za-')));
  const socket = join(root, 'legacy.sock');
  let connections = 0;
  const listener = createServer(stream => { connections++; stream.destroy(); });
  await new Promise((resolve, reject) => { listener.once('error', reject); listener.listen(socket, resolve); });
  try {
    const config = join(root, 'config.toml');
    const sentinel = join(root, 'legacy.db');
    writeFileSync(sentinel, 'owned legacy sentinel');
    const env = { PATH: '/usr/bin:/bin', HOME: root, TMPDIR: root, XDG_CONFIG_HOME: root,
      XDG_STATE_HOME: root, XDG_RUNTIME_DIR: root, ZYNK_V4_CONFIG: config,
      ZYNK_V4_STATE: join(root, 'state'), ZYNK_V4_SOCKET: join(root, 'api.sock'),
      ZYNK_SOCKET_PATH: socket, ZYNK_HOME: root, ZYNK_SQLITE_HOME: sentinel,
      ZYNK_CLIENT_SOCKET_PATH: socket, ZYNK_ENV: '1', ZYNK_PANE_ID: 'foreign-pane' };
    let noStateChange = true;
    const invoke = async args => {
      const before = snapshot(root);
      const result = await execute(binary, args, { cwd: root, env });
      noStateChange &&= snapshot(root) === before;
      return result;
    };
    const json = result => {
      if (result.signal || result.stderr || result.stdout.trim().split('\n').length !== 1) throw new Error('not one complete F4 envelope');
      return { ...JSON.parse(result.stdout), exit: result.exit };
    };
    const version = await invoke(['--version']);
    const defaults = await invoke(['--default-config']);
    if (version.exit !== 0 || defaults.exit !== 0) throw new Error('static command failed');
    writeFileSync(config, defaults.stdout, { mode: 0o600 });
    const valid = json(await invoke(['config', 'check']));
    if (valid.result !== 'ok' || valid.exit !== 0) throw new Error('default config is not valid');
    const server = json(await invoke(['server', 'run']));
    const sent = json(await invoke(['send', 'host/rex/block', '--', 'owned audit body']));
    const usage = await invoke(['send', 'host/rex/block', '--request-id', 'literal', '--', 'body']);
    if (usage.exit !== 2 || usage.stdout || !usage.stderr.includes('Usage:')) throw new Error('unframed ID is not a usage refusal');
    let fakeRejected = true;
    for (const text of ["[backend]\nname='fake'\n", "[retrieval]\nembedding='fake'\n"]) {
      writeFileSync(config, text);
      const result = json(await invoke(['config', 'check']));
      fakeRejected &&= result.exit === 1 && result.result === 'failed' && result.code === 'config_invalid';
    }
    for (const args of [['__fake'], ['server', 'run', '--fake']]) {
      const result = await invoke(args);
      fakeRejected &&= result.exit === 2 && !result.stdout && result.stderr.includes('Usage:');
    }
    const o = { platform, arch: process.arch, version: version.stdout.trim(), expectedVersion,
      defaultEmbedding: /^embedding = "off"$/m.test(defaults.stdout) ? 'off' : 'unexpected',
      fakeRejected, noStateChange, noLegacyConnection: connections === 0, server,
      send: { ...sent, code: sent.error?.code, effect: sent.error?.context?.effect,
        proofAbsent: !('proof' in sent), statusAbsent: !('delivery_status' in sent) && !('submitted_at' in sent) } };
    const file = await execute('/usr/bin/file', ['-b', binary], { cwd: root, env });
    if (file.exit !== 0) throw new Error('missing binary format evidence');
    const tool = platform === 'darwin' ? '/usr/bin/otool' : '/usr/bin/ldd';
    const dependency = await execute(tool, platform === 'darwin' ? ['-L', binary] : [binary], { cwd: root, env });
    o.dependency = { tool, ...dependency };
    o.standalone = standaloneDependencies(platform, binary, dependency);
    if (platform === 'darwin') {
      const build = await execute('/usr/bin/vtool', ['-show-build', binary], { cwd: root, env });
      if (build.exit !== 0) throw new Error('missing Mach-O build version');
      o.macho = /Mach-O 64-bit executable arm64/.test(file.stdout) ? 'arm64' : null;
      o.minos = build.stdout.match(/\bminos\s+(\d+\.\d+)/)?.[1];
    } else o.standalone &&= /ELF 64-bit.*x86-64/.test(file.stdout);
    return o;
  } finally {
    await new Promise((resolve, reject) => listener.close(error => error ? reject(error) : resolve()));
    rmSync(root, { recursive: true, force: true });
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const binary = process.argv[2];
  if (!binary || !existsSync(binary)) throw new Error('usage: node scripts/release-audit.mjs ABSOLUTE_ARTIFACT');
  const metadata = await run('cargo', ['metadata', '--no-deps', '--locked', '--offline', '--format-version=1'], { cwd: process.cwd(), env: process.env });
  if (metadata.exit !== 0) throw new Error(metadata.stderr);
  const expected = JSON.parse(metadata.stdout).packages.find(p => p.name === 'zynk').version;
  const observation = await observeArtifact(realpathSync(binary), 'zynk ' + expected);
  const failures = validateObservation(observation);
  console.log(JSON.stringify({ artifact_sha256: createHash('sha256').update(readFileSync(binary)).digest('hex'),
    scope: 'Release refusal/isolation with no Rex or bound store; not native authority', observation, failures }, null, 2));
  if (failures.length) process.exitCode = 1;
}
