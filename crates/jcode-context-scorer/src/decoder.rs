use std::{fs::File, io::Read, path::Path};

use candle_core::{DType, Device, Tensor, safetensors::SliceSafetensors};
use candle_nn::{ops, rotary_emb};
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;

use crate::Error;

pub(crate) const HEADS: [(usize, usize); 4] = [(19, 4), (20, 6), (18, 11), (19, 5)];
const FULL_LAYERS: usize = 20;
const MIXED_MLP_LAYERS: usize = 18;
const HIDDEN: usize = 2048;
const MLP: usize = 6144;
const QUERY_HEADS: usize = 16;
const KV_HEADS: usize = 8;
const GROUPS: usize = QUERY_HEADS / KV_HEADS;
const HEAD_DIM: usize = 128;
const VOCAB: usize = 151_936;
const RMS_EPS: f32 = 1e-6;
const ROPE_THETA: f32 = 1_000_000.0;
const MAX_POSITIONS: usize = 32768;
const CPU_QUERY_CHUNK: usize = 128;

pub(crate) type HeadRows = [Vec<f32>; HEADS.len()];

pub(crate) struct VerifiedCheckpoint<'a>(&'a Path);

impl<'a> VerifiedCheckpoint<'a> {
    pub fn new(path: &'a Path) -> Result<Self, Error> {
        let checkpoint = Self(path);
        checkpoint.read(
            "config.json",
            727,
            "1bb33a92c3548fbc68b889b490e810440435253598835bd71dff0396060c12db",
        )?;
        Ok(checkpoint)
    }

    pub fn tokenizer(&self) -> Result<Tokenizer, Error> {
        let data = self.read(
            "tokenizer.json",
            7_031_645,
            "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539",
        )?;
        let mut tokenizer =
            Tokenizer::from_bytes(&data).map_err(|_| Error::Checkpoint("tokenizer.json"))?;
        let mut model = tokenizer.get_model().clone();
        model.resize_cache(0);
        tokenizer.with_model(model);
        Ok(tokenizer)
    }

    fn weights(&self) -> Result<Vec<u8>, Error> {
        self.read(
            "model.safetensors",
            3_441_185_608,
            "6df85b39330e5a425ee36253d0f894e4387e4f0a15b9c53cb467d668e6b3a841",
        )
    }

    fn read(&self, name: &'static str, size: usize, digest: &str) -> Result<Vec<u8>, Error> {
        let path = self.0.join(name);
        let invalid = |_| Error::Checkpoint(name);
        let meta = path.metadata().map_err(invalid)?;
        if !meta.is_file() || meta.len() != size as u64 {
            return Err(Error::Checkpoint(name));
        }

        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| Error::Checkpoint(name))?;
        File::open(path)
            .map_err(invalid)?
            .take(size as u64)
            .read_to_end(&mut data)
            .map_err(invalid)?;
        if data.len() != size || hex::encode(Sha256::digest(&data)) != digest {
            return Err(Error::Checkpoint(name));
        }
        Ok(data)
    }
}

pub(crate) struct Decoder {
    device: Device,
    embeddings: Tensor,
    layers: Vec<Layer>,
    // The final calibrated layer emits attention scores directly.
    last: Qk,
    sin: Tensor,
    cos: Tensor,
}

struct Qk {
    input_norm: Tensor,
    q_proj: Tensor,
    k_proj: Tensor,
    q_norm: Tensor,
    k_norm: Tensor,
}

impl Qk {
    fn load(w: impl Fn(&str, &[usize]) -> Result<Tensor, Error>) -> Result<Self, Error> {
        Ok(Self {
            input_norm: w("input_layernorm", &[HIDDEN])?,
            q_proj: w("self_attn.q_proj", &[QUERY_HEADS * HEAD_DIM, HIDDEN])?,
            k_proj: w("self_attn.k_proj", &[KV_HEADS * HEAD_DIM, HIDDEN])?,
            q_norm: w("self_attn.q_norm", &[HEAD_DIM])?,
            k_norm: w("self_attn.k_norm", &[HEAD_DIM])?,
        })
    }
}

struct Layer {
    qk: Qk,
    v_proj: Tensor,
    out_proj: Tensor,
    mlp_norm: Tensor,
    gate: Tensor,
    up: Tensor,
    down: Tensor,
}

