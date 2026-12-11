import fs from 'node:fs';
import path from 'node:path';
import { formatLocalDay, formatLocalHour } from './kimi.mjs';

export function readClaudeUsageFile(filePath) {
  const session = path.basename(filePath, path.extname(filePath));
  const project = path.basename(path.dirname(filePath));
  const text = fs.readFileSync(filePath, 'utf8');
  const lines = text.split(/\r?\n/);
  const records = [];
  let invalidRecords = 0;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (!line || !line.includes('"usage"')) continue;
    let j;
    try { j = JSON.parse(line); } catch { invalidRecords++; continue; }
    const usage = j?.message?.usage;
    if (!usage) continue;
    try {
      let day = '';
      let ts = 0;
      if (j.timestamp) {
        const dt = new Date(j.timestamp);
        if (!Number.isNaN(dt.getTime())) {
          day = formatLocalDay(dt);
          ts = dt.getTime();
        }
      }
      records.push({
        eventId: `line:${i + 1}`,
        tool: 'Claude Code',
        sourceFile: filePath,
        model: String(j.message.model || ''),
        day,
        hour: '',
        ts,
        session,
        project,
        input: Math.trunc(Number(usage.input_tokens) || 0),
        output: Math.trunc(Number(usage.output_tokens) || 0),
        cacheRead: Math.trunc(Number(usage.cache_read_input_tokens) || 0),
        cacheWrite: Math.trunc(Number(usage.cache_creation_input_tokens) || 0),
      });
    } catch { invalidRecords++; }
  }

  return { records, invalidRecords, project };
}
