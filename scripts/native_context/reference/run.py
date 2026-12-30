#!/usr/bin/env python3
"""Offline Qwen3-1.7B-Base raw / last_sum reference."""
import argparse
import hashlib
import json
import math
import platform
import time
from pathlib import Path

import safetensors
import tokenizers
import torch
from safetensors import safe_open
from tokenizers import Tokenizer
from torch.nn import functional as F

HERE = Path(__file__).resolve().parent
REVISION = "ea980cb0a6c2ae4b936e82123acc929f1cec04c1"
HEADS = ((19, 4), (20, 6), (18, 11), (19, 5))
DEPTH = 21
CHUNK = 128
ITEM_TOKENS = 256
WINDOW_TOKENS = 8000
TOLERANCES = {"fp32": (0.002, 0.0005), "bf16": (0.05, 0.015)}


def hash_artifacts(model):
    hashes = {}
    for line in (HERE / "SHA256SUMS").read_text().splitlines():
        expected, filename = line.split()
        with (model / filename).open("rb") as stream:
            actual = hashlib.file_digest(stream, "sha256").hexdigest()
        if actual != expected:
            raise ValueError(f"{filename}: expected SHA-256 {expected}, measured {actual}")
        hashes[filename] = actual
    return hashes


def tokenize(tokenizer, text, limit=None):
    encoded = tokenizer.encode(text, add_special_tokens=False)
    byte_offsets = [0]
    for char in text:
        byte_offsets.append(byte_offsets[-1] + len(char.encode("utf-8")))
    return {
        "ids": encoded.ids[:limit],
        "offsets": [
            [byte_offsets[start], byte_offsets[end]]
            for start, end in encoded.offsets[:limit]
        ],
    }


def split_windows(items, limit):
    windows = [[]]
    used = 0
    for index, item in enumerate(items):
        size = len(item["ids"])
        if size > limit:
            raise ValueError("window_tokens must fit the longest truncated item")
        if used + size > limit:
            windows.append([])
            used = 0
        windows[-1].append(index)
        used += size
    return windows


