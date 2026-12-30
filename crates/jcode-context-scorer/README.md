# Native context scorer

This crate scores caller-supplied text with attention from Qwen3-1.7B-Base.
It runs decoder layers 0–20 and reads the last question position on four
calibrated query heads. It omits text generation and the language-model head.

The model revision is `ea980cb0a6c2ae4b936e82123acc929f1cec04c1`. Supply
`config.json`, `tokenizer.json`, and `model.safetensors` from that revision
in one local directory. `Model::load` verifies the SHA-256 of each file before
using it. The offline reference lists the checksums, license and source links.
[Candle](https://github.com/huggingface/candle) supplies the tensor kernels.
The question template, head IDs and reference reduction follow the MIT-licensed
[Spotlight ranker](https://github.com/Snazzie/omp-local-spotlight-ranking/tree/b4ca1c184d9fe8797e60cfa8ed6656d58b0b305a).
See [LICENSE-Spotlight](LICENSE-Spotlight) for the notice.

## Inference

Load the model once per runtime and share the immutable model across requests.
The caller owns dispatch, concurrency, fallback, and the mapping from item
indices to original byte ranges. Each request keeps its own key/value cache.
Each window's prefix runs once and each question continues from that prefix.
The scorer returns a relative score per item and question.

CPU and Metal both use FP32. The `metal` crate feature enables Metal on macOS.
CPU on macOS uses Accelerate for matrix multiplication. CPU attention processes
at most 128 query positions per chunk. Metal uses fused scaled dot-product
attention. CPU and Metal both extract selected probabilities one row at a time.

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
reference.

```sh
CARGO_NET_OFFLINE=true justrust test -p jcode-context-scorer --release cpu_matches_reference -- --ignored --nocapture
CARGO_NET_OFFLINE=true justrust test -p jcode-context-scorer --release --features metal metal_matches_reference -- --ignored --nocapture
CARGO_NET_OFFLINE=true justrust run -p jcode-context-scorer --release --features metal --example scorer_bench -- "$JCODE_SCORER_MODEL" metal 5
```

The parity tests check IDs, UTF-8 offsets, window membership, ranks, budgets,
and cached versus fresh inference. The FP32 maximum and mean absolute error
limits are 0.002 and 0.0005. The benchmark prints JSON lines for model load,
warmup, and each measured scoring call. Use `/usr/bin/time -l` around the
built example on macOS to record process memory independent of compilation.
