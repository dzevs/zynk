import { spawnSync } from 'node:child_process';

const filters = ['cli::', 'core::', 'store::', 'service::tests::peers::'];
for (const filter of filters) {
  const list = spawnSync('cargo', ['test', '--lib', '--locked', '--offline', filter, '--', '--list'],
    { encoding: 'utf8', timeout: 300000, maxBuffer: 8 * 1024 * 1024 });
  if (list.error || list.status !== 0 || !list.stdout.split('\n').some(line => line.endsWith(': test'))) {
    throw new Error(`${filter}: no proven parity selection or compile failed\n${list.stderr}`);
  }
  console.log(`Additional parity subset: ${filter}`);
  const result = spawnSync('cargo', ['nextest', 'run', '--lib', '--locked', '--offline', '--retries', '0', '--no-fail-fast', '--no-tests', 'fail', filter],
    { stdio: 'inherit', timeout: 300000 });
  if (result.error || result.status !== 0) throw new Error(`${filter}: parity failed`);
}
