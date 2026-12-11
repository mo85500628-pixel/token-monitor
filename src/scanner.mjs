#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { loadMonitorConfig } from './config.mjs';
import { scanAllSources } from './sources/index.mjs';
import { aggregateSnapshot } from './aggregator.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const DEFAULT_APP_DIR = path.resolve(__dirname, '..');

function parseArgs(argv) {
  const args = { config: '', output: '', state: '', appDir: DEFAULT_APP_DIR, offline: false };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--config' && argv[i + 1]) args.config = argv[++i];
    else if (a === '--output' && argv[i + 1]) args.output = argv[++i];
    else if (a === '--state' && argv[i + 1]) args.state = argv[++i];
    else if (a === '--app-dir' && argv[i + 1]) args.appDir = path.resolve(argv[++i]);
    else if (a === '--offline') args.offline = true;
  }
  if (!args.config) args.config = path.join(args.appDir, 'monitor-config.json');
  return args;
}

function readJsonOptional(filePath, fallback) {
  try {
    if (filePath && fs.existsSync(filePath)) {
      return JSON.parse(fs.readFileSync(filePath, 'utf8').replace(/^\uFEFF/, ''));
    }
  } catch { /* ignore */ }
  return fallback;
}

function writeJsonAtomic(filePath, value) {
  const tmp = `${filePath}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(value), 'utf8');
  fs.renameSync(tmp, filePath);
}

export function runScan(options = {}) {
  const t0 = performance.now();
  const appDir = options.appDir || DEFAULT_APP_DIR;
  const configPath = options.config || path.join(appDir, 'monitor-config.json');
  const cfg = loadMonitorConfig(configPath, appDir);

  let fileState = {};
  if (options.state && fs.existsSync(options.state)) {
    const loaded = readJsonOptional(options.state, null);
    if (loaded && loaded.schemaVersion === 'node-v1' && loaded.files) {
      fileState = loaded.files;
    }
  }

  const scanResult = scanAllSources(cfg, fileState);
  const dataDir = path.join(appDir, 'data');
  const notes = readJsonOptional(path.join(dataDir, 'heatmap-notes.json'), readJsonOptional(path.join(appDir, 'heatmap-notes.json'), {}));
  const ui = readJsonOptional(path.join(dataDir, 'heatmap-config.json'), readJsonOptional(path.join(appDir, 'heatmap-config.json'), {}));
  const data = aggregateSnapshot({
    cfg,
    records: scanResult.records,
    diagnostics: scanResult.diagnostics,
    sessionMeta: scanResult.sessionMeta,
    filesSeenCount: scanResult.filesSeenCount,
    reusedFiles: scanResult.reusedFiles,
    rebuiltFiles: scanResult.rebuiltFiles,
    notes,
    ui,
    includeAllToolsInQuota: Boolean(options.includeAllToolsInQuota),
  });

  const elapsedMs = Math.round((performance.now() - t0) * 10) / 10;
  data.diagnostics.elapsedMs = elapsedMs;

  if (options.state) {
    writeJsonAtomic(options.state, {
      schemaVersion: 'node-v1',
      updatedAt: new Date().toISOString(),
      files: fileState,
    });
  }

  const bundle = {
    ok: true,
    engine: 'node-scanner-v1',
    elapsedMs,
    data,
  };

  if (options.output) {
    writeJsonAtomic(options.output, bundle);
  }

  return bundle;
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  const args = parseArgs(process.argv.slice(2));
  const bundle = runScan(args);
  if (!args.output) {
    process.stdout.write(JSON.stringify(bundle) + '\n');
  }
}
