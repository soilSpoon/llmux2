const Database = require('/app/node_modules/better-sqlite3');
const crypto = require('crypto');
const fs = require('fs');
let pass = process.env.STORAGE_ENCRYPTION_KEY;
if (!pass) { for (const l of fs.readFileSync('/app/data/server.env','utf8').split('\n')) { const t=l.trim(); if (t.startsWith('STORAGE_ENCRYPTION_KEY=')) pass=t.split('=',2)[1].trim().replace(/^["'](.*)["']$/,'$1'); } }
const key = crypto.scryptSync(pass, 'omniroute-field-encryption-v1', 32);
let fails = 0;
function dec(s) {
  if (typeof s !== 'string' || !s.startsWith('enc:v1:')) return s;
  const [iv, ct, tag] = s.slice(7).split(':');
  try { const d = crypto.createDecipheriv('aes-256-gcm', key, Buffer.from(iv,'hex'), {authTagLength:16}); d.setAuthTag(Buffer.from(tag,'hex')); return d.update(ct,'hex','utf8') + d.final('utf8'); } catch { fails++; return s; }
}
function walk(v) {
  if (typeof v === 'string') {
    if (v.startsWith('enc:v1:')) return dec(v);
    if (/^[\[{]/.test(v)) { try { const p = JSON.parse(v); const w = walk(p); return JSON.stringify(w); } catch {} }
    return v;
  }
  if (Array.isArray(v)) return v.map(walk);
  if (v && typeof v === 'object') { const o = {}; for (const k in v) o[k] = walk(v[k]); return o; }
  return v;
}
const db = new Database('/app/data/storage.sqlite', {readonly: true, fileMustExist: true});
const out = {};
for (const t of ['provider_connections','provider_nodes','api_keys','combos','model_combo_mappings','key_value','model_context_overrides','model_capability_overrides']) {
  out[t] = db.prepare(`SELECT * FROM ${t}`).all().map(walk);
}
process.stdout.write(JSON.stringify(out));
process.stderr.write(`rows: ${Object.entries(out).map(([k,v])=>k+'='+v.length).join(' ')} decrypt_fail=${fails}\n`);