struct Kv {
    key: Tensor,
    value: Tensor,
}

pub(crate) struct PrefixCache {
    positions: usize,
    layers: Vec<Kv>,
    last_key: Tensor,
}

enum Forward<'a> {
    Prefill(&'a mut Vec<Kv>),
    Question {
        prefix: Option<&'a PrefixCache>,
        rows: &'a mut HeadRows,
    },
}

impl Decoder {
    pub fn load(
        checkpoint: &VerifiedCheckpoint<'_>,
        device: Device,
        mlp_precision: DType,
    ) -> Result<Self, Error> {
        let weights = checkpoint.weights()?;
        let source = SliceSafetensors::new(&weights)?;
        // Cast only the gathered embedding rows, preserving their exact BF16 values.
        let embeddings = load_tensor(
            &source,
            &device,
            "model.embed_tokens.weight",
            &[VOCAB, HIDDEN],
        )?;
        let layer_weight = |index, suffix: &str, dims: &[usize], precision| {
            load_tensor(
                &source,
                &device,
                &format!("model.layers.{index}.{suffix}.weight"),
                dims,
            )?
            .to_dtype(precision)
            .map_err(Error::from)
        };
        let mut layers = Vec::with_capacity(FULL_LAYERS);
        for index in 0..FULL_LAYERS {
            let w = |suffix: &str, dims: &[usize]| layer_weight(index, suffix, dims, DType::F32);
            let mlp_dtype = if index < MIXED_MLP_LAYERS {
                mlp_precision
            } else {
                DType::F32
            };
            let m = |suffix: &str, dims: &[usize]| layer_weight(index, suffix, dims, mlp_dtype);
            layers.push(Layer {
                qk: Qk::load(w)?,
                v_proj: w("self_attn.v_proj", &[KV_HEADS * HEAD_DIM, HIDDEN])?,
                out_proj: w("self_attn.o_proj", &[HIDDEN, QUERY_HEADS * HEAD_DIM])?,
                mlp_norm: w("post_attention_layernorm", &[HIDDEN])?,
                gate: m("mlp.gate_proj", &[MLP, HIDDEN])?,
                up: m("mlp.up_proj", &[MLP, HIDDEN])?,
                down: m("mlp.down_proj", &[HIDDEN, MLP])?,
            });
        }
        let last = Qk::load(|suffix, dims| layer_weight(FULL_LAYERS, suffix, dims, DType::F32))?;
        drop(weights);

        let frequencies: Vec<_> = (0..HEAD_DIM)
            .step_by(2)
            .map(|i| ROPE_THETA.powf(-(i as f32) / HEAD_DIM as f32))
            .collect();
        let frequencies = Tensor::from_vec(frequencies, (1, HEAD_DIM / 2), &device)?;
        let positions = Tensor::arange(0u32, MAX_POSITIONS as u32, &device)?
            .to_dtype(DType::F32)?
            .reshape((MAX_POSITIONS, 1))?;
        let angles = positions.matmul(&frequencies)?;
        let (sin, cos) = (angles.sin()?, angles.cos()?);
        device.synchronize()?;
        Ok(Self {
            device,
            embeddings,
            layers,
            last,
            sin,
            cos,
        })
    }

    pub fn prefill(
        &self,
        ids: &[u32],
        check: &dyn Fn() -> Result<(), Error>,
    ) -> Result<PrefixCache, Error> {
        let mut layers = Vec::with_capacity(FULL_LAYERS);
        let last_key = self.forward(ids, Forward::Prefill(&mut layers), check)?;
        Ok(PrefixCache {
            positions: ids.len(),
            layers,
            last_key,
        })
    }

    pub fn question(
        &self,
        ids: &[u32],
        prefix: Option<&PrefixCache>,
        check: &dyn Fn() -> Result<(), Error>,
    ) -> Result<HeadRows, Error> {
        let mut rows = Default::default();
        self.forward(
            ids,
            Forward::Question {
                prefix,
                rows: &mut rows,
            },
            check,
        )?;
        Ok(rows)
    }

