// SPDX-License-Identifier: Apache-2.0
//! Documents longer than the model's token window.
//!
//! The tokenizers stop at the window, so a long chunk would be represented by
//! its beginning only. [`EmbeddingEngine::embed_documents`] splits it into
//! consecutive windows at word boundaries, embeds each and pools them: the
//! mean weighted by token count, L2-normalised like every other vector. At
//! most [`MAX_WINDOWS`] windows are embedded per document; a longer one is
//! sampled evenly, first and last window included, so the cost stays bounded
//! and the choice depends on the text alone. A document that fits is embedded
//! exactly as [`EmbeddingEngine::embed_batch`] does.

use rayon::prelude::*;

use super::{EmbeddingEngine, TokenizedInput, TokenizerKind, pooling, tokenize};

/// Windows embedded per document. In LeanCTX's own sources about 0.3 % of the
/// functions need more at 256 tokens.
pub const MAX_WINDOWS: usize = 8;

/// Tokens in one model run. Activations grow with batch size times length: 45
/// full windows of 256 tokens took MiniLM to 2.1 GB and the memory guard
/// stopped the build; 16 stay near 0.7 GB at the same speed. A GPU gets no more:
/// ONNX Runtime can still run there on the host, and an unbounded run of 256
/// windows took it to 10.8 GB (GH #2356).
const MAX_BATCH_TOKENS: usize = 4096;
/// Bytes one token of a batch takes per embedding dimension, measured with
/// MiniLM (about 200 KB per token at 384 dimensions).
const BYTES_PER_TOKEN_AND_DIMENSION: u64 = 512;

/// Only a static model, which looks vectors up instead of running a graph, may
/// take a batch of any size. The device is no exception (GH #2356).
fn token_bound(static_model: bool, dimensions: usize) -> usize {
    if static_model {
        return usize::MAX;
    }
    crate::core::memory_guard::adaptive_batch_size(
        1,
        MAX_BATCH_TOKENS,
        BYTES_PER_TOKEN_AND_DIMENSION.saturating_mul(dimensions as u64),
    )
}

/// A part of a document and its number of tokens (its pooling weight).
type Window<'a> = (&'a str, usize);

impl EmbeddingEngine {
    /// One vector per text, covering all of it (see the module comment).
    pub fn embed_documents(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        let budget = self.document_budget();
        if budget == 0 {
            // The document prefix alone fills the window: nothing to split.
            return self.embed_batch(texts);
        }
        let plan: Vec<Vec<Window<'_>>> = texts
            .par_iter()
            .map(|text| spread(split(text, budget, &|part| self.token_count(part))))
            .collect();
        let parts: Vec<Window<'_>> = plan.iter().flatten().copied().collect();
        let mut vectors = Vec::with_capacity(parts.len());
        let mut rest = parts.as_slice();
        while !rest.is_empty() {
            let lengths = rest.iter().map(|&(_, tokens)| tokens);
            let (batch, later) = rest.split_at(batch_len(lengths, self.batch_tokens()));
            let texts: Vec<&str> = batch.iter().map(|(part, _)| *part).collect();
            vectors.extend(self.embed_batch(&texts)?);
            rest = later;
        }
        let mut vectors = vectors.into_iter();
        Ok(plan
            .iter()
            .map(|windows| pool(windows, vectors.by_ref().take(windows.len()).collect()))
            .collect())
    }

    /// Embed `inputs` in runs of a bounded padded size. The number of texts
    /// says little about memory, so every caller of the model is bounded here,
    /// on every device (GH #2356).
    pub(super) fn run_bounded(&self, inputs: &[TokenizedInput]) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut vectors = Vec::with_capacity(inputs.len());
        let mut rest = inputs;
        while !rest.is_empty() {
            let lengths = rest.iter().map(|input| input.input_ids.len());
            let (run, later) = rest.split_at(batch_len(lengths, self.batch_tokens()));
            vectors.extend(self.run_inference_batch(run)?);
            rest = later;
        }
        Ok(vectors)
    }

    /// Tokens to hand to the model at once, fewer when memory is short.
    fn batch_tokens(&self) -> usize {
        token_bound(self.static_model().is_some(), self.dimensions)
    }

    /// Tokens of the window left for the document itself.
    fn document_budget(&self) -> usize {
        if self.static_model().is_some() {
            return self.max_seq_len;
        }
        let prefix = self.model_config.document_prefix.as_deref().unwrap_or("");
        let framed = tokenize(&self.tokenizer, prefix, usize::MAX);
        self.max_seq_len.saturating_sub(framed.input_ids.len())
    }

    /// Tokens of `text` as this engine's model sees them, without framing.
    fn token_count(&self, text: &str) -> usize {
        if self.static_model().is_some() {
            return match &self.tokenizer {
                TokenizerKind::WordPiece(wp) => wp.encode_plain(text, usize::MAX).len(),
                TokenizerKind::HfTokenizer(hf) => hf.encode_plain(text, usize::MAX).len(),
            };
        }
        let len = |text| tokenize(&self.tokenizer, text, usize::MAX).input_ids.len();
        len(text).saturating_sub(len(""))
    }
}

/// How many of the first inputs, given by their `lengths` in tokens, fit
/// `max_tokens`, padded to the longest of them as the model gets them; at
/// least one.
fn batch_len(lengths: impl Iterator<Item = usize>, max_tokens: usize) -> usize {
    let mut longest = 0;
    lengths
        .enumerate()
        .take_while(|(i, tokens)| {
            longest = longest.max(*tokens);
            *i == 0 || longest.saturating_mul(i + 1) <= max_tokens
        })
        .count()
}

