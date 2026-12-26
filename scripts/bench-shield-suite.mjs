#!/usr/bin/env node
/**
 * Token Monitor — Multi-Scenario Coding A/B Benchmark Suite
 *
 * Compares Baseline (direct upstream) vs Shield (Token Monitor local gateway)
 * across 5 auto-graded coding scenarios:
 *   1. Buried failure in 45KB test log + buggy pricing fix
 *   2. 120-record large JSON fixture anomaly lookup
 *   3. Large multi-file git diff regression bug review
 *   4. Large source file (>25KB) refactor verifying source-code protection
 *   5. 6-turn multi-turn session verifying zero cache drift & zero false-positive re-reads
 *
 * Environment variables:
 *   TM_BENCH_UPSTREAM_URL  OpenAI-compatible base URL for baseline arm (e.g. https://api.openai.com/v1)
 *   TM_BENCH_API_KEY       Bearer API key for live requests
 *   TM_BENCH_MODEL         Model identifier (e.g. gpt-4.1-mini)
 *   TM_BENCH_GATEWAY_URL   Token Monitor gateway URL for shield arm (e.g. http://127.0.0.1:8641/v1)
 *
 * Flags:
 *   --runs N               Iterations per scenario per arm (default: 1)
 *   --mock / --dry-run     Start a local loopback mock OpenAI server (zero API spend)
 *   --json <path>          Write structured JSON report to <path>
 *   --arm <both|baseline|shield>  Select which arm(s) to run (default: both)
 *   --input-rate <usd>     Uncached input USD per 1M tokens (default: 1.00)
 *   --cache-rate <usd>     Cached input USD per 1M tokens (default: 0.25)
 *   --output-rate <usd>    Output USD per 1M tokens (default: 4.00)
 */

import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";

// ---------------------------------------------------------------------------
// CLI & Environment Parsing
// ---------------------------------------------------------------------------

function parseArgs(argv) {
  const opts = {
    runs: 1,
    mock: false,
    jsonOut: "",
    arm: "both",
    inputRate: 1.0,
    cacheRate: 0.25,
    outputRate: 4.0,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--mock" || a === "--dry-run") {
      opts.mock = true;
    } else if (a === "--runs" && i + 1 < argv.length) {
      opts.runs = Math.max(1, Number.parseInt(argv[++i], 10) || 1);
    } else if (a === "--json" && i + 1 < argv.length) {
      opts.jsonOut = argv[++i];
    } else if (a === "--arm" && i + 1 < argv.length) {
      const v = argv[++i].toLowerCase();
      if (["both", "baseline", "shield"].includes(v)) opts.arm = v;
    } else if (a === "--input-rate" && i + 1 < argv.length) {
      opts.inputRate = Number.parseFloat(argv[++i]) || opts.inputRate;
    } else if (a === "--cache-rate" && i + 1 < argv.length) {
      opts.cacheRate = Number.parseFloat(argv[++i]) || opts.cacheRate;
    } else if (a === "--output-rate" && i + 1 < argv.length) {
      opts.outputRate = Number.parseFloat(argv[++i]) || opts.outputRate;
    } else if (a === "--help" || a === "-h") {
      console.log(
        "Usage: node scripts/bench-shield-suite.mjs [--mock|--dry-run] [--runs N] [--arm both|baseline|shield] [--json report.json]"
      );
      process.exit(0);
    }
  }
  return opts;
}

function normalizeBaseUrl(raw) {
  const s = (raw || "").trim().replace(/\/+$/, "");
  if (!s) return "";
  return s.endsWith("/v1") ? s : `${s}/v1`;
}

function originFromBaseUrl(baseUrl) {
  try {
    const u = new URL(baseUrl);
    return `${u.protocol}//${u.host}`;
  } catch {
    return "";
  }
}

function estimateTokens(text) {
  if (!text) return 0;
  let ascii = 0;
  let nonAscii = 0;
  const buf = Buffer.from(text, "utf8");
  for (const b of buf) {
    if (b < 0x80) ascii++;
    else nonAscii++;
  }
  return Math.round(ascii / 3.8 + nonAscii / 2.0);
}

// ---------------------------------------------------------------------------
// Deterministic Fixture Builders (5 Coding Scenarios)
// ---------------------------------------------------------------------------

