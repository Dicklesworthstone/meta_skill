//! Pluggable embedding backends
//!
//! Supports multiple embedding strategies:
//! - Hash: FNV-1a based, zero dependencies, fully deterministic
//! - API: External embedding services (`OpenAI`, Voyage, etc.)
//! - Local: ONNX runtime (not yet implemented)

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::config::SearchConfig;
use crate::error::{MsError, Result};

/// Pluggable embedding backend interface
pub trait Embedder: Send + Sync {
    fn embed(&self, text: &str) -> Vec<f32>;
    fn dims(&self) -> usize;
    fn name(&self) -> &str;
    /// The vector space this backend produces, stored with each embedding and
    /// used in its cache keys. Vectors are only comparable within one identity.
    fn identity(&self) -> &str {
        self.name()
    }
}

/// Build an embedder from search config.
pub fn build_embedder(config: &SearchConfig) -> Result<Box<dyn Embedder>> {
    let backend = config.embedding_backend.trim().to_lowercase();
    let dims = config.embedding_dims as usize;
    if dims == 0 {
        return Err(MsError::Config(
            "search.embedding_dims must be greater than 0".to_string(),
        ));
    }

    match backend.as_str() {
        "" | "hash" => Ok(Box::new(HashEmbedder::new(dims))),
        "local" => {
            let _onnx_available = crate::search::embeddings_local::LocalEmbedder::is_available();
            let subword_path = std::path::Path::new("subword");
            let embedder = crate::search::embeddings_local::LocalEmbedder::new(subword_path, dims)
                .unwrap_or_else(|_| {
                    crate::search::embeddings_local::LocalEmbedder::with_subword(dims)
                });
            Ok(Box::new(embedder))
        }
        "api" => {
            let api_key = std::env::var(&config.api_key_env).map_err(|_| {
                MsError::Config(format!(
                    "API embedding requires {} environment variable",
                    config.api_key_env
                ))
            })?;
            Ok(Box::new(ApiEmbedder::new(
                config.api_endpoint.clone(),
                config.api_model.clone(),
                api_key,
                dims,
            )?))
        }
        other => Err(MsError::Config(format!(
            "unknown embedding backend: {other}"
        ))),
    }
}

/// Hash embedder using FNV-1a
pub struct HashEmbedder {
    /// Embedding dimension (default: 384)
    dim: usize,
}

impl Default for HashEmbedder {
    fn default() -> Self {
        Self { dim: 384 }
    }
}

impl HashEmbedder {
    /// Create embedder with specified dimension
    #[must_use]
    pub const fn new(dim: usize) -> Self {
        Self { dim }
    }

    /// Embedding dimension
    #[must_use]
    pub const fn dims(&self) -> usize {
        self.dim
    }

    /// Embed text into vector
    #[must_use]
    pub fn embed(&self, text: &str) -> Vec<f32> {
        if self.dim == 0 {
            return Vec::new();
        }

        let tokens = tokenize(text);
        let mut embedding = vec![0.0; self.dim];

        if tokens.is_empty() {
            return embedding;
        }

        for token in &tokens {
            accumulate_embedding(&mut embedding, token, 1.0);
        }

        for window in tokens.windows(2) {
            let bigram = format!("{} {}", window[0], window[1]);
            accumulate_embedding(&mut embedding, &bigram, 0.5);
        }

        l2_normalize(&mut embedding);
        embedding
    }

    /// Compute cosine similarity between two embeddings using portable SIMD (`wide::f32x8`).
    #[must_use]
    pub fn similarity(&self, a: &[f32], b: &[f32]) -> f32 {
        if a.len() != b.len() {
            return 0.0;
        }

        let dot = dot_product(a, b);
        let norm_a = dot_product(a, a).sqrt();
        let norm_b = dot_product(b, b).sqrt();

        if norm_a == 0.0 || norm_b == 0.0 {
            0.0
        } else {
            dot / (norm_a * norm_b)
        }
    }
}

impl Embedder for HashEmbedder {
    fn embed(&self, text: &str) -> Vec<f32> {
        Self::embed(self, text)
    }

    fn dims(&self) -> usize {
        self.dim
    }

    fn name(&self) -> &'static str {
        "hash"
    }
}

