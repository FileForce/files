pub use file_force_task::{State, can_retry, cancel, clear_finished, jobs, on_retry, retry};

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

/// One search, split into where its time went (DevTools → Search).
#[derive(Clone, Debug, PartialEq)]
pub struct SearchProfile {
    /// "Folder" or "Global".
    pub scope: &'static str,
    pub query: String,
    pub candidates: usize,
    pub results: usize,
    /// Reading the folder (or the search index), filtering, matching, sorting.
    pub list: Duration,
    pub matching: Duration,
    pub sort: Duration,
}

impl SearchProfile {
    pub fn total(&self) -> Duration {
        self.list + self.matching + self.sort
    }
}

static SEARCHES: Mutex<VecDeque<SearchProfile>> = Mutex::new(VecDeque::new());

pub fn record_search(profile: SearchProfile) {
    let mut searches = SEARCHES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    searches.push_back(profile);
    while searches.len() > 50 {
        searches.pop_front();
    }
}

pub fn searches() -> Vec<SearchProfile> {
    SEARCHES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .cloned()
        .collect()
}
