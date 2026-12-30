# Native context scorer

This crate scores caller-supplied text with attention from Qwen3-1.7B-Base.
It runs decoder layers 0–20 and reads the last question position on four
calibrated query heads. It omits text generation and the language-model head.

The model revision is `ea980cb0a6c2ae4b936e82123acc929f1cec04c1`. Supply
`config.json`, `tokenizer.json`, and `model.safetensors` from that revision
in one local directory. `Model::load` verifies the SHA-256 of each file before
using it. The [offline reference](../../scripts/native_context/reference/README.md)
lists the checksums, license and source links.
[Candle](https://github.com/huggingface/candle) supplies the tensor kernels.
The question template, head IDs and reference reduction follow the MIT-licensed
local Spotlight ranking implementation by Snazzie (revision
`b4ca1c184d9fe8797e60cfa8ed6656d58b0b305a`).
See [LICENSE-Spotlight](LICENSE-Spotlight) for the notice.

## Inference

Load the model once per runtime and share the immutable model across requests.
The caller owns dispatch, concurrency, fallback, and the mapping from item
indices to original byte ranges. Each request keeps its own key/value cache.
Each window's prefix runs once and each question continues from that prefix.
The scorer returns a relative score per item and question.

`Model::load` uses FP32 on CPU and Metal. Embeddings stay in the checkpoint's
BF16 format until the scorer gathers the requested rows, then casts those
rows to FP32. The `metal` crate feature enables Metal on macOS. CPU on macOS
uses Accelerate for matrix multiplication. CPU attention processes at most
128 query positions per chunk. Metal uses fused scaled dot-product attention.
Both devices extract selected probabilities one row at a time.

`Model::load_metal_mixed_precision` opts into FP16 MLP computation in layers
0–17. Attention, RMS normalization, RoPE, the residual stream, and the
calibrated layers use FP32.

The scorer accepts up to eight 2,048-token body windows, 1,024 context tokens,
four questions of at most 128 formatted tokens each, 4,096 items and 512 KiB
of total UTF-8 input. It splits long items every 256 tokens and associates all
segments with the original input index. A product request with more than one
window ranks local finalists again in a shared window. The original order
determines the order of finalists in the shared prefix. The scorer checks
cancellation and the deadline around tokenization, between layers and windows,
and during CPU attention. The deadline is cooperative and an in-flight kernel
can finish after it expires.

## Offline checks

Set `JCODE_SCORER_MODEL` to the local checkpoint directory. Run the synthetic
fixtures against the same pinned inputs and golden scores as the Python
reference. Run from the workspace root with the Rust dependencies cached.

```sh
export CARGO_NET_OFFLINE=true CARGO_PROFILE_TEST_OPT_LEVEL=2
justrust test -p jcode-context-scorer --locked cpu_matches_reference -- --ignored --nocapture
justrust test -p jcode-context-scorer --locked --features metal metal_matches_reference -- --ignored --nocapture
justrust test -p jcode-context-scorer --locked --features metal metal_mixed_matches_reference -- --ignored --nocapture
```

The parity tests check IDs, UTF-8 offsets, window membership, ranks, budgets,
cached versus fresh inference, and long items in uneven product windows.
The maximum and mean absolute error limits are 0.002 and 0.0005 for both
precision modes.

## CPU and Metal benchmark

Run the benchmark on macOS from the workspace root. Supply existing evidence
and target directories.

```sh
crates/jcode-context-scorer/examples/run_benchmark.sh MODEL_DIR EVIDENCE_PARENT TARGET_DIR
```

The script alternates
CPU and Metal over five pairs with a fresh process for each device. Each process
loads the checkpoint, warms the six item-count and question-count combinations,
and measures one repeat of each. A fresh process can read from the OS file cache.

The script saves the raw JSON lines, the host environment, and TSV summaries
to a private directory under `EVIDENCE_PARENT`. Process peak RSS and physical
footprint come from macOS `/usr/bin/time -l`.

To compare Metal precision modes, run the same optimized `scorer_bench`
example with `metal` and `metal-mixed` as the device argument. The example
reports precision, measured phase times, and expected-winner checks in JSON.