    fn forward(
        &self,
        ids: &[u32],
        mut forward: Forward<'_>,
        check: &dyn Fn() -> Result<(), Error>,
    ) -> Result<Tensor, Error> {
        check()?;
        let prefix = match forward {
            Forward::Prefill(_) => None,
            Forward::Question { prefix, .. } => prefix,
        };
        let offset = prefix.map_or(0, |cache| cache.positions);
        let count = ids.len();
        if offset + count > MAX_POSITIONS {
            return Err(Error::Limit("model position count"));
        }
        let token_ids = Tensor::from_slice(ids, count, &self.device)?;
        let mut x = self
            .embeddings
            .index_select(&token_ids, 0)?
            .to_dtype(DType::F32)?;
        let cos = self.cos.narrow(0, offset, count)?;
        let sin = self.sin.narrow(0, offset, count)?;

        for (index, layer) in self.layers.iter().enumerate() {
            check()?;
            let normalized = ops::rms_norm(&x, &layer.qk.input_norm, RMS_EPS)?;
            let query = project(&normalized, &layer.qk.q_proj, QUERY_HEADS)?;
            let key = project(&normalized, &layer.qk.k_proj, KV_HEADS)?;
            let value = project(&normalized, &layer.v_proj, KV_HEADS)?;
            let query = rotate(query, &layer.qk.q_norm, &cos, &sin)?;
            let key = rotate(key, &layer.qk.k_norm, &cos, &sin)?;
            let (key, value) = if let Some(prefix) = prefix {
                let cached = &prefix.layers[index];
                (
                    Tensor::cat(&[&cached.key, &key], 2)?,
                    Tensor::cat(&[&cached.value, &value], 2)?,
                )
            } else {
                (key, value)
            };

            match &mut forward {
                Forward::Prefill(cache) => cache.push(Kv {
                    key: key.clone(),
                    value: value.clone(),
                }),
                Forward::Question { rows, .. } => {
                    for (row, &(head_layer, head)) in rows.iter_mut().zip(&HEADS) {
                        if head_layer == index {
                            *row = last_row(&query, &key, head)?;
                        }
                    }
                }
            }
            let attention = attention(&query, &key, &value, offset, check)?;
            let attention = attention
                .transpose(1, 2)?
                .reshape((count, QUERY_HEADS * HEAD_DIM))?;
            x = (x + linear(&attention, &layer.out_proj)?)?;
            let normalized =
                ops::rms_norm(&x, &layer.mlp_norm, RMS_EPS)?.to_dtype(layer.gate.dtype())?;
            let gate = ops::silu(&linear(&normalized, &layer.gate)?)?;
            let up = linear(&normalized, &layer.up)?;
            x = (x + linear(&(gate * up)?, &layer.down)?.to_dtype(DType::F32)?)?;
            self.device.synchronize()?;
        }

        check()?;
        let normalized = ops::rms_norm(&x, &self.last.input_norm, RMS_EPS)?;
        let key = project(&normalized, &self.last.k_proj, KV_HEADS)?;
        let key = rotate(key, &self.last.k_norm, &cos, &sin)?;
        if let Forward::Question { rows, .. } = forward {
            let keys = match prefix {
                Some(prefix) => Tensor::cat(&[&prefix.last_key, &key], 2)?,
                None => key.clone(),
            };
            let query = project(&normalized, &self.last.q_proj, QUERY_HEADS)?;
            let query = rotate(query, &self.last.q_norm, &cos, &sin)?;
            for (row, &(layer, head)) in rows.iter_mut().zip(&HEADS) {
                if layer == FULL_LAYERS {
                    *row = last_row(&query, &keys, head)?;
                }
            }
        }
        self.device.synchronize()?;
        check()?;
        Ok(key)
    }
}

fn load_tensor(
    source: &SliceSafetensors<'_>,
    device: &Device,
    name: &str,
    shape: &[usize],
) -> Result<Tensor, Error> {
    let tensor = source.get(name)?;
    if tensor.shape() != shape {
        return Err(Error::Checkpoint("model.safetensors tensor shape"));
    }
    Ok(source.load(name, device)?)
}

fn linear(x: &Tensor, weight: &Tensor) -> candle_core::Result<Tensor> {
    x.matmul(&weight.t()?)
}

fn project(x: &Tensor, weight: &Tensor, heads: usize) -> candle_core::Result<Tensor> {
    let tokens = x.dim(0)?;
    linear(x, weight)?
        .reshape((1, tokens, heads, HEAD_DIM))?
        .transpose(1, 2)?
        .contiguous()
}