class Qwen:
    def __init__(self, directory, device, dtype):
        cfg = json.loads((directory / "config.json").read_text())
        self.device = device
        self.dtype = dtype
        self.dim = cfg["head_dim"]
        self.query_heads = cfg["num_attention_heads"]
        self.kv_heads = cfg["num_key_value_heads"]
        self.groups = self.query_heads // self.kv_heads
        self.scale = self.dim ** -0.5
        self.eps = cfg["rms_norm_eps"]
        self.max_positions = cfg["max_position_embeddings"]
        self.frequency = cfg["rope_theta"] ** (
            -torch.arange(0, self.dim, 2, dtype=torch.float32, device=device) / self.dim
        )
        with safe_open(directory / "model.safetensors", framework="pt", device="cpu") as source:
            self.embedding = source.get_tensor("model.embed_tokens.weight").to(device=device, dtype=dtype)
            self.layers = []
            for layer in range(DEPTH):
                prefix = f"model.layers.{layer}."
                self.layers.append({
                    name.removeprefix(prefix).removesuffix(".weight"):
                    source.get_tensor(name).to(device=device, dtype=dtype)
                    for name in source.keys()
                    if name.startswith(prefix) and name.endswith(".weight")
                })

    def rms(self, x, weight):
        x32 = x.float()
        normalized = x32 * torch.rsqrt(x32.square().mean(dim=-1, keepdim=True) + self.eps)
        return normalized.to(self.dtype) * weight

    @staticmethod
    def rotate(x, cos, sin):
        first, second = x.chunk(2, dim=-1)
        half_rotated = torch.cat((-second, first), dim=-1)
        return x * cos + half_rotated * sin

    def attention(self, query, key, value, positions, eager):
        key = key.repeat_interleave(self.groups, dim=0)
        value = value.repeat_interleave(self.groups, dim=0)
        key_positions = torch.arange(key.shape[1], device=self.device)
        chunks = []
        last_weights = None
        for start in range(0, query.shape[1], CHUNK):
            block = query[:, start:start + CHUNK, :]
            allow = positions[start:start + CHUNK, None] >= key_positions[None, :]
            if eager:
                logits = (block.float() @ key.float().transpose(-2, -1)) * self.scale
                weights = logits.masked_fill(~allow, -torch.inf).softmax(dim=-1)
                chunks.append((weights @ value.float()).to(self.dtype))
                last_weights = weights[:, -1, :]
            else:
                chunks.append(F.scaled_dot_product_attention(
                    block[None], key[None], value[None], attn_mask=allow, scale=self.scale,
                )[0])
        return torch.cat(chunks, dim=1), last_weights

    @torch.inference_mode()
    def forward(self, ids, cache=None, capture=False, eager=False):
        start = 0 if cache is None else cache[0][0].shape[1]
        if start + len(ids) > self.max_positions:
            raise ValueError("input and question exceed checkpoint position limit")
        positions = torch.arange(start, start + len(ids), device=self.device)
        angle = positions[:, None].float() * self.frequency
        angle = torch.cat((angle, angle), dim=-1)
        cos, sin = angle.cos().to(self.dtype), angle.sin().to(self.dtype)
        x = F.embedding(torch.tensor(ids, device=self.device), self.embedding)
        new_cache, selected = [], {}
        for layer, w in enumerate(self.layers):
            normalized = self.rms(x, w["input_layernorm"])
            q = F.linear(normalized, w["self_attn.q_proj"]).view(-1, self.query_heads, self.dim)
            k = F.linear(normalized, w["self_attn.k_proj"]).view(-1, self.kv_heads, self.dim)
            v = F.linear(normalized, w["self_attn.v_proj"]).view(-1, self.kv_heads, self.dim)
            q = self.rotate(self.rms(q, w["self_attn.q_norm"]).transpose(0, 1), cos, sin)
            k = self.rotate(self.rms(k, w["self_attn.k_norm"]).transpose(0, 1), cos, sin)
            v = v.transpose(0, 1)
            if cache is not None:
                prefix_key, prefix_value = cache[layer]
                k = torch.cat((prefix_key, k), dim=1)
                v = torch.cat((prefix_value, v), dim=1)
            if not capture:
                new_cache.append((k, v))
            attention, eager_weights = self.attention(q, k, v, positions, eager)
            if capture:
                for selected_layer, head in HEADS:
                    if selected_layer == layer:
                        if eager:
                            selected[(layer, head)] = eager_weights[head]
                        else:
                            logits = (k[head // self.groups] @ q[head, -1]).float() * self.scale
                            selected[(layer, head)] = logits.softmax(dim=-1)
            x = x + F.linear(attention.transpose(0, 1).reshape(len(ids), -1), w["self_attn.o_proj"])
            normalized = self.rms(x, w["post_attention_layernorm"])
            gate = F.silu(F.linear(normalized, w["mlp.gate_proj"]))
            up = F.linear(normalized, w["mlp.up_proj"])
            x = x + F.linear(gate * up, w["mlp.down_proj"])
        if capture:
            return torch.stack([selected[head] for head in HEADS]).cpu()
        return new_cache


def item_masses(probabilities, header_size, rows):
    masses = []
    start = header_size
    for row in rows:
        end = start + len(row)
        masses.append(probabilities[:, start:end].sum(dim=-1))
        start = end
    return torch.stack(masses, dim=1)


def rank(masses, case):
    shares = masses / masses.sum(dim=-1, keepdim=True).clamp_min(1e-9)
    scores = shares.mean(dim=0)
    scores = (scores / scores.max().clamp_min(1e-9)).tolist()
    order = sorted(range(len(scores)), key=lambda i: (-scores[i], i))
    remaining = case["budget_bytes"]
    kept = []
    for i in order:
        size = len(case["items"][i].encode("utf-8")) + 1
        if size <= remaining:
            kept.append(i)
            remaining -= size
    kept.sort()
    return {
        "scores": scores,
        "top_k": order[:case["top_k"]],
        "kept": kept,
        "text": "".join(case["items"][i] + "\n" for i in kept),
    }


def evaluate(model, tokenizer, case, *, reuse=True, eager=False):
    tokenization = {
        "context": tokenize(tokenizer, case["context"] + "\n"),
        "items": [tokenize(tokenizer, item + "\n", ITEM_TOKENS) for item in case["items"]],
        "questions": [
            tokenize(tokenizer, f"\nTo get {intent}, the key line is: `")
            for intent in case["goals"]
        ],
    }
    limit = case.get("window_tokens", WINDOW_TOKENS)
    if not case["items"] or not case["goals"] or not 1 <= limit <= WINDOW_TOKENS:
        raise ValueError("each case needs items, goals, and a window_tokens limit between 1 and 8000")
    windows = split_windows(tokenization["items"], limit)
    header = tokenization["context"]["ids"]
    masses = [[] for _ in case["goals"]]
    for window in windows:
        rows = [tokenization["items"][index]["ids"] for index in window]
        prefix = header + [token for row in rows for token in row]
        cache = model.forward(prefix) if reuse else None
        for parts, question in zip(masses, tokenization["questions"]):
            tail = question["ids"]
            ids = tail if reuse else prefix + tail
            probabilities = model.forward(ids, cache, capture=True, eager=eager)
            parts.append(item_masses(probabilities, len(header), rows))
    return {
        "name": case["name"],
        "tokenization": tokenization,
        "windows": windows,
        "results": [rank(torch.cat(parts, dim=1), case) for parts in masses],
    }


def compare(actual, expected):
    errors = []
    ordering_changes = []
    reversed_pairs = []
    if len(actual) != len(expected):
        raise ValueError("case count differs")
    for got, want in zip(actual, expected):
        for field in ("name", "tokenization", "windows"):
            if got[field] != want[field]:
                raise ValueError(f"{got['name']}: {field} differs")
        if len(got["results"]) != len(want["results"]):
            raise ValueError(f"{got['name']}: goal count differs")
        for i, (g, w) in enumerate(zip(got["results"], want["results"])):
            if len(g["scores"]) != len(w["scores"]):
                raise ValueError(f"{got['name']}: score count differs for goal {i}")
            errors.extend(abs(x - y) for x, y in zip(g["scores"], w["scores"]))
            for field in ("top_k", "kept", "text"):
                if g[field] != w[field]:
                    ordering_changes.append(f"{got['name']}/goal-{i}/{field}")
            if g["top_k"] != w["top_k"]:
                relevant = sorted(set(g["top_k"]) | set(w["top_k"]))
                for index, left in enumerate(relevant):
                    for right in relevant[index + 1:]:
                        actual_gap = g["scores"][left] - g["scores"][right]
                        expected_gap = w["scores"][left] - w["scores"][right]
                        if (actual_gap >= 0) != (expected_gap >= 0):
                            reversed_pairs.append({
                                "case": got["name"], "goal": i, "items": [left, right],
                                "actual_gap": actual_gap, "expected_gap": expected_gap,
                            })
    return {"max_abs": max(errors), "mean_abs": math.fsum(errors) / len(errors),
            "scores_compared": len(errors), "ordering_changes": ordering_changes,
            "reversed_pairs": reversed_pairs}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--input", type=Path, default=HERE / "inputs.json")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--compare", type=Path)
    parser.add_argument("--device", choices=("cpu", "mps"), default="cpu")
    args = parser.parse_args()

    torch.set_num_threads(4)
    torch.set_num_interop_threads(1)
    if args.device == "mps" and not torch.backends.mps.is_available():
        parser.error("MPS is unavailable")
    device = torch.device(args.device)
    dtype = torch.float32 if device.type == "cpu" else torch.bfloat16
    precision = "fp32" if dtype == torch.float32 else "bf16"
    hashes = hash_artifacts(args.model)
    tokenizer = Tokenizer.from_file(str(args.model / "tokenizer.json"))
    source = args.input.read_bytes()
    inputs = json.loads(source)
    if inputs["schema_version"] != 1:
        parser.error("unsupported input schema")
    started = time.perf_counter()
    model = Qwen(args.model, device, dtype)
    cases = [evaluate(model, tokenizer, case) for case in inputs["cases"]]
    fresh = [evaluate(model, tokenizer, case, reuse=False) for case in inputs["cases"]]
    eager = [evaluate(model, tokenizer, case, reuse=False, eager=True) for case in inputs["cases"]]
    if device.type == "mps":
        torch.mps.synchronize()
    print(f"Model load and three forward paths: {time.perf_counter() - started:.3f} s")

    checks = {
        "fresh_sdpa_vs_cached": compare(cases, fresh),
        "fresh_eager_vs_cached": compare(cases, eager),
    }
    if args.compare:
        expected = json.loads(args.compare.read_bytes())
        if expected["input_sha256"] != hashlib.sha256(source).hexdigest() or expected["artifacts_sha256"] != hashes:
            parser.error("comparison file used different inputs or model artifacts")
        checks["vs_fp32_golden"] = compare(cases, expected["cases"])
    output = {
        "schema_version": 1,
        "model_revision": REVISION,
        "input_sha256": hashlib.sha256(source).hexdigest(),
        "artifacts_sha256": hashes,
        "head_order": HEADS,
        "device": args.device,
        "precision": precision,
        "versions": {"python": platform.python_version(),
                     "torch": torch.__version__, "tokenizers": tokenizers.__version__,
                     "safetensors": safetensors.__version__},
        "checks": checks,
        "cases": cases,
    }
    args.output.write_text(json.dumps(output, indent=2, ensure_ascii=False, allow_nan=False) + "\n")
    print(json.dumps(checks, indent=2))
    max_abs, mean_abs = TOLERANCES[precision]
    for stats in checks.values():
        if stats["max_abs"] > max_abs or stats["mean_abs"] > mean_abs or stats["ordering_changes"]:
            raise SystemExit(1)


if __name__ == "__main__":
    main()
