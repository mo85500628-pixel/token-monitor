import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { readKimiFile } from './kimi.mjs';
import { readClaudeUsageFile } from './claude.mjs';
import { readCodexUsageFile } from './codex.mjs';
import { readAntigravityUsageFile } from './antigravity.mjs';
import { readGenericJsonlFile } from './generic.mjs';

export const SOURCE_PARSERS = {
  'kimi-code': readKimiFile,
  'claude-jsonl': readClaudeUsageFile,
  'codex-jsonl': readCodexUsageFile,
  'antigravity-jsonl': readAntigravityUsageFile,
  'generic-jsonl': readGenericJsonlFile,
};

function globToRegex(filter) {
  const escaped = String(filter || '*').replace(/[.+^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*').replace(/\?/g, '.');
  return new RegExp(`^${escaped}$`, 'i');
}

function collectFiles(rootDir, matcher, out = []) {
  let entries;
  try { entries = fs.readdirSync(rootDir, { withFileTypes: true }); }
  catch { return out; }
  for (const entry of entries) {
    const fullPath = path.join(rootDir, entry.name);
    if (entry.isDirectory()) {
      collectFiles(fullPath, matcher, out);
    } else if (entry.isFile() && matcher.test(entry.name)) {
      out.push(fullPath);
    }
  }
  return out;
}

export function loadKimiProjectIndex() {
  const map = new Map();
  const home = process.env.USERPROFILE || process.env.HOME || os.homedir();
  const idxPath = path.join(home, '.kimi-code', 'projects.json');
  try {
    if (fs.existsSync(idxPath)) {
      const raw = JSON.parse(fs.readFileSync(idxPath, 'utf8').replace(/^\uFEFF/, ''));
      if (raw && typeof raw === 'object') {
        for (const [k, v] of Object.entries(raw)) {
          if (typeof v === 'string') map.set(k, v);
          else if (v && typeof v === 'object' && v.project) map.set(k, String(v.project));
        }
      }
    }
  } catch { /* ignore */ }
  return map;
}

export function scanAllSources(cfg, fileState = {}) {
  const projects = loadKimiProjectIndex();
  const sessionMeta = {};
  const allRecords = [];
  const diagnostics = [];
  const filesSeen = new Set();
  const changedFiles = [];
  const removedFiles = [];
  let reusedFiles = 0;
  let rebuiltFiles = 0;

  for (const adapter of cfg.sources) {
    const t0 = performance.now();
    const rootPresent = Boolean(adapter.root && fs.existsSync(adapter.root) && fs.statSync(adapter.root).isDirectory());
    const diag = {
      id: adapter.id,
      tool: adapter.tool,
      optional: Boolean(adapter.optional),
      rootPresent,
      status: 'ok',
      files: 0,
      inventoryMode: 'full',
      cachedFiles: 0,
      records: 0,
      invalidRecords: 0,
      invalidRecordsKnown: true,
      failedFiles: 0,
      elapsedMs: 0,
      error: '',
    };

    if (!adapter.enabled) {
      diag.inventoryMode = 'disabled';
      diag.status = 'disabled';
      diag.error = '来源已在配置中停用；历史记录归档';
      diag.elapsedMs = Math.round(performance.now() - t0);
      diagnostics.push(diag);
      continue;
    }

    if (!rootPresent) {
      diag.inventoryMode = 'missing';
      diag.status = 'missing';
      diag.error = '来源目录不存在或未安装；已有记录归档';
      diag.elapsedMs = Math.round(performance.now() - t0);
      diagnostics.push(diag);
      continue;
    }

    const parserFn = SOURCE_PARSERS[adapter.parser];
    if (!parserFn) {
      diag.status = 'error';
      diag.failedFiles = 1;
      diag.error = `来源适配器解析器不在白名单中: ${adapter.parser}`;
      diag.elapsedMs = Math.round(performance.now() - t0);
      diagnostics.push(diag);
      continue;
    }

    const files = collectFiles(adapter.root, globToRegex(adapter.filter));
    diag.files = files.length;

    for (const filePath of files) {
      filesSeen.add(filePath);
      try {
        const stat = fs.statSync(filePath);
        const cached = fileState[filePath];
        const mtimeMs = Math.trunc(stat.mtimeMs);
        const ctimeMs = Math.trunc(stat.birthtimeMs || stat.ctimeMs);
        if (cached && !cached.archived && cached.parser === adapter.parser && cached.size === stat.size && cached.mtimeMs === mtimeMs && cached.ctimeMs === ctimeMs) {
          reusedFiles++;
          diag.cachedFiles++;
          for (const r of cached.recs) allRecords.push(r);
          diag.records += cached.recs.length;
          diag.invalidRecords += cached.invalidRecords || 0;
          if (cached.sessionMeta) Object.assign(sessionMeta, cached.sessionMeta);
          continue;
        }
        rebuiltFiles++;
        changedFiles.push(filePath);
        const localMeta = {};
        const parsed = parserFn(filePath, stat, projects, localMeta, adapter.tool);
        Object.assign(sessionMeta, localMeta);
        fileState[filePath] = {
          parser: adapter.parser,
          size: stat.size,
          mtimeMs,
          ctimeMs,
          recs: parsed.records,
          invalidRecords: parsed.invalidRecords || 0,
          project: parsed.project || '',
          sessionMeta: localMeta,
          archived: false,
        };
        for (const r of parsed.records) allRecords.push(r);
        diag.records += parsed.records.length;
        diag.invalidRecords += parsed.invalidRecords || 0;
      } catch (err) {
        diag.failedFiles++;
        diag.status = 'partial';
        if (!diag.error) diag.error = `文件读取/解析失败: ${err.message}`;
        const cached = fileState[filePath];
        if (cached && !cached.archived && Array.isArray(cached.recs)) {
          for (const r of cached.recs) allRecords.push(r);
          diag.records += cached.recs.length;
          diag.cachedFiles++;
        }
      }
    }

    diag.elapsedMs = Math.round(performance.now() - t0);
    diagnostics.push(diag);
  }

  for (const [filePath, entry] of Object.entries(fileState)) {
    if (!filesSeen.has(filePath) && !entry.archived) {
      entry.archived = true;
      entry.archivedAt = new Date().toISOString();
      removedFiles.push(filePath);
    }
  }

  return {
    records: allRecords,
    diagnostics,
    sessionMeta,
    filesSeenCount: filesSeen.size,
    reusedFiles,
    rebuiltFiles,
    changedFiles,
    removedFiles,
  };
}
