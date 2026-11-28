// Records the README demo: an agent's real calls against a Ghost-owned window.
//
//   node scripts/demo-capture.mjs <ghost-mcp.exe> <out-dir> [scale]
//
// It compiles scripts/demo-app/InvoiceApproval.cs (an invoice-approval form
// with large type) with the C# compiler that ships with Windows, starts its own
// ghost-mcp, has Ghost launch the form (on a hidden desktop under the default
// background policy), then types, clicks and asserts through the same verbs an
// agent uses. Each step's screenshot is of the form alone, taken by Ghost on
// its hidden desktop, and is saved with the call and its response to
// <out-dir>/steps.json. Nothing touches the user's windows, the clipboard or
// the emergency stop. scripts/demo-gif.py turns the output into the README GIF.
import { spawn, execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { launchHidden } from './demo-launch.mjs';

const [exe, outArg, scaleArg = '1.28'] = process.argv.slice(2);
if (!exe || !outArg) {
  console.error('usage: node scripts/demo-capture.mjs <ghost-mcp.exe> <out-dir> [scale]');
  process.exit(2);
}
const out = resolve(outArg);
mkdirSync(out, { recursive: true });

const source = join(dirname(fileURLToPath(import.meta.url)), 'demo-app', 'InvoiceApproval.cs');
const app = join(out, 'InvoiceApproval.exe');
const csc = join(process.env.WINDIR ?? 'C:\\Windows', 'Microsoft.NET', 'Framework64', 'v4.0.30319', 'csc.exe');
execFileSync(csc, ['-nologo', '-target:winexe', `-out:${app}`, source], { stdio: 'inherit' });

// Pin the default background policy: an inherited GHOST_FOCUS_POLICY would
// start the form on the user's desktop and aim every later call at the
// user's foreground window.
const env = { ...process.env, GHOST_FOCUS_POLICY: 'background' };
delete env.GHOST_FOCUS_LOCK;
const server = spawn(exe, [], { stdio: ['pipe', 'pipe', 'pipe'], env });
server.stdin.on('error', () => {});
const pending = new Map();
let buf = '';
server.stdout.on('data', (chunk) => {
  buf += chunk;
  let nl;
  while ((nl = buf.indexOf('\n')) >= 0) {
    const line = buf.slice(0, nl).trim();
    buf = buf.slice(nl + 1);
    if (!line) continue;
    let m;
    try { m = JSON.parse(line); } catch { console.error(`not JSON-RPC: ${line.slice(0, 200)}`); continue; }
    if (m.id != null && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); }
  }
});
server.stderr.on('data', () => {});
server.on('exit', (code) => {
  for (const settle of pending.values()) settle({ error: { message: `ghost-mcp exited (${code})` } });
  pending.clear();
});

let nextId = 1;
function rpc(method, params, timeoutMs = 30000) {
  const id = nextId++;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { pending.delete(id); reject(new Error(`${method} timed out`)); }, timeoutMs);
    pending.set(id, (m) => { clearTimeout(timer); resolve(m); });
    server.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
  });
}

async function call(name, args) {
  const m = await rpc('tools/call', { name, arguments: args });
  if (m.error) throw new Error(`${name}: ${JSON.stringify(m.error)}`);
  const content = m.result?.content ?? [];
  const text = content.find((c) => c.type === 'text')?.text;
  const image = content.find((c) => c.type === 'image');
  let body = null;
  try { body = text ? JSON.parse(text) : null; } catch { body = { raw: text }; }
  body = body?.data ?? body;
  if (m.result?.isError) throw new Error(`${name}: ${text}`);
  return { body, image };
}

const steps = [];
let launched = null;
async function step(label, name, args) {
  // A launch that misses the hidden desktop closes its own window and throws.
  const body = name === 'ghost_window' ? await launchHidden(call, args, undefined, 'Close') : (await call(name, args)).body;
  if (name === 'ghost_window') {
    launched = body;
    await call('ghost_wait', { for: 'element', name: 'Invoice', role: 'edit', timeout_ms: 10000 });
  }
  const shot = await call('ghost_screenshot', { max_dim: 0, jpeg_quality: 95 });
  const encoded = shot.image?.data ?? shot.body?.png_base64 ?? shot.body?.jpeg_base64;
  if (!encoded) throw new Error(`ghost_screenshot returned no image: ${JSON.stringify(shot.body).slice(0, 400)}`);
  const png = `step-${steps.length}.${shot.body?.jpeg_base64 && !shot.image ? 'jpg' : 'png'}`;
  writeFileSync(join(out, png), Buffer.from(encoded, 'base64'));
  steps.push({ label, call: { name, args }, response: body, png });
  console.log(label, JSON.stringify(body).slice(0, 300));
}

try {
  await rpc('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'demo-capture', version: '1' } });
  server.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n');

  await step('Ghost opens the app on a hidden desktop.', 'ghost_window', { op: 'launch', exe: `"${app}" --scale ${Number(scaleArg)}` });
  await step('Types the invoice number, in the background.', 'ghost_act',
    { name: 'Invoice', role: 'edit', action: 'type', text_input: 'INV-2041' });
  await step('Clicks Approve and checks it took effect.', 'ghost_act', { name: 'Approve', action: 'click' });
  await step('Proves the result: Status reads Approved.', 'ghost_assert',
    { predicate: 'value-equals', name: 'Status', text: 'Approved' });

  const stats = await call('ghost_stats', {});
  writeFileSync(join(out, 'steps.json'), JSON.stringify({ steps, stats: stats.body }, null, 2));
} finally {
  // Close through the anchor (the form Ghost launched), never by title: a
  // title search could match one of the user's windows. The form's Close
  // button ends its process; the pid is printed so the caller can confirm it
  // is gone. Skipped unless the form launched hidden and anchored.
  if (launched) {
    await call('ghost_act', { name: 'Close', action: 'click' }).catch((e) => console.error(`close failed: ${e.message}`));
    console.log(`closed demo app pid ${launched.pid}`);
  }
  server.stdin.end();
  setTimeout(() => server.kill(), 2000).unref();
}