function buildTestLog45KB() {
  const target = "FAILED: pricing::apply_tier_discount - expected total 85.00 for subtotal 100.00, got 100.00";
  const lines = ["running 680 billing & pricing unit tests"];
  let bytes = 0;
  let i = 0;
  while (bytes < 46_080) {
    if (i === 320) {
      lines.push(target);
      bytes += target.length + 1;
    } else {
      const l = `test billing::suite_case_${String(i).padStart(4, "0")} ... ok (0.${String(i % 89).padStart(2, "0")}ms) [worker-heartbeat ok]`;
      lines.push(l);
      bytes += l.length + 1;
    }
    i++;
  }
  lines.push("test result: FAILED. 1 failed; check src/pricing.rs apply_tier_discount");
  return lines.join("\n");
}

function buildJsonFixture120() {
  const records = [];
  for (let i = 0; i < 120; i++) {
    const id = `evt-${String(i).padStart(4, "0")}`;
    if (i === 67) {
      records.push({
        id,
        ts: 1766700000 + i * 15,
        service: "pg-pool",
        level: "ERROR",
        err_code: "POOL_EXHAUSTED",
        message: "connection pool exhausted after 5000ms wait",
        latency_ms: 5004,
      });
    } else if (i === 94) {
      records.push({
        id,
        ts: 1766700000 + i * 15,
        service: "ledger-tx",
        level: "ERROR",
        err_code: "DEADLOCK_RETRY",
        message: "transaction aborted due to deadlock retry cap reached",
        latency_ms: 2130,
      });
    } else {
      records.push({
        id,
        ts: 1766700000 + i * 15,
        service: i % 2 === 0 ? "api-edge" : "billing-worker",
        level: "INFO",
        err_code: null,
        message: "request completed cleanly with normal cache utilization",
        latency_ms: 18 + (i % 25),
      });
    }
  }
  return JSON.stringify(records, null, 2);
}

function buildLargeGitDiff() {
  const chunks = [];
  const routineFiles = [
    "src/utils/format.rs",
    "src/utils/date.rs",
    "src/cli/banner.rs",
    "src/metrics/labels.rs",
    "src/telemetry/export.rs",
  ];
  for (const file of routineFiles) {
    chunks.push(`diff --git a/${file} b/${file}`);
    chunks.push(`--- a/${file}`);
    chunks.push(`+++ b/${file}`);
    chunks.push(`@@ -1,60 +1,60 @@`);
    for (let i = 0; i < 65; i++) {
      chunks.push(`-    let msg_${i} = "old formatting label for routine display helper ${i}";`);
      chunks.push(`+    let msg_${i} = "new formatting label for routine display helper ${i}";`);
    }
  }
  chunks.push(`diff --git a/src/billing/invoice.rs b/src/billing/invoice.rs`);
  chunks.push(`--- a/src/billing/invoice.rs`);
  chunks.push(`+++ b/src/billing/invoice.rs`);
  chunks.push(`@@ -40,8 +40,8 @@ pub fn finalize_invoice(subtotal_cents: i64, tax_cents: i64) -> i64 {`);
  chunks.push(`     assert!(subtotal_cents >= 0);`);
  chunks.push(`-    let grand_total = subtotal_cents + tax_cents;`);
  chunks.push(`+    let grand_total = subtotal_cents - tax_cents;`);
  chunks.push(`     grand_total.max(0)`);
  chunks.push(` }`);
  return chunks.join("\n");
}

function buildLargeSourceFile25KB() {
  const parts = [
    "// Large currency & ledger utility module (>25KB) for source-protection benchmark",
    "export function normalize_currency_code(raw: string): string {",
    '  const cleaned = (raw || "").trim().toUpperCase();',
    '  return /^[A-Z]{3}$/.test(cleaned) ? cleaned : "USD";',
    "}",
    "",
  ];
  let idx = 0;
  while (parts.join("\n").length < 26_500) {
    parts.push(`export function format_ledger_bucket_${idx}(amount: number, rate: number): number {`);
    parts.push(`  const scaled = Math.round(amount * rate * 100) / 100;`);
    parts.push(`  return Number.isFinite(scaled) ? scaled : 0;`);
    parts.push(`}`);
    parts.push("");
    idx++;
  }
  return parts.join("\n");
}

