//! Offline embedding backends: explicit subword hashing and optional ONNX inference.
//!
//! `local` loads an existing, self-contained ONNX model and tokenizer JSON. It
//! never downloads a model or runtime, and never substitutes hashed vectors for
//! failed inference. Build with `local-embeddings` and install ONNX Runtime 1.17
//! or newer; `ORT_DYLIB_PATH` can select its shared library.

use std::path::Path;

#[cfg(any(not(feature = "local-embeddings"), test))]
use crate::error::MsError;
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

/// An ONNX sentence embedder, with inference serialized for runtime safety.
pub struct LocalEmbedder {
    dims: usize,
    identity: String,
    #[cfg(feature = "local-embeddings")]
    backend: onnx::Backend,
}

impl LocalEmbedder {
    /// Load exact model and tokenizer bytes; neither path is fetched remotely.
    ///
    /// Supported exports accept `input_ids` and optional `attention_mask` and
    /// `token_type_ids` as rank-two int64 tensors, with batch size one. Outputs
    /// are float32 token embeddings (mean/CLS pooled) or a sentence embedding.
    /// External tensor data is rejected so every weight belongs to the stored
    /// model identity. A fixed sequence dimension must equal `max_tokens`.
    pub fn new(
        model_path: &Path,
        tokenizer_path: &Path,
        dims: usize,
        max_tokens: usize,
        pooling: &str,
    ) -> Result<Self> {
        #[cfg(feature = "local-embeddings")]
        {
            let (backend, identity) =
                onnx::Backend::load(model_path, tokenizer_path, dims, max_tokens, pooling)?;
            Ok(Self {
                dims,
                identity,
                backend,
            })
        }
        #[cfg(not(feature = "local-embeddings"))]
        {
            let _ = (model_path, tokenizer_path, dims, max_tokens, pooling);
            Err(MsError::NotImplemented(
                "Local ONNX embeddings require a build with --features local-embeddings. \
                 No model was loaded. Install that build and ONNX Runtime, or explicitly select \
                 search.embedding_backend='subword' for feature hashing."
                    .into(),
            ))
        }
    }

    /// Whether this binary includes ONNX support (runtime files are checked on load).
    #[must_use]
    pub const fn is_available() -> bool {
        cfg!(feature = "local-embeddings")
    }
}

impl Embedder for LocalEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        #[cfg(feature = "local-embeddings")]
        {
            self.backend.embed(text, self.dims)
        }
        #[cfg(not(feature = "local-embeddings"))]
        {
            let _ = text;
            Err(MsError::NotImplemented(
                "This binary was built without local-embeddings".into(),
            ))
        }
    }

    fn dims(&self) -> usize {
        self.dims
    }

    fn name(&self) -> &'static str {
        "local"
    }

    fn identity(&self) -> &str {
        &self.identity
    }
}

#[cfg(feature = "local-embeddings")]
mod onnx {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use ort::environment::Environment;
    use ort::session::Session;
    use ort::value::{Tensor, TensorElementType, ValueType};
    use sha2::{Digest, Sha256};
    use tokenizers::{PaddingStrategy, PostProcessor, Tokenizer, TruncationParams};

    use crate::error::{MsError, Result};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Pooling {
        Mean,
        Cls,
    }

    impl Pooling {
        fn parse(value: &str) -> Result<Self> {
            match value.trim().to_ascii_lowercase().as_str() {
                "mean" => Ok(Self::Mean),
                "cls" => Ok(Self::Cls),
                _ => Err(MsError::Config(
                    "search.local_pooling must be 'mean' or 'cls'".into(),
                )),
            }
        }
    }

    pub(super) struct Backend {
        session: Mutex<Session>,
        tokenizer: Tokenizer,
        input_names: Vec<String>,
        output_name: String,
        max_tokens: usize,
        pooling: Pooling,
    }

    fn failed(message: impl Into<String>) -> MsError {
        MsError::EmbeddingFailed(message.into())
    }

    fn load_failed(error: MsError) -> MsError {
        match error {
            MsError::EmbeddingFailed(message) => MsError::EmbeddingFailed(format!(
                "{message}. No model was loaded; fix the local model/tokenizer or explicitly \
                 select search.embedding_backend='subword', 'hash', or 'api'"
            )),
            MsError::Config(message) => MsError::Config(format!(
                "{message}. No model was loaded; fix the local model/tokenizer or explicitly \
                 select search.embedding_backend='subword', 'hash', or 'api'"
            )),
            other => other,
        }
    }

