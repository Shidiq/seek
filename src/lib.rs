pub mod config;
pub mod crawl;
pub mod fsevents;
pub mod index;
pub mod search;
pub mod snapshot;
pub mod watch;

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