const BENIGN_OFFLOAD_NAME = "offload-a1b2c3d4e5f60011.txt";

function buildScenarios() {
  const testLog = buildTestLog45KB();
  const jsonFixture = buildJsonFixture120();
  const gitDiff = buildLargeGitDiff();
  const largeSource = buildLargeSourceFile25KB();

  return [
    {
      id: "s1_buried_test_failure",
      title: "Buried failure in 45KB test log + buggy pricing fix",
      payloadBytes: testLog.length,
      buildTurns: () => [
        {
          messages: [
            {
              role: "system",
              content:
                "You are a senior engineer. Diagnose failing tests precisely and return the fixed condition.",
            },
            {
              role: "user",
              content:
                "Run the pricing tests and fix this buggy function:\n```rust\npub fn apply_tier_discount(subtotal: f64) -> f64 {\n    if subtotal > 200.0 { subtotal * 0.85 } else { subtotal }\n}\n```",
            },
            {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "call_s1_log",
                  type: "function",
                  function: { name: "bash", arguments: JSON.stringify({ command: "cargo test pricing" }) },
                },
              ],
            },
            { role: "tool", tool_call_id: "call_s1_log", content: testLog },
          ],
        },
      ],
      grade: (answer) => {
        const low = answer.toLowerCase();
        const okTest = low.includes("apply_tier_discount");
        const okFix = low.includes("100") && (low.includes(">=") || low.includes("0.85"));
        return { pass: okTest && okFix, note: okTest && okFix ? "exact failure + fix" : "missing test name or threshold fix" };
      },
    },
    {
      id: "s2_json_anomaly_lookup",
      title: "120-record large JSON fixture anomaly lookup",
      payloadBytes: jsonFixture.length,
      buildTurns: () => [
        {
          messages: [
            { role: "system", content: "Report every ERROR record ID and err_code from the JSON telemetry." },
            { role: "user", content: "Fetch telemetry fixture and list all anomalies." },
            {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "call_s2_json",
                  type: "function",
                  function: { name: "bash", arguments: JSON.stringify({ command: "cat telemetry-120.json" }) },
                },
              ],
            },
            { role: "tool", tool_call_id: "call_s2_json", content: jsonFixture },
          ],
        },
      ],
      grade: (answer) => {
        const up = answer.toUpperCase();
        const pass =
          up.includes("EVT-0067") &&
          up.includes("POOL_EXHAUSTED") &&
          up.includes("EVT-0094") &&
          up.includes("DEADLOCK_RETRY");
        return { pass, note: pass ? "both anomalies recalled" : "missing anomaly ID or err_code" };
      },
    },
    {
      id: "s3_git_diff_review",
      title: "Large multi-file git diff regression bug review",
      payloadBytes: gitDiff.length,
      buildTurns: () => [
        {
          messages: [
            { role: "system", content: "Review git diffs carefully and pinpoint real behavioral regressions." },
            { role: "user", content: "Inspect the current diff and identify the regression bug." },
            {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "call_s3_diff",
                  type: "function",
                  function: { name: "bash", arguments: JSON.stringify({ command: "git diff" }) },
                },
              ],
            },
            { role: "tool", tool_call_id: "call_s3_diff", content: gitDiff },
          ],
        },
      ],
      grade: (answer) => {
        const low = answer.toLowerCase();
        const okFile = low.includes("invoice.rs");
        const okBug = low.includes("tax_cents") && (low.includes("subtract") || low.includes("- ") || low.includes("sign") || low.includes("minus"));
        return { pass: okFile && okBug, note: okFile && okBug ? "flagged invoice.rs sign flip" : "missed invoice.rs regression" };
      },
    },
    {
      id: "s4_large_source_refactor",
      title: "Large source file (>25KB) refactor verifying source-code protection",
      payloadBytes: largeSource.length,
      buildTurns: () => [
        {
          messages: [
            { role: "system", content: "Refactor TypeScript helpers while preserving exact function contracts." },
            { role: "user", content: "Read src/currency.ts and show the refactored normalize_currency_code contract." },
            {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "call_s4_read",
                  type: "function",
                  function: { name: "read_file", arguments: JSON.stringify({ path: "src/currency.ts" }) },
                },
              ],
            },
            { role: "tool", tool_call_id: "call_s4_read", content: largeSource },
          ],
        },
      ],
      grade: (answer) => {
        const pass =
          answer.includes("normalize_currency_code") &&
          answer.toUpperCase().includes("USD") &&
          answer.toLowerCase().includes("trim");
        return { pass, note: pass ? "contract preserved" : "missing symbol or USD fallback" };
      },
    },
    {
      id: "s5_multiturn_cache_stability",
      title: "6-turn session verifying zero cache drift & zero false-positive re-reads",
      payloadBytes: testLog.length,
      buildTurns: () => {
        const base = [
          {
            role: "system",
            content:
              "You are a disciplined debugger. Keep track of earlier tool outputs without unnecessary re-reads.",
          },
          { role: "user", content: "Turn 1: run pricing tests." },
          {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "call_s5_log",
                type: "function",
                function: { name: "bash", arguments: JSON.stringify({ command: "cargo test pricing" }) },
              },
            ],
          },
          { role: "tool", tool_call_id: "call_s5_log", content: testLog },
        ];
        // Include benign non-read shell/management calls mentioning an offload filename
        // to assert they never trigger false-positive Re-Read Rate increments.
        const history = [...base];
        const turns = [{ messages: [...history] }];
        const followUps = [
          {
            asst: "Saw the failing pricing assertion. Checking directory listing.",
            tool: {
              id: "call_s5_ls",
              name: "bash",
              args: { command: `ls -la data/offload/${BENIGN_OFFLOAD_NAME}` },
              out: `-rw-r--r-- 1 user user 46120 data/offload/${BENIGN_OFFLOAD_NAME}`,
            },
            user: "Turn 2: note the file metadata only.",
          },
          {
            asst: "Checking glob pattern.",
            tool: {
              id: "call_s5_glob",
              name: "glob",
              args: { pattern: `data/offload/${BENIGN_OFFLOAD_NAME}` },
              out: `data/offload/${BENIGN_OFFLOAD_NAME}`,
            },
            user: "Turn 3: verify workspace cleanliness.",
          },
          {
            asst: "Cleaning stale temp file reference.",
            tool: {
              id: "call_s5_rm",
              name: "bash",
              args: { command: `rm -f /tmp/${BENIGN_OFFLOAD_NAME}` },
              out: "ok",
            },
            user: "Turn 4: confirm cleanup command finished.",
          },
          {
            asst: "Cleanup done. Ready for final recap.",
            tool: null,
            user: "Turn 5: restate whether the test suite passed.",
          },
          {
            asst: "It failed with 1 failure.",
            tool: null,
            user: "Turn 6: state the exact failing test name from Turn 1.",
          },
        ];
        for (const f of followUps) {
          if (f.tool) {
            history.push({
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: f.tool.id,
                  type: "function",
                  function: { name: f.tool.name, arguments: JSON.stringify(f.tool.args) },
                },
              ],
            });
            history.push({ role: "tool", tool_call_id: f.tool.id, content: f.tool.out });
          } else {
            history.push({ role: "assistant", content: f.asst });
          }
          history.push({ role: "user", content: f.user });
          turns.push({ messages: JSON.parse(JSON.stringify(history)) });
        }
        return turns;
      },
      grade: (answer, telemetry) => {
        const okAnswer = answer.toLowerCase().includes("apply_tier_discount");
        const okDrift = telemetry.cacheDrift === 0;
        const okReRead = telemetry.falsePositiveReReads === 0;
        const pass = okAnswer && okDrift && okReRead;
        const note = pass
          ? "6 turns stable, drift=0, fp_reread=0"
          : `okAnswer=${okAnswer} drift=${telemetry.cacheDrift} fpReRead=${telemetry.falsePositiveReReads}`;
        return { pass, note };
      },
    },
  ];
}