/// API-based embedder for external embedding services (`OpenAI`, Voyage, etc.)
pub struct ApiEmbedder {
    client: reqwest::blocking::Client,
    endpoint: String,
    model: String,
    api_key: String,
    dims: usize,
    identity: String,
    /// Rate limiting: track last request time
    last_request: Mutex<Option<Instant>>,
    /// Minimum delay between requests (100ms default)
    min_delay: Duration,
}

/// `api:` plus a hash of the endpoint and model, so two API configurations
/// never share vectors and the stored value names neither of them. The URL's
/// credentials, query and fragment stay out because they can hold secrets.
fn api_identity(endpoint: &str, model: &str) -> String {
    let endpoint = reqwest::Url::parse(endpoint).map_or_else(
        |_| endpoint.to_string(),
        |mut url| {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        },
    );
    let mut hasher = Sha256::new();
    hasher.update(endpoint.as_bytes());
    hasher.update([0]);
    hasher.update(model.as_bytes());
    format!("api:{}", hex::encode(&hasher.finalize()[..8]))
}

impl ApiEmbedder {
    pub fn new(endpoint: String, model: String, api_key: String, dims: usize) -> Result<Self> {
        Ok(Self {
            client: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| MsError::Config(format!("failed to create HTTP client: {}", e)))?,
            identity: api_identity(&endpoint, &model),
            endpoint,
            model,
            api_key,
            dims,
            last_request: Mutex::new(None),
            min_delay: Duration::from_millis(100),
        })
    }

    fn rate_limit(&self) {
        let mut last = self.last_request.lock().expect("lock poisoned");
        if let Some(last_time) = *last {
            let elapsed = last_time.elapsed();
            if elapsed < self.min_delay {
                std::thread::sleep(self.min_delay.checked_sub(elapsed).unwrap());
            }
        }
        *last = Some(Instant::now());
    }

    fn call_api(&self, text: &str) -> std::result::Result<Vec<f32>, String> {
        self.rate_limit();

        let body = serde_json::json!({
            "model": self.model,
            "input": text,
            "dimensions": self.dims
        });

        let response = self
            .client
            .post(&self.endpoint)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .map_err(|e| format!("API request failed: {e}"))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().unwrap_or_default();
            // Handle rate limiting with exponential backoff hint
            if status.as_u16() == 429 {
                return Err(format!(
                    "Rate limited by API (429). Try again later. Response: {text}"
                ));
            }
            return Err(format!("API returned {status}: {text}"));
        }

        let json: serde_json::Value = response
            .json()
            .map_err(|e| format!("Failed to parse API response: {e}"))?;

        // Parse OpenAI-style response: { "data": [{ "embedding": [...] }] }
        let embedding = json["data"][0]["embedding"]
            .as_array()
            .ok_or_else(|| "Invalid response format: missing data[0].embedding".to_string())?
            .iter()
            .filter_map(|v| v.as_f64().map(|f| f as f32))
            .collect::<Vec<f32>>();

        if embedding.len() != self.dims {
            return Err(format!(
                "Embedding dimension mismatch: expected {}, got {}",
                self.dims,
                embedding.len()
            ));
        }

        Ok(embedding)
    }
}

impl Embedder for ApiEmbedder {
    fn embed(&self, text: &str) -> Vec<f32> {
        match self.call_api(text) {
            Ok(mut embedding) => {
                // `VectorIndex::search` ranks by raw dot product, so every
                // embedder must hand back unit vectors; API providers do not
                // all guarantee that.
                l2_normalize(&mut embedding);
                embedding
            }
            Err(e) => {
                eprintln!("API embedding error: {e}");
                // Return zero vector on error (graceful degradation)
                vec![0.0; self.dims]
            }
        }
    }

    fn dims(&self) -> usize {
        self.dims
    }

    fn name(&self) -> &'static str {
        "api"
    }

    fn identity(&self) -> &str {
        &self.identity
    }
}

/// In-memory vector index for semantic search
pub struct VectorIndex {
    embeddings: HashMap<String, Vec<f32>>,
    dims: usize,
}

impl VectorIndex {
    /// Create a new empty vector index
    #[must_use]
    pub fn new(dims: usize) -> Self {
        Self {
            embeddings: HashMap::new(),
            dims,
        }
    }

