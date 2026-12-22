#!/data/data/com.termux/files/usr/bin/node
/**
 * mb-bridge — Ultra-lightweight MCP Gateway + Device Control + Thorium CDP Proxy
 * Zero external npm dependencies. Pure Node.js (~18 MB RAM).
 *
 * Endpoints (all protected by Bearer token via Authorization header or ?token=):
 *   POST /mcp/<server>          — MCP Streamable HTTP (JSON-RPC 2.0)
 *   GET  /sse/<server>          — MCP Legacy SSE transport
 *   POST /messages/<sessionId>  — MCP Legacy SSE message endpoint
 *   ALL  /cdp/*                 — HTTP + WebSocket proxy to Thorium CDP (127.0.0.1:9222)
 *   GET  /health                — Public liveness check
 *   GET  /info                  — Authenticated status & endpoints
 *
 * Built-in MCP servers:
 *   - device               (shell_exec, read_file, write_file, list_dir, adb_exec)
 *   - thorium-devtools     (lazy stdio bridge to thorium-devtools-mcp)
 *   - thorium-superpowers  (lazy stdio bridge to thorium-superpowers-mcp-sh)
 */

import http from 'node:http';
import net from 'node:net';
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawn, exec } from 'node:child_process';

const HOME = process.env.HOME || '/data/data/com.termux/files/home';
const PREFIX = process.env.PREFIX || `${HOME}/usr`;
const PORT = parseInt(process.env.MB_BRIDGE_PORT || '8787', 10);
const HOST = process.env.MB_BRIDGE_HOST || '0.0.0.0';
const CDP_PORT = parseInt(process.env.THORIUM_CDP_PORT || '9222', 10);
const TOKEN_FILE = path.join(HOME, 'mb-bridge', 'token');

// Load or generate persistent Bearer token
let AUTH_TOKEN = process.env.MB_BRIDGE_TOKEN || '';
if (!AUTH_TOKEN) {
  if (fs.existsSync(TOKEN_FILE)) {
    AUTH_TOKEN = fs.readFileSync(TOKEN_FILE, 'utf8').trim();
  } else {
    AUTH_TOKEN = 'mb_' + crypto.randomBytes(24).toString('hex');
    fs.mkdirSync(path.dirname(TOKEN_FILE), { recursive: true });
    fs.writeFileSync(TOKEN_FILE, AUTH_TOKEN + '\n', { mode: 0o600 });
  }
}

const BASE_ENV = {
  ...process.env,
  HOME,
  PREFIX,
  TMPDIR: '/data/data/com.termux/cache',
  LD_LIBRARY_PATH: `${PREFIX}/lib`,
  PATH: `${PREFIX}/bin:/system/bin:/vendor/bin`,
  THORIUM_CDP_URL: `http://127.0.0.1:${CDP_PORT}`,
  CLUSTERX_EXT_ID: 'okgcoipohkchfcbgoclmkmochpfbimgo',
};

// Configured stdio MCP servers (lazy-spawned on first call)
const STDIO_SERVERS = {
  'thorium-devtools': {
    command: `${PREFIX}/bin/thorium-devtools-mcp`,
    args: [],
  },
  'thorium-superpowers': {
    command: `${PREFIX}/bin/thorium-superpowers-mcp-sh`,
    args: [],
  },
};

// Crash-proof process guards: never die on malformed packets or broken pipes
process.on('uncaughtException', (err) => {
  console.error('[mb-bridge] uncaughtException (recovered):', err?.message || err);
});
process.on('unhandledRejection', (reason) => {
  console.error('[mb-bridge] unhandledRejection (recovered):', reason);
});

const IDLE_REAP_MS = parseInt(process.env.MB_IDLE_REAP_MS || String(10 * 60 * 1000), 10);

// ============================================================================
// 1. Lazy Self-Healing Stdio MCP Bridge (auto-reaps idle children to save RAM)
// ============================================================================
class StdioMcpBridge {
  constructor(name, spec) {
    this.name = name;
    this.spec = spec;
    this.proc = null;
    this.buf = '';
    this.pending = new Map(); // internalId -> { resolve, reject, origId, timer }
    this.nextId = 1;
    this.lastUsed = 0;
  }

