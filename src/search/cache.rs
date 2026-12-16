//! LRU caching layer for performance optimization.
//!
//! Provides caching for:
//! - Query results (avoid re-searching)
//! - Skill embeddings (avoid re-computing)
//! - Session fingerprints (dedup suggestions)
//!
//! Cache sizes are configurable and default to reasonable limits that
//! balance memory usage with hit rates for typical workloads.

use std::borrow::Borrow;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use lru::LruCache;

use crate::error::{MsError, Result};
use crate::search::embeddings::{Embedder, dot_product};
use crate::search::hybrid::HybridResult;

/// Default cache size for query results (number of queries)
const DEFAULT_QUERY_CACHE_SIZE: usize = 128;

/// Default cache size for embeddings (number of skills)
const DEFAULT_EMBEDDING_CACHE_SIZE: usize = 1024;

/// Default cache size for fingerprints (number of sessions)
const DEFAULT_FINGERPRINT_CACHE_SIZE: usize = 256;

/// Query result entry with metadata for cache management.
#[derive(Debug, Clone)]
pub struct CachedQueryResult {
    /// The hybrid search results
    pub results: Vec<HybridResult>,
    /// When this entry was cached
    pub cached_at: std::time::Instant,
    /// Number of times this entry was hit
    pub hit_count: u64,
}

/// Embedding cache entry.
#[derive(Debug, Clone)]
pub struct CachedEmbedding {
    /// The embedding vector
    pub embedding: Vec<f32>,
    /// Compact IEEE 754 `f16` representation of the embedding
    pub quantized: Vec<half::f16>,
    /// Content hash used to generate this embedding
    pub content_hash: String,
}

/// Session fingerprint for deduplication.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct SessionFingerprint {
    /// Hash of significant session content
    pub content_hash: String,
    /// Key topics/keywords from the session
    pub keywords: Vec<String>,
}

struct Entry<V> {
    value: V,
    stored: Instant,
    bytes: usize,
}

/// Keep the existing entry limits as a second bound for small items. Account
/// for retained payloads, including spare capacity in strings and vectors.
struct BoundedCache<K: Hash + Eq, V> {
    entries: LruCache<K, Entry<V>>,
    ttl: Duration,
    budget: usize,
    used: usize,
}

impl<K: Hash + Eq, V> BoundedCache<K, V> {
    fn new(count: usize, ttl: Duration, budget: usize) -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(count).unwrap_or(NonZeroUsize::MIN)),
            ttl,
            budget,
            used: 0,
        }
    }

    fn get_mut<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        if self.entries.peek(key)?.stored.elapsed() >= self.ttl {
            if let Some(expired) = self.entries.pop(key) {
                self.used -= expired.bytes;
            }
            return None;
        }
        Some(&mut self.entries.get_mut(key)?.value)
    }

    fn put(&mut self, key: K, value: V, heap_bytes: usize) {
        // A replacement that exceeds the limit must also retire the old value.
        if let Some(previous) = self.entries.pop(&key) {
            self.used -= previous.bytes;
        }
        let bytes = heap_bytes.saturating_add(size_of::<(K, Entry<V>)>());
        if self.ttl.is_zero() || bytes > self.budget {
            return;
        }
        while self.used > self.budget - bytes {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                return;
            };
            self.used -= evicted.bytes;
        }
        let entry = Entry {
            value,
            stored: Instant::now(),
            bytes,
        };
        if let Some((_, evicted)) = self.entries.push(key, entry) {
            self.used -= evicted.bytes;
        }
        self.used += bytes;
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Thread-safe LRU caching layer for search operations.
///
/// Caches are protected by mutexes for concurrent access.
/// All cache operations are non-blocking (try-lock pattern).
pub struct CacheLayer {
    /// Query result cache (query hash -> results)
    query_cache: Mutex<BoundedCache<u64, CachedQueryResult>>,
    /// Embedding cache (skill ID -> embedding)
    embedding_cache: Mutex<BoundedCache<String, CachedEmbedding>>,
    /// Session fingerprint cache (session ID -> fingerprint)
    fingerprint_cache: Mutex<BoundedCache<String, SessionFingerprint>>,
    /// Cache statistics
    stats: Mutex<CacheStats>,
}

