import { randomUUID } from 'node:crypto';
import { openClaudeTool } from './claude-mcp.js';
import { evidenceItem } from './evidence.js';
import { parseReviewArguments, PR_REVIEW_INSTRUCTIONS, PR_REVIEW_TOOL } from './github-review.js';
import type { RunRequest } from './runtime-contract.js';

const serverName = 'namo_review';
export const CLAUDE_REVIEW_TOOL = `mcp__${serverName}__${PR_REVIEW_TOOL.name}`;

export function explicitReviewUrl(text: string): string | undefined {
  const urls = new Set<string>();
  for (const match of text.matchAll(/https:\/\/github\.com\/[A-Za-z0-9-]+\/[A-Za-z0-9_.-]+\/pull\/[0-9]+(?=$|[\s/<>()[\]`.,!?;，。；、：！？])/g)) {
    const url = match[0];
    try { parseReviewArguments({ url }); urls.add(url); } catch { /* Ignore invalid targets. */ }
  }
  if (urls.size !== 1) return;
  const url = urls.values().next().value!;
  if (/\breview\b|审查|评审|审阅|审一下|看看|看一下|分析/iu.test(text.replaceAll(url, ''))) return url;
}

export async function openClaudeReview(dataDir: string, url: string, run: RunRequest) {
  const review = run.onReview;
  if (!review) throw Error('github_review_unavailable');
  parseReviewArguments({ url });
  let successes = 0;
  const readReview = async (args: unknown, signal: AbortSignal) => {
    if (!args || typeof args !== 'object' || !('url' in args) || args.url !== url) throw Error('github_review_target_mismatch');
    const evidence = evidenceItem({ id: randomUUID(), type: 'dynamicToolCall', tool: 'read_pull_request', status: 'inProgress' });
    if (evidence) run.onEvidence?.(evidence);
    try {
      const result = await review(args, signal);
      if (signal.aborted) throw Error('github_review_unavailable');
      if (evidence) run.onEvidence?.({ ...evidence, status: 'completed' });
      successes++;
      return result;
    } catch (error) {
      if (evidence && !signal.aborted) run.onEvidence?.({ ...evidence, status: 'failed' });
      throw error;
    }
  };
  const bridge = await openClaudeTool(dataDir, run.signal, {
    serverName, tools: [{ tool: PR_REVIEW_TOOL, callLimit: 300, run: readReview,
      unavailable: 'github_review_unavailable', errorPrefix: 'github_' }],
  });
  const instructions = `${PR_REVIEW_INSTRUCTIONS.replaceAll(PR_REVIEW_TOOL.name, CLAUDE_REVIEW_TOOL)}\n本轮允许读取的 PR 是 ${url}。本轮只在飞书提供审查结果。`;
  return { ...bridge, instructions, ready: () => successes > 0 };
}