  ensureStarted() {
    this.lastUsed = Date.now();
    if (this.proc && !this.proc.killed && this.proc.exitCode === null) return;
    this.buf = '';
    this.proc = spawn(this.spec.command, this.spec.args || [], {
      env: BASE_ENV,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    this.proc.stdout.setEncoding('utf8');
    this.proc.stdout.on('data', (chunk) => this._onData(chunk));
    this.proc.stderr.on('data', () => {}); // keep drained
    this.proc.on('error', (err) => {
      console.error(`[mb-bridge] bridge ${this.name} spawn error:`, err.message);
    });
    this.proc.on('exit', () => {
      for (const [, p] of this.pending) {
        clearTimeout(p.timer);
        p.reject(new Error(`MCP server ${this.name} exited`));
      }
      this.pending.clear();
      this.proc = null;
    });
  }

  reapIfIdle() {
    if (
      this.proc &&
      this.pending.size === 0 &&
      Date.now() - this.lastUsed > IDLE_REAP_MS
    ) {
      try {
        this.proc.kill('SIGTERM');
      } catch {}
      this.proc = null;
    }
  }

  _onData(chunk) {
    this.buf += chunk;
    let idx;
    while ((idx = this.buf.indexOf('\n')) !== -1) {
      const line = this.buf.slice(0, idx).trim();
      this.buf = this.buf.slice(idx + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        continue;
      }
      if (msg.id !== undefined && this.pending.has(msg.id)) {
        const entry = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        clearTimeout(entry.timer);
        msg.id = entry.origId;
        entry.resolve(msg);
      }
    }
  }

  async send(rpcRequest, timeoutMs = 60000) {
    this.ensureStarted();
    // Notification (no id) -> fire and forget
    if (rpcRequest.id === undefined || rpcRequest.id === null) {
      this.proc.stdin.write(JSON.stringify(rpcRequest) + '\n');
      return null;
    }
    const internalId = this.nextId++;
    const origId = rpcRequest.id;
    const forwarded = { ...rpcRequest, id: internalId };

    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(internalId);
        reject(new Error(`Timeout waiting for ${this.name} (${rpcRequest.method})`));
      }, timeoutMs);
      this.pending.set(internalId, { resolve, reject, origId, timer });
      this.proc.stdin.write(JSON.stringify(forwarded) + '\n');
    });
  }
}

const bridges = new Map();
for (const [name, spec] of Object.entries(STDIO_SERVERS)) {
  bridges.set(name, new StdioMcpBridge(name, spec));
}
setInterval(() => {
  for (const b of bridges.values()) b.reapIfIdle();
}, 60_000).unref();

// ============================================================================
// 2. Built-in "device" MCP Server (shell_exec, root/su, rish, files, adb_exec)
// ============================================================================
const DEVICE_TOOLS = [
  {
    name: 'shell_exec',
    description:
      'Execute any shell command on the Android device. Supports normal user, root (su), or Shizuku (rish).',
    inputSchema: {
      type: 'object',
      properties: {
        command: { type: 'string', description: 'Shell command to execute' },
        cwd: { type: 'string', description: 'Working directory (default: HOME)' },
        as_root: { type: 'boolean', description: 'Run via /system/bin/su -c (Magisk root)' },
        timeout_ms: { type: 'number', description: 'Timeout in ms (default: 30000)' },
      },
      required: ['command'],
    },
  },
  {
    name: 'read_file',
    description: 'Read a text file from the Android device.',
    inputSchema: {
      type: 'object',
      properties: {
        path: { type: 'string', description: 'Absolute file path' },
        max_bytes: { type: 'number', description: 'Max bytes to read (default: 100000)' },
      },
      required: ['path'],
    },
  },
  {
    name: 'write_file',
    description: 'Write or overwrite a text file on the Android device.',
    inputSchema: {
      type: 'object',
      properties: {
        path: { type: 'string', description: 'Absolute file path' },
        content: { type: 'string', description: 'Content to write' },
      },
      required: ['path', 'content'],
    },
  },
  {
    name: 'list_dir',
    description: 'List files and directories at a given path.',
    inputSchema: {
      type: 'object',
      properties: {
        path: { type: 'string', description: 'Absolute directory path' },
      },
      required: ['path'],
    },
  },
];

function runShell(command, { cwd = HOME, as_root = false, timeout_ms = 30000 } = {}) {
  return new Promise((resolve) => {
    const cmd = as_root
      ? `/system/bin/su -c ${JSON.stringify(command)}`
      : command;
    exec(
      cmd,
      { cwd, env: BASE_ENV, timeout: timeout_ms, maxBuffer: 4 * 1024 * 1024, shell: '/system/bin/sh' },
      (err, stdout, stderr) => {
        resolve({
          exitCode: err ? (typeof err.code === 'number' ? err.code : 1) : 0,
          stdout: stdout || '',
          stderr: stderr || (err ? err.message : ''),
        });
      }
    );
  });
}

