import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { createConnection } from 'node:net';
import test from 'node:test';
import { observeArtifact } from './release-audit.mjs';
import { validateObservation } from './policy.mjs';

const version = 'zynk 4.0.0-dev.0';
const response = (value, exit = 1) => ({ exit, signal: null, stdout: JSON.stringify(value) + '\n', stderr: '' });
const usage = () => ({ exit: 2, signal: null, stdout: '', stderr: 'Usage: zynk' });
function fixture(change = () => {}) {
  return async (binary, args, options) => {
    const key = args.join(' ');
    await change(binary, key, options);
    if (binary === '/usr/bin/file') return { exit: 0, stdout: process.platform === 'darwin' ? 'Mach-O 64-bit executable arm64' : 'ELF 64-bit LSB pie executable, x86-64' };
    if (binary === '/usr/bin/ldd' || binary === '/usr/bin/otool') return { exit: 0, stdout: '/usr/lib/system-library' };
    if (binary === '/usr/bin/vtool') return { exit: 0, stdout: 'minos 15.0' };
    if (key === '--version') return { exit: 0, stdout: version + '\n' };
    if (key === '--default-config') return { exit: 0, stdout: 'instance = "default"\n[retrieval]\nembedding = "off"\n' };
    if (key === 'config check') {
      return readFileSync(options.env.ZYNK_V4_CONFIG, 'utf8').includes('fake')
        ? response({ result: 'failed', code: 'config_invalid' }) : response({ result: 'ok' }, 0);
    }
    if (key === 'server run') return response({ result: 'failed', command: 'zynk server run', code: 'backend_unsupported' });
    if (key.includes('--request-id') || key.startsWith('__') || key.includes('--fake')) return usage();
    return response({ result: 'failed', command: 'zynk send', error: { code: 'local_zynk_unavailable', context: { effect: 'not_submitted' } } });
  };
}

test('artifact observer measures owned state instead of reporting a fixture as release evidence', async () => {
  const observed = await observeArtifact('/owned/fixture', version, fixture());
  assert.deepEqual(validateObservation(observed), []);
});

test('artifact observer detects state mutation', async () => {
  const observed = await observeArtifact('/owned/fixture', version, fixture((_binary, key, { cwd }) => {
    if (key.startsWith('send ')) writeFileSync(cwd + '/legacy.db', 'changed by a faulty artifact');
  }));
  assert.equal(observed.noStateChange, false);
  assert.ok(validateObservation(observed).includes('isolation'));
});

test('artifact observer detects an attempted legacy connection', async () => {
  const observed = await observeArtifact('/owned/fixture', version, fixture(async (_binary, key, { env }) => {
    if (key === 'server run') await new Promise((resolve, reject) => {
      const socket = createConnection(env.ZYNK_SOCKET_PATH);
      socket.once('connect', () => socket.end());
      socket.once('close', resolve); socket.once('error', reject);
    });
  }));
  assert.equal(observed.noLegacyConnection, false);
  assert.ok(validateObservation(observed).includes('isolation'));
});

test('artifact observer refuses incomplete F4 and missing native evidence', async () => {
  for (const broken of ['server', 'platform']) {
    const good = fixture();
    await assert.rejects(observeArtifact('/owned/fixture', version, (binary, args, options) => {
      if (broken === 'server' && args.join(' ') === 'server run') return { exit: 1, stdout: '{}\n{}\n', stderr: '' };
      if (broken === 'platform' && binary === '/usr/bin/file') return { exit: 127, stdout: '' };
      return good(binary, args, options);
    }));
  }
});
