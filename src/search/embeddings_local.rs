//! Deterministic subword embeddings.
//!
//! This backend hashes character 3/4-grams and word 1/2-grams. It does not
//! load a trained model or perform ONNX inference. Select it explicitly with
//! `search.embedding_backend = "subword"`; the reserved `local` selection
//! reports that model inference is unavailable instead of substituting vectors.

use crate::error::Result;
use crate::search::embeddings::{Embedder, accumulate_embedding, l2_normalize, tokenize};

/// Morphology-aware feature hashing without a model or network access.
pub struct SubwordEmbedder {
    dims: usize,
}

impl SubwordEmbedder {
    /// Create a character 3/4-gram and word 1/2-gram embedder.
    #[must_use]
    pub const fn new(dims: usize) -> Self {
        Self { dims }
    }
}

impl Embedder for SubwordEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        if self.dims == 0 {
            return Ok(Vec::new());
        }

        let tokens = tokenize(text);
        let mut embedding = vec![0.0; self.dims];
        if tokens.is_empty() {
            return Ok(embedding);
        }

        for token in &tokens {
            accumulate_embedding(&mut embedding, token, 1.0);
            let bounded = format!("<{token}>");
            let chars: Vec<char> = bounded.chars().collect();
            for n in [3usize, 4usize] {
                if chars.len() >= n {
                    for window in chars.windows(n) {
                        let ngram: String = window.iter().collect();
                        accumulate_embedding(&mut embedding, &format!("cg:{ngram}"), 0.35);
                    }
                }
            }
        }

        for window in tokens.windows(2) {
            let bigram = format!("{} {}", window[0], window[1]);
            accumulate_embedding(&mut embedding, &bigram, 0.5);
        }

        l2_normalize(&mut embedding);
        Ok(embedding)
    }

    fn dims(&self) -> usize {
        self.dims
    }

    fn name(&self) -> &'static str {
        "subword"
    }

    fn identity(&self) -> &'static str {
        // Version the tokenizer and feature recipe together. Width is a
        // separate component of every persisted-vector and query-cache key.
        "subword:fnv1a:char3-4:word1-2:v1"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subword_embedder_produces_normalized_morphological_vectors() {
        let embedder = SubwordEmbedder::new(128);
        let v1 = embedder.embed("refactoring rust modules").unwrap();
        let v2 = embedder.embed("refactor rust module").unwrap();
        let v3 = embedder.embed("kubernetes ingress controller").unwrap();

        let norm1: f32 = v1.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm1 - 1.0).abs() < 1e-3);

        let sim_12: f32 = v1.iter().zip(&v2).map(|(a, b)| a * b).sum();
        let sim_13: f32 = v1.iter().zip(&v3).map(|(a, b)| a * b).sum();
        assert!(
            sim_12 > sim_13,
            "morphologically related phrases should have higher cosine similarity"
        );
    }

    #[test]
    fn subword_vectors_are_deterministic_for_unicode_and_empty_input() {
        let embedder = SubwordEmbedder::new(64);
        let text = "réparer les contrôleurs 🦀";
        let first = embedder.embed(text).unwrap();
        assert_eq!(first, embedder.embed(text).unwrap());
        assert_eq!(first.len(), 64);
        assert!(first.iter().all(|component| component.is_finite()));
        assert_eq!(embedder.embed("   ").unwrap(), vec![0.0; 64]);
    }
}