/// Consecutive windows of at most `budget` tokens that together hold every
/// word of `text`; the text itself when it fits.
fn split<'a>(text: &'a str, budget: usize, count: &dyn Fn(&str) -> usize) -> Vec<Window<'a>> {
    let total = count(text);
    if total <= budget {
        return vec![(text, total)];
    }
    let mut windows = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    let mut used = 0usize;
    for word in text.split_whitespace() {
        let start = word.as_ptr() as usize - text.as_ptr() as usize;
        let end = start + word.len();
        let tokens = count(word);
        match open {
            Some((from, _)) if used + tokens <= budget => {
                open = Some((from, end));
                used += tokens;
            }
            _ => {
                if let Some((from, to)) = open {
                    push_fitting(&text[from..to], budget, count, &mut windows);
                }
                open = Some((start, end));
                used = tokens;
            }
        }
    }
    if let Some((from, to)) = open {
        push_fitting(&text[from..to], budget, count, &mut windows);
    }
    windows
}

/// Push `part`, halved until each piece fits: for a single word longer than
/// the window, and for tokenizers that spend tokens on the space between words.
fn push_fitting<'a>(
    part: &'a str,
    budget: usize,
    count: &dyn Fn(&str) -> usize,
    windows: &mut Vec<Window<'a>>,
) {
    let tokens = count(part);
    let mut middle = part.len() / 2;
    while !part.is_char_boundary(middle) {
        middle -= 1;
    }
    if tokens <= budget || middle == 0 {
        windows.push((part, tokens));
        return;
    }
    // Prefer the last word boundary of the first half.
    let at = part[..middle]
        .rfind(char::is_whitespace)
        .filter(|&at| at > 0)
        .unwrap_or(middle);
    push_fitting(&part[..at], budget, count, windows);
    push_fitting(&part[at..], budget, count, windows);
}

/// At most [`MAX_WINDOWS`] of `windows`, evenly spread, first and last kept.
fn spread(windows: Vec<Window<'_>>) -> Vec<Window<'_>> {
    let n = windows.len();
    if n <= MAX_WINDOWS {
        return windows;
    }
    (0..MAX_WINDOWS)
        .map(|i| windows[i * (n - 1) / (MAX_WINDOWS - 1)])
        .collect()
}

/// Mean of the window vectors, weighted by token count, L2-normalised.
fn pool(windows: &[Window<'_>], mut vectors: Vec<Vec<f32>>) -> Vec<f32> {
    if vectors.len() <= 1 {
        return vectors.pop().unwrap_or_default();
    }
    let mut mean = vec![0.0f32; vectors[0].len()];
    for ((_, tokens), vector) in windows.iter().zip(&vectors) {
        for (sum, value) in mean.iter_mut().zip(vector) {
            *sum += *tokens as f32 * value;
        }
    }
    pooling::normalize_l2(&mut mean);
    mean
}

#[cfg(test)]
mod tests {
    use super::super::tokenizer::WordPieceTokenizer;
    use super::*;

    fn count(text: &str) -> usize {
        let vocab = "[PAD]\n[UNK]\n[CLS]\n[SEP]\nhello\nworld\na\n##a";
        let tokenizer = WordPieceTokenizer::from_vocab_str(vocab).expect("vocab");
        tokenizer.encode(text, usize::MAX).input_ids.len() - 2
    }

    #[test]
    fn windows_fit_the_budget_and_hold_every_word() {
        let long = format!("{}world", "hello world\n    ".repeat(25));
        let windows = split(&long, 10, &count);
        assert!(windows.len() > 1);
        assert!(windows.iter().all(|&(part, n)| n <= 10 && n == count(part)));
        let words: Vec<&str> = windows
            .iter()
            .flat_map(|(part, _)| part.split_whitespace())
            .collect();
        assert_eq!(words, long.split_whitespace().collect::<Vec<_>>());

        // One word longer than the window is cut inside, nothing is lost.
        let word = "a".repeat(64);
        let windows = split(&word, 10, &count);
        assert!(windows.iter().all(|&(_, n)| n <= 10));
        assert_eq!(windows.iter().map(|w| w.0).collect::<String>(), word);

        assert_eq!(split("hello world", 10, &count), [("hello world", 2)]);
    }

    #[test]
    fn a_batch_is_bounded_by_its_padded_size() {
        let full = |count| std::iter::repeat_n(256, count);
        assert_eq!(batch_len(full(45), MAX_BATCH_TOKENS), 16);
        assert_eq!(batch_len(full(45), 1), 1);
        // GH #2356: 256 full windows went into one run on a GPU build.
        assert!(batch_len(full(256), token_bound(false, 384)) <= 16);
        // Padding counts: one long window among short ones widens them all.
        assert_eq!(batch_len([10, 10, 100].into_iter(), 250), 2);
    }

    #[test]
    fn a_very_long_document_is_sampled_from_start_to_end() {
        let long = "hello world ".repeat(500);
        let windows = split(&long, 10, &count);
        let kept = spread(windows.clone());
        assert_eq!(kept.len(), MAX_WINDOWS);
        assert_eq!(kept[0].0.as_ptr(), windows[0].0.as_ptr());
        assert_eq!(
            kept[MAX_WINDOWS - 1].0.as_ptr(),
            windows[windows.len() - 1].0.as_ptr()
        );
    }

    #[test]
    fn pooling_weighs_windows_by_their_tokens() {
        let pooled = pool(&[("x", 3), ("y", 4)], vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        assert!((pooled[0] - 0.6).abs() < 1e-6 && (pooled[1] - 0.8).abs() < 1e-6);
        assert_eq!(pool(&[("x", 3)], vec![vec![0.3, 0.4]]), [0.3, 0.4]);
    }
}
