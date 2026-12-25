pub mod audio;
pub mod bearer;
pub mod cache;
pub mod cenc;
pub mod error;
pub mod ids;
pub mod pcm_cache;
pub mod spatial;
pub mod stream;
pub mod transition;
pub mod webplayback;
pub mod widevine;

pub use error::{PlaybackError, Result};
pub use transition::{
    process_rss_mb, rss_under_budget, LoopSpec, LoopTarget, TransitionConfig, TransitionMode,
    TransitionPlan, MIX_META_SWITCH, RSS_GUARD_MB,
};
