pub mod bulk;
pub mod config;
pub mod crawl;
pub mod daemon;
pub mod fsevents;
pub mod fuzzy;
pub mod index;
pub mod ipc;
pub mod query;
pub mod snapshot;
pub mod source;
pub mod tui;
pub mod view;
pub mod watch;

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