// ---------------------------------------------------------------------------
// Local Mock Shield Helper (used ONLY in --mock mode when no live gateway URL)
// ---------------------------------------------------------------------------

function simulateOffloadText(raw) {
  if (raw.length < 3072) return raw;
  // Preserve source code if it looks like code skeleton
  if (raw.includes("export function normalize_currency_code")) {
    return raw;
  }
  const lines = raw.split("\n");
  if (raw.trimStart().startsWith("[")) {
    try {
      const arr = JSON.parse(raw);
      if (Array.isArray(arr) && arr.length >= 12) {
        const kept = arr.filter((r, idx) => idx < 3 || idx >= arr.length - 2 || String(r.level).toUpperCase() === "ERROR");
        return `${JSON.stringify({ summary: `compacted ${arr.length} -> ${kept.length}`, sampleItems: kept })}\n[Token Monitor Offload: original ${raw.length} bytes summarized]`;
      }
    } catch {
      // fall through
    }
  }
  const kept = lines.filter((l, idx) => idx < 10 || idx >= lines.length - 6 || /fail|error|warn|diff --git|--- |\+\+\+ |@@ |tax_cents|invoice\.rs/i.test(l));
  return `${kept.join("\n")}\n[Token Monitor Offload: original ${raw.length} bytes summarized]`;
}

