use std::io::{self, BufRead, Read, Write};

#[allow(dead_code)]
#[path = "../crates/jcode-message-types/src/token_estimate.rs"]
mod token_estimate;

use token_estimate::{Estimator, TokenFamily};

fn main() -> io::Result<()> {
    let model = std::env::args().nth(1).expect("model argument");
    let family = TokenFamily::from_model(&model);
    let mut input = io::stdin().lock();
    let mut output = io::BufWriter::new(io::stdout().lock());
    let mut header = String::new();
    let mut payload = Vec::new();
    let mut estimate = Estimator::new(family);
    while input.read_line(&mut header)? != 0 {
        let (kind, size) = header.trim_end().split_once(' ').expect("kind and length");
        payload.resize(size.parse().expect("payload length"), 0);
        input.read_exact(&mut payload)?;
        let value = std::str::from_utf8(&payload).expect("UTF-8 payload");
        match kind {
            "text-block" if !value.is_empty() => estimate.text_block().text(value),
            "text-block" => &mut estimate,
            "text" => estimate.text(value),
            "reasoning" => estimate.reasoning(value),
            "signature" => estimate.signature(value.len()),
            "encrypted" => estimate.encrypted(value.len()),
            "native" => estimate.native_json(value.len()),
            "tool" => estimate.tool_call().text(value),
            "fixed" => estimate.fixed_tokens(value.parse().expect("token count")),
            "end" => {
                writeln!(output, "{}", estimate.tokens())?;
                estimate = Estimator::new(family);
                &mut estimate
            }
            _ => panic!("unknown estimate kind: {kind}"),
        };
        header.clear();
    }
    output.flush()
}
