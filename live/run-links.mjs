// Keep the collector's opaque run keys out of GitHub deep links. Local runs
// can have arbitrary IDs, so use a single encoded segment for those.
const githubKey = /^github:([a-z0-9-]+\/(?!\.{1,2}:)[a-z0-9._-]+):([1-9]\d*):([1-9]\d*)$/i;
const githubPath = /^\/([a-z0-9-]+\/(?!\.{1,2}\/)[a-z0-9._-]+)\/runs\/([1-9]\d*)\/attempts\/([1-9]\d*)\/?$/i;

export function runPath(key) {
  const match = githubKey.exec(key);
  if (!match) return `/runs/${encodeURIComponent(key)}`;
  const [, repository, id, attempt] = match;
  return `/${repository.toLowerCase()}/runs/${id}/attempts/${attempt}`;
}

export function runKeyFromPath(pathname) {
  const match = githubPath.exec(pathname);
  if (match) return `github:${match[1].toLowerCase()}:${match[2]}:${match[3]}`;
  const local = /^\/runs\/([^/]+)$/.exec(pathname);
  if (!local) return null;
  try {
    const key = decodeURIComponent(local[1]);
    return githubKey.test(key) ? null : key;
  } catch { return null; }
}

export function isRunRepository(key, repository) {
  const match = githubKey.exec(key);
  return !!match && match[1].toLowerCase() === repository?.toLowerCase();
}
