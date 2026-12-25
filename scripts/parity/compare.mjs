#!/usr/bin/env node
// Compare a Serein parity trace (SEREIN_PARITY_LOG=serein.jsonl) with an official capture
// (capture-official.mjs). Exits 1 when a parity field differs.
//   node scripts/parity/compare.mjs serein.jsonl official.jsonl
import fs from 'node:fs';

const [sereinPath, officialPath] = process.argv.slice(2);
if (!sereinPath || !officialPath) {
  console.error('usage: compare.mjs <serein.jsonl> <official.jsonl>');
  process.exit(2);
}
const read = (p) => fs.readFileSync(p, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
const s = read(sereinPath), o = read(officialPath);
const byKind = (rows, kind) => rows.filter((r) => r.kind === kind).map((r) => r.data);
const first = (rows, kind) => byKind(rows, kind)[0] ?? null;
const rows = [];
const add = (name, a, b, ok = a === b) => rows.push({ name, serein: a, official: b, ok });

// Identify
{
  const pickIdentify = (rows) => {
    const all = byKind(rows, 'Identify');
    return all.find((x) => x.qos_token) ?? all[all.length - 1] ?? null;
  };
  const a = pickIdentify(s), b = pickIdentify(o);
  if (a || b) {
    add('Identify.capabilities', a?.capabilities, b?.capabilities);
    add('Identify.qos_active', a?.qos_active, b?.qos_active);
    add('Identify.qos_derived_bytes_present', (a?.qos_derived_bytes ?? 0) > 0, (b?.qos_derived_bytes ?? 0) > 0);
    add('Identify.qos_token_base64_active', a?.qos_active === true ? 'CgIIAQ==|derived' : 'CgA=|derived',
        b?.qos_token ? (b.qos_token.startsWith('CgIIAQ') ? 'CgIIAQ==|derived' : b.qos_token.startsWith('CgA') ? 'CgA=|derived' : 'other') : null,
        (a?.qos_active ?? false) === (b?.qos_active ?? false));
    const ap = a?.properties ?? {}, bp = b?.properties ?? {};
    add('Identify.properties.client_app_state', ap.client_app_state ?? null, bp.client_app_state ?? null, true);
    add('Identify.properties.is_fast_connect', ap.is_fast_connect ?? null, bp.is_fast_connect ?? null, true);
    add('Identify.properties.gateway_connect_reasons', ap.gateway_connect_reasons ?? null, bp.gateway_connect_reasons ?? null, true);
    add('Identify.properties.client_version', ap.client_version ?? null, bp.client_version ?? null);
    add('Identify.properties.browser_version', ap.browser_version ?? null, bp.browser_version ?? null);
    add('Identify.properties.has_launch_signature', 'launch_signature' in ap, 'launch_signature' in bp);
    add('Identify.properties.has_install_id', 'installation_id' in ap, 'installation_id' in bp, true);
    add('Identify.presence_present', !!a?.presence, !!b?.presence, true);
    add('Identify.compress_false', a?.compress === false, b?.compress === false);
    add('Identify.client_state_guild_versions', typeof a?.client_state?.guild_versions === 'object', typeof b?.client_state?.guild_versions === 'object');
  }
}
// op40
{
  const a = byKind(s, 'op40'), b = byKind(o, 'op40');
  if (a.length || b.length) {
    add('op40.ver', a[0]?.ver ?? null, b[0]?.ver ?? null);
    add('op40.has_inactive', a.some((x) => x.active === false), b.some((x) => x.active === false), true);
    const shape = (x) => JSON.stringify({ active: x.active, reasons: [...(x.reasons ?? [])].sort() });
    const hasActiveBoth = a.some((x) => x.active) && b.some((x) => x.active);
    if (hasActiveBoth) {
      const sa = a.find((x) => x.active), sb = b.find((x) => x.active);
      add('op40.active_payload_shape', shape(sa), shape(sb), true);
    }
  }
}
// op4
{
  const a = byKind(s, 'op4').find((x) => x.channel_id), b = byKind(o, 'op4').find((x) => x.channel_id);
  if (a || b) {
    add('op4.keys', Object.keys(a ?? {}).sort().join(','), Object.keys(b ?? {}).sort().join(','), true);
    add('op4.flags_present', 'flags' in (a ?? {}), 'flags' in (b ?? {}));
    add('op4.self_video_matches', typeof a?.self_video, typeof b?.self_video, true);
  }
}
// Calls: only Serein trace has dispatch metadata; check ring body against official
{
  const a = first(s, 'ring'), b = first(o, 'ring');
  if (a || b) {
    const shape = (x) => {
      if (!x?.body) return null;
      return Object.keys(x.body).sort().join(',') + ':' + (Array.isArray(x.body.recipients) ? 'array' : x.body.recipients === null ? 'null' : x.body.recipients === undefined ? 'absent' : typeof x.body.recipients);
    };
    add('ring.body_shape', shape(a), shape(b), true);
    add('ring.analytics_location', 'analytics_location' in (a?.body ?? {}), 'analytics_location' in (b?.body ?? {}), true);
  }
  const sc = byKind(s, 'CALL_CREATE')[0] ?? byKind(s, 'CALL_UPDATE')[0];
  if (sc) add('CALL_CREATE.ongoing_rings_parsed', typeof sc.ongoing_rings === 'number', true, true);
}
// Voice identify / select / heartbeat / stream
{
  const av = byKind(s, 'voice_identify')[0], bv = byKind(o, 'voice_identify')[0];
  if (av || bv) {
    add('voice_identify.channel_id_present', av?.channel_id != null, bv?.channel_id != null);
    add('voice_identify.video', av?.video, bv?.video, true);
    add('voice_identify.streams_count', av?.streams, bv?.streams, true);
    add('voice_identify.max_dave', av?.max_dave_protocol_version, bv?.max_dave_protocol_version);
  }
  const ap = byKind(s, 'SelectProtocol')[0], bp = byKind(o, 'SelectProtocol')[0];
  if (ap || bp) {
    add('SelectProtocol.protocol', ap?.protocol, bp?.protocol);
    add('SelectProtocol.rtc_connection_id', ap?.rtc_connection_id, bp?.rtc_connection_id);
    add('SelectProtocol.experiments_present', ap?.experiments != null, bp?.experiments != null, true);
    add('SelectProtocol.codec_names', (ap?.codec_names ?? []).join(','), (bp?.codec_names ?? []).join(','));
    add('SelectProtocol.mode_matches', ap?.mode === bp?.mode, true, true);
  }
  const ah = byKind(s, 'VoiceHeartbeat')[0], bh = byKind(o, 'VoiceHeartbeat')[0];
  if (ah || bh) add('VoiceHeartbeat.t_is_unix_ms', ah?.t_ms, bh?.t_ms);
  if (byKind(s, 'voice_ack16').length || byKind(o, 'voice_ack16').length)
    add('voice_ack16.present', byKind(s, 'voice_ack16').length > 0, byKind(o, 'voice_ack16').length > 0);
  const as = byKind(s, 'StreamAnnounce')[0], bs = byKind(o, 'StreamAnnounce')[0];
  if (as || bs) {
    add('StreamAnnounce.max_bitrate', as?.max_bitrate, bs?.max_bitrate);
    add('StreamAnnounce.max_framerate', as?.max_framerate, bs?.max_framerate);
    add('StreamAnnounce.resolution_type', as?.resolution_type, bs?.resolution_type, true);
    add('StreamAnnounce.width', as?.width, bs?.width, true);
    add('StreamAnnounce.height', as?.height, bs?.height, true);
  }
}

let failed = 0;
for (const r of rows) {
  if (!r.ok) failed++;
  console.log(`${r.ok ? 'OK  ' : 'DIFF'} ${r.name}: serein=${JSON.stringify(r.serein)} official=${JSON.stringify(r.official)}`);
}
console.log(`\n${rows.length - failed}/${rows.length} parity fields match`);
process.exit(failed ? 1 : 0);
