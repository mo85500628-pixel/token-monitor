import fs from 'node:fs';
import path from 'node:path';
import { formatLocalDay } from './kimi.mjs';

export function readCodexUsageFile(filePath, stat) {
  const text = fs.readFileSync(filePath, 'utf8');
  const lines = text.split(/\r?\n/);
  let invalidRecords = 0;
  const segmentMarks = [];
  let currentModel = '(unknown)';
  let pendingUsage = null;

  for (const line of lines) {
    if (!line) continue;
    if (line.includes('turn_context')) {
      let nextModel = '';
      try {
        const turn = JSON.parse(line);
        if (turn?.type === 'turn_context' && turn.payload?.model) {
          nextModel = String(turn.payload.model);
        }
      } catch { invalidRecords++; }
      if (nextModel && nextModel !== currentModel) {
        if (pendingUsage) segmentMarks.push({ model: currentModel, line: pendingUsage });
        pendingUsage = null;
        currentModel = nextModel;
      }
      continue;
    }
    if (line.includes('total_token_usage')) {
      pendingUsage = line;
    }
  }
  if (pendingUsage) segmentMarks.push({ model: currentModel, line: pendingUsage });

  const segments = new Map();
  let prevInput = 0;
  let prevOutput = 0;
  let prevCached = 0;

  for (const mark of segmentMarks) {
    let usage = null;
    try { usage = JSON.parse(mark.line)?.payload?.info?.total_token_usage; } catch { invalidRecords++; continue; }
    if (!usage) continue;
    const totalInput = Math.trunc(Number(usage.input_tokens) || 0);
    const totalOutput = Math.trunc(Number(usage.output_tokens) || 0);
    const totalCached = Math.trunc(Number(usage.cached_input_tokens) || 0);
    let deltaInput = totalInput - prevInput;
    let deltaOutput = totalOutput - prevOutput;
    let deltaCached = totalCached - prevCached;
    if (deltaInput < 0 || deltaOutput < 0 || deltaCached < 0) {
      deltaInput = totalInput;
      deltaOutput = totalOutput;
      deltaCached = totalCached;
    }
    prevInput = totalInput;
    prevOutput = totalOutput;
    prevCached = totalCached;

    const key = String(mark.model);
    if (!segments.has(key)) segments.set(key, { input: 0, output: 0, cacheRead: 0 });
    const seg = segments.get(key);
    seg.input += Math.max(0, deltaInput - deltaCached);
    seg.output += deltaOutput;
    seg.cacheRead += deltaCached;
  }

  const day = formatLocalDay(stat.mtime);
  const session = path.basename(filePath, path.extname(filePath));
  const records = [];
  for (const [key, seg] of segments.entries()) {
    if (seg.input === 0 && seg.output === 0 && seg.cacheRead === 0) continue;
    records.push({
      eventId: `token-count:${key}`,
      tool: 'Codex',
      sourceFile: filePath,
      model: key,
      day,
      hour: '',
      ts: 0,
      session,
      project: '',
      input: seg.input,
      output: seg.output,
      cacheRead: seg.cacheRead,
      cacheWrite: 0,
    });
  }

  return { records, invalidRecords, project: '' };
}
