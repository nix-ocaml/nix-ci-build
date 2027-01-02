export const LOG_BYTES = 128 * 1024;
export const LOG_PATH = /^\/nix\/store\/[0-9a-df-np-sv-z]{32}-[a-zA-Z0-9+._?=-]{1,211}\.drv$/;

export function allowLogs(env, event) {
  if (!env.GITHUB_ACTIONS) return true;
  if (env.GITHUB_EVENT_NAME === 'pull_request') {
    return Boolean(env.GITHUB_REPOSITORY_ID && event?.pull_request?.head?.repo?.id
      && String(event.pull_request.head.repo.id) === env.GITHUB_REPOSITORY_ID);
  }
  return ['push', 'workflow_dispatch', 'schedule'].includes(env.GITHUB_EVENT_NAME);
}
