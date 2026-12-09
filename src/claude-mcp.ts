import { randomBytes, timingSafeEqual } from 'node:crypto';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer, type IncomingMessage } from 'node:http';
import { join } from 'node:path';
import type { CallToolResult, Tool } from '@modelcontextprotocol/sdk/types.js';

async function readBody(request: IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    if (size > 65_536) throw Error('claude_mcp_request_too_large');
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString('utf8'));
}

export interface ClaudeHostTool {
  tool: Pick<Tool, 'name' | 'description' | 'inputSchema'>;
  callLimit: number;
  run: (args: Record<string, unknown> | undefined, signal: AbortSignal) => Promise<unknown>;
  unavailable: string;
  errorPrefix: 'mcp_' | 'github_' | 'git_push_' | 'schedule_' | 'control_' | 'browser_';
}

/** Serves one or more host tools to a Claude run over an authenticated loopback MCP server. */
export async function openClaudeTool(dataDir: string, runSignal: AbortSignal, options: { serverName: string; tools: ClaudeHostTool[] }) {
  const { serverName, tools } = options;
  if (!tools.length || new Set(tools.map(item => item.tool.name)).size !== tools.length) throw Error('claude_mcp_unavailable');
  const [{ Server }, { StreamableHTTPServerTransport }, { CallToolRequestSchema, ListToolsRequestSchema }] = await Promise.all([
    import('@modelcontextprotocol/sdk/server/index.js'), import('@modelcontextprotocol/sdk/server/streamableHttp.js'),
    import('@modelcontextprotocol/sdk/types.js'),
  ]);
  const directory = await mkdtemp(join(dataDir, '.claude-mcp-'));
  const configFile = join(directory, 'mcp.json');
  const token = randomBytes(32).toString('hex'), authorization = Buffer.from(`Bearer ${token}`);
  const lifetime = new AbortController(), signal = AbortSignal.any([runSignal, lifetime.signal]);
  let active = false, port: number;
  const counts = new Map<string, number>();

  const call = async (requestedTool: string, args: Record<string, unknown> | undefined): Promise<CallToolResult> => {
    const entry = tools.find(item => item.tool.name === requestedTool);
    const unavailable = entry?.unavailable ?? tools[0].unavailable;
    try {
      const count = (counts.get(requestedTool) ?? 0) + 1;
      if (!entry || signal.aborted || active || count > entry.callLimit) throw Error(unavailable);
      counts.set(requestedTool, count);
      active = true;
      try {
        const result = await entry.run(args, signal);
        if (signal.aborted) throw Error(unavailable);
        return { content: [{ type: 'text', text: JSON.stringify(result) }] };
      } finally { active = false; }
    } catch (error) {
      const code = entry && error instanceof Error && error.message.startsWith(entry.errorPrefix)
        && /^[a-z_]+$/.test(error.message) ? error.message : unavailable;
      return { isError: true, content: [{ type: 'text', text: JSON.stringify({ error: code }) }] };
    }
  };

  const listener = createServer({ requestTimeout: 5000, headersTimeout: 5000, connectionsCheckingInterval: 1000 }, (request, response) => {
    const supplied = Buffer.from(request.headers.authorization ?? '');
    if (signal.aborted || request.url !== '/mcp' || request.headers.origin !== undefined || request.headers.host !== `127.0.0.1:${port}`
      || supplied.length !== authorization.length || !timingSafeEqual(supplied, authorization)) {
      response.writeHead(403).end();
      return;
    }
    if (request.method !== 'POST') { response.writeHead(405).end(); return; }
    void (async () => {
      const body = await readBody(request);
      if (signal.aborted || Array.isArray(body)) { response.writeHead(400).end(); return; }
      const server = new Server({ name: serverName, version: '1' }, { capabilities: { tools: {} } });
      const transport = new StreamableHTTPServerTransport({ enableJsonResponse: true });
      server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: tools.map(({ tool: { name, description, inputSchema } }) => ({ name, description, inputSchema })) }));
      server.setRequestHandler(CallToolRequestSchema, async ({ params }) => call(params.name, params.arguments));
      response.on('close', () => { void server.close().catch(() => {}); });
      await server.connect(transport);
      await transport.handleRequest(request, response, body);
    })().catch(() => { if (!response.headersSent && !response.destroyed) response.writeHead(400).end(); });
  });
  const close = async () => {
    lifetime.abort();
    listener.closeAllConnections();
    if (listener.listening) await new Promise<void>(resolve => listener.close(() => resolve()));
    await rm(directory, { recursive: true, force: true });
  };
  try {
    await new Promise<void>((resolve, reject) => {
      listener.once('error', reject);
      listener.listen(0, '127.0.0.1', () => { listener.off('error', reject); resolve(); });
    });
    const address = listener.address();
    if (!address || typeof address === 'string') throw Error('claude_mcp_unavailable');
    port = address.port;
    await writeFile(configFile, JSON.stringify({ mcpServers: { [serverName]: { type: 'http',
      url: `http://127.0.0.1:${port}/mcp`, headers: { Authorization: `Bearer ${token}` } } } }), { mode: 0o600, flag: 'wx' });
    return { configFile, close };
  } catch (error) { await close(); throw error; }
}
