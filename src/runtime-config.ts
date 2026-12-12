import { readFileSync } from 'node:fs';
import type { Config } from './config.js';
import { claudeGatewaySecrets } from './agent-registry.js';
import { digest } from './paths.js';
import { codexEnvironment } from './safety.js';
import { hostExecutionEligible } from './access.js';
import type { Incoming } from './store.js';

export function runtimeSecrets(config: Config): string[] {
  return [config.feishu.appSecret, config.github?.token ?? '', ...(config.mcpConnections ?? []).map(c => c.token), ...claudeGatewaySecrets(config.agents)];
}

/** Resolve host credentials without inheriting ambient model-provider configuration. */
export function workerEnvironment(config: Config, message?: Incoming): NodeJS.ProcessEnv {
  const raw = JSON.parse(readFileSync(config.file, 'utf8'));
  const env = message && hostExecutionEligible(config,message) ? {...process.env} : codexEnvironment(config.codex.home);
  for (const name of [raw.feishu?.appSecret ? undefined : raw.feishu?.appSecretEnv ?? 'FEISHU_APP_SECRET', config.github?.tokenEnv, raw.github?.tokenEnv]) {
    if (typeof name === 'string' && Object.hasOwn(process.env, name)) env[name] = process.env[name];
  }
  return env;
}

/** Only the parent-owned pipe is accepted; snapshots never enter argv, logs or persistent storage. */
export async function readWorkerSnapshot(): Promise<string> {
  const chunks: Buffer[] = []; let bytes = 0;
  for await (const chunk of process.stdin) {
    const buffer = Buffer.from(chunk); bytes += buffer.length;
    if (bytes > 1_048_576) throw new Error('worker_snapshot_too_large');
    chunks.push(buffer);
  }
  return Buffer.concat(chunks).toString('utf8');
}

/** Presentation and execution defaults apply after the accepted queue drains. Revocation is immediate. */
export function authorizationRevision(c: Config): string {
  const { token: _token, tokenEnv: _env, ...github } = c.github ?? {};
  return digest(JSON.stringify({
    appId: c.feishu.appId, domain: c.feishu.domain, access: c.feishu.access,
    users: c.feishu.allowedUserIds, chats: c.feishu.allowedChatIds,
    hostExecution: c.hostExecution,
    directories:c.codex.directories,
    sandbox: c.codex.sandbox, network: c.codex.networkAccess, commits: c.codex.allowLocalCommits,
    // MCP has its own call and delivery authorization checks. Including all
    // connections here aborts unrelated work when an unrelated connection changes.
    read: c.codex.readPaths, deny: c.codex.denyPaths, github,
  }));
}
