use std::ops::Range;

use tokenizers::Tokenizer;

use crate::Error;

pub(crate) const WINDOW_TOKENS: usize = 2048;
#[cfg(test)]
const REFERENCE_WINDOW_TOKENS: usize = 8000;
const ITEM_TOKENS: usize = 256;
const MAX_ITEMS: usize = 4096;
const MAX_QUESTIONS: usize = 4;
const MAX_WINDOWS: usize = 8;
const MAX_CONTEXT_TOKENS: usize = 1024;
const MAX_QUESTION_TOKENS: usize = 128;
const MAX_INPUT_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Product,
    #[cfg(test)]
    Reference(usize),
}

pub(crate) struct Tokens {
    pub ids: Vec<u32>,
    #[cfg(test)]
    pub offsets: Vec<(usize, usize)>,
}

pub(crate) struct Segment {
    pub item: usize,
    pub tokens: Range<usize>,
}

pub(crate) struct Window {
    pub segments: Range<usize>,
}

pub(crate) struct Request {
    pub context: Tokens,
    pub questions: Vec<Tokens>,
    pub items: Vec<Tokens>,
    pub segments: Vec<Segment>,
    pub windows: Vec<Window>,
    pub item_count: usize,
    mode: Mode,
}

impl Request {
    pub fn new(
        tokenizer: &Tokenizer,
        context: &str,
        items: &[&str],
        questions: &[&str],
        mode: Mode,
        check: &dyn Fn() -> Result<(), Error>,
    ) -> Result<Self, Error> {
        check()?;
        if items.is_empty() || questions.is_empty() {
            return Err(Error::InvalidInput("missing items or questions"));
        }
        if items.len() > MAX_ITEMS {
            return Err(Error::Limit("item count"));
        }
        if questions.len() > MAX_QUESTIONS {
            return Err(Error::Limit("question count"));
        }
        let bytes = items
            .iter()
            .chain(questions)
            .fold(context.len(), |total, text| {
                total.saturating_add(text.len())
            });
        if bytes > MAX_INPUT_BYTES {
            return Err(Error::Limit("UTF-8 byte count"));
        }
        let context = encode(tokenizer, &format!("{context}\n"))?;
        if context.ids.len() > MAX_CONTEXT_TOKENS {
            return Err(Error::Limit("context tokens"));
        }
        let questions: Vec<_> = questions
            .iter()
            .map(|question| {
                check()?;
                if question.trim().is_empty() {
                    return Err(Error::InvalidInput("empty question"));
                }
                let tokens = encode(
                    tokenizer,
                    &format!("\nTo get {question}, the key line is: `"),
                )?;
                if tokens.ids.len() > MAX_QUESTION_TOKENS {
                    return Err(Error::Limit("question tokens"));
                }
                Ok(tokens)
            })
            .collect::<Result<_, _>>()?;
        let window_limit = match mode {
            Mode::Product => WINDOW_TOKENS,
            #[cfg(test)]
            Mode::Reference(limit) if (1..=REFERENCE_WINDOW_TOKENS).contains(&limit) => limit,
            #[cfg(test)]
            Mode::Reference(_) => return Err(Error::InvalidInput("reference window size")),
        };
        let mut windows = Vec::new();
        let mut segments = Vec::new();
        let mut encoded_items = Vec::with_capacity(items.len());
        let (mut start, mut used) = (0, 0);
        for (item, text) in items.iter().enumerate() {
            check()?;
            let tokens = encode(tokenizer, &format!("{text}\n"))?;
            #[cfg(test)]
            let tokens = if matches!(mode, Mode::Reference(_)) {
                truncate(tokens, ITEM_TOKENS)
            } else {
                tokens
            };
            if tokens.ids.is_empty() {
                return Err(Error::InvalidInput("item produced no tokens"));
            }
            for offset in (0..tokens.ids.len()).step_by(ITEM_TOKENS) {
                let end = (offset + ITEM_TOKENS).min(tokens.ids.len());
                let len = end - offset;
                if len > window_limit {
                    return Err(Error::Limit("item exceeds window size"));
                }
                if used + len > window_limit {
                    windows.push(Window {
                        segments: start..segments.len(),
                    });
                    if windows.len() == MAX_WINDOWS {
                        return Err(Error::Limit("window count"));
                    }
                    start = segments.len();
                    used = 0;
                }
                segments.push(Segment {
                    item,
                    tokens: offset..end,
                });
                used += len;
            }
            encoded_items.push(tokens);
        }
        windows.push(Window {
            segments: start..segments.len(),
        });
        Ok(Self {
            context,
            questions,
            items: encoded_items,
            segments,
            windows,
            item_count: items.len(),
            mode,
        })
    }

    pub fn segments(&self, window: &Window) -> &[Segment] {
        &self.segments[window.segments.clone()]
    }

    pub fn segment_ids(&self, segment: &Segment) -> &[u32] {
        &self.items[segment.item].ids[segment.tokens.clone()]
    }

    pub fn prefix(&self, window: &Window) -> Vec<u32> {
        let mut ids = self.context.ids.clone();
        for segment in self.segments(window) {
            ids.extend_from_slice(self.segment_ids(segment));
        }
        ids
    }

    pub fn is_multi_window_product(&self) -> bool {
        matches!(self.mode, Mode::Product) && self.windows.len() > 1
    }
}

fn encode(tokenizer: &Tokenizer, text: &str) -> Result<Tokens, Error> {
    let encoding = tokenizer
        .encode(text, false)
        .map_err(|_| Error::InvalidInput("tokenization failed"))?;
    Ok(Tokens {
        ids: encoding.get_ids().to_vec(),
        #[cfg(test)]
        offsets: encoding.get_offsets().to_vec(),
    })
}

#[cfg(test)]
fn truncate(mut tokens: Tokens, len: usize) -> Tokens {
    tokens.ids.truncate(len);
    tokens.offsets.truncate(len);
    tokens
}
