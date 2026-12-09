import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { createConnection } from 'node:net';
import test from 'node:test';
import { observeArtifact } from './release-audit.mjs';
import { validateObservation } from './policy.mjs';

const version = 'zynk 4.0.0-dev.0';
const response = (value, exit = 1) => ({ exit, signal: null, stdout: JSON.stringify(value) + '\n', stderr: '' });
const usage = () => ({ exit: 2, signal: null, stdout: '', stderr: 'Usage: zynk' });
const dependencyReport = stdout => ({ exit: 0, signal: null, stdout, stderr: '' });
// Recorded with otool -L; only the private executable path is replaced.
const macLibraries = '\t/usr/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)\n'
  + '\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1351.0.0)\n';
const macReport = binary => `${binary}:\n${macLibraries}`;
const linuxReport = '\tlinux-vdso.so.1 (0x00007fbbb7a61000)\n'
  + '\tlibgcc_s.so.1 => /lib64/libgcc_s.so.1 (0x00007fbbb7811000)\n'
  + '\tlibm.so.6 => /lib64/libm.so.6 (0x00007fbbb76f5000)\n'
  + '\tlibc.so.6 => /lib64/libc.so.6 (0x00007fbbb74f7000)\n'
  + '\t/lib64/ld-linux-x86-64.so.2 (0x00007fbbb7a63000)\n';

function fixture(change = () => {}, { platform = process.platform, dependency } = {}) {
  return async (binary, args, options) => {
    const key = args.join(' ');
    await change(binary, key, options);
    if (binary === '/usr/bin/file') return { exit: 0, stdout: platform === 'darwin' ? 'Mach-O 64-bit executable arm64' : 'ELF 64-bit LSB pie executable, x86-64' };
    if (binary === '/usr/bin/otool') return dependency ?? dependencyReport(macReport(args[1]));
    if (binary === '/usr/bin/ldd') return dependency ?? dependencyReport(linuxReport);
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

test('artifact observer ignores target/ in the recorded otool executable header, not the libraries', async () => {
  const binary = '/build/zynk-product-target/release/zynk';
  const dependency = dependencyReport(macReport(binary));
  const observed = await observeArtifact(binary, version, fixture(undefined, { platform: 'darwin', dependency }), 'darwin');
  assert.equal(observed.standalone, true);
  assert.deepEqual(observed.dependency, { tool: '/usr/bin/otool', ...dependency });
});

for (const platform of ['darwin', 'linux']) {
  test(`artifact observer refuses non-system ${platform} libraries`, async () => {
    const binary = '/owned/fixture';
    const stdout = platform === 'darwin'
      ? macReport(binary) + '\t/opt/vendor/libplugin.dylib (compatibility version 1.0.0, current version 1.0.0)\n'
      : linuxReport + '\tlibplugin.so => /opt/vendor/libplugin.so (0x1234)\n';
    const dependency = dependencyReport(stdout);
    const observed = await observeArtifact(binary, version, fixture(undefined, { platform, dependency }), platform);
    assert.equal(observed.standalone, false);
  });
}

test('artifact observer refuses incomplete or forbidden dependency reports', async () => {
  const binary = '/owned/fixture';
  const cases = [
    ['darwin', dependencyReport(macLibraries)],
    ['darwin', dependencyReport(macReport(binary).replace('/usr/lib/libiconv', '/usr/lib/target/libiconv'))],
    ['linux', dependencyReport(linuxReport + '\tlibmissing.so => not found\n')],
    ['linux', dependencyReport(linuxReport + '\tlibsqlite3.so => /usr/lib64/libsqlite3.so (0x1234)\n')],
    ['linux', { ...dependencyReport(linuxReport), exit: 1, stderr: 'ldd failed\n' }],
  ];
  for (const [platform, dependency] of cases) {
    const observed = await observeArtifact(binary, version, fixture(undefined, { platform, dependency }), platform);
    assert.equal(observed.standalone, false, [platform, dependency.stdout]);
  }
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