fn rotate(x: Tensor, norm: &Tensor, cos: &Tensor, sin: &Tensor) -> candle_core::Result<Tensor> {
    rotary_emb::rope(&ops::rms_norm(&x, norm, RMS_EPS)?, cos, sin)
}

fn scale() -> f64 {
    (HEAD_DIM as f64).sqrt().recip()
}

fn last_row(query: &Tensor, key: &Tensor, head: usize) -> Result<Vec<f32>, Error> {
    let length = query.dim(2)?;
    let q = query
        .narrow(1, head, 1)?
        .narrow(2, length - 1, 1)?
        .reshape((1, HEAD_DIM))?;
    let k = key
        .narrow(1, head / GROUPS, 1)?
        .reshape((key.dim(2)?, HEAD_DIM))?;
    let logits = (q.matmul(&k.t()?)? * scale())?;
    let row = ops::softmax_last_dim(&logits)?
        .squeeze(0)?
        .to_vec1::<f32>()?;
    if row.iter().any(|p| !p.is_finite() || *p < 0.0) {
        return Err(Error::InvalidOutput);
    }
    Ok(row)
}

fn attention(
    query: &Tensor,
    key: &Tensor,
    value: &Tensor,
    offset: usize,
    check: &dyn Fn() -> Result<(), Error>,
) -> Result<Tensor, Error> {
    let count = query.dim(2)?;
    if query.device().is_metal() && (count == 1 || count > 8) {
        // Candle Metal 0.11.1 uses the end of the whole query tile to bound
        // the causal KV loop, even when that tile extends past K/V.
        const QUERY_TILE: usize = 32;
        const KV_TILE: usize = 16;
        let query_end = count.next_multiple_of(QUERY_TILE);
        let key_end = (offset + count).next_multiple_of(KV_TILE);
        let pad = if count > 8 && offset + query_end > key_end {
            query_end - count
        } else {
            0
        };
        // Put padding queries in the cached prefix first. Any right padding
        // extends Q, K, and V together to preserve causal positions.
        let left = pad.min(offset);
        let right = pad - left;
        let output = ops::sdpa(
            &query.pad_with_zeros(2, left, right)?,
            &key.pad_with_zeros(2, 0, right)?,
            &value.pad_with_zeros(2, 0, right)?,
            None,
            count > 1,
            scale() as f32,
            1.0,
        )?;
        return Ok(output.narrow(2, left, count)?);
    }

    // Where fused SDPA is unavailable, keep only a slab of logits. The KV
    // tensors stay grouped, so the matmuls use the same key for each Q group.
    let query = query.reshape((KV_HEADS, GROUPS, count, HEAD_DIM))?;
    let key = key.squeeze(0)?;
    let value = value.squeeze(0)?;
    let chunk = CPU_QUERY_CHUNK.min(count.div_ceil(2));
    let mut blocks = Vec::with_capacity(count.div_ceil(chunk));
    for start in (0..count).step_by(chunk) {
        check()?;
        let len = chunk.min(count - start);
        let keys = offset + start + len;
        let block = query
            .narrow(2, start, len)?
            .reshape((KV_HEADS, GROUPS * len, HEAD_DIM))?;
        let k = key.narrow(1, 0, keys)?.transpose(1, 2)?;
        let v = value.narrow(1, 0, keys)?;
        let logits = (block.matmul(&k)? * scale())?;
        let mask: Vec<_> = (0..GROUPS * len)
            .flat_map(|row| {
                let position = offset + start + row % len;
                (0..keys).map(move |pos| {
                    if pos <= position {
                        0.0f32
                    } else {
                        f32::NEG_INFINITY
                    }
                })
            })
            .collect();
        let mask = Tensor::from_vec(mask, (GROUPS * len, keys), query.device())?;
        let weights = ops::softmax_last_dim(&logits.broadcast_add(&mask)?)?;
        let output = weights
            .matmul(&v)?
            .reshape((1, QUERY_HEADS, len, HEAD_DIM))?;
        blocks.push(output);
    }
    Ok(Tensor::cat(&blocks, 2)?)
}

#[cfg(all(test, feature = "metal", target_os = "macos"))]
mod metal_tests;