/// Cache statistics for monitoring and tuning.
#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    /// Total query cache hits
    pub query_hits: u64,
    /// Total query cache misses
    pub query_misses: u64,
    /// Total embedding cache hits
    pub embedding_hits: u64,
    /// Total embedding cache misses
    pub embedding_misses: u64,
    /// Total fingerprint cache hits
    pub fingerprint_hits: u64,
    /// Total fingerprint cache misses
    pub fingerprint_misses: u64,
}

impl CacheStats {
    /// Calculate query cache hit rate.
    #[must_use]
    pub fn query_hit_rate(&self) -> f64 {
        let total = self.query_hits + self.query_misses;
        if total == 0 {
            0.0
        } else {
            self.query_hits as f64 / total as f64
        }
    }

    /// Calculate embedding cache hit rate.
    #[must_use]
    pub fn embedding_hit_rate(&self) -> f64 {
        let total = self.embedding_hits + self.embedding_misses;
        if total == 0 {
            0.0
        } else {
            self.embedding_hits as f64 / total as f64
        }
    }

    /// Calculate fingerprint cache hit rate.
    #[must_use]
    pub fn fingerprint_hit_rate(&self) -> f64 {
        let total = self.fingerprint_hits + self.fingerprint_misses;
        if total == 0 {
            0.0
        } else {
            self.fingerprint_hits as f64 / total as f64
        }
    }
}

impl Default for CacheLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl CacheLayer {
    /// Create a new cache layer with default sizes.
    #[must_use]
    pub fn new() -> Self {
        Self::with_sizes(
            DEFAULT_QUERY_CACHE_SIZE,
            DEFAULT_EMBEDDING_CACHE_SIZE,
            DEFAULT_FINGERPRINT_CACHE_SIZE,
        )
    }

    /// Create a new cache layer with custom sizes.
    #[must_use]
    pub fn with_sizes(query_size: usize, embedding_size: usize, fingerprint_size: usize) -> Self {
        Self::with_limits(
            [query_size, embedding_size, fingerprint_size],
            Duration::MAX,
            usize::MAX,
        )
    }

    /// Apply the application's search cache policy. A zero TTL or byte budget
    /// disables retention, including for successful provider responses.
    #[must_use]
    pub(crate) fn configured(enabled: bool, max_size_mb: u32, ttl_seconds: u64) -> Self {
        let budget = if enabled {
            (max_size_mb as usize).saturating_mul(1024 * 1024)
        } else {
            0
        };
        Self::with_limits(
            [
                DEFAULT_QUERY_CACHE_SIZE,
                DEFAULT_EMBEDDING_CACHE_SIZE,
                DEFAULT_FINGERPRINT_CACHE_SIZE,
            ],
            Duration::from_secs(ttl_seconds),
            budget,
        )
    }

    fn with_limits(
        [queries, embeddings, fingerprints]: [usize; 3],
        ttl: Duration,
        budget: usize,
    ) -> Self {
        // Independent budgets keep the nonblocking caches free of lock ordering.
        let query_budget = budget / 2;
        let fingerprint_budget = budget / 8;
        let embedding_budget = budget - query_budget - fingerprint_budget;
        Self {
            query_cache: Mutex::new(BoundedCache::new(queries, ttl, query_budget)),
            embedding_cache: Mutex::new(BoundedCache::new(embeddings, ttl, embedding_budget)),
            fingerprint_cache: Mutex::new(BoundedCache::new(fingerprints, ttl, fingerprint_budget)),
            stats: Mutex::new(CacheStats::default()),
        }
    }