async function handleDeviceMcp(req) {
  const { id, method, params = {} } = req;
  if (method === 'initialize') {
    return {
      jsonrpc: '2.0',
      id,
      result: {
        protocolVersion: params.protocolVersion || '2024-11-05',
        capabilities: { tools: {} },
        serverInfo: { name: 'agy-device-mcp', version: '1.0.0' },
      },
    };
  }
  if (method === 'notifications/initialized') return null;
  if (method === 'ping') return { jsonrpc: '2.0', id, result: {} };
  if (method === 'tools/list') {
    return { jsonrpc: '2.0', id, result: { tools: DEVICE_TOOLS } };
  }
  if (method === 'tools/call') {
    const { name, arguments: args = {} } = params;
    try {
      let text = '';
      if (name === 'shell_exec') {
        const res = await runShell(args.command, args);
        text = JSON.stringify(res, null, 2);
      } else if (name === 'read_file') {
        const maxBytes = args.max_bytes || 100000;
        const buf = fs.readFileSync(args.path);
        text = buf.subarray(0, maxBytes).toString('utf8');
      } else if (name === 'write_file') {
        fs.mkdirSync(path.dirname(args.path), { recursive: true });
        fs.writeFileSync(args.path, args.content, 'utf8');
        text = `Wrote ${Buffer.byteLength(args.content, 'utf8')} bytes to ${args.path}`;
      } else if (name === 'list_dir') {
        const entries = fs.readdirSync(args.path, { withFileTypes: true }).map((e) => ({
          name: e.name,
          type: e.isDirectory() ? 'dir' : e.isSymbolicLink() ? 'symlink' : 'file',
        }));
        text = JSON.stringify(entries, null, 2);
      } else {
        return { jsonrpc: '2.0', id, error: { code: -32601, message: `Unknown tool: ${name}` } };
      }
      return {
        jsonrpc: '2.0',
        id,
        result: { content: [{ type: 'text', text }] },
      };
    } catch (e) {
      return {
        jsonrpc: '2.0',
        id,
        result: { content: [{ type: 'text', text: `Error: ${e.message}` }], isError: true },
      };
    }
  }
  return { jsonrpc: '2.0', id, error: { code: -32601, message: `Method not found: ${method}` } };
}

async function dispatchMcp(serverName, rpcReq) {
  if (serverName === 'device') {
    return handleDeviceMcp(rpcReq);
  }
  const bridge = bridges.get(serverName);
  if (!bridge) {
    return {
      jsonrpc: '2.0',
      id: rpcReq.id ?? null,
      error: { code: -32601, message: `Unknown MCP server: ${serverName}` },
    };
  }
  return bridge.send(rpcReq);
}

// ============================================================================
// 3. HTTP + SSE + CDP Proxy Server
// ============================================================================
const sseSessions = new Map(); // sessionId -> { res, serverName }

function isAuthorized(req, urlObj) {
  const auth = req.headers['authorization'] || '';
  if (auth === `Bearer ${AUTH_TOKEN}`) return true;
  if (req.headers['x-api-key'] === AUTH_TOKEN) return true;
  if (urlObj.searchParams.get('token') === AUTH_TOKEN) return true;
  return false;
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
    req.on('error', reject);
  });
}