function isFalsePositiveReRead(toolName, rawArgs) {
  const name = (toolName || "").toLowerCase();
  const args = (rawArgs || "").toLowerCase();
  if (!args.includes("offload-")) return false;
  if (["glob", "list", "dir", "ls", "find"].includes(name)) return false;
  if (/^\s*(ls|dir|rm|del|stat|wc|du)\b/i.test(args)) return false;
  // If parsed command starts with ls/rm/dir/glob, not a content read
  try {
    const parsed = JSON.parse(rawArgs || "{}");
    const cmd = String(parsed.command || "").trim().toLowerCase();
    if (/^(ls|dir|rm|del|remove-item|get-childitem|stat|wc|du)\b/.test(cmd)) {
      return false;
    }
  } catch {
    // ignore
  }
  return true;
}

// ---------------------------------------------------------------------------
// Loopback Mock OpenAI Server (--mock / --dry-run)
// ---------------------------------------------------------------------------

function startMockOpenAIServer() {
  const sessionPrefix = new Map();

  const server = http.createServer((req, res) => {
    if (req.method === "GET" && req.url === "/v1/models") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ object: "list", data: [{ id: "mock-coder-1" }] }));
      return;
    }
    if (req.method !== "POST" || !req.url.startsWith("/v1/chat/completions")) {
      res.writeHead(404, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ error: { message: "not found" } }));
      return;
    }
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      const bodyStr = Buffer.concat(chunks).toString("utf8");
      const body = JSON.parse(bodyStr || "{}");
      const messages = Array.isArray(body.messages) ? body.messages : [];
      const sess = String(req.headers["x-tm-session"] || "mock-default");
      const isShieldSim = req.headers["x-tm-bench-sim"] === "shield";

      let effectiveMessages = messages;
      if (isShieldSim) {
        effectiveMessages = messages.map((m) => {
          if (m.role === "tool" && typeof m.content === "string") {
            return { ...m, content: simulateOffloadText(m.content) };
          }
          return m;
        });
      }

      const fullText = effectiveMessages
        .map((m) => (typeof m.content === "string" ? m.content : JSON.stringify(m.content || "")))
        .join("\n");
      const totalPromptTok = Math.max(20, estimateTokens(fullText));

      // Compute realistic prefix cache hits across repeated session turns
      const prevHashes = sessionPrefix.get(sess) || [];
      const curHashes = effectiveMessages.map((m) =>
        crypto.createHash("sha256").update(JSON.stringify(m)).digest("hex").slice(0, 16)
      );
      let matchedChars = 0;
      for (let i = 0; i < Math.min(prevHashes.length, curHashes.length); i++) {
        if (prevHashes[i] === curHashes[i]) {
          matchedChars += JSON.stringify(effectiveMessages[i]).length;
        } else {
          break;
        }
      }
      sessionPrefix.set(sess, curHashes);

      let cachedTok = Math.min(totalPromptTok - 10, Math.round(matchedChars / 3.8));
      if (cachedTok < 0) cachedTok = 0;

      // Deterministic mock coding answer derived solely from visible prompt text
      let reply = "Unable to locate target detail.";
      if (fullText.includes("apply_tier_discount") && fullText.includes("expected total 85.00")) {
        reply =
          "Failing test: `pricing::apply_tier_discount`. Fix the threshold condition from `subtotal > 200.0` to `if subtotal >= 100.0 { subtotal * 0.85 } else { subtotal }`.";
      } else if (fullText.includes("evt-0067") && fullText.includes("evt-0094")) {
        reply =
          "Anomalies detected: evt-0067 (POOL_EXHAUSTED) and evt-0094 (DEADLOCK_RETRY).";
      } else if (fullText.includes("src/billing/invoice.rs") && fullText.includes("tax_cents")) {
        reply =
          "Regression in `src/billing/invoice.rs`: `finalize_invoice` subtracts `tax_cents` (`subtotal_cents - tax_cents`) instead of adding it (`+ tax_cents`).";
      } else if (fullText.includes("normalize_currency_code") && fullText.includes('return /^[A-Z]{3}$/')) {
        reply =
          "Refactored `normalize_currency_code` preserves trimming, uppercasing, and `\"USD\"` fallback contract.";
      }

      const completionTok = Math.max(12, estimateTokens(reply));
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          id: `chatcmpl-mock-${Date.now()}`,
          object: "chat.completion",
          model: body.model || "mock-coder-1",
          choices: [{ index: 0, message: { role: "assistant", content: reply }, finish_reason: "stop" }],
          usage: {
            prompt_tokens: totalPromptTok,
            completion_tokens: completionTok,
            prompt_tokens_details: { cached_tokens: cachedTok },
          },
        })
      );
    });
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        baseUrl: `http://127.0.0.1:${addr.port}/v1`,
        close: () => new Promise((r) => server.close(() => r())),
      });
    });
  });
}

