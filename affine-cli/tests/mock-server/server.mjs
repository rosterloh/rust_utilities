// Minimal stand-in for an AFFiNE server, for end-to-end tests of affine-cli's sync code.
//
// It speaks the subset of the realtime protocol the CLI uses, in either of the two
// generations AFFiNE has shipped:
//   MODE=legacy  (<= 0.27.4)  space:join, no intent on push
//   MODE=batch   (>= 0.27.5)  space:join rejected; space:join-batch per doc; intent required
// Docs are real Yjs docs, so whatever the CLI writes must decode in the JS reference
// implementation. GET /debug/docs/:ws/:doc returns a doc as JSON for assertions.
//
// Usage: MODE=batch PORT=3999 node server.mjs

import http from 'node:http';
import { Server } from 'socket.io';
import * as Y from 'yjs';

const MODE = process.env.MODE || 'legacy';
const PORT = Number(process.env.PORT || 3999);
const COMPAT = process.env.COMPAT ?? (MODE === 'batch' ? '0.27.5' : '0.27.4');

const docs = new Map(); // `${ws}/${doc}` -> Y.Doc
const key = (ws, doc) => `${ws}/${doc}`;

function docToJson(doc) {
  const out = {};
  // Root types decode untyped; every root AFFiNE uses is a map.
  for (const name of doc.share.keys()) out[name] = doc.getMap(name).toJSON();
  return out;
}

// Rich-text deltas for every Y.Text under blocks, so tests can check formatting.
function blockDeltas(doc) {
  const out = {};
  const blocks = doc.getMap('blocks');
  for (const [id, block] of blocks) {
    if (!(block instanceof Y.Map)) continue;
    for (const [k, v] of block) {
      if (v instanceof Y.Text) (out[id] ??= {})[k] = v.toDelta();
    }
  }
  return out;
}

const server = http.createServer((req, res) => {
  const url = new URL(req.url, 'http://localhost');
  if (url.pathname === '/info') {
    res.writeHead(200, { 'content-type': 'application/json' });
    return res.end(JSON.stringify({ compatibility: COMPAT, flavor: 'mock' }));
  }
  const m = url.pathname.match(/^\/debug\/docs\/([^/]+)\/(.+)$/);
  if (m) {
    const doc = docs.get(key(decodeURIComponent(m[1]), decodeURIComponent(m[2])));
    if (!doc) { res.writeHead(404); return res.end('{}'); }
    res.writeHead(200, { 'content-type': 'application/json' });
    return res.end(JSON.stringify({ json: docToJson(doc), deltas: blockDeltas(doc) }));
  }
  if (url.pathname === '/debug/stats') {
    res.writeHead(200, { 'content-type': 'application/json' });
    return res.end(JSON.stringify(stats));
  }
  if (url.pathname === '/graphql') {
    let body = '';
    req.on('data', c => (body += c));
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'application/json' });
      const { query } = JSON.parse(body || '{}');
      if (/currentUser/.test(query)) return res.end(JSON.stringify({ data: { currentUser: { id: 'user-1', name: 'Mock', email: 'mock@example.com' } } }));
      res.end(JSON.stringify({ errors: [{ message: 'mock server does not implement this query' }] }));
    });
    return;
  }
  res.writeHead(404); res.end();
});

// Seed a workspace root so the CLI has somewhere to work.
const SEED_WS = process.env.SEED_WS || 'ws1';
{
  const root = new Y.Doc();
  root.getMap('meta').set('name', 'Mock workspace');
  root.getMap('meta').set('pages', new Y.Array());
  docs.set(key(SEED_WS, SEED_WS), root);
}

const stats = { joins: 0, joinBatches: 0, pushes: 0, rejectedLegacyJoins: 0, pushIntents: [] };
// AFFiNE's own default (base/websocket/config.ts); socket.io's 1 MB default drops big docs.
const MAX_BUFFER = Number(process.env.MAX_BUFFER || 1e8);
const io = new Server(server, { transports: ['websocket'], maxHttpBufferSize: MAX_BUFFER });

