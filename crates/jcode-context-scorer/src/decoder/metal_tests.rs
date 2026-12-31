use super::*;

#[test]
#[ignore = "requires a Metal device, no model weights"]
fn metal_causal_attention_uses_only_visible_rows() -> Result<(), Error> {
    let device = Device::new_metal(0)?;
    // Equal logits make the exact result the mean of the visible values.
    // Exercise a cached question straddling a key tile, then both sides of
    // query tile boundaries. Every output row is checked, including prefill.
    for (prefix, count) in [
        (66, 14),
        (66, 15),
        (1, 15),
        (1, 31),
        (1, 32),
        (1, 33),
        (1, 47),
        (15, 49),
        (17, 63),
        (64, 64),
        (0, 66),
        (0, 32),
        (1025, 31),
        (2048, 17),
        (512, 1),
        (512, 8),
        (512, 9),
    ] {
        let keys = prefix + count;
        let q = Tensor::zeros((1, QUERY_HEADS, count, HEAD_DIM), DType::F32, &device)?;
        let k = Tensor::zeros((1, KV_HEADS, keys, HEAD_DIM), DType::F32, &device)?;
        let values: Vec<_> = (0..KV_HEADS * keys * HEAD_DIM)
            .map(|i| ((i / HEAD_DIM) % keys) as f32 / keys as f32)
            .collect();
        let v = Tensor::from_vec(values, (1, KV_HEADS, keys, HEAD_DIM), &device)?;
        let result = attention(&q, &k, &v, prefix, &|| Ok(()))?;
        assert_eq!(result.dims(), q.dims());
        for (i, got) in result
            .flatten_all()?
            .to_vec1::<f32>()?
            .into_iter()
            .enumerate()
        {
            let row = (i / HEAD_DIM) % count;
            let expected = (prefix + row) as f32 / (2 * keys) as f32;
            assert!(
                (got - expected).abs() < 1e-5,
                "prefix {prefix}, count {count}, row {row}: {got} vs {expected}"
            );
        }
    }
    Ok(())
}