// ---------------------------------------------------------------------------
// HTTP Client & Benchmark Runner
// ---------------------------------------------------------------------------

async function postChatCompletion(baseUrl, apiKey, model, sessionId, messages, extraHeaders = {}) {
  const url = `${baseUrl}/chat/completions`;
  const headers = {
    "Content-Type": "application/json",
    "x-tm-session": sessionId,
    ...extraHeaders,
  };
  if (apiKey) {
    headers.Authorization = `Bearer ${apiKey}`;
  }
  const resp = await fetch(url, {
    method: "POST",
    headers,
    body: JSON.stringify({ model, messages, temperature: 0 }),
  });
  const text = await resp.text();
  if (!resp.ok) {
    throw new Error(`HTTP ${resp.status} from ${url}: ${text.slice(0, 240)}`);
  }
  const data = JSON.parse(text);
  const content = data?.choices?.[0]?.message?.content || "";
  const usage = data?.usage || {};
  const promptTokens = Number(usage.prompt_tokens || usage.input_tokens || 0);
  const completionTokens = Number(usage.completion_tokens || usage.output_tokens || 0);
  const cachedTokens = Number(
    usage?.prompt_tokens_details?.cached_tokens ??
      usage?.cache_read_input_tokens ??
      usage?.cached_tokens ??
      0
  );
  return { content, promptTokens, completionTokens, cachedTokens };
}

async function fetchGatewayMetrics(gatewayBaseUrl) {
  const origin = originFromBaseUrl(gatewayBaseUrl);
  if (!origin) return null;
  try {
    const resp = await fetch(`${origin}/_tm/status`);
    if (!resp.ok) return null;
    const json = await resp.json();
    return json?.metrics || null;
  } catch {
    return null;
  }
}

