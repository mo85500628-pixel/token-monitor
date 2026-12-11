import fs from 'node:fs';
import path from 'node:path';

export function formatLocalDay(dt) {
  const y = dt.getFullYear();
  const m = String(dt.getMonth() + 1).padStart(2, '0');
  const d = String(dt.getDate()).padStart(2, '0');
  return `${y}-${m}-${d}`;
}

export function formatLocalHour(dt) {
  return String(dt.getHours()).padStart(2, '0');
}

export function readKimiFile(filePath, stat, projects, sessionMeta) {
  const dir = path.dirname(filePath);
  let sessionDir = path.dirname(dir);
  if (path.basename(sessionDir) === 'agents') {
    sessionDir = path.dirname(sessionDir);
  }
  const session = path.basename(sessionDir);
  const project = projects.get(session) || '';

  const meta = { title: '', project };
  const stateJson = path.join(sessionDir, 'state.json');
  try {
    if (fs.existsSync(stateJson)) {
      const st = JSON.parse(fs.readFileSync(stateJson, 'utf8').replace(/^\uFEFF/, ''));
      if (st && st.title) meta.title = String(st.title);
    }
  } catch { /* ignore */ }
  sessionMeta[session] = meta;

  const buf = fs.readFileSync(filePath);
  const endsWithNewline = buf.length === 0 || buf[buf.length - 1] === 10;
  const text = buf.toString('utf8');
  const lines = text.split(/\r?\n/);
  const limit = endsWithNewline ? lines.length : Math.max(0, lines.length - 1);

  const records = [];
  let invalidRecords = 0;
  let recordOrdinal = 0;

  for (let i = 0; i < limit; i++) {
    const line = lines[i];
    if (!line || !line.includes('"type":"usage.record"')) continue;
    let j;
    try { j = JSON.parse(line); } catch { invalidRecords++; continue; }
    if (!j || !j.usage) { invalidRecords++; continue; }
    try {
      const ts = Math.trunc(Number(j.time) || 0);
      const dt = new Date(ts);
      records.push({
        eventId: `record:${recordOrdinal}`,
        tool: 'Kimi Code',
        sourceFile: filePath,
        model: String(j.model || ''),
        day: formatLocalDay(dt),
        hour: formatLocalHour(dt),
        ts,
        session,
        project,
        input: Math.trunc(Number(j.usage.inputOther) || 0),
        output: Math.trunc(Number(j.usage.output) || 0),
        cacheRead: Math.trunc(Number(j.usage.inputCacheRead) || 0),
        cacheWrite: Math.trunc(Number(j.usage.inputCacheCreation) || 0),
      });
      recordOrdinal++;
    } catch { invalidRecords++; }
  }

  return { records, invalidRecords, project };
}
