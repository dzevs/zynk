export function cleanGitEnvironment(env) {
  return { ...Object.fromEntries(Object.entries(env).filter(([key]) => !key.startsWith('GIT_')
    && !['GITLEAKS_CONFIG', 'GITLEAKS_CONFIG_TOML'].includes(key))), GIT_NO_REPLACE_OBJECTS: '1' };
}
