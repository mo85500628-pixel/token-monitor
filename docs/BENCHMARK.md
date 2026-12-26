# Shield A/B Benchmark Suite

`scripts/bench-shield-suite.mjs` compares a **baseline** direct upstream arm against the **shield** arm (Token Monitor local FinOps gateway) across 5 deterministic, auto-graded coding scenarios.

## Quick Start (Zero-Spend Mock Mode)

Run the full 5-scenario harness locally against a built-in loopback mock OpenAI server:

```bash
node scripts/bench-shield-suite.mjs --mock
```

Optional flags:

- `--runs N` — repeat each scenario `N` times per arm (default: `1`)
- `--dry-run` — alias for `--mock`
- `--arm both|baseline|shield` — run one or both arms (default: `both`)
- `--json report.json` — write the structured JSON summary to disk
- `--input-rate <usd>` / `--cache-rate <usd>` / `--output-rate <usd>` — override USD per 1M token rates used for cost estimates (defaults: `1.00` / `0.25` / `4.00`)

## Live A/B Benchmark

Point `TM_BENCH_UPSTREAM_URL` directly at your OpenAI-compatible upstream and `TM_BENCH_GATEWAY_URL` at your running Token Monitor gateway (default `:8641`):

```bash
export TM_BENCH_UPSTREAM_URL="https://api.example.com/v1"
export TM_BENCH_GATEWAY_URL="http://127.0.0.1:8641/v1"
export TM_BENCH_API_KEY="YOUR_API_KEY"
export TM_BENCH_MODEL="gpt-4.1-mini"

node scripts/bench-shield-suite.mjs --runs 3 --json bench-report.json
```

When `TM_BENCH_GATEWAY_URL` is provided, the `shield` arm also reads `/_tm/status` deltas to report real `cacheDrift` and `reReadCount` metrics recorded by the gateway.

## Scenarios

| ID | Description | What It Verifies |
| --- | --- | --- |
| `s1_buried_test_failure` | 45KB+ test log with 1 buried assertion failure + buggy pricing snippet | Error-context retention during offloading |
| `s2_json_anomaly_lookup` | 120-record JSON telemetry fixture containing 2 embedded `ERROR` anomalies | Anomaly-preserving JSON array compaction |
| `s3_git_diff_review` | Large multi-file unified `git diff` with a sign-flip regression in `src/billing/invoice.rs` | Diff compaction preserves buggy hunks |
| `s4_large_source_refactor` | >25KB source file refactor on `normalize_currency_code` | Source-code protection preserves contracts |
| `s5_multiturn_cache_stability` | 6-turn session carrying Turn-1 logs + benign `ls`/`glob`/`rm` offload references | Zero cache drift and zero false-positive re-reads |

## Reported Metrics

- **Pass Rate**: percentage of auto-graded scenario runs passing all assertions
- **Avg Prompt Tokens**: mean prompt tokens billed per request
- **Cache Hit Rate**: `totalCachedTokens / totalPromptTokens * 100`
- **Re-Read Rate**: genuine content re-reads of `offload-*.txt` files (excludes `ls`, `glob`, `rm`, and `.summary.txt`)
- **Cache Drift**: delta in gateway `cacheDriftCount` across the arm
- **Estimated Cost (USD)**: weighted cost across uncached input, cached input, and output tokens using the configured rates
