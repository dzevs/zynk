import { spawnSync } from 'node:child_process';
import { isAbsolute } from 'node:path';
import { pathToFileURL } from 'node:url';
import { cleanGitEnvironment } from './git-env.mjs';

export function runHookCommand(binary, args, options = {}) {
  return spawnSync(binary, args, { ...options, env: cleanGitEnvironment(options.env ?? process.env),
    stdio: 'inherit', timeout: 300000 });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [hook, file] = process.argv.slice(2);
  const commands = hook === 'pre-commit'
    ? [['just', ['check']], ['just', ['gate']]]
    : hook === 'commit-msg' && file ? [[process.execPath, ['scripts/gate.mjs', '--commit-message', file]]] : null;
  if (!commands) throw new Error('pre-commit or commit-msg FILE required');
  if (hook === 'pre-commit' && !isAbsolute(process.env.CARGO_TARGET_DIR ?? '')) {
    throw new Error('set an absolute isolated CARGO_TARGET_DIR');
  }
  for (const [binary, args] of commands) {
    const result = runHookCommand(binary, args);
    if (result.error || result.status !== 0) {
      process.exitCode = result.status ?? 1;
      break;
    }
  }
}