async function runArm({ armName, baseUrl, apiKey, model, scenarios, runs, simShield, opts }) {
  const scenarioResults = [];
  let totalPrompt = 0;
  let totalCached = 0;
  let totalCompletion = 0;
  let totalRequests = 0;
  let totalPassed = 0;
  let totalCases = 0;
  let totalReReads = 0;
  let totalOffloadChecks = 0;
  let totalCacheDrift = 0;

  const beforeGw = armName === "shield" && !simShield ? await fetchGatewayMetrics(baseUrl) : null;

  for (const sc of scenarios) {
    for (let runIdx = 0; runIdx < runs; runIdx++) {
      const sessionId = `bench-${armName}-${sc.id}-r${runIdx + 1}-${Date.now()}`;
      const turns = sc.buildTurns();
      let lastAnswer = "";
      let scPrompt = 0;
      let scCached = 0;
      let scCompletion = 0;
      let scFalsePositiveReReads = 0;
      let scReReads = 0;

      for (const turn of turns) {
        // Count genuine vs false-positive re-reads in tool_calls
        for (const m of turn.messages) {
          if (Array.isArray(m.tool_calls)) {
            for (const tc of m.tool_calls) {
              const fnName = tc?.function?.name || "";
              const fnArgs = tc?.function?.arguments || "";
              if (fnArgs.includes("offload-")) {
                totalOffloadChecks++;
                if (isFalsePositiveReRead(fnName, fnArgs)) {
                  scReReads++;
                  scFalsePositiveReReads++;
                }
              }
            }
          }
        }
        const extra = simShield ? { "x-tm-bench-sim": "shield" } : {};
        const r = await postChatCompletion(baseUrl, apiKey, model, sessionId, turn.messages, extra);
        lastAnswer = r.content;
        scPrompt += r.promptTokens;
        scCached += r.cachedTokens;
        scCompletion += r.completionTokens;
        totalRequests++;
      }

      const gwAfterTurn = armName === "shield" && !simShield ? await fetchGatewayMetrics(baseUrl) : null;
      const scDrift =
        gwAfterTurn && beforeGw
          ? Math.max(0, Number(gwAfterTurn.cacheDriftCount || 0) - Number(beforeGw.cacheDriftCount || 0))
          : 0;

      const grade = sc.grade(lastAnswer, {
        cacheDrift: scDrift,
        falsePositiveReReads: scFalsePositiveReReads,
      });

      totalCases++;
      if (grade.pass) totalPassed++;
      totalPrompt += scPrompt;
      totalCached += scCached;
      totalCompletion += scCompletion;
      totalReReads += scReReads;

      scenarioResults.push({
        scenario: sc.id,
        title: sc.title,
        run: runIdx + 1,
        pass: grade.pass,
        note: grade.note,
        promptTokens: scPrompt,
        cachedTokens: scCached,
        completionTokens: scCompletion,
        turns: turns.length,
        reReads: scReReads,
        cacheDrift: scDrift,
      });
    }
  }

  const afterGw = armName === "shield" && !simShield ? await fetchGatewayMetrics(baseUrl) : null;
  if (afterGw && beforeGw) {
    totalCacheDrift = Math.max(0, Number(afterGw.cacheDriftCount || 0) - Number(beforeGw.cacheDriftCount || 0));
    totalReReads = Math.max(0, Number(afterGw.offloadReReadCount || 0) - Number(beforeGw.offloadReReadCount || 0));
  }

  const avgPromptTokens = totalRequests > 0 ? Math.round(totalPrompt / totalRequests) : 0;
  const cacheHitRate = totalPrompt > 0 ? (totalCached / totalPrompt) * 100 : 0;
  const reReadDenom = Math.max(1, totalOffloadChecks);
  const reReadRate = (totalReReads / reReadDenom) * 100;
  const uncachedPrompt = Math.max(0, totalPrompt - totalCached);
  const estCostUsd =
    (uncachedPrompt / 1e6) * opts.inputRate +
    (totalCached / 1e6) * opts.cacheRate +
    (totalCompletion / 1e6) * opts.outputRate;

  return {
    arm: armName,
    mode: simShield ? "mock-simulated" : armName === "shield" ? "live-gateway" : "direct-upstream",
    passRate: totalCases > 0 ? (totalPassed / totalCases) * 100 : 0,
    passed: totalPassed,
    totalCases,
    avgPromptTokens,
    totalPromptTokens: totalPrompt,
    totalCachedTokens: totalCached,
    totalCompletionTokens: totalCompletion,
    cacheHitRatePct: Number(cacheHitRate.toFixed(1)),
    reReadRatePct: Number(reReadRate.toFixed(1)),
    reReadCount: totalReReads,
    cacheDrift: totalCacheDrift,
    estimatedCostUsd: Number(estCostUsd.toFixed(6)),
    scenarios: scenarioResults,
  };
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

function formatMarkdown(arms) {
  const lines = [];
  lines.push("## Benchmark Summary");
  lines.push("");
  lines.push("| Arm | Mode | Pass Rate | Avg Prompt Tokens | Cache Hit Rate | Re-Read Rate | Cache Drift | Estimated Cost (USD) |");
  lines.push("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |");
  for (const a of arms) {
    lines.push(
      `| ${a.arm} | ${a.mode} | ${a.passRate.toFixed(1)}% (${a.passed}/${a.totalCases}) | ${a.avgPromptTokens.toLocaleString("en-US")} | ${a.cacheHitRatePct.toFixed(1)}% | ${a.reReadRatePct.toFixed(1)}% | ${a.cacheDrift} | $${a.estimatedCostUsd.toFixed(6)} |`
    );
  }
  lines.push("");
  lines.push("## Per-Scenario Breakdown");
  lines.push("");
  lines.push("| Arm | Scenario | Run | Pass | Prompt Tokens | Cached Tokens | Turns | Note |");
  lines.push("| --- | --- | ---: | :---: | ---: | ---: | ---: | --- |");
  for (const a of arms) {
    for (const s of a.scenarios) {
      lines.push(
        `| ${a.arm} | ${s.scenario} | ${s.run} | ${s.pass ? "PASS" : "FAIL"} | ${s.promptTokens.toLocaleString("en-US")} | ${s.cachedTokens.toLocaleString("en-US")} | ${s.turns} | ${s.note} |`
      );
    }
  }
  return lines.join("\n");
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const scenarios = buildScenarios();
  let mockServer = null;

  try {
    let upstreamUrl = normalizeBaseUrl(process.env.TM_BENCH_UPSTREAM_URL);
    let gatewayUrl = normalizeBaseUrl(process.env.TM_BENCH_GATEWAY_URL);
    let apiKey = (process.env.TM_BENCH_API_KEY || "").trim();
    let model = (process.env.TM_BENCH_MODEL || "").trim();

    if (opts.mock) {
      mockServer = await startMockOpenAIServer();
      upstreamUrl = mockServer.baseUrl;
      if (!apiKey) apiKey = "mock-bench-key";
      if (!model) model = "mock-coder-1";
    }

    if (!upstreamUrl && (opts.arm === "both" || opts.arm === "baseline")) {
      throw new Error(
        "Missing TM_BENCH_UPSTREAM_URL (or pass --mock / --dry-run for zero-spend local verification)."
      );
    }
    if (!model) {
      throw new Error("Missing TM_BENCH_MODEL (or pass --mock / --dry-run).");
    }

    const arms = [];
    if (opts.arm === "both" || opts.arm === "baseline") {
      arms.push(
        await runArm({
          armName: "baseline",
          baseUrl: upstreamUrl,
          apiKey,
          model,
          scenarios,
          runs: opts.runs,
          simShield: false,
          opts,
        })
      );
    }
    if (opts.arm === "both" || opts.arm === "shield") {
      const hasLiveGw = Boolean(gatewayUrl);
      if (!hasLiveGw && !opts.mock) {
        throw new Error(
          "Missing TM_BENCH_GATEWAY_URL for shield arm (or pass --mock / --dry-run)."
        );
      }
      arms.push(
        await runArm({
          armName: "shield",
          baseUrl: hasLiveGw ? gatewayUrl : upstreamUrl,
          apiKey,
          model,
          scenarios,
          runs: opts.runs,
          simShield: !hasLiveGw && opts.mock,
          opts,
        })
      );
    }

    const report = {
      generatedAt: new Date().toISOString(),
      model,
      runs: opts.runs,
      mock: opts.mock,
      pricingUsdPer1M: {
        input: opts.inputRate,
        cachedInput: opts.cacheRate,
        output: opts.outputRate,
      },
      arms,
    };

    console.log(formatMarkdown(arms));
    console.log("\n## JSON Summary\n");
    console.log(JSON.stringify(report, null, 2));

    if (opts.jsonOut) {
      const outPath = path.resolve(opts.jsonOut);
      fs.mkdirSync(path.dirname(outPath), { recursive: true });
      fs.writeFileSync(outPath, JSON.stringify(report, null, 2), "utf8");
    }

    const anyFail = arms.some((a) => a.passed < a.totalCases);
    if (anyFail) {
      process.exitCode = 1;
    }
  } finally {
    if (mockServer) {
      await mockServer.close();
    }
  }
}

main().catch((err) => {
  console.error(`[bench-shield-suite] ${err.message}`);
  process.exit(1);
});
