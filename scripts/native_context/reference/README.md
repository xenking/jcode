# Qwen3 raw attention reference

This standalone runner computes `raw / last_sum` scores on synthetic text. It
loads local Qwen3-1.7B-Base tensors through safetensors and reads the Hugging Face
tokenizer JSON through Tokenizers. The checkpoint revision is
`ea980cb0a6c2ae4b936e82123acc929f1cec04c1`. The runner verifies the files against
`SHA256SUMS` before loading the model. It runs offline and executes no model
repository code. Use the checkpoint files from the
[Apache-2.0 model revision](https://huggingface.co/Qwen/Qwen3-1.7B-Base/tree/ea980cb0a6c2ae4b936e82123acc929f1cec04c1).

## Run the comparison

Use Python 3.11 or later with PyTorch, safetensors, and Tokenizers. The golden
output records the versions from the CPU run. Run these commands from this
directory and set `MODEL` to the local checkpoint directory.

```sh
export VECLIB_MAXIMUM_THREADS=4
python run.py --model "$MODEL" --compare golden.json --output /tmp/qwen-cpu.json
# MPS is diagnostic. Near-tied scores can change the exact order.
PYTORCH_ENABLE_MPS_FALLBACK=0 python run.py --model "$MODEL" --device mps \
  --output /tmp/qwen-mps.json
```

The runner writes the JSON even when a check fails. It exits nonzero if numeric
errors exceed the table below or if top-k order, retained item indices, or
budgeted text differ. Token IDs, offsets, and window item indices are exact
comparisons.

| Precision | Maximum absolute error | Mean absolute error |
| --- | ---: | ---: |
| CPU fp32 | 0.002 | 0.0005 |
| MPS bf16 | 0.05 | 0.015 |

On the 20 golden scores, CPU fp32 matched both fresh calculations within
0.000003 maximum absolute error. The MPS bf16 cached run matched CPU fp32
within 0.042519 maximum and 0.004542 mean absolute error. It reversed the
second and third items for the Unicode fixture's second goal. The CPU score
gap was 0.008506. MPS cached and fresh SDPA also differed on that pair. MPS
fresh eager and cached SDPA reversed a different near tie in the changing-goal
fixture's second goal, changing the budgeted text. All four winners agreed.

## Input and output

`inputs.json` contains the cases. Each case has a name, context, items, goals,
top-k count, and UTF-8 byte budget. The optional `window_tokens` lowers the
default 8,000-token body limit to exercise windowing with short text. It must
hold the longest truncated item in the case.

The tokenizer separately encodes the context plus a newline, each item plus a
newline, and each goal's question. The question starts with a newline and
uses `To get {intent}, the key line is: ` followed by a backtick. The output
retains token IDs and half-open UTF-8 byte offsets relative to each rendered
segment, including any overlapping offsets reported by Tokenizers. Each item
contributes at most 256 tokens to the model.

The output gives each window as a list of zero-based item indices. Each goal's
result gives scores in input order and top-k in descending score order, with
ties resolved by lower input index. To render budgeted text, the runner visits
items in score order and keeps any item that fits in the remaining byte budget.
The budget charges the full original item and a newline. It renders kept items
in original input order.

## Model and checks

The model runs decoder layers 0–20. It applies Qwen3 RMS normalization,
split-half RoPE, grouped-query attention, residual connections, and the gated
MLP. It omits the final model norm and language-model head because the reference
reads attention rather than predicting tokens. The prefix's K and V tensors
stay immutable while the independent questions branch from them.

For each of the heads `(19, 4)`, `(20, 6)`, `(18, 11)`, and `(19, 5)`, the
runner takes the last question position's softmax over all keys, including
context and question tokens. It then sums item token masses, concatenates
windows in input order, divides each head's row by its sum, averages the heads,
and divides by the maximum score. Forward attention uses query chunks of at
most 128 positions.

The runner compares cached SDPA, fresh SDPA, and fresh eager attention on the
same inputs. Fresh eager attention obtains the selected probabilities from its
own attention calculation in float32. It shares the checkpoint tensors and
decoder equations with the cached path. This is a second attention calculation,
not a second Qwen3 implementation. The fixture covers goal changes, Unicode
offsets, a three-window case, ranked results, and byte-budget rendering. It
does not measure retrieval quality or full-window latency.

The question template, head selection, and score reduction follow the
MIT-licensed local Spotlight ranking implementation by Snazzie (revision
`b4ca1c184d9fe8797e60cfa8ed6656d58b0b305a`).
