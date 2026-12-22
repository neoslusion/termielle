mod config;
mod island;
mod protocol;
mod reducer;

pub use config::{AppConfig, AssetCatalog, ConfigError, load_config, save_config_atomic};
pub use island::{
    BarConfig, DotfilesConfig, IslandConfig, LauncherConfig, SpringParams, WmConfig, spring_params,
};
pub use protocol::{
    EventKind, EventMessage, MAX_EVENT_BYTES, MAX_SESSION_ID_BYTES, MAX_SOURCE_BYTES,
    PROTOCOL_VERSION, ProtocolError, Source, decode_event_line, encode_event_line,
};
pub use reducer::{ApplyOutcome, SessionReducer, VisualState};