const server = http.createServer(async (req, res) => {
  const urlObj = new URL(req.url, `http://${req.headers.host || 'localhost'}`);
  const pathname = urlObj.pathname;

  // CORS for browser/web agents
  res.setHeader('Access-Control-Allow-Origin', '*');
  res.setHeader('Access-Control-Allow-Headers', 'Authorization, Content-Type, X-API-Key, Mcp-Session-Id');
  res.setHeader('Access-Control-Allow-Methods', 'GET, POST, OPTIONS');
  if (req.method === 'OPTIONS') {
    res.writeHead(204);
    res.end();
    return;
  }

  if (pathname === '/health') {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ ok: true, service: 'mb-bridge', pid: process.pid }));
    return;
  }

  if (!isAuthorized(req, urlObj)) {
    res.writeHead(401, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ error: 'Unauthorized. Provide Authorization: Bearer <token>' }));
    return;
  }

  if (pathname === '/info') {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(
      JSON.stringify(
        {
          ok: true,
          servers: ['device', ...Object.keys(STDIO_SERVERS)],
          endpoints: {
            streamableHttp: '/mcp/<server>',
            sse: '/sse/<server>',
            cdp: '/cdp/json/version',
          },
          sshPort: 8022,
          adbPort: 5555,
        },
        null,
        2
      )
    );
    return;
  }

  // Streamable HTTP MCP: POST /mcp/<server>
  if (pathname.startsWith('/mcp/') && req.method === 'POST') {
    const serverName = pathname.slice('/mcp/'.length).replace(/\/$/, '');
    try {
      const raw = await readBody(req);
      const rpcReq = JSON.parse(raw);
      const rpcRes = await dispatchMcp(serverName, rpcReq);
      if (rpcRes === null) {
        res.writeHead(202);
        res.end();
      } else {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(rpcRes));
      }
    } catch (e) {
      res.writeHead(500, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ jsonrpc: '2.0', id: null, error: { code: -32603, message: e.message } }));
    }
    return;
  }

  // Legacy SSE MCP: GET /sse/<server>
  if (pathname.startsWith('/sse/') && req.method === 'GET') {
    const serverName = pathname.slice('/sse/'.length).replace(/\/$/, '');
    const sessionId = crypto.randomBytes(12).toString('hex');
    res.writeHead(200, {
      'Content-Type': 'text/event-stream',
      'Cache-Control': 'no-cache',
      Connection: 'keep-alive',
    });
    sseSessions.set(sessionId, { res, serverName });
    const msgEndpoint = `/messages/${sessionId}?token=${encodeURIComponent(AUTH_TOKEN)}`;
    res.write(`event: endpoint\ndata: ${msgEndpoint}\n\n`);
    const ka = setInterval(() => res.write(': keepalive\n\n'), 25000);
    req.on('close', () => {
      clearInterval(ka);
      sseSessions.delete(sessionId);
    });
    return;
  }

  // Legacy SSE MCP: POST /messages/<sessionId>
  if (pathname.startsWith('/messages/') && req.method === 'POST') {
    const sessionId = pathname.slice('/messages/'.length);
    const session = sseSessions.get(sessionId);
    if (!session) {
      res.writeHead(404, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ error: 'Unknown SSE session' }));
      return;
    }
    try {
      const raw = await readBody(req);
      const rpcReq = JSON.parse(raw);
      res.writeHead(202);
      res.end('Accepted');
      const rpcRes = await dispatchMcp(session.serverName, rpcReq);
      if (rpcRes !== null) {
        session.res.write(`event: message\ndata: ${JSON.stringify(rpcRes)}\n\n`);
      }
    } catch (e) {
      res.writeHead(400);
      res.end(e.message);
    }
    return;
  }

  // Thorium CDP HTTP Proxy: /cdp/* -> 127.0.0.1:9222/*
  if (pathname.startsWith('/cdp')) {
    const targetPath = pathname.slice('/cdp'.length) || '/';
    const proxyReq = http.request(
      {
        hostname: '127.0.0.1',
        port: CDP_PORT,
        path: targetPath + (urlObj.search || ''),
        method: req.method,
        headers: { ...req.headers, host: `127.0.0.1:${CDP_PORT}` },
      },
      (proxyRes) => {
        res.writeHead(proxyRes.statusCode || 502, proxyRes.headers);
        proxyRes.pipe(res);
      }
    );
    proxyReq.on('error', (e) => {
      res.writeHead(502, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ error: `Thorium CDP unreachable on :${CDP_PORT}: ${e.message}` }));
    });
    req.pipe(proxyReq);
    return;
  }

  res.writeHead(404, { 'Content-Type': 'application/json' });
  res.end(JSON.stringify({ error: 'Not found. Try /info, /mcp/device, /mcp/thorium-devtools, /mcp/thorium-superpowers, /cdp/json/version' }));
});

// WebSocket Upgrade Proxy for Thorium CDP (/cdp/devtools/...)
server.on('upgrade', (req, socket, head) => {
  const urlObj = new URL(req.url, `http://${req.headers.host || 'localhost'}`);
  if (!isAuthorized(req, urlObj) || !urlObj.pathname.startsWith('/cdp')) {
    socket.write('HTTP/1.1 401 Unauthorized\r\n\r\n');
    socket.destroy();
    return;
  }
  const targetPath = urlObj.pathname.slice('/cdp'.length) || '/';
  const upstream = net.connect(CDP_PORT, '127.0.0.1', () => {
    const hdrs = Object.entries(req.headers)
      .filter(([k]) => k.toLowerCase() !== 'host')
      .map(([k, v]) => `${k}: ${v}`)
      .join('\r\n');
    upstream.write(`GET ${targetPath} HTTP/1.1\r\nHost: 127.0.0.1:${CDP_PORT}\r\n${hdrs}\r\n\r\n`);
    if (head && head.length) upstream.write(head);
    upstream.pipe(socket);
    socket.pipe(upstream);
  });
  upstream.on('error', () => socket.destroy());
  socket.on('error', () => upstream.destroy());
});

server.listen(PORT, HOST, () => {
  console.log(`[mb-bridge] Listening on http://${HOST}:${PORT} (PID ${process.pid})`);
});
