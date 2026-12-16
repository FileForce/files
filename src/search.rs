use std::collections::HashMap;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::model::{Entry, SearchQuery, SearchScope};

const RRF_K: f64 = 60.0;

/// A local semantic index. Implementations must do their work off the UI thread.
pub trait DeepSearch: Send + Sync {
    fn search(&self, root: &Path, query: &SearchQuery) -> Vec<Entry>;
}

#[derive(Default)]
pub struct HybridSearcher {
    deep: Vec<Arc<dyn DeepSearch>>,
}

impl HybridSearcher {
    pub fn new(deep: Vec<Arc<dyn DeepSearch>>) -> Self {
        Self { deep }
    }

    pub fn fast_path(root: &Path, query: &str, include_remote: bool) -> Vec<Entry> {
        let started = Instant::now();
        let candidates: Vec<_> = crate::model::searchable_entries(root)
            .into_iter()
            .chain(
                crate::model::remote::loaded_entries()
                    .into_iter()
                    .filter(move |_| include_remote),
            )
            .collect();
        let listed = Instant::now();
        let count = candidates.len();
        let ranked = crate::model::rank_entries_in(candidates, query, SearchScope::Global);
        crate::tasks::record_search(crate::tasks::SearchProfile {
            scope: "Global",
            query: query.to_string(),
            candidates: count,
            results: ranked.len(),
            list: listed - started,
            matching: listed.elapsed(),
            sort: std::time::Duration::ZERO,
        });
        ranked
    }

    pub fn deep_path(&self, root: &Path, query: &str) -> Vec<Entry> {
        if !routes_to_deep(query) {
            return Vec::new();
        }
        let query = SearchQuery::parse_in(query, SearchScope::Global);
        self.deep
            .iter()
            .flat_map(|provider| provider.search(root, &query))
            .collect()
    }
}

/// Paths are answered directly, while filter-only and extension queries have no
/// natural-language text for a semantic provider.
pub fn routes_to_deep(query: &str) -> bool {
    let query = query.trim();
    let lowercase = query.to_lowercase();
    !query.is_empty()
        && !looks_like_path(query)
        && !lowercase.starts_with("email:")
        && !lowercase.starts_with("music:")
        && !SearchQuery::parse_in(query, SearchScope::Global)
            .text
            .trim()
            .is_empty()
}

fn looks_like_path(query: &str) -> bool {
    let text = query.trim_matches(['"', '\'']);
    text.starts_with(['/', '~'])
        || text.starts_with("file://")
        || text.starts_with("\\\\")
        || (text.len() >= 2
            && text.as_bytes()[1] == b':'
            && text.as_bytes()[0].is_ascii_alphabetic())
        || text.contains('*')
}

/// Reciprocal Rank Fusion needs only each provider's ordering, not scores on a
/// shared scale. The first list breaks ties so fast matches remain stable.
pub fn reciprocal_rank_fusion(fast: Vec<Entry>, deep: Vec<Entry>) -> Vec<Entry> {
    let mut fused: HashMap<String, (Entry, f64, usize)> = HashMap::new();
    let mut order = 0;
    for results in [fast, deep] {
        for (rank, entry) in results.into_iter().enumerate() {
            let score = 1.0 / (RRF_K + rank as f64 + 1.0);
            let item = fused
                .entry(entry.id.to_string())
                .or_insert_with(|| (entry, 0.0, order));
            item.1 += score;
            order += 1;
        }
    }
    let mut results: Vec<_> = fused.into_values().collect();
    results.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
    results.into_iter().map(|(entry, _, _)| entry).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CloudState, FileEntry, FileKind, Location};

    fn entry(id: &str) -> Entry {
        FileEntry {
            id: id.into(),
            name: id.into(),
            kind: FileKind::Text,
            parent: Location::Recents,
            target: None,
            modified: String::new().into(),
            modified_at: None,
            created: String::new().into(),
            created_at: None,
            bytes: 0,
            metadata: String::new().into(),
            tags: Vec::new(),
            preview: None,
            path: Some(Arc::from(PathBuf::from(id))),
            cloud: CloudState::Local,
        }
        .shared()
    }

    fn ids(entries: Vec<Entry>) -> Vec<String> {
        entries
            .into_iter()
            .map(|entry| entry.id.to_string())
            .collect()
    }

    #[test]
    fn rrf_merges_duplicate_hits_without_normalized_provider_scores() {
        let merged = reciprocal_rank_fusion(
            vec![entry("fast"), entry("shared"), entry("fast-only")],
            vec![entry("deep"), entry("shared")],
        );
        assert_eq!(ids(merged), ["shared", "fast", "deep", "fast-only"]);
    }

    #[test]
    fn deep_search_is_only_for_natural_language_queries() {
        assert!(routes_to_deep("sunset over water"));
        assert!(!routes_to_deep(""));
        assert!(!routes_to_deep("kind:image size:>10mb"));
        assert!(!routes_to_deep("~/Pictures"));
        assert!(!routes_to_deep("/docs/*.pdf"));
        assert!(!routes_to_deep("email:budget"));
    }

    #[test]
    fn fast_path_does_not_invoke_a_slow_deep_provider() {
        struct Slow;
        impl DeepSearch for Slow {
            fn search(&self, _: &Path, _: &SearchQuery) -> Vec<Entry> {
                panic!("fast path must be independent")
            }
        }
        let dir = std::env::temp_dir().join(format!("file-force-fast-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("needle.txt"), "x").unwrap();
        let searcher = HybridSearcher::new(vec![Arc::new(Slow)]);
        let results = HybridSearcher::fast_path(&dir, "needle", false);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_ref(), "needle.txt");
        drop(searcher);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