    /// Compute a hash key for a query string.
    fn query_hash(query: &str, limit: usize) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        query.hash(&mut hasher);
        limit.hash(&mut hasher);
        hasher.finish()
    }

    /// Get cached query results.
    ///
    /// Returns None if not cached or cache is locked.
    pub fn get_query(&self, query: &str, limit: usize) -> Option<Vec<HybridResult>> {
        let key = Self::query_hash(query, limit);
        let mut cache = self.query_cache.try_lock().ok()?;
        let mut stats = self.stats.try_lock().ok()?;

        if let Some(entry) = cache.get_mut(&key) {
            entry.hit_count += 1;
            stats.query_hits += 1;
            Some(entry.results.clone())
        } else {
            stats.query_misses += 1;
            None
        }
    }

    /// Cache query results.
    ///
    /// Silently fails if cache is locked.
    pub fn put_query(&self, query: &str, limit: usize, results: Vec<HybridResult>) {
        let key = Self::query_hash(query, limit);
        if let Ok(mut cache) = self.query_cache.try_lock() {
            let bytes = results.capacity() * size_of::<HybridResult>()
                + results
                    .iter()
                    .map(|hit| hit.skill_id.capacity())
                    .sum::<usize>();
            cache.put(
                key,
                CachedQueryResult {
                    results,
                    cached_at: std::time::Instant::now(),
                    hit_count: 0,
                },
                bytes,
            );
        }
    }

    fn query_embedding_key(embedder: &dyn Embedder, query: &str) -> (String, String) {
        // Give each query its own LRU slot. Retain a digest instead of storing
        // raw user queries alongside provider vectors in a long-lived server.
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(query.as_bytes()));
        let key = format!(
            "__query__:{}:{}:{digest}",
            embedder.identity(),
            embedder.dims()
        );
        (key, digest)
    }

    /// Cache only successful query embeddings, shared by retrieval modes.
    /// Keeping the original vector prevents cache hits from changing rankings
    /// merely because a prior request quantized the query.
    pub fn embed_query(&self, embedder: &dyn Embedder, query: &str) -> Result<Vec<f32>> {
        let (key, digest) = Self::query_embedding_key(embedder, query);
        if let Some(embedding) = self.get_embedding(&key, &digest) {
            let norm = dot_product(&embedding, &embedding);
            if embedding.len() == embedder.dims() && norm.is_finite() && norm > 0.0 {
                return Ok(embedding);
            }
        }
        let embedding = embedder.embed(query)?;
        let norm = dot_product(&embedding, &embedding);
        if embedding.len() != embedder.dims() || !norm.is_finite() {
            return Err(MsError::EmbeddingFailed(
                "backend returned an invalid query vector".to_string(),
            ));
        }
        // Tokenless local input legitimately produces zeros. It has no matches,
        // but unlike an API failure it does not make the provider unavailable.
        if norm > 0.0 {
            self.put_embedding(&key, &digest, embedding.clone());
        }
        Ok(embedding)
    }

    fn skill_embedding_key(embedder_identity: &str, dims: usize, skill_id: &str) -> String {
        format!("__skill__:{embedder_identity}:{dims}:{skill_id}")
    }

    /// Get cached embedding for a skill scoped to one vector-space identity and width.
    ///
    /// Returns `None` if not cached for that `(embedder_identity, dims)`, if
    /// `content_hash` differs, if the cached vector has the wrong width, or if
    /// the cache is locked.
    pub fn get_embedding_for(
        &self,
        embedder_identity: &str,
        dims: usize,
        skill_id: &str,
        content_hash: &str,
    ) -> Option<Vec<f32>> {
        let key = Self::skill_embedding_key(embedder_identity, dims, skill_id);
        self.get_embedding(&key, content_hash)
            .filter(|embedding| embedding.len() == dims)
    }

    /// Get cached quantized (`half::f16`) embedding for a skill scoped to one
    /// vector-space identity and width.
    pub fn get_embedding_quantized_for(
        &self,
        embedder_identity: &str,
        dims: usize,
        skill_id: &str,
        content_hash: &str,
    ) -> Option<Vec<half::f16>> {
        let key = Self::skill_embedding_key(embedder_identity, dims, skill_id);
        self.get_embedding_quantized(&key, content_hash)
            .filter(|quantized| quantized.len() == dims)
    }

    /// Cache a skill embedding bound to `(embedder_identity, dims, content_hash)`.
    ///
    /// Drops vectors whose length does not match `dims` so incompatible widths
    /// can never enter the cache.
    pub fn put_embedding_for(
        &self,
        embedder_identity: &str,
        dims: usize,
        skill_id: &str,
        content_hash: &str,
        embedding: Vec<f32>,
    ) {
        if embedding.len() != dims {
            return;
        }
        let key = Self::skill_embedding_key(embedder_identity, dims, skill_id);
        self.put_embedding(&key, content_hash, embedding);
    }

    /// Cache a pre-quantized (`half::f16`) skill embedding bound to
    /// `(embedder_identity, dims, content_hash)`.
    pub fn put_embedding_quantized_for(
        &self,
        embedder_identity: &str,
        dims: usize,
        skill_id: &str,
        content_hash: &str,
        quantized: Vec<half::f16>,
    ) {
        if quantized.len() != dims {
            return;
        }
        let key = Self::skill_embedding_key(embedder_identity, dims, skill_id);
        self.put_embedding_quantized(&key, content_hash, quantized);
    }

    /// Get cached embedding for a skill.
    ///
    /// Returns None if not cached, hash mismatch, or cache is locked.
    pub fn get_embedding(&self, skill_id: &str, content_hash: &str) -> Option<Vec<f32>> {
        let mut cache = self.embedding_cache.try_lock().ok()?;
        let mut stats = self.stats.try_lock().ok()?;

        if let Some(entry) = cache.get_mut(skill_id) {
            if entry.content_hash == content_hash {
                stats.embedding_hits += 1;
                return Some(entry.embedding.clone());
            }
        }
        stats.embedding_misses += 1;
        None
    }

    /// Get cached quantized (`half::f16`) embedding for a skill.
    pub fn get_embedding_quantized(
        &self,
        skill_id: &str,
        content_hash: &str,
    ) -> Option<Vec<half::f16>> {
        let mut cache = self.embedding_cache.try_lock().ok()?;
        let mut stats = self.stats.try_lock().ok()?;

        if let Some(entry) = cache.get_mut(skill_id) {
            if entry.content_hash == content_hash {
                stats.embedding_hits += 1;
                return Some(entry.quantized.clone());
            }
        }
        stats.embedding_misses += 1;
        None
    }

    /// Cache embedding for a skill (alongside its `f16` quantized representation).
    ///
    /// Silently fails if cache is locked.
    pub fn put_embedding(&self, skill_id: &str, content_hash: &str, embedding: Vec<f32>) {
        if let Ok(mut cache) = self.embedding_cache.try_lock() {
            let quantized = crate::search::embeddings::quantize_f16(&embedding);
            let bytes = skill_id.len()
                + content_hash.len()
                + embedding.capacity() * size_of::<f32>()
                + quantized.capacity() * size_of::<half::f16>();
            cache.put(
                skill_id.to_string(),
                CachedEmbedding {
                    embedding,
                    quantized,
                    content_hash: content_hash.to_string(),
                },
                bytes,
            );
        }
    }

    /// Cache a pre-quantized (`half::f16`) embedding for a skill.
    pub fn put_embedding_quantized(
        &self,
        skill_id: &str,
        content_hash: &str,
        quantized: Vec<half::f16>,
    ) {
        if let Ok(mut cache) = self.embedding_cache.try_lock() {
            let embedding = crate::search::embeddings::dequantize_f16(&quantized);
            let bytes = skill_id.len()
                + content_hash.len()
                + embedding.capacity() * size_of::<f32>()
                + quantized.capacity() * size_of::<half::f16>();
            cache.put(
                skill_id.to_string(),
                CachedEmbedding {
                    embedding,
                    quantized,
                    content_hash: content_hash.to_string(),
                },
                bytes,
            );
        }
    }

    /// Get cached fingerprint for a session.
    ///
    /// Returns None if not cached or cache is locked.
    pub fn get_fingerprint(&self, session_id: &str) -> Option<SessionFingerprint> {
        let mut cache = self.fingerprint_cache.try_lock().ok()?;
        let mut stats = self.stats.try_lock().ok()?;

        if let Some(fp) = cache.get_mut(session_id) {
            stats.fingerprint_hits += 1;
            Some(fp.clone())
        } else {
            stats.fingerprint_misses += 1;
            None
        }
    }

    /// Cache fingerprint for a session.
    ///
    /// Silently fails if cache is locked.
    pub fn put_fingerprint(&self, session_id: &str, fingerprint: SessionFingerprint) {
        if let Ok(mut cache) = self.fingerprint_cache.try_lock() {
            let bytes = session_id.len()
                + fingerprint.content_hash.capacity()
                + fingerprint.keywords.capacity() * size_of::<String>()
                + fingerprint
                    .keywords
                    .iter()
                    .map(String::capacity)
                    .sum::<usize>();
            cache.put(session_id.to_string(), fingerprint, bytes);
        }
    }

    /// Get current cache statistics.
    pub fn stats(&self) -> CacheStats {
        self.stats.try_lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Clear all caches.
    pub fn clear(&self) {
        if let Ok(mut cache) = self.query_cache.try_lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.embedding_cache.try_lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.fingerprint_cache.try_lock() {
            cache.clear();
        }
        if let Ok(mut stats) = self.stats.try_lock() {
            *stats = CacheStats::default();
        }
    }

    /// Get the current number of entries in each cache.
    pub fn sizes(&self) -> (usize, usize, usize) {
        let query = self.query_cache.try_lock().map(|c| c.len()).unwrap_or(0);
        let embedding = self
            .embedding_cache
            .try_lock()
            .map(|c| c.len())
            .unwrap_or(0);
        let fingerprint = self
            .fingerprint_cache
            .try_lock()
            .map(|c| c.len())
            .unwrap_or(0);
        (query, embedding, fingerprint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_query_embedding_recovers_without_caching_remote_failure() {
        use httpmock::prelude::*;

        let server = MockServer::start();
        let mut failure = server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.status(503);
        });
        let embedder = crate::search::embeddings::ApiEmbedder::new(
            server.url("/embeddings"),
            "test-model".to_string(),
            "not-a-real-key".to_string(),
            2,
        )
        .unwrap();
        let cache = CacheLayer::new();
        let (key, digest) = CacheLayer::query_embedding_key(&embedder, "rust");
        // Old or malformed cache entries must not hide provider failures.
        cache.put_embedding(&key, &digest, vec![0.0, 0.0]);
        assert!(matches!(
            cache.embed_query(&embedder, "rust"),
            Err(MsError::EmbeddingFailed(_))
        ));
        failure.assert();
        failure.delete();

        let success = server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.status(200).json_body(serde_json::json!({
                "data": [{"embedding": [3, 4]}],
            }));
        });
        let recovered = cache.embed_query(&embedder, "rust").unwrap();
        assert!((recovered[0] - 0.6).abs() < 1e-6);
        assert!((recovered[1] - 0.8).abs() < 1e-6);
        assert_eq!(cache.embed_query(&embedder, "rust").unwrap(), recovered);
        // Recovery contacts the service once; the next success is cached.
        success.assert();
    }

    #[test]
    fn test_query_embedding_recomputes_malformed_cache_and_separates_dimensions() {
        let cache = CacheLayer::new();
        let embedder = crate::search::embeddings::HashEmbedder::new(2);
        let expected = embedder.embed("rust");
        for invalid in [
            vec![0.0, 0.0],
            vec![1.0],
            vec![f32::NAN, 1.0],
            vec![f32::MAX, f32::MAX],
        ] {
            let (key, digest) = CacheLayer::query_embedding_key(&embedder, "rust");
            cache.put_embedding(&key, &digest, invalid);
            assert_eq!(cache.embed_query(&embedder, "rust").unwrap(), expected);
        }
        let wider = crate::search::embeddings::HashEmbedder::new(4);
        let wide = cache.embed_query(&wider, "rust").unwrap();
        assert_eq!(wide.len(), 4);
        assert_eq!(wide, wider.embed("rust"));
        assert_eq!(cache.embed_query(&embedder, "rust").unwrap(), expected);
    }

    #[test]
    fn interleaved_query_vectors_survive_until_expiry_or_eviction() {
        let cache = CacheLayer::configured(true, 1, 60);
        let embedder = crate::search::embeddings::HashEmbedder::new(32);
        let first = cache.embed_query(&embedder, "confidential query").unwrap();
        cache.embed_query(&embedder, "other query").unwrap();
        assert_eq!(
            cache.embed_query(&embedder, "confidential query").unwrap(),
            first
        );
        assert_eq!(cache.stats().embedding_hits, 1);
        assert_eq!(cache.sizes().1, 2);
        {
            let mut vectors = cache.embedding_cache.lock().unwrap();
            for (key, entry) in &mut vectors.entries {
                assert!(!key.contains("confidential"));
                assert!(!entry.value.content_hash.contains("confidential"));
                entry.stored -= Duration::from_secs(61);
            }
        }
        assert_eq!(
            cache.embed_query(&embedder, "confidential query").unwrap(),
            first
        );
        assert_eq!(cache.stats().embedding_hits, 1);
        assert_eq!(cache.stats().embedding_misses, 3);
    }

    #[test]
    fn disabled_and_zero_budget_caches_never_retain_results() {
        for cache in [
            CacheLayer::configured(false, 1, 60),
            CacheLayer::configured(true, 0, 60),
            CacheLayer::configured(true, 1, 0),
        ] {
            let embedder = crate::search::embeddings::HashEmbedder::new(32);
            assert_eq!(
                cache.embed_query(&embedder, "rust").unwrap(),
                embedder.embed("rust")
            );
            cache.put_query("rust", 10, vec![]);
            cache.put_fingerprint(
                "s",
                SessionFingerprint {
                    content_hash: "h".into(),
                    keywords: vec![],
                },
            );
            assert_eq!(cache.sizes(), (0, 0, 0));
            assert!(cache.get_query("rust", 10).is_none());
        }
    }

    #[test]
    fn cache_budget_evicts_by_size_and_expires_without_sliding_on_hits() {
        let mut cache = BoundedCache::new(10, Duration::from_secs(60), 1024);
        cache.put(1, "first", 400);
        cache.put(2, "second", 400);
        assert!(cache.get_mut(&1).is_some());
        cache.put(3, "third", 400);
        assert!(cache.get_mut(&2).is_none());
        assert!(cache.get_mut(&1).is_some());
        cache.entries.get_mut(&1).unwrap().stored -= Duration::from_secs(61);
        assert!(cache.get_mut(&1).is_none());
        cache.put(3, "oversized", 1025);
        assert!(cache.get_mut(&3).is_none());
        assert_eq!(cache.used, 0);
        cache.put(4, "small", 1);
        cache.clear();
        assert_eq!(cache.used, 0);
    }

    #[test]
    fn test_query_cache_basic() {
        let cache = CacheLayer::new();

        // Miss on empty cache
        assert!(cache.get_query("test query", 10).is_none());

        // Put and get
        let results = vec![HybridResult {
            skill_id: "skill-1".to_string(),
            score: 0.95,
            bm25_rank: Some(1),
            semantic_rank: Some(1),
            bm25_score: Some(0.9),
            semantic_score: Some(0.85),
        }];
        cache.put_query("test query", 10, results.clone());

        let cached = cache.get_query("test query", 10).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].skill_id, "skill-1");
    }

    #[test]
    fn test_query_cache_different_limits() {
        let cache = CacheLayer::new();

        let results_10 = vec![HybridResult {
            skill_id: "skill-1".to_string(),
            score: 0.9,
            bm25_rank: Some(1),
            semantic_rank: Some(1),
            bm25_score: Some(0.85),
            semantic_score: Some(0.8),
        }];
        let results_20 = vec![
            HybridResult {
                skill_id: "skill-1".to_string(),
                score: 0.9,
                bm25_rank: Some(1),
                semantic_rank: Some(1),
                bm25_score: Some(0.85),
                semantic_score: Some(0.8),
            },
            HybridResult {
                skill_id: "skill-2".to_string(),
                score: 0.8,
                bm25_rank: Some(2),
                semantic_rank: Some(2),
                bm25_score: Some(0.75),
                semantic_score: Some(0.7),
            },
        ];

        cache.put_query("test", 10, results_10);
        cache.put_query("test", 20, results_20);

        // Different limits should return different results
        assert_eq!(cache.get_query("test", 10).unwrap().len(), 1);
        assert_eq!(cache.get_query("test", 20).unwrap().len(), 2);
    }

    #[test]
    fn test_embedding_cache_basic() {
        let cache = CacheLayer::new();

        // Miss on empty cache
        assert!(cache.get_embedding("skill-1", "hash1").is_none());

        // Put and get
        let embedding = vec![0.1, 0.2, 0.3];
        cache.put_embedding("skill-1", "hash1", embedding.clone());

        let cached = cache.get_embedding("skill-1", "hash1").unwrap();
        assert_eq!(cached, embedding);
    }

    #[test]
    fn test_embedding_cache_hash_invalidation() {
        let cache = CacheLayer::new();

        let embedding = vec![0.1, 0.2, 0.3];
        cache.put_embedding("skill-1", "hash1", embedding);

        // Different hash should miss
        assert!(cache.get_embedding("skill-1", "hash2").is_none());
    }

    #[test]
    fn test_skill_embedding_cache_isolates_backends_models_and_dimensions() {
        let cache = CacheLayer::new();
        let subword_vec = vec![1.0, 0.0, 0.0];
        let model_v1_vec = vec![0.6, 0.8, 0.0];
        let model_v2_vec = vec![0.0, 0.0, 1.0];
        let wide_vec = vec![0.5, 0.5, 0.5, 0.5];

        cache.put_embedding_for(
            "subword:fnv1a:char3-4:word1-2:v1",
            3,
            "skill-1",
            "same-content-hash",
            subword_vec.clone(),
        );
        cache.put_embedding_for(
            "local:onnx:model-v1-tok-v1",
            3,
            "skill-1",
            "same-content-hash",
            model_v1_vec.clone(),
        );
        cache.put_embedding_for(
            "local:onnx:model-v1-tok-v2",
            3,
            "skill-1",
            "same-content-hash",
            model_v2_vec.clone(),
        );
        cache.put_embedding_for(
            "local:onnx:model-v1-tok-v1",
            4,
            "skill-1",
            "same-content-hash",
            wide_vec.clone(),
        );
        // Wrong-width insertion is rejected.
        cache.put_embedding_for(
            "api:deadbeef",
            3,
            "skill-1",
            "same-content-hash",
            vec![1.0, 0.0],
        );

        assert_eq!(
            cache.get_embedding_for(
                "subword:fnv1a:char3-4:word1-2:v1",
                3,
                "skill-1",
                "same-content-hash",
            ),
            Some(subword_vec)
        );
        assert_eq!(
            cache.get_embedding_for(
                "local:onnx:model-v1-tok-v1",
                3,
                "skill-1",
                "same-content-hash",
            ),
            Some(model_v1_vec)
        );
        assert_eq!(
            cache.get_embedding_for(
                "local:onnx:model-v1-tok-v2",
                3,
                "skill-1",
                "same-content-hash",
            ),
            Some(model_v2_vec)
        );
        assert_eq!(
            cache.get_embedding_for(
                "local:onnx:model-v1-tok-v1",
                4,
                "skill-1",
                "same-content-hash",
            ),
            Some(wide_vec)
        );
        assert!(
            cache
                .get_embedding_for(
                    "local:onnx:model-v2-tok-v2",
                    3,
                    "skill-1",
                    "same-content-hash"
                )
                .is_none()
        );
        assert!(
            cache
                .get_embedding_for("api:deadbeef", 3, "skill-1", "same-content-hash")
                .is_none()
        );
    }

    #[test]
    fn test_fingerprint_cache_basic() {
        let cache = CacheLayer::new();

        // Miss on empty cache
        assert!(cache.get_fingerprint("session-1").is_none());

        // Put and get
        let fp = SessionFingerprint {
            content_hash: "abc123".to_string(),
            keywords: vec!["rust".to_string(), "async".to_string()],
        };
        cache.put_fingerprint("session-1", fp.clone());

        let cached = cache.get_fingerprint("session-1").unwrap();
        assert_eq!(cached.content_hash, "abc123");
        assert_eq!(cached.keywords.len(), 2);
    }

    #[test]
    fn test_cache_stats() {
        let cache = CacheLayer::new();

        // Generate some hits and misses
        cache.get_query("miss1", 10);
        cache.get_query("miss2", 10);
        cache.put_query("hit", 10, vec![]);
        cache.get_query("hit", 10);
        cache.get_query("hit", 10);

        let stats = cache.stats();
        assert_eq!(stats.query_misses, 2);
        assert_eq!(stats.query_hits, 2);
        assert!((stats.query_hit_rate() - 0.5).abs() < 0.01);
    }

    #[test]
    fn test_cache_clear() {
        let cache = CacheLayer::new();

        cache.put_query("test", 10, vec![]);
        cache.put_embedding("skill-1", "hash", vec![0.1]);
        cache.put_fingerprint(
            "session-1",
            SessionFingerprint {
                content_hash: "x".to_string(),
                keywords: vec![],
            },
        );

        let (q, e, f) = cache.sizes();
        assert_eq!((q, e, f), (1, 1, 1));

        cache.clear();

        let (q, e, f) = cache.sizes();
        assert_eq!((q, e, f), (0, 0, 0));
    }

    #[test]
    fn test_cache_lru_eviction() {
        // Small cache to test eviction
        let cache = CacheLayer::with_sizes(2, 2, 2);

        // Fill cache
        cache.put_query("q1", 10, vec![]);
        cache.put_query("q2", 10, vec![]);

        // Both should be present
        assert!(cache.get_query("q1", 10).is_some());
        assert!(cache.get_query("q2", 10).is_some());

        // Add third entry, should evict q1 (least recently used after we accessed q2)
        cache.put_query("q3", 10, vec![]);

        // q2 was accessed more recently, q1 should be evicted
        assert!(cache.get_query("q1", 10).is_none());
        assert!(cache.get_query("q2", 10).is_some());
        assert!(cache.get_query("q3", 10).is_some());
    }

    #[test]
    fn test_default_cache_sizes() {
        let cache = CacheLayer::default();
        // Just verify it creates without panicking
        assert!(cache.get_query("test", 10).is_none());
    }
}
