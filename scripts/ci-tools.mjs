import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

if (process.env.CI !== 'true' || !process.env.RUNNER_TEMP) throw new Error('hosted-runner setup only');
const parent = realpathSync(process.env.RUNNER_TEMP);
const destination = join(parent, 'zynk-tools');
mkdirSync(destination, { recursive: true, mode: 0o700 });
const mac = process.platform === 'darwin' && process.arch === 'arm64';
if (!mac && !(process.platform === 'linux' && process.arch === 'x64')) throw new Error('unsupported author runner');
// Official release checksums, not an unchecked latest download.
const packages = mac ? [
  ['just', 'https://github.com/casey/just/releases/download/1.59.0/just-1.59.0-aarch64-apple-darwin.tar.gz', '6574cea774ed4cae12e24b6aa11857de33e80dab4667cf628fd5840df96a2a9d'],
  ['gitleaks', 'https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_darwin_arm64.tar.gz', 'b40ab0ae55c505963e365f271a8d3846efbc170aa17f2607f13df610a9aeb6a5'],
  ['cargo-nextest', 'https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.146/cargo-nextest-0.9.146-universal-apple-darwin.tar.gz', '39785160b3c2f6ed9a765049cf4fa79f3b39aa02eb7598a5a0e2a1a0b9ffb9a8'],
] : [
  ['just', 'https://github.com/casey/just/releases/download/1.59.0/just-1.59.0-x86_64-unknown-linux-musl.tar.gz', '409044617b6f06517c1035e55ca38c8c856ff8b650e41bc2aa1ef82d5903a23e'],
  ['gitleaks', 'https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_x64.tar.gz', '551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb'],
  ['cargo-nextest', 'https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.146/cargo-nextest-0.9.146-x86_64-unknown-linux-gnu.tar.gz', '682c21b777c333e96fd532e114d3a5a894e0729ab88d94c0a9f20f8419695428'],
];
const temp = mkdtempSync(join(parent, 'tool-download-'));
try {
  for (const [name, url, expected] of packages) {
    const response = await fetch(url, { signal: AbortSignal.timeout(30000) });
    if (!response.ok) throw new Error(`${name}: HTTP ${response.status}`);
    const chunks = []; let size = 0;
    for await (const chunk of response.body) {
      size += chunk.length;
      if (size > 20 * 1024 * 1024) throw new Error(`${name}: archive exceeds 20 MiB`);
      chunks.push(chunk);
    }
    const bytes = Buffer.concat(chunks);
    if (createHash('sha256').update(bytes).digest('hex') !== expected) throw new Error(`${name}: checksum mismatch`);
    const archive = join(temp, name + '.tgz');
    writeFileSync(archive, bytes, { flag: 'wx', mode: 0o600 });
    const result = spawnSync('tar', ['-xzf', archive, '-C', destination, name], { stdio: 'inherit', timeout: 30000 });
    if (result.error || result.status !== 0) throw new Error(`${name}: extraction failed`);
    console.log(`${name}: verified ${expected}`);
  }
} finally { rmSync(temp, { recursive: true, force: true }); }