io.on('connection', socket => {
  const auth = socket.handshake.headers.authorization || socket.handshake.headers.cookie;
  if (!auth) { socket.disconnect(true); return; }
  const joinedWorkspaces = new Set();
  const subscribed = new Set();

  socket.on('space:join', (msg, ack) => {
    stats.joins++;
    if (MODE === 'batch') {
      stats.rejectedLegacyJoins++;
      ack({ error: { name: 'UNSUPPORTED_CLIENT_VERSION', message: `Unsupported client version: ${msg.clientVersion}, please upgrade to >=0.27.5-0.` } });
      socket.disconnect(true);
      return;
    }
    joinedWorkspaces.add(msg.spaceId);
    ack({ data: { clientId: socket.id, success: true } });
  });

  socket.on('space:join-batch', (msg, ack) => {
    stats.joinBatches++;
    if (MODE !== 'batch') return ack({ error: { name: 'BAD_REQUEST', message: 'unknown event' } });
    if (msg.protocolVersion !== 1 && msg.protocolVersion !== 2) return ack({ error: { name: 'BAD_REQUEST', message: 'Sync protocol upgrade required.' } });
    if (!Array.isArray(msg.spaces) || msg.spaces.length === 0 || msg.spaces.length > 100) return ack({ error: { name: 'BAD_REQUEST', message: 'bad batch size' } });
    const [major, minor, patch] = String(msg.clientVersion).split(/[.-]/).map(Number);
    if (!(major > 0 || minor > 27 || (minor === 27 && patch >= 5))) return ack({ data: { clientId: socket.id, success: false, protocolVersion: msg.protocolVersion } });
    const seen = new Set();
    for (const s of msg.spaces) {
      const k = key(s.spaceId, s.docId ?? '');
      if (seen.has(k)) return ack({ error: { name: 'BAD_REQUEST', message: 'Space join batch contains duplicate entries.' } });
      seen.add(k);
      joinedWorkspaces.add(s.spaceId);
      if (s.docId) subscribed.add(key(s.spaceId, s.docId));
    }
    ack({ data: { clientId: socket.id, success: true, protocolVersion: msg.protocolVersion } });
  });

  const assertIn = (ws, ack) => {
    if (!joinedWorkspaces.has(ws)) { ack({ error: { name: 'NOT_IN_SPACE', message: `You are not in space ${ws}` } }); return false; }
    return true;
  };

  socket.on('space:load-doc', (msg, ack) => {
    if (!assertIn(msg.spaceId, ack)) return;
    if (MODE === 'batch' && !subscribed.has(key(msg.spaceId, msg.docId))) {
      return ack({ error: { name: 'NOT_IN_SPACE', message: 'doc not subscribed' } });
    }
    const doc = docs.get(key(msg.spaceId, msg.docId));
    if (!doc) return ack({ error: { name: 'DOC_NOT_FOUND', message: `Doc ${msg.docId} not found` } });
    const update = Buffer.from(Y.encodeStateAsUpdate(doc)).toString('base64');
    ack({ data: { missing: update, state: Buffer.from(Y.encodeStateVector(doc)).toString('base64'), timestamp: Date.now() } });
  });

  socket.on('space:push-doc-update', (msg, ack) => {
    if (!assertIn(msg.spaceId, ack)) return;
    stats.pushes++;
    stats.pushIntents.push(msg.intent ?? null);
    if (MODE === 'batch' && msg.intent !== 'create' && msg.intent !== 'update') {
      return ack({ error: { name: 'BAD_REQUEST', message: 'Document update intent is required.' } });
    }
    let doc = docs.get(key(msg.spaceId, msg.docId));
    if (!doc) { doc = new Y.Doc(); docs.set(key(msg.spaceId, msg.docId), doc); }
    try {
      Y.applyUpdate(doc, Buffer.from(msg.update, 'base64'));
    } catch (e) {
      return ack({ error: { name: 'INVALID_UPDATE', message: String(e) } });
    }
    ack({ data: { accepted: true, timestamp: Date.now(), created: false } });
  });

  socket.on('space:delete-doc', (msg, ack) => {
    if (!assertIn(msg.spaceId, ack)) return;
    docs.delete(key(msg.spaceId, msg.docId));
    ack({ data: { success: true } });
  });

  for (const ev of ['space:leave', 'space:leave-batch']) socket.on(ev, (_msg, ack) => ack?.({ data: { success: true } }));
});

server.listen(PORT, () => console.log(`mock affine (${MODE}, compat ${COMPAT}) on ${PORT}`));
