mod aux_routing;
mod cache_guard;
mod compactor;
mod config;
mod offload;

#[cfg(test)]
mod tests;

pub use aux_routing::{matches_aux_intent, probe_headroom_stats};
pub use cache_guard::{apply_cache_guard, derive_session_id};
pub use compactor::{estimate_tokens_weighted, looks_like_source_code, redact_sensitive_text};
pub use config::{
    AuxRoutingConfig, CacheGuardConfig, CacheGuardResult, FinOpsShieldConfig, HeadroomBridgeConfig,
    OffloadConfig, OffloadResult, SessionPrefixState,
};
pub use offload::{
    apply_local_offload, clear_offload_files, detect_offload_reread_call_ids, get_offload_stats,
    offload_dir, OffloadReplayStore,
};