    /// Current embedding dimension
    #[must_use]
    pub const fn dims(&self) -> usize {
        self.dims
    }

    /// Number of embeddings stored
    #[must_use]
    pub fn len(&self) -> usize {
        self.embeddings.len()
    }

    /// Whether the index is empty
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.embeddings.is_empty()
    }

    /// Insert or replace an embedding
    pub fn insert(&mut self, skill_id: impl Into<String>, embedding: Vec<f32>) -> bool {
        if embedding.len() != self.dims {
            return false;
        }
        self.embeddings.insert(skill_id.into(), embedding);
        true
    }

    /// Insert or replace an embedding from a quantized `half::f16` slice
    pub fn insert_quantized(
        &mut self,
        skill_id: impl Into<String>,
        quantized: &[half::f16],
    ) -> bool {
        if quantized.len() != self.dims {
            return false;
        }
        self.embeddings
            .insert(skill_id.into(), dequantize_f16(quantized));
        true
    }

    /// Retrieve a stored embedding quantized to `half::f16`
    #[must_use]
    pub fn get_quantized(&self, skill_id: &str) -> Option<Vec<half::f16>> {
        self.embeddings.get(skill_id).map(|emb| quantize_f16(emb))
    }

    /// Remove an embedding by skill id
    pub fn remove(&mut self, skill_id: &str) -> Option<Vec<f32>> {
        self.embeddings.remove(skill_id)
    }

    /// Cosine similarity search (expects embeddings to be L2 normalized)
    #[must_use]
    pub fn search(&self, query_embedding: &[f32], limit: usize) -> Vec<(String, f32)> {
        if query_embedding.len() != self.dims {
            return Vec::new();
        }

        let mut scores: Vec<(String, f32)> = self
            .embeddings
            .iter()
            .map(|(id, emb)| (id.clone(), dot_product(query_embedding, emb)))
            .collect();

        scores.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        scores.truncate(limit);
        scores
    }
}

pub(crate) fn tokenize(text: &str) -> Vec<String> {
    let lowered = text.to_lowercase();
    lowered
        .split(|c: char| !(c.is_alphanumeric() || c == '+' || c == '#'))
        .filter(|token| !token.is_empty()) // Allow 1-char tokens (like "c", "r")
        .map(std::string::ToString::to_string)
        .collect()
}

pub(crate) fn accumulate_embedding(embedding: &mut [f32], token: &str, weight: f32) {
    let token_hash = fnv1a_hash(token.as_bytes());

    for (i, slot) in embedding.iter_mut().enumerate() {
        let dim_hash = fnv1a_hash_with_salt(token_hash, i as u64);
        // Use 16 bits to create a continuous value in [-weight, weight]
        // This reduces the probability of exact cancellation from ~1/2^n to ~0
        let bits = (dim_hash & 0xFFFF) as f32;
        let normalized = (bits / 32767.5) - 1.0; // Maps [0, 65535] to [-1, 1]
        *slot += normalized * weight;
    }
}

fn fnv1a_hash_with_salt(seed: u64, salt: u64) -> u64 {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    bytes[8..].copy_from_slice(&salt.to_le_bytes());
    fnv1a_hash(&bytes)
}

fn fnv1a_hash(data: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;

    let mut hash = FNV_OFFSET;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// The text a skill is embedded from: name, description, and body.
///
/// Shared by indexing and any tool that recomputes a skill's vector, so a
/// query is always compared against vectors built from the same projection.
#[must_use]
pub fn skill_embedding_text(skill: &crate::storage::SkillRecord) -> String {
    format!("{}\n{}\n{}", skill.name, skill.description, skill.body)
}

/// Scale `vec` to unit L2 length in place using portable SIMD (`wide::f32x8`);
/// an all-zero vector is left as is.
pub fn l2_normalize(vec: &mut [f32]) {
    let norm = dot_product(vec, vec).sqrt();
    if norm > 0.0 {
        let inv_norm = wide::f32x8::splat(1.0 / norm);
        let (chunks, remainder) = vec.as_chunks_mut::<8>();
        for chunk in chunks {
            let scaled = (wide::f32x8::from(*chunk) * inv_norm).to_array();
            *chunk = scaled;
        }
        for value in remainder {
            *value /= norm;
        }
    }
}

/// Compute dot product of two equal-length `f32` slices using 8-lane portable SIMD (`wide::f32x8`).
#[must_use]
pub fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    let len = a.len().min(b.len());
    let a = &a[..len];
    let b = &b[..len];

    let mut acc = wide::f32x8::ZERO;
    let (a_chunks, a_rem) = a.as_chunks::<8>();
    let (b_chunks, b_rem) = b.as_chunks::<8>();

    for (ac, bc) in a_chunks.iter().zip(b_chunks.iter()) {
        acc += wide::f32x8::from(*ac) * wide::f32x8::from(*bc);
    }

    let lanes = acc.to_array();
    let mut sum =
        lanes[0] + lanes[1] + lanes[2] + lanes[3] + lanes[4] + lanes[5] + lanes[6] + lanes[7];

    for (&x, &y) in a_rem.iter().zip(b_rem.iter()) {
        sum += x * y;
    }

    sum
}

