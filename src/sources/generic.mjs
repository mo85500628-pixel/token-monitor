import fs from 'node:fs';
import path from 'node:path';
import { formatLocalDay, formatLocalHour } from './kimi.mjs';

function pickNum(obj, keys) {
  if (!obj || typeof obj !== 'object') return 0;
  for (const k of keys) {
    if (obj[k] !== undefined && obj[k] !== null) {
      const n = Number(obj[k]);
      if (Number.isFinite(n)) return Math.trunc(n);
    }
  }
  return 0;
}

export function readGenericJsonlFile(filePath, stat, _projects, _sessionMeta, toolName = 'Custom') {
  const session = path.basename(filePath, path.extname(filePath));
  const project = path.basename(path.dirname(filePath));
  const text = fs.readFileSync(filePath, 'utf8');
  const lines = text.split(/\r?\n/);
  const records = [];
  let invalidRecords = 0;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (!line || !line.includes('{')) continue;
    if (!/(usage|input_tokens|prompt_tokens|output_tokens|completion_tokens)/i.test(line)) continue;
    let j;
    try { j = JSON.parse(line); } catch { invalidRecords++; continue; }
    const u = j?.usage || j?.message?.usage || j?.response?.usage || j;
    const input = pickNum(u, ['input_tokens', 'prompt_tokens', 'inputOther', 'input']);
    const output = pickNum(u, ['output_tokens', 'completion_tokens', 'output']);
    const cacheRead = pickNum(u, ['cache_read_input_tokens', 'cache_read_tokens', 'cached_tokens', 'inputCacheRead', 'cacheRead']);
    const cacheWrite = pickNum(u, ['cache_creation_input_tokens', 'cache_write_tokens', 'inputCacheCreation', 'cacheWrite']);
    if (input === 0 && output === 0 && cacheRead === 0 && cacheWrite === 0) continue;

    const model = String(j?.model || j?.message?.model || j?.payload?.model || '(unknown)');
    const rawTs = j?.timestamp ?? j?.created_at ?? j?.time ?? null;
    let dt = null;
    if (typeof rawTs === 'number' && Number.isFinite(rawTs)) {
      dt = new Date(rawTs > 1e12 ? rawTs : rawTs * 1000);
    } else if (typeof rawTs === 'string' && rawTs) {
      dt = new Date(rawTs);
    }
    if (!dt || Number.isNaN(dt.getTime())) dt = stat.mtime;

    records.push({
      eventId: `line:${i + 1}`,
      tool: toolName || 'Custom',
      sourceFile: filePath,
      model,
      day: formatLocalDay(dt),
      hour: formatLocalHour(dt),
      ts: dt.getTime(),
      session,
      project,
      input,
      output,
      cacheRead,
      cacheWrite,
    });
  }

  return { records, invalidRecords, project };
}
