use super::*;
use serde_json::json;

fn grep_fixture(target: usize) -> ToolOutput {
    let mut output = String::from(
        "query: fixture\nmatches: 100 in 1 files\n\nsrc/lease:driver.rs\n  symbols: 100 total, 100 matched, 0 other\n",
    );
    for line in 1..=100 {
        let symbol = if line == target {
            "handleLeaseLoss"
        } else {
            "fixture"
        };
        output.push_str(&format!("    - fn sample @ {line}-{line}\n      - @ {line} pub fn {symbol}_{line}() {{ /* synthetic fixture */ }}\n"));
    }
    ToolOutput::new(output).with_title("agentgrep grep")
}

#[test]
fn ranks_a_match_at_any_position_and_retains_its_original_header() {
    for target in [1, 50, 97, 100] {
        let output = grep_fixture(target);
        let pool = Pool::extract("agentgrep", &json!({}), &output, "").unwrap();
        let rendered = pool
            .render(
                "обработчик потери аренды",
                Method::Lexical,
                None,
                TokenFamily::Generic,
                350,
            )
            .unwrap();
        assert_eq!(rendered.candidates, 100);
        assert!(!rendered.incomplete);
        assert!(rendered.body.contains("matches: 100 in 1 files"));
        assert_eq!(rendered.body.matches("src/lease:driver.rs").count(), 1);
        assert!(
            rendered
                .body
                .contains(&format!("@ {target} pub fn handleLeaseLoss_{target}"))
        );
        let original: Vec<_> = output.output.lines().collect();
        let shown: Vec<_> = rendered.body.lines().collect();
        for span in &rendered.spans {
            if let Some((first, last)) = span.shown {
                assert_eq!(shown[first - 1..last], original[span.first - 1..span.last]);
                if span.file_line == Some(target) {
                    assert_eq!(span.rank, Some(1));
                }
            }
        }
        let changed = pool
            .render(
                "fixture_30",
                Method::Lexical,
                None,
                TokenFamily::Generic,
                350,
            )
            .unwrap();
        assert!(changed.body.contains("@ 30 pub fn fixture_30"));
        assert_eq!(
            changed
                .spans
                .iter()
                .find(|span| span.file_line == Some(30))
                .unwrap()
                .reason,
            "exact"
        );
    }
}

#[test]
fn neural_and_hybrid_keep_candidates_without_lexical_overlap() {
    let output = grep_fixture(97);
    let pool = Pool::extract("agentgrep", &json!({}), &output, "").unwrap();
    let mut neural = vec![0.0; pool.items().len()];
    neural[96] = 1.0;
    assert!(
        pool.render(
            "unknown",
            Method::Neural,
            Some(&neural),
            TokenFamily::Generic,
            350
        )
        .unwrap()
        .body
        .contains("@ 97 pub fn")
    );
    assert!(
        pool.render(
            "unknown",
            Method::Hybrid,
            Some(&neural),
            TokenFamily::Generic,
            350
        )
        .unwrap()
        .body
        .contains("@ 97 pub fn")
    );
    neural[96] = f32::NAN;
    assert!(
        pool.render(
            "unknown",
            Method::Hybrid,
            Some(&neural),
            TokenFamily::Generic,
            350
        )
        .is_none()
    );
}