/// Quantize an `f32` embedding slice to IEEE 754 `half::f16` values (2x memory reduction).
#[must_use]
pub fn quantize_f16(vec: &[f32]) -> Vec<half::f16> {
    vec.iter().copied().map(half::f16::from_f32).collect()
}

/// Dequantize a `half::f16` slice back to `f32`.
#[must_use]
pub fn dequantize_f16(vec: &[half::f16]) -> Vec<f32> {
    vec.iter().copied().map(half::f16::to_f32).collect()
}

/// Encode an `f32` embedding vector as compact little-endian `f16` bytes (2 bytes per dimension).
#[must_use]
pub fn encode_f16_bytes(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 2);
    for &val in vec {
        out.extend_from_slice(&half::f16::from_f32(val).to_le_bytes());
    }
    out
}

/// Decode compact little-endian `f16` bytes back into an `f32` embedding vector.
#[must_use]
pub fn decode_f16_bytes(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| half::f16::from_le_bytes(*chunk).to_f32())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fnv1a_hash_known_value() {
        assert_eq!(fnv1a_hash(b"hello"), 0xa430d84680aabd0b);
    }

    #[test]
    fn test_embedding_dimensions() {
        let embedder = HashEmbedder::new(64);
        let embedding = embedder.embed("git commit workflow");
        assert_eq!(embedding.len(), 64);
    }

    #[test]
    fn test_embedding_normalized() {
        let embedder = HashEmbedder::new(128);
        let embedding = embedder.embed("semantic search for skills");
        let norm = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-3);
    }

    #[test]
    fn test_embedding_empty_input() {
        let embedder = HashEmbedder::new(32);
        // Test truly empty or whitespace-only input
        let embedding = embedder.embed("   ");
        let norm = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert_eq!(norm, 0.0);
    }

    #[test]
    fn test_embedding_single_char_tokens() {
        let embedder = HashEmbedder::new(32);
        // 1-char tokens like "C" should now be included
        let embedding = embedder.embed("a b c d");
        let norm = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!(
            norm > 0.0,
            "Single-char tokens should produce non-zero embedding"
        );
    }

    #[test]
    fn test_similarity_prefers_related_text() {
        let embedder = HashEmbedder::new(64);
        let a = embedder.embed("git commit workflow");
        let b = embedder.embed("git commit messages");
        let c = embedder.embed("quantum entanglement photons");

        let sim_ab = embedder.similarity(&a, &b);
        let sim_ac = embedder.similarity(&a, &c);

        assert!(sim_ab > sim_ac);
    }

    #[test]
    fn test_vector_index_search() {
        // Use higher dimensions for more reliable similarity
        let embedder = HashEmbedder::new(128);
        let mut index = VectorIndex::new(128);
        index.insert(
            "git".to_string(),
            embedder.embed("git commit workflow repository version"),
        );
        index.insert(
            "rust".to_string(),
            embedder.embed("rust error handling compile memory safety"),
        );

        let query = embedder.embed("git commit workflow");
        let results = index.search(&query, 1);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "git");
    }

    #[test]
    fn test_embedding_normalized_random_inputs() {
        let embedder = HashEmbedder::new(64);
        let mut seed = 0x1234_5678_9abc_def0u64;

        for _ in 0..20 {
            let text = random_text(&mut seed, 6);
            let embedding = embedder.embed(&text);
            let norm = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-3);
        }
    }

    fn random_text(seed: &mut u64, words: usize) -> String {
        let mut out = String::new();
        for i in 0..words {
            if i > 0 {
                out.push(' ');
            }
            let len = 3 + (next_u32(seed) % 6) as usize;
            out.push_str(&random_word(seed, len));
        }
        out
    }

    fn random_word(seed: &mut u64, len: usize) -> String {
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            let ch = (b'a' + (next_u32(seed) % 26) as u8) as char;
            out.push(ch);
        }
        out
    }

    fn next_u32(seed: &mut u64) -> u32 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (*seed >> 32) as u32
    }

    #[test]
    fn test_tokenize_c_language() {
        let tokens = tokenize("C programming");
        // "C" is preserved because we allow single-char tokens (len >= 1)
        assert!(tokens.contains(&"c".to_string()), "Should contain 'c'");
        assert!(tokens.contains(&"programming".to_string()));
    }

    #[test]
    fn test_simd_dot_product_and_f16_roundtrip() {
        // Non-multiple-of-8 length (13) exercises both SIMD 8-lane loop and scalar tail
        let a: Vec<f32> = (1..=13).map(|x| x as f32 * 0.1).collect();
        let b: Vec<f32> = (1..=13).map(|x| (14 - x) as f32 * 0.2).collect();
        let expected: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let actual = dot_product(&a, &b);
        assert!((actual - expected).abs() < 1e-5);

        // f16 quantization and byte encoding roundtrip
        let embedder = HashEmbedder::new(384);
        let vec = embedder.embed("simd vector quantization test");
        let f16_vec = quantize_f16(&vec);
        assert_eq!(f16_vec.len(), 384);
        let restored = dequantize_f16(&f16_vec);
        let sim = embedder.similarity(&vec, &restored);
        assert!(sim > 0.9999, "f16 roundtrip cosine similarity was {sim}");

        let bytes = encode_f16_bytes(&vec);
        assert_eq!(bytes.len(), 384 * 2);
        let decoded = decode_f16_bytes(&bytes);
        assert_eq!(decoded, restored);

        let mut idx = VectorIndex::new(384);
        assert!(idx.insert_quantized("skill-q", &f16_vec));
        let fetched_q = idx.get_quantized("skill-q").expect("quantized present");
        assert_eq!(fetched_q, f16_vec);
    }

    fn api(endpoint: &str, model: &str, key: &str) -> ApiEmbedder {
        ApiEmbedder::new(endpoint.to_string(), model.to_string(), key.to_string(), 8).unwrap()
    }

    #[test]
    fn test_api_identity_changes_with_model_and_endpoint_at_the_same_dims() {
        let base = api("https://one.example/v1/embeddings", "model-a", "key");
        let other_model = api("https://one.example/v1/embeddings", "model-b", "key");
        let other_endpoint = api("https://two.example/v1/embeddings", "model-a", "key");
        assert_ne!(base.identity(), other_model.identity());
        assert_ne!(base.identity(), other_endpoint.identity());
        assert_ne!(other_model.identity(), other_endpoint.identity());
        // A row written before identities existed says only "api".
        assert_ne!(base.identity(), "api");
    }

    #[test]
    fn test_api_identity_is_stable_and_holds_no_secret() {
        let plain = api("https://one.example/v1/embeddings", "model-a", "first-key");
        let rotated = api("https://one.example/v1/embeddings", "model-a", "second-key");
        let with_url_secrets = api(
            "https://user:secret@one.example/v1/embeddings?api_key=secret#fragment",
            "model-a",
            "first-key",
        );
        assert_eq!(plain.identity(), rotated.identity());
        assert_eq!(plain.identity(), with_url_secrets.identity());
        assert_eq!(plain.name(), "api");

        let identity = plain.identity();
        assert!(identity.starts_with("api:"), "{identity}");
        for secret in ["first-key", "secret", "one.example", "model-a"] {
            assert!(!identity.contains(secret), "{identity} contains {secret}");
        }
    }

    #[test]
    fn test_identity_defaults_to_the_backend_name() {
        assert_eq!(HashEmbedder::new(8).identity(), "hash");
    }
}