    fn runtime_environment() -> Result<Environment> {
        // ort permits only one environment per process, even after all of its
        // sessions are dropped. Keep it alive and serialize first use; retain
        // only successful initialization so a missing runtime can be corrected.
        static ENVIRONMENT: Mutex<Option<Environment>> = Mutex::new(None);
        let mut shared = ENVIRONMENT
            .lock()
            .map_err(|_| failed("ONNX Runtime initialization lock is poisoned"))?;
        if let Some(environment) = shared.as_ref() {
            return Ok(environment.clone());
        }
        let library = std::env::var_os("ORT_DYLIB_PATH")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_library_path);
        // init_from returns loading errors; ort::init alone can panic when no
        // dynamic runtime is installed. Telemetry is disabled explicitly.
        let environment = ort::init_from(&library)
            .map_err(|error| {
                failed(format!(
                    "Cannot load ONNX Runtime: {error}. Install ONNX Runtime >=1.17 and set ORT_DYLIB_PATH to its shared library"
                ))
            })?
            .with_name("meta_skill")
            .with_telemetry(false)
            .build()
            .map_err(|error| failed(format!("Cannot initialize ONNX Runtime: {error}")))?;
        *shared = Some(environment.clone());
        Ok(environment)
    }

    impl Backend {
        pub(super) fn load(
            model_path: &Path,
            tokenizer_path: &Path,
            dims: usize,
            max_tokens: usize,
            pooling: &str,
        ) -> Result<(Self, String)> {
            Self::load_inner(model_path, tokenizer_path, dims, max_tokens, pooling)
                .map_err(load_failed)
        }

        fn load_inner(
            model_path: &Path,
            tokenizer_path: &Path,
            dims: usize,
            max_tokens: usize,
            pooling: &str,
        ) -> Result<(Self, String)> {
            let pooling = Pooling::parse(pooling)?;
            if dims == 0 || max_tokens == 0 {
                return Err(MsError::Config(
                    "local embedding dimensions and local_max_tokens must be greater than zero"
                        .into(),
                ));
            }
            let model = std::fs::read(model_path).map_err(|error| {
                failed(format!(
                    "Cannot read local ONNX model {}: {error}",
                    model_path.display()
                ))
            })?;
            let tokenizer_bytes = std::fs::read(tokenizer_path).map_err(|error| {
                failed(format!(
                    "Cannot read local tokenizer {}: {error}",
                    tokenizer_path.display()
                ))
            })?;
            validate_model(&model, Message::Model, 0)?;
            let mut tokenizer = Tokenizer::from_bytes(&tokenizer_bytes)
                .map_err(|error| failed(format!("Invalid tokenizer JSON: {error}")))?;
            let special_tokens = tokenizer
                .get_post_processor()
                .map_or(0, |processor| processor.added_tokens(false));
            // tokenizers subtracts this count internally. Validate before that
            // subtraction, and leave room for at least one actual input token.
            if max_tokens <= special_tokens {
                return Err(MsError::Config(format!(
                    "search.local_max_tokens must exceed the tokenizer's {special_tokens} special tokens"
                )));
            }
            let truncation_direction = tokenizer
                .get_truncation()
                .map(|params| params.direction)
                .unwrap_or_default();
            tokenizer
                .with_truncation(Some(TruncationParams {
                    max_length: max_tokens,
                    direction: truncation_direction,
                    ..TruncationParams::default()
                }))
                .map_err(|error| {
                    failed(format!("Cannot configure tokenizer truncation: {error}"))
                })?;

            let environment = runtime_environment()?;
            let mut builder = Session::builder(&environment)
                .map_err(|error| failed(format!("Cannot create ONNX session: {error}")))?
                .with_intra_threads(1)
                .map_err(|error| failed(format!("Cannot configure ONNX session: {error}")))?;
            let session = builder.commit_from_memory(&model).map_err(|error| {
                failed(format!("Cannot load self-contained ONNX model: {error}"))
            })?;
            let fixed_sequence = validate_inputs(&session, max_tokens)?;
            let output_name = select_output(&session, dims)?;
            if fixed_sequence {
                let mut padding = tokenizer.get_padding().cloned().ok_or_else(|| {
                    failed("A fixed-length ONNX model requires padding configuration in tokenizer.json")
                })?;
                padding.strategy = PaddingStrategy::Fixed(max_tokens);
                padding.pad_to_multiple_of = None;
                tokenizer.with_padding(Some(padding));
            }
            if let Some(padding) = tokenizer.get_padding() {
                if matches!(padding.strategy, PaddingStrategy::Fixed(length) if length > max_tokens)
                    || padding.pad_to_multiple_of.is_some_and(|multiple| {
                        multiple > 0 && !max_tokens.is_multiple_of(multiple)
                    })
                {
                    return Err(failed(
                        "Tokenizer padding can exceed local_max_tokens; adjust tokenizer.json or search.local_max_tokens",
                    ));
                }
            }
            let identity = model_identity(&model, &tokenizer_bytes, dims, max_tokens, pooling);
            let input_names = session
                .inputs()
                .iter()
                .map(|input| input.name().to_string())
                .collect();
            Ok((
                Self {
                    session: Mutex::new(session),
                    tokenizer,
                    input_names,
                    output_name,
                    max_tokens,
                    pooling,
                },
                identity,
            ))
        }

        pub(super) fn embed(&self, text: &str, dims: usize) -> Result<Vec<f32>> {
            let encoded = self
                .tokenizer
                .encode(text, true)
                .map_err(|error| failed(format!("Local tokenization failed: {error}")))?;
            let length = encoded.get_ids().len();
            if length == 0 || length > self.max_tokens {
                return Err(failed(format!(
                    "Tokenizer produced {length} tokens; expected 1..={}",
                    self.max_tokens
                )));
            }
            let mut inputs = Vec::with_capacity(self.input_names.len());
            for name in &self.input_names {
                let values = match name.as_str() {
                    "input_ids" => encoded.get_ids(),
                    "attention_mask" => encoded.get_attention_mask(),
                    "token_type_ids" => encoded.get_type_ids(),
                    _ => return Err(failed("ONNX input contract changed after validation")),
                };
                if values.len() != length {
                    return Err(failed("Tokenizer produced inconsistent input lengths"));
                }
                let tensor = Tensor::from_array((
                    [1usize, length],
                    values.iter().copied().map(i64::from).collect::<Vec<_>>(),
                ))
                .map_err(|error| failed(format!("Cannot construct ONNX input: {error}")))?;
                inputs.push((name.as_str(), tensor));
            }
            let mut session = self
                .session
                .lock()
                .map_err(|_| failed("Local ONNX inference lock is poisoned"))?;
            let outputs = session
                .run(inputs)
                .map_err(|error| failed(format!("Local ONNX inference failed: {error}")))?;
            let output = outputs
                .get(&self.output_name)
                .ok_or_else(|| failed("ONNX inference did not return the embedding output"))?;
            let (shape, values) = output
                .try_extract_tensor::<f32>()
                .map_err(|error| failed(format!("ONNX output is not a float32 tensor: {error}")))?;
            pool_output(
                shape,
                values,
                encoded.get_attention_mask(),
                dims,
                self.pooling,
            )
        }
    }

    fn default_library_path() -> PathBuf {
        if cfg!(target_os = "windows") {
            PathBuf::from("onnxruntime.dll")
        } else if cfg!(target_os = "macos") {
            PathBuf::from("libonnxruntime.dylib")
        } else {
            PathBuf::from("libonnxruntime.so")
        }
    }

    fn validate_inputs(session: &Session, max_tokens: usize) -> Result<bool> {
        let mut has_ids = false;
        let mut fixed_sequence = false;
        for input in session.inputs() {
            match input.name() {
                "input_ids" => has_ids = true,
                "attention_mask" | "token_type_ids" => {}
                other => {
                    return Err(failed(format!(
                        "Unsupported ONNX input '{other}'; expected input_ids, attention_mask, or token_type_ids"
                    )));
                }
            }
            let ValueType::Tensor { ty, shape, .. } = input.dtype() else {
                return Err(failed(format!(
                    "ONNX input '{}' must be a tensor",
                    input.name()
                )));
            };
            if *ty != TensorElementType::Int64
                || shape.len() != 2
                || !matches!(shape[0], -1 | 1)
                || !(shape[1] == -1 || usize::try_from(shape[1]) == Ok(max_tokens))
            {
                return Err(failed(format!(
                    "ONNX input '{}' must be int64 [1, sequence] with a dynamic sequence or sequence equal to local_max_tokens ({max_tokens}); got {ty:?} {shape:?}",
                    input.name()
                )));
            }
            fixed_sequence |= shape[1] != -1;
        }
        if !has_ids {
            return Err(failed("ONNX model is missing the input_ids input"));
        }
        Ok(fixed_sequence)
    }

    fn select_output(session: &Session, dims: usize) -> Result<String> {
        let outputs = session.outputs();
        // An exported sentence vector may include learned pooling/projection
        // that cannot be reproduced by pooling the model's hidden states.
        let selected = ["sentence_embedding", "token_embeddings", "last_hidden_state"]
            .into_iter()
            .find_map(|name| outputs.iter().find(|output| output.name() == name))
            .or_else(|| (outputs.len() == 1).then(|| &outputs[0]))
            .ok_or_else(|| failed("ONNX model must expose last_hidden_state, token_embeddings, sentence_embedding, or one unambiguous output"))?;
        let ValueType::Tensor { ty, shape, .. } = selected.dtype() else {
            return Err(failed("ONNX embedding output must be a tensor"));
        };
        if *ty != TensorElementType::Float32
            || !matches!(shape.len(), 2 | 3)
            || !matches!(shape[0], -1 | 1)
            || !shape
                .last()
                .is_some_and(|width| *width == -1 || usize::try_from(*width) == Ok(dims))
        {
            return Err(failed(format!(
                "ONNX embedding output must be float32 [1, sequence, {dims}] or [1, {dims}]; got {ty:?} {shape:?}"
            )));
        }
        Ok(selected.name().to_string())
    }

    fn model_identity(
        model: &[u8],
        tokenizer: &[u8],
        dims: usize,
        max_tokens: usize,
        pooling: Pooling,
    ) -> String {
        let mut hash = Sha256::new();
        hash.update(b"meta_skill-onnx-v1\0");
        hash.update(Sha256::digest(model));
        hash.update(Sha256::digest(tokenizer));
        hash.update((dims as u64).to_le_bytes());
        hash.update((max_tokens as u64).to_le_bytes());
        hash.update([u8::from(pooling == Pooling::Cls)]);
        format!("local:onnx:{}", hex::encode(hash.finalize()))
    }

    fn pool_output(
        shape: &[i64],
        values: &[f32],
        mask: &[u32],
        dims: usize,
        pooling: Pooling,
    ) -> Result<Vec<f32>> {
        if dims == 0 || values.iter().any(|value| !value.is_finite()) {
            return Err(failed(
                "ONNX embedding must have finite components and positive dimensions",
            ));
        }
        let mut pooled = vec![0.0f64; dims];
        match shape {
            [1, width] if usize::try_from(*width) == Ok(dims) && values.len() == dims => {
                for (target, value) in pooled.iter_mut().zip(values) {
                    *target = f64::from(*value);
                }
            }
            [1, sequence, width]
                if usize::try_from(*width) == Ok(dims)
                    && usize::try_from(*sequence) == Ok(mask.len())
                    && mask.len().checked_mul(dims) == Some(values.len()) =>
            {
                if mask.iter().any(|value| *value > 1) {
                    return Err(failed(
                        "Tokenizer attention mask must contain only zero or one",
                    ));
                }
                let mut attended = 0usize;
                for (token, active) in values.chunks_exact(dims).zip(mask) {
                    if *active == 0 {
                        continue;
                    }
                    for (target, value) in pooled.iter_mut().zip(token) {
                        *target += f64::from(*value);
                    }
                    attended += 1;
                    if pooling == Pooling::Cls {
                        break;
                    }
                }
                if attended == 0 {
                    return Err(failed("Tokenizer attention mask contains no active tokens"));
                }
                for value in &mut pooled {
                    *value /= attended as f64;
                }
            }
            _ => {
                return Err(failed(format!(
                    "ONNX output shape {shape:?} does not match embedding_dims={dims} and {} input tokens",
                    mask.len()
                )));
            }
        }
        let norm = pooled.iter().map(|value| value * value).sum::<f64>().sqrt();
        if !norm.is_finite() || norm == 0.0 {
            return Err(failed("ONNX embedding must have a finite, nonzero norm"));
        }
        Ok(pooled
            .into_iter()
            .map(|value| (value / norm) as f32)
            .collect())
    }

    // Visit only protobuf fields that can contain TensorProto. This is not a
    // model decoder: ONNX Runtime performs complete model validation afterwards.
    // The bounded visitor prevents external files from escaping the exact-byte
    // identity, even in tensors nested inside graph or function attributes.
    // Field numbers are from https://github.com/onnx/onnx/blob/main/onnx/onnx.proto.
    #[derive(Clone, Copy)]
    enum Message {
        Model,
        Graph,
        Node,
        Attribute,
        Tensor,
        SparseTensor,
        Training,
        Function,
    }

    fn read_varint(bytes: &mut &[u8]) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..70).step_by(7) {
            let (&next, rest) = bytes
                .split_first()
                .ok_or_else(|| failed("Truncated ONNX protobuf"))?;
            *bytes = rest;
            if shift == 63 && next > 1 {
                return Err(failed("Invalid ONNX protobuf integer"));
            }
            value |= u64::from(next & 0x7f) << shift;
            if next & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(failed("Invalid ONNX protobuf integer"))
    }

    fn validate_model(mut bytes: &[u8], message: Message, depth: usize) -> Result<()> {
        if depth > 64 {
            return Err(failed("ONNX graph nesting exceeds the supported depth"));
        }
        while !bytes.is_empty() {
            let tag = read_varint(&mut bytes)?;
            let field = tag >> 3;
            if field == 0 || field > 0x1fff_ffff {
                return Err(failed("Invalid ONNX protobuf field"));
            }
            if matches!(message, Message::Tensor) && matches!(field, 13 | 14) {
                // A present external_data entry is rejected even if the model
                // forgot its data_location discriminator. DEFAULT (0) is safe.
                if field == 13 || tag & 7 != 0 || read_varint(&mut bytes)? != 0 {
                    return Err(failed(
                        "External ONNX tensor data is not supported; export one .onnx file with embedded weights",
                    ));
                }
                continue;
            }
            let length = match tag & 7 {
                0 => {
                    read_varint(&mut bytes)?;
                    continue;
                }
                1 => 8,
                2 => usize::try_from(read_varint(&mut bytes)?)
                    .map_err(|_| failed("ONNX protobuf field is too large"))?,
                5 => 4,
                _ => return Err(failed("Unsupported ONNX protobuf wire type")),
            };
            if length > bytes.len() {
                return Err(failed("Truncated ONNX protobuf field"));
            }
            let (value, rest) = bytes.split_at(length);
            bytes = rest;
            let child = match (message, field) {
                (Message::Model, 7) | (Message::Attribute, 6 | 11) | (Message::Training, 1 | 2) => {
                    Some(Message::Graph)
                }
                (Message::Model, 20) => Some(Message::Training),
                (Message::Model, 25) => Some(Message::Function),
                (Message::Graph, 1) | (Message::Function, 7) => Some(Message::Node),
                (Message::Graph, 5)
                | (Message::Attribute, 5 | 10)
                | (Message::SparseTensor, 1 | 2) => Some(Message::Tensor),
                (Message::Graph, 15) | (Message::Attribute, 22 | 23) => Some(Message::SparseTensor),
                (Message::Node, 5) | (Message::Function, 11) => Some(Message::Attribute),
                _ => None,
            };
            if let Some(child) = child {
                if tag & 7 != 2 {
                    return Err(failed("Invalid ONNX protobuf nested message"));
                }
                validate_model(value, child, depth + 1)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pooling_masks_padding_and_normalizes() {
            let values = [1.0, 0.0, 2.0, 4.0, 100.0, 100.0];
            let mean = pool_output(&[1, 3, 2], &values, &[1, 1, 0], 2, Pooling::Mean).unwrap();
            assert!((mean[0] - 0.6).abs() < 1e-6);
            assert!((mean[1] - 0.8).abs() < 1e-6);
            let cls = pool_output(&[1, 3, 2], &values, &[1, 1, 0], 2, Pooling::Cls).unwrap();
            assert_eq!(cls, [1.0, 0.0]);
            let left_padded = pool_output(
                &[1, 3, 2],
                &[100.0, 100.0, 1.0, 0.0, 2.0, 4.0],
                &[0, 1, 1],
                2,
                Pooling::Cls,
            )
            .unwrap();
            assert_eq!(left_padded, cls);
        }

        #[test]
        fn pooling_rejects_invalid_vectors_and_shapes() {
            for (shape, values, mask) in [
                (vec![1, 2], vec![0.0, 0.0], vec![1]),
                (vec![1, 2], vec![f32::NAN, 1.0], vec![1]),
                (vec![1, 2], vec![f32::INFINITY, 1.0], vec![1]),
                (vec![1, 3], vec![1.0, 2.0, 3.0], vec![1]),
                (vec![2, 2], vec![1.0, 2.0, 3.0, 4.0], vec![1]),
                (vec![1, 1, 2], vec![1.0, 2.0], vec![0]),
                (vec![1, 1, 2], vec![1.0, 2.0], vec![2]),
            ] {
                assert!(pool_output(&shape, &values, &mask, 2, Pooling::Mean).is_err());
            }
            let large =
                pool_output(&[1, 2], &[f32::MAX, f32::MAX], &[1], 2, Pooling::Mean).unwrap();
            assert!(large.iter().all(|value| value.is_finite()));
        }

        #[test]
        fn identity_binds_both_files_and_inference_settings() {
            let id = model_identity(b"model", b"tokenizer", 3, 8, Pooling::Mean);
            for other in [
                model_identity(b"different model", b"tokenizer", 3, 8, Pooling::Mean),
                model_identity(b"model", b"different tokenizer", 3, 8, Pooling::Mean),
                model_identity(b"model", b"tokenizer", 4, 8, Pooling::Mean),
                model_identity(b"model", b"tokenizer", 3, 16, Pooling::Mean),
                model_identity(b"model", b"tokenizer", 3, 8, Pooling::Cls),
            ] {
                assert_ne!(id, other);
            }
            assert_eq!(
                id,
                model_identity(b"model", b"tokenizer", 3, 8, Pooling::Mean)
            );
        }

        #[test]
        fn external_tensors_are_rejected_in_nested_onnx_structures() {
            fn nested(field: u8, value: &[u8]) -> Vec<u8> {
                let mut bytes = vec![field << 3 | 2, value.len() as u8];
                bytes.extend_from_slice(value);
                bytes
            }
            let external = [14 << 3, 1];
            let direct = nested(7, &nested(5, &external));
            let attribute = nested(7, &nested(1, &nested(5, &nested(5, &external))));
            let subgraph = nested(7, &nested(1, &nested(5, &nested(6, &nested(5, &external)))));
            let sparse = nested(7, &nested(15, &nested(1, &external)));
            for model in [direct, attribute, subgraph, sparse] {
                let error = validate_model(&model, Message::Model, 0).unwrap_err();
                assert!(error.to_string().contains("External ONNX"));
            }
            let inline = nested(7, &nested(5, &[14 << 3, 0, 9 << 3 | 2, 2, 0xff, 0xff]));
            validate_model(&inline, Message::Model, 0).unwrap();
            for corrupt in [&[0][..], &[0xff; 20][..], &[7 << 3 | 2, 200][..]] {
                assert!(validate_model(corrupt, Message::Model, 0).is_err());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "local-embeddings"))]
    #[test]
    fn local_embedder_returns_not_implemented() {
        let result = LocalEmbedder::new(
            Path::new("/fake/model.onnx"),
            Path::new("/fake/tokenizer.json"),
            384,
            256,
            "mean",
        );
        assert!(result.is_err());
        if let Err(MsError::NotImplemented(msg)) = result {
            assert!(msg.contains("local-embeddings"));
            assert!(msg.contains("subword"));
        } else {
            panic!("Expected NotImplemented error");
        }
    }

    #[test]
    fn local_embedder_reports_compiled_support() {
        assert_eq!(
            LocalEmbedder::is_available(),
            cfg!(feature = "local-embeddings")
        );
    }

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
        assert_eq!(embedder.name(), "subword");
        assert_eq!(embedder.identity(), "subword:fnv1a:char3-4:word1-2:v1");
        assert_eq!(embedder.identity(), SubwordEmbedder::new(384).identity());
    }

    #[cfg(feature = "local-embeddings")]
    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/embeddings")
            .join(name)
    }

    #[cfg(feature = "local-embeddings")]
    #[test]
    fn local_onnx_rejects_external_weights_before_loading_runtime() {
        let result = LocalEmbedder::new(
            &fixture("external.onnx"),
            &fixture("tokenizer.json"),
            3,
            8,
            "mean",
        );
        assert!(matches!(
            result,
            Err(MsError::EmbeddingFailed(message))
                if message.contains("External ONNX tensor data")
                    && message.contains("No model was loaded")
                    && message.contains("subword")
        ));
    }

    #[cfg(feature = "local-embeddings")]
    #[test]
    fn local_onnx_rejects_missing_corrupt_and_url_inputs_without_network_fetch() {
        use httpmock::prelude::*;

        let temp = tempfile::tempdir().unwrap();
        let missing_model = temp.path().join("does-not-exist.onnx");
        let err = LocalEmbedder::new(&missing_model, &fixture("tokenizer.json"), 3, 8, "mean")
            .err()
            .expect("missing model file must fail");
        assert!(matches!(&err, MsError::EmbeddingFailed(_)));
        assert!(err.to_string().contains("Cannot read local ONNX model"));
        assert!(err.to_string().contains("No model was loaded"));

        let bad_tokenizer = temp.path().join("bad-tokenizer.json");
        std::fs::write(&bad_tokenizer, "{not valid json").unwrap();
        let err = LocalEmbedder::new(&fixture("model.onnx"), &bad_tokenizer, 3, 8, "mean")
            .err()
            .expect("invalid tokenizer JSON must fail");
        assert!(matches!(&err, MsError::EmbeddingFailed(_)));
        assert!(err.to_string().contains("Invalid tokenizer JSON"));
        assert!(err.to_string().contains("No model was loaded"));

        let corrupt_onnx = temp.path().join("corrupt.onnx");
        std::fs::write(&corrupt_onnx, [0xffu8; 32]).unwrap();
        let err = LocalEmbedder::new(&corrupt_onnx, &fixture("tokenizer.json"), 3, 8, "mean")
            .err()
            .expect("corrupt ONNX bytes must fail");
        assert!(matches!(&err, MsError::EmbeddingFailed(_)));
        assert!(err.to_string().contains("No model was loaded"));

        // Passing HTTP URLs must never trigger an implicit network download.
        let server = MockServer::start();
        let model_mock = server.mock(|when, then| {
            when.path("/model.onnx");
            then.status(200).body("unexpected");
        });
        let tok_mock = server.mock(|when, then| {
            when.path("/tokenizer.json");
            then.status(200).body("unexpected");
        });
        let err = LocalEmbedder::new(
            Path::new(&server.url("/model.onnx")),
            Path::new(&server.url("/tokenizer.json")),
            3,
            8,
            "mean",
        )
        .err()
        .expect("URL model path must fail as missing local file");
        assert!(matches!(&err, MsError::EmbeddingFailed(_)));
        assert!(err.to_string().contains("No model was loaded"));
        model_mock.assert_calls(0);
        tok_mock.assert_calls(0);
    }

    #[cfg(feature = "local-embeddings")]
    #[test]
    #[ignore = "requires an installed ONNX Runtime shared library; set ORT_DYLIB_PATH"]
    fn local_onnx_inference_matches_independent_reference_vectors() {
        fn close(actual: &[f32], expected: &[f32]) {
            assert_eq!(actual.len(), expected.len());
            for (actual, expected) in actual.iter().zip(expected) {
                assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
            }
        }

        // The fixture uses an explicit embedding table and ONNX Gather. These
        // references are derived directly from that table, independently of
        // the Rust tokenizer/inference/pooling implementation.
        // When run by itself, this also races first-time environment creation.
        let constructors: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let embedder = LocalEmbedder::new(
                        &fixture("model.onnx"),
                        &fixture("tokenizer.json"),
                        3,
                        8,
                        "mean",
                    )
                    .unwrap();
                    embedder.embed("rust").unwrap()
                })
            })
            .collect();
        for constructor in constructors {
            close(&constructor.join().unwrap(), &[0.6, 0.8, 0.0]);
        }
        let tokenizer = fixture("tokenizer.json");
        let model = fixture("model.onnx");
        let mean = LocalEmbedder::new(&model, &tokenizer, 3, 8, "mean").unwrap();
        close(&mean.embed("rust").unwrap(), &[0.6, 0.8, 0.0]);
        let cargo_norm = 38.0f32.sqrt();
        close(
            &mean.embed("cargo").unwrap(),
            &[1.0 / cargo_norm, 1.0 / cargo_norm, 6.0 / cargo_norm],
        );
        let both_norm = 61.0f32.sqrt();
        close(
            &mean.embed("rust cargo").unwrap(),
            &[3.0 / both_norm, 4.0 / both_norm, 6.0 / both_norm],
        );
        let empty = 2.0f32.sqrt().recip();
        close(&mean.embed("").unwrap(), &[empty, empty, 0.0]);
        close(
            &mean.embed("rust rust rust rust rust rust cargo").unwrap(),
            &mean.embed("rust rust rust rust rust rust").unwrap(),
        );
        assert_eq!(mean.dims(), 3);
        assert_eq!(mean.name(), "local");
        assert!(mean.identity().starts_with("local:onnx:"));
        let subword = SubwordEmbedder::new(3);
        assert_eq!(subword.dims(), mean.dims());
        assert_ne!(subword.identity(), mean.identity());
        assert_ne!(
            subword.embed("rust").unwrap(),
            mean.embed("rust").unwrap(),
            "model vectors must differ from subword vectors even at equal dimensions"
        );
        let cls = LocalEmbedder::new(&model, &tokenizer, 3, 8, "cls").unwrap();
        close(&cls.embed("rust").unwrap(), &[1.0, 0.0, 0.0]);
        assert_ne!(mean.identity(), cls.identity());

        let left =
            LocalEmbedder::new(&model, &fixture("tokenizer-left.json"), 3, 8, "mean").unwrap();
        close(&left.embed("rust").unwrap(), &[0.6, 0.8, 0.0]);
        assert_ne!(mean.identity(), left.identity());
        let left_cls =
            LocalEmbedder::new(&model, &fixture("tokenizer-left.json"), 3, 8, "cls").unwrap();
        close(&left_cls.embed("rust").unwrap(), &[1.0, 0.0, 0.0]);
        for file in ["static.onnx", "pooled.onnx"] {
            let embedder = LocalEmbedder::new(&fixture(file), &tokenizer, 3, 8, "mean").unwrap();
            close(&embedder.embed("rust").unwrap(), &[0.6, 0.8, 0.0]);
            assert_ne!(mean.identity(), embedder.identity());
        }
        // This export also exposes wider token states. Its sentence projection
        // must take precedence rather than failing the requested output width.
        let projected =
            LocalEmbedder::new(&fixture("projected.onnx"), &tokenizer, 3, 8, "mean").unwrap();
        close(&projected.embed("rust").unwrap(), &[0.0, 0.0, 1.0]);
        let temporary = tempfile::tempdir().unwrap();
        let mut left_truncation: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&tokenizer).unwrap()).unwrap();
        left_truncation["truncation"] = serde_json::json!({
            "direction": "Left", "max_length": 8, "strategy": "LongestFirst", "stride": 0,
        });
        let left_truncation_path = temporary.path().join("left-truncation.json");
        std::fs::write(
            &left_truncation_path,
            serde_json::to_vec(&left_truncation).unwrap(),
        )
        .unwrap();
        let left_truncated =
            LocalEmbedder::new(&model, &left_truncation_path, 3, 8, "mean").unwrap();
        close(
            &left_truncated
                .embed("cargo rust rust rust rust rust rust")
                .unwrap(),
            &mean.embed("rust rust rust rust rust rust").unwrap(),
        );
        assert!(LocalEmbedder::new(&model, &tokenizer, 4, 8, "mean").is_err());
        assert!(LocalEmbedder::new(&fixture("static.onnx"), &tokenizer, 3, 16, "mean").is_err());

        let shared = std::sync::Arc::new(mean);
        let worker = std::sync::Arc::clone(&shared);
        let thread = std::thread::spawn(move || worker.embed("rust").unwrap());
        close(
            &shared.embed("cargo").unwrap(),
            &[1.0 / cargo_norm, 1.0 / cargo_norm, 6.0 / cargo_norm],
        );
        close(&thread.join().unwrap(), &[0.6, 0.8, 0.0]);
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
