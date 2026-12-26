use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_offload_mode() -> String {
    "balanced".into()
}

fn default_min_bytes() -> usize {
    3072
}

fn default_large_code_bytes() -> usize {
    24_576
}

fn default_max_storage_mb() -> u64 {
    200
}

fn default_retention_hours() -> u64 {
    24
}

pub(crate) fn effective_retention_hours(hours: u64) -> u64 {
    hours.max(1)
}

fn default_aux_max_chars() -> usize {
    2400
}

fn default_aux_keywords() -> String {
    "commit message,git commit,translate,翻译,润色,总结,summarize,解释一下,explain,format,格式化,起个标题,title".into()
}

fn default_headroom_url() -> String {
    "http://127.0.0.1:8787".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheGuardConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub stabilize_tools: bool,
    #[serde(default = "default_true")]
    pub inject_anthropic_cache_control: bool,
    #[serde(default = "default_true")]
    pub detect_prefix_drift: bool,
}

impl Default for CacheGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stabilize_tools: true,
            inject_anthropic_cache_control: true,
            detect_prefix_drift: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffloadConfig {
    /// "off" | "conservative" | "balanced" | "aggressive"
    #[serde(default = "default_offload_mode")]
    pub mode: String,
    #[serde(default = "default_min_bytes")]
    pub min_bytes: usize,
    #[serde(default = "default_true")]
    pub save_original_file: bool,
    #[serde(default = "default_retention_hours")]
    pub retention_hours: u64,
    #[serde(default = "default_true")]
    pub skip_source_code: bool,
    /// When >= this size (bytes), summarize huge source files into line-numbered skeletons + saved original.
    /// Set 0 to never offload source code when `skip_source_code` is true.
    #[serde(default = "default_large_code_bytes")]
    pub large_code_min_bytes: usize,
    /// Redact common API keys / Bearer tokens / passwords / PEM keys before writing offload files & summaries.
    #[serde(default = "default_true")]
    pub redact_secrets: bool,
    /// Total storage quota (MB) for `data/offload/`. `0` = unlimited. Oldest raw files are evicted first.
    #[serde(default = "default_max_storage_mb")]
    pub max_storage_mb: u64,
}

impl Default for OffloadConfig {
    fn default() -> Self {
        Self {
            mode: default_offload_mode(),
            min_bytes: default_min_bytes(),
            save_original_file: true,
            retention_hours: default_retention_hours(),
            skip_source_code: true,
            large_code_min_bytes: default_large_code_bytes(),
            redact_secrets: true,
            max_storage_mb: default_max_storage_mb(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuxRoutingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub target_model: String,
    #[serde(default = "default_aux_max_chars")]
    pub max_prompt_chars: usize,
    #[serde(default = "default_true")]
    pub lock_flagship_when_tools_present: bool,
    #[serde(default = "default_aux_keywords")]
    pub intent_keywords: String,
}

impl Default for AuxRoutingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_model: String::new(),
            max_prompt_chars: default_aux_max_chars(),
            lock_flagship_when_tools_present: true,
            intent_keywords: default_aux_keywords(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadroomBridgeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_headroom_url")]
    pub base_url: String,
    #[serde(default = "default_true")]
    pub fail_open: bool,
}

impl Default for HeadroomBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: default_headroom_url(),
            fail_open: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FinOpsShieldConfig {
    #[serde(default)]
    pub cache_guard: CacheGuardConfig,
    #[serde(default)]
    pub offload: OffloadConfig,
    #[serde(default)]
    pub aux_routing: AuxRoutingConfig,
    #[serde(default)]
    pub headroom: HeadroomBridgeConfig,
}

#[derive(Debug, Clone, Default)]
pub struct SessionPrefixState {
    pub system_hash: String,
    pub tools_hash: String,
    pub full_messages_hash: String,
    pub messages_len: usize,
    pub prefix_hashes: Vec<String>,
    pub prefix_lens: Vec<usize>,
    pub last_seen_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct CacheGuardResult {
    pub body_modified: bool,
    pub tools_checked: bool,
    pub tools_stabilized: bool,
    pub breakpoints_injected: u32,
    pub drift_detected: bool,
    pub drift_reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct OffloadResult {
    pub offloaded_count: u32,
    pub replayed_count: u32,
    pub bytes_before: usize,
    pub bytes_after: usize,
    pub est_tokens_saved: i64,
    pub fresh_tokens_saved: i64,
    pub replay_tokens_saved: i64,
    pub saved_files: Vec<String>,
    pub details: Vec<String>,
}
