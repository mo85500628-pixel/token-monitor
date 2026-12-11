import fs from 'node:fs';
import path from 'node:path';
import { formatLocalDay, formatLocalHour } from './kimi.mjs';

function inferProjectFromToolCalls(toolCalls) {
  if (!Array.isArray(toolCalls)) return '';
  for (const tc of toolCalls) {
    const args = tc?.args;
    if (!args || typeof args !== 'object') continue;
    for (const val of Object.values(args)) {
      if (typeof val !== 'string') continue;
      // Match workspace folder paths like ...\my-code\<project>\... or ...\projects\<project>\...
      const cleaned = val.replace(/^["']|["']$/g, '').replace(/\\\\/g, '\\');
      if (cleaned.toLowerCase().includes('\\.gemini\\')) continue;
      const m = /(?:Desktop\\my-code|projects|workspace|repos)[\\/]([^\\/"':\s]+)/i.exec(cleaned);
      if (m && m[1] && !m[1].startsWith('.') && m[1].length <= 80) {
        return m[1];
      }
    }
  }
  return '';
}

export function readAntigravityUsageFile(filePath, stat) {
  const dir = path.dirname(filePath);
  let session = path.basename(dir);
  if (session === 'logs') {
    const parentDir = path.dirname(dir);
    if (parentDir && path.basename(parentDir) === '.system_generated') {
      const convDir = path.dirname(parentDir);
      if (convDir) session = path.basename(convDir);
    }
  }

  const text = fs.readFileSync(filePath, 'utf8');
  const lines = text.split(/\r?\n/);
  const records = [];
  let invalidRecords = 0;
  let inferredProject = '';

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (!line || (!line.includes('"input_tokens"') && !line.includes('"output_tokens"'))) continue;
    let j;
    try { j = JSON.parse(line); } catch { invalidRecords++; continue; }
    if (!inferredProject && Array.isArray(j.tool_calls)) {
      inferredProject = inferProjectFromToolCalls(j.tool_calls);
    }
    try {
      const inputTokens = Math.trunc(Number(j.input_tokens) || 0);
      const outputTokens = Math.trunc(Number(j.output_tokens) || 0);
      const cacheReadTokens = Math.trunc(Number(j.cache_read_tokens) || 0);
      const cacheWriteTokens = Math.trunc(Number(j.cache_write_tokens) || 0);
      if (inputTokens === 0 && outputTokens === 0 && cacheReadTokens === 0 && cacheWriteTokens === 0) continue;

      const model = j.model ? String(j.model) : '(unknown)';
      let dt = j.created_at ? new Date(j.created_at) : null;
      if (!dt || Number.isNaN(dt.getTime())) dt = stat.mtime;

      const eventId = j.step_index !== undefined && j.step_index !== null ? `step:${j.step_index}` : `line:${i + 1}`;
      records.push({
        eventId,
        tool: 'Antigravity',
        sourceFile: filePath,
        model,
        day: formatLocalDay(dt),
        hour: formatLocalHour(dt),
        ts: dt.getTime(),
        session,
        project: '',
        input: inputTokens,
        output: outputTokens,
        cacheRead: cacheReadTokens,
        cacheWrite: cacheWriteTokens,
      });
    } catch { invalidRecords++; }
  }

  if (inferredProject) {
    for (const r of records) r.project = inferredProject;
  }

  return { records, invalidRecords, project: inferredProject };
}
