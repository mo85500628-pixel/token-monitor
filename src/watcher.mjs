import fs from 'node:fs';

export class SourceWatcher {
  constructor(onDirty) {
    this.onDirty = onDirty;
    this.watchers = [];
    this.signature = '';
    this.debounceTimer = null;
    this.eventsCount = 0;
    this.error = '';
    this.enabled = false;
  }

  configure(sources, { enabled = true, debounceMs = 10000 } = {}) {
    this.enabled = Boolean(enabled);
    const active = [];
    const parts = [`enabled=${this.enabled}`, `debounce=${debounceMs}`];
    for (const s of sources || []) {
      const present = Boolean(s.enabled && s.root && fs.existsSync(s.root) && fs.statSync(s.root).isDirectory());
      parts.push(`${s.id}|${s.root}|${s.filter}|${Boolean(s.enabled)}|${present}`);
      if (present) active.push(s);
    }
    const sig = parts.join('\n');
    if (sig === this.signature) return false;

    this.close();
    this.signature = sig;
    this.error = '';
    if (!this.enabled) return true;

    for (const s of active) {
      try {
        const w = fs.watch(s.root, { recursive: true }, () => {
          this.eventsCount++;
          if (this.debounceTimer) clearTimeout(this.debounceTimer);
          this.debounceTimer = setTimeout(() => {
            this.debounceTimer = null;
            this.onDirty(s.id);
          }, debounceMs);
        });
        w.on('error', err => {
          this.error = `来源目录监听异常 (${s.id}): ${err.message}`;
        });
        this.watchers.push({ id: s.id, watcher: w });
      } catch (err) {
        this.error = `来源目录变更通知不可用 (${s.id}): ${err.message}`;
      }
    }
    return true;
  }

  status() {
    return {
      sourceWatchEnabled: this.enabled && this.watchers.length > 0,
      sourceWatchEvents: this.eventsCount,
      sourceWatchError: this.error,
      watchedCount: this.watchers.length,
    };
  }

  close() {
    if (this.debounceTimer) {
      clearTimeout(this.debounceTimer);
      this.debounceTimer = null;
    }
    for (const entry of this.watchers) {
      try { entry.watcher.close(); } catch { /* ignore */ }
    }
    this.watchers = [];
  }
}
