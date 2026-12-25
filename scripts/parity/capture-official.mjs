#!/usr/bin/env node
// Capture normalized outbound wire events from the running official Discord desktop.
// Start Discord with --remote-debugging-port=9222, then:
//   node scripts/parity/capture-official.mjs --out official.jsonl [--seconds 300]
// Wait for "watching", reload Discord (Ctrl+R), then exercise: identify, focus/blur,
// join/leave call, ring a DM, share screen. Ctrl+C writes the JSONL file.
import fs from 'node:fs';

const args = process.argv.slice(2);
const opt = (name, fallback) => {
  const i = args.indexOf(`--${name}`);
  return i >= 0 && args[i + 1] ? args[i + 1] : fallback;
};
const port = Number(opt('port', 9222));
const out = opt('out', 'official.jsonl');
const seconds = Number(opt('seconds', 0));

const hook = `(() => {
  if (window.__parityHooked) return;
  window.__parityHooked = true;
  window.__parityEvents = [];
  const push = (e) => { window.__parityEvents.push(e); if (window.__parityEvents.length > 2000) window.__parityEvents.splice(0, 500); };
  const b64 = (bytes) => btoa(String.fromCharCode(...new Uint8Array(bytes)));
  const isWs = (url) => /gateway\\.discord\\.gg|discord\\.media/.test(url);
  const emit = (url, data) => {
    const bin = typeof data !== 'string';
    let b = null;
    if (bin) { try { b = b64(data); } catch {} }
    push({ t: 'ws-send', url, text: bin ? '' : data, binary: bin, b64: b });
  };
  const Orig = window.WebSocket;
  // Patch prototype AND constructor: catches sockets made before hook/realm.
  const protoSend = Orig.prototype.send;
  Orig.prototype.send = function (data) {
    if (isWs(this.url || '')) emit(this.url, data);
    return protoSend.call(this, data);
  };
  class ParityWS extends Orig {
    constructor(...a) {
      super(...a);
      const url = String(a[0]);
      if (isWs(url)) push({ t: 'ws-open', url });
    }
  }
  ParityWS.CONNECTING = Orig.CONNECTING; ParityWS.OPEN = Orig.OPEN;
  ParityWS.CLOSING = Orig.CLOSING; ParityWS.CLOSED = Orig.CLOSED;
  window.WebSocket = ParityWS;
  const patchSocket = (w) => {
    if (w && !w.__parityOwn) {
      const orig = w.send;
      w.send = function (data) { emit(w.url || 'wss://gateway.discord.gg', data); return orig.apply(this, arguments); };
      w.__parityOwn = true;
    }
  };
  window.__parityPatch = () => { try { patchSocket(window._ws && window._ws.ws); } catch {} };
  // fast-connect assigns window._ws before main adopts and clears it; patch at assignment.
  let heldWs;
  try { heldWs = window._ws; } catch {}
  try { patchSocket(heldWs && heldWs.ws); } catch {}
  try {
    Object.defineProperty(window, '_ws', {
      configurable: true,
      get() { return heldWs; },
      set(v) { heldWs = v; try { patchSocket(v && v.ws); } catch {} },
    });
  } catch {}
  try { window.__parityPatch(); } catch {}
  setInterval(() => { try { window.__parityPatch(); } catch {} }, 250);
  const of = window.fetch;
  window.fetch = async function (input, init) {
    try {
      const url = String(input?.url ?? input);
      const method = (init?.method || 'GET').toUpperCase();
      if (/\\/api\\/v\\d+\\//.test(url) && method !== 'GET') {
        push({ t: 'http', method, url, body: typeof init.body === 'string' ? init.body : null });
      }
    } catch {}
    return of.apply(this, arguments);
  };
  window.__parityDump = () => { const e = window.__parityEvents; window.__parityEvents = []; return e; };
})();`;

const b64decode = (s) => {
  try {
    const buf = Buffer.from(s, 'base64');
    let at = 0, active = false, derived = 0;
    const varint = () => { let v = 0, sh = 0; for (;;) { const b = buf[at++]; v |= (b & 0x7f) << sh; if (!(b & 0x80)) return v; sh += 7; } };
    while (at < buf.length) {
      const tag = varint(), wire = tag & 7, field = tag >> 3;
      if (wire === 2) {
        const len = varint(), slice = buf.subarray(at, at + len); at += len;
        if (field === 1) {
          let p = 0;
          while (p < slice.length) {
            const t2 = slice[p++];
            if ((t2 >> 3) === 1 && (t2 & 7) === 0) active = slice[p++] !== 0;
            else if ((t2 & 7) === 0) p++; else if ((t2 & 7) === 2) { const l = slice[p++]; p += l; }
          }
        } else if (field === 2) derived = len;
      } else if (wire === 0) varint();
      else if (wire === 1) at += 8;
      else if (wire === 5) at += 4;
      else break;
    }
    return { active, derived };
  } catch { return { active: null, derived: 0 }; }
};

