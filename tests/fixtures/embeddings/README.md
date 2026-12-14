# Local embedding inference fixtures

These tiny models and WordPiece tokenizers were generated specifically for the
local embedding tests. They contain no third-party model weights. Every model
uses ONNX opset 17 and IR version 9, with `int64` inputs named `input_ids`,
`attention_mask`, and `token_type_ids`.

`model.onnx` gathers token embeddings into `last_hidden_state` with shape
`[1, sequence, 3]`. `static.onnx` uses the same graph with a fixed sequence
length of 8. `pooled.onnx` additionally applies the attention mask and mean
pooling, returning `sentence_embedding` with shape `[1, 3]`.
`projected.onnx` exposes a four-dimensional token output first and a separate
`sentence_embedding` output `[0, 0, 1]`, testing that an exported sentence
projection takes precedence over unprojected token embeddings.
`external.onnx` references an intentionally absent `missing.weights` file and
must be rejected before ONNX Runtime attempts to read external tensor data.

Both tokenizers insert `[CLS]` and `[SEP]` and pad to 8 tokens; the `-left`
variant pads on the left. Their vocabulary and embedding table are:

| ID | Token | Embedding |
| --- | --- | --- |
| 0 | `[PAD]` | `[100, 100, 100]` |
| 1 | `[UNK]` | `[0, 0, 1]` |
| 2 | `[CLS]` | `[1, 0, 0]` |
| 3 | `[SEP]` | `[0, 1, 0]` |
| 4 | `rust` | `[2, 3, 0]` |
| 5 | `cargo` | `[0, 0, 6]` |
| 6 | `skill` | `[2, 1, 4]` |

Attention-masked, L2-normalized mean pooling produces `[0.6, 0.8, 0]` for
`rust`, `[1, 1, 6] / sqrt(38)` for `cargo`, and
`[3, 4, 6] / sqrt(61)` for `rust cargo`. CLS pooling produces `[1, 0, 0]`.
Large padding values make accidental inclusion of padding detectable.
These reference values were checked independently using Python ONNX Runtime
1.32.0's CPU provider with the same model files.

The native inference tests require the `local-embeddings` Cargo feature and an
installed ONNX Runtime shared library, selected with `ORT_DYLIB_PATH` when it
is not on the system library path.

Run the native smoke and CLI/index/search regression explicitly:

```bash
export ORT_DYLIB_PATH=/path/to/libonnxruntime.so
cargo test --features local-embeddings --lib local_onnx_inference -- --ignored
cargo test --features local-embeddings --test e2e local_model_and_tokenizer_replacements -- --ignored
```

The second test also verifies that replacing model or tokenizer bytes at the
same path excludes obsolete vectors from semantic search and causes an ordinary
index pass to rebuild them. Tests that only check pooling, model identity, and
external-weight rejection run without an installed runtime.