function decodeEtf(buf) {
  let at = 0;
  const u8 = () => buf[at++];
  const u16 = () => { const v = buf.readUInt16BE(at); at += 2; return v; };
  const u32 = () => { const v = buf.readUInt32BE(at); at += 4; return v; };
  const val = () => {
    const tag = u8();
    switch (tag) {
      case 97: return u8();
      case 98: { const v = buf.readInt32BE(at); at += 4; return v; }
      case 70: { const v = buf.readDoubleBE(at); at += 8; return v; }
      case 99: { const v = parseFloat(buf.toString('latin1', at, at + 31)); at += 31; return v; }
      case 100: case 118: { const len = u16(); const v = buf.toString('utf8', at, at + len); at += len; return v; }
      case 119: case 115: { const len = u8(); const v = buf.toString('utf8', at, at + len); at += len; return v; }
      case 107: { const len = u16(); const v = buf.toString('utf8', at, at + len); at += len; return v; }
      case 109: { const len = u32(); const v = buf.toString('utf8', at, at + len); at += len; return v; }
      case 116: { const n = u32(); const o = {}; for (let i = 0; i < n; i++) { const k = val(); o[k] = val(); } return o; }
      case 108: { const n = u32(); const a = []; for (let i = 0; i < n; i++) a.push(val()); return a; }
      case 104: { const n = u8(); const a = []; for (let i = 0; i < n; i++) a.push(val()); return a; }
      case 105: { const n = u32(); const a = []; for (let i = 0; i < n; i++) a.push(val()); return a; }
      case 106: return null;
      case 77: { const n = u32(); u8(); const v = buf.toString('utf8', at, at + n); at += n; return v; }
      default: throw new Error('etf tag ' + tag);
    }
  };
  if (u8() !== 131) throw new Error('etf version');
  return val();
}

function normalize(e) {
  if (e.t === 'ws-send') {
    let url;
    try { url = new URL(e.url); } catch { return []; }
    let v;
    try {
      if (e.b64) {
        v = decodeEtf(Buffer.from(e.b64, 'base64'));
      } else if (e.text.charCodeAt(0) === 131) {
        v = decodeEtf(Buffer.from(e.text, 'latin1'));
      } else {
        v = JSON.parse(e.text);
      }
    } catch { return []; }
    const op = v?.op, d = v?.d;
    if (/gateway\\.discord\\.gg/.test(url.host)) {
      if (op === 2) {
        const q = b64decode(d.qos_token || '');
        return [{ kind: 'Identify', data: {
          capabilities: d.capabilities,
          qos_token: d.qos_token ?? null,
          qos_active: q.active,
          qos_derived_bytes: q.derived,
          properties: d.properties,
          presence: !!d.presence,
          compress: d.compress,
          client_state: d.client_state,
        } }];
      }
      if (op === 40) return [{ kind: 'op40', data: { seq: d?.seq ?? null, active: d?.qos?.active ?? null, ver: d?.qos?.ver, reasons: d?.qos?.reasons ?? null } }];
      if (op === 4) return [{ kind: 'op4', data: d }];
      if (op === 13) return [{ kind: 'CALL_CONNECT', data: d }];
      if (op === 41) return [{ kind: 'op41', data: d }];
      if (op === 0 && d?.server_id) return [{ kind: 'voice_identify', data: { server_id: d.server_id, channel_id: d.channel_id ?? null, video: d.video, streams: (d.streams ?? []).length, max_dave_protocol_version: d.max_dave_protocol_version ?? null } }];
      if (op === 1 && d?.codecs) return [{ kind: 'SelectProtocol', data: { protocol: d.protocol, mode: d.data?.mode ?? d.mode ?? null, codecs: (d.codecs ?? []).length, codec_names: (d.codecs ?? []).map((c) => c.name), rtc_connection_id: !!d.rtc_connection_id, experiments: Array.isArray(d.experiments) ? d.experiments.length : null } }];
      if (op === 16) return [{ kind: 'voice_ack16', data: {} }];
      if (op === 3 && d?.seq_ack !== undefined) return [{ kind: 'VoiceHeartbeat', data: { t: d?.t ?? null, t_ms: typeof d?.t === 'number' && d.t > 1e12, seq_ack: d?.seq_ack ?? null } }];
      if (op === 3) return [{ kind: 'presence', data: d }];
      return [{ kind: 'gw_op', data: { op, keys: d && typeof d === 'object' ? Object.keys(d) : [] } }];
    }
    if (/discord\\.media/.test(url.host)) {
      if (op === 0) return [{ kind: 'voice_identify', data: { server_id: d.server_id, channel_id: d.channel_id ?? null, video: d.video, streams: (d.streams ?? []).length, max_dave_protocol_version: d.max_dave_protocol_version ?? null } }];
      if (op === 1) return [{ kind: 'SelectProtocol', data: { protocol: d.protocol, mode: d.data?.mode ?? null, codecs: (d.codecs ?? []).length, codec_names: (d.codecs ?? []).map((c) => c.name), rtc_connection_id: !!d.rtc_connection_id, experiments: Array.isArray(d.experiments) ? d.experiments.length : null } }];
      if (op === 16) return [{ kind: 'voice_ack16', data: {} }];
      if (op === 3) return [{ kind: 'VoiceHeartbeat', data: { t: d?.t ?? null, t_ms: typeof d?.t === 'number' && d.t > 1e12, seq_ack: d?.seq_ack ?? null } }];
      if (op === 12 && Array.isArray(d?.streams) && d.streams[0]?.max_bitrate != null) {
        const s = d.streams[0];
        return [{ kind: 'StreamAnnounce', data: { max_bitrate: s.max_bitrate, max_framerate: s.max_framerate ?? null, width: s.max_resolution?.width ?? null, height: s.max_resolution?.height ?? null, resolution_type: s.max_resolution?.type ?? null, streams: d.streams.length } }];
      }
    }
  }
  if (e.t === 'http') {
    let path = e.url; try { const u = new URL(e.url); path = u.pathname; } catch {}
    if (/\/channels\/\d+\/call(\/|$)/.test(path)) {
      const kind = /stop-ringing/.test(path) ? 'ring-stop' : 'ring';
      let body = null; try { body = e.body ? JSON.parse(e.body) : null; } catch {}
      return [{ kind, data: { url: e.url, body } }];
    }
    return [{ kind: 'rest', data: { method: e.method, path, body: e.body ? e.body.slice(0, 300) : null } }];
  }
  return [];
}

const targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
const page = targets.find((t) => t.type === 'page' && /discord\\.com/.test(t.url)) ?? targets.find((t) => t.type === 'page');
if (!page) throw new Error('No Discord page target; start Discord with --remote-debugging-port=' + port);

const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });
let id = 0;
const pending = new Map();
const send = (method, params = {}) => new Promise((res) => {
  const n = ++id; pending.set(n, res); ws.send(JSON.stringify({ id: n, method, params }));
});
const wsUrls = new Map();
const lines = [];
const emitLine = (e) => {
  for (const n of normalize(e)) {
    const line = { t: Date.now(), kind: n.kind, data: n.data };
    lines.push(line);
    fs.appendFileSync(out, JSON.stringify(line) + '\n');
    console.log(line.kind, JSON.stringify(line.data).slice(0, 180));
  }
};
fs.writeFileSync(out, '');
ws.onmessage = (m) => {
  let v;
  try { v = JSON.parse(m.data); } catch { return; }
  if (v.id && pending.has(v.id)) { pending.get(v.id)(v.result); pending.delete(v.id); return; }
  try {
    if (v.method === 'Network.webSocketCreated') wsUrls.set(v.params.requestId, v.params.url);
    if (v.method === 'Network.webSocketFrameSent') {
      let url = wsUrls.get(v.params.requestId) || '';
      if (!url) url = 'wss://gateway.discord.gg'; // CDP missed Created; op decides below
      let text = v.params.response?.payloadData || '';
      let b64 = null;
      if (v.params.response?.opcode === 2) {
        b64 = text;
        try { text = Buffer.from(text, 'base64').toString('latin1'); } catch {}
      }
      emitLine({ t: 'ws-send', url, text, binary: v.params.response?.opcode === 2, b64 });
    }
  } catch (err) { console.error('capture event error', err); }
};
await send('Runtime.enable');
await send('Network.enable');
await send('Page.enable');
await send('Page.addScriptToEvaluateOnNewDocument', { source: hook });
await send('Runtime.evaluate', { expression: hook });
console.log('watching', page.url, '— reload Discord (Ctrl+R) if Identify was already sent; Ctrl+C or --seconds N to finish');
let stop = false;
process.on('SIGINT', () => { stop = true; });
let warnedHook = false;
const started = Date.now();
setInterval(async () => {
  const r = await send('Runtime.evaluate', { expression: '(()=>{try{window.__parityPatch&&window.__parityPatch()}catch{};return JSON.stringify(window.__parityDump?window.__parityDump():[])})()', returnByValue: true });
  let events = [];
  try { events = JSON.parse(r?.result?.value ?? '[]'); } catch {}
  if (!warnedHook && !events.length) {
    const h = await send('Runtime.evaluate', { expression: '!!window.__parityHooked', returnByValue: true });
    if (h?.result?.value === false) { warnedHook = true; console.error('page hook not installed yet — reload Discord (Ctrl+R)'); }
  }
  for (const e of events) emitLine(e);
  if (stop || (seconds > 0 && Date.now() - started > seconds * 1000)) {
    fs.writeFileSync(out, lines.map((l) => JSON.stringify(l)).join('\n') + '\n');
    console.log('wrote', out, lines.length, 'events');
    process.exit(0);
  }
}, 300);
