//! Minimal WordPiece tokenizer for BERT-style embedding models.
//!
//! Implements the standard BERT tokenization pipeline:
//! 1. Lowercase + accent stripping
//! 2. Whitespace + punctuation splitting
//! 3. WordPiece subword tokenization
//! 4. Special token insertion (`[CLS]`, `[SEP]`)
//!
//! Optimized for code search: handles camelCase, snake_case, and common
//! programming punctuation correctly.
//!
//! HuggingFace `tokenizer.json` files with a SentencePiece Unigram model
//! (XLM-R, multilingual-e5, bge-m3) run through [`UnigramTokenizer`] instead.

use std::collections::HashMap;
use std::path::Path;

pub struct WordPieceTokenizer {
    vocab: HashMap<String, i32>,
    cls_id: i32,
    sep_id: i32,
    pad_id: i32,
    unk_id: i32,
    max_word_chars: usize,
}

#[derive(Debug, Clone)]
pub struct TokenizedInput {
    pub input_ids: Vec<i32>,
    pub attention_mask: Vec<i32>,
    pub token_type_ids: Vec<i32>,
}

impl TokenizedInput {
    /// Pad the input to a fixed length.
    pub fn pad_to(&mut self, target_len: usize, pad_id: i32) {
        while self.input_ids.len() < target_len {
            self.input_ids.push(pad_id);
            self.attention_mask.push(0);
            self.token_type_ids.push(0);
        }
    }
}

impl WordPieceTokenizer {
    /// Load vocabulary from a standard vocab.txt file (one token per line).
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Failed to read vocab file {}: {}", path.display(), e))?;
        Self::from_vocab_str(&content)
    }

    /// Build tokenizer from vocabulary string (one token per line).
    pub fn from_vocab_str(vocab_str: &str) -> anyhow::Result<Self> {
        Self::build(vocab_str, true)
    }

    /// `require_markers`: transformer inputs are framed by `[CLS]`/`[SEP]`, so
    /// those must exist. Static embedding models (model2vec) average plain
    /// token vectors and may ship no sentence markers at all; they are encoded
    /// with [`Self::encode_plain`] only, which never reads the markers.
    fn build(vocab_str: &str, require_markers: bool) -> anyhow::Result<Self> {
        let vocab: HashMap<String, i32> = vocab_str
            .lines()
            .enumerate()
            .map(|(i, line)| (line.to_string(), i as i32))
            .collect();

        let marker = |name: &str| -> anyhow::Result<i32> {
            match vocab.get(name) {
                Some(id) => Ok(*id),
                None if require_markers => anyhow::bail!("Vocabulary missing {name} token"),
                None => Ok(-1),
            }
        };
        let cls_id = marker("[CLS]")?;
        let sep_id = marker("[SEP]")?;
        let pad_id = *vocab
            .get("[PAD]")
            .ok_or_else(|| anyhow::anyhow!("Vocabulary missing [PAD] token"))?;
        let unk_id = *vocab
            .get("[UNK]")
            .ok_or_else(|| anyhow::anyhow!("Vocabulary missing [UNK] token"))?;

        Ok(Self {
            vocab,
            cls_id,
            sep_id,
            pad_id,
            unk_id,
            max_word_chars: 200,
        })
    }

    /// Encode text into token IDs with `[CLS]` prefix and `[SEP]` suffix.
    pub fn encode(&self, text: &str, max_len: usize) -> TokenizedInput {
        let words = self.pre_tokenize(text);
        let mut ids = vec![self.cls_id];

        for word in &words {
            if ids.len() >= max_len - 1 {
                break;
            }
            let subword_ids = self.wordpiece_encode(word);
            for id in subword_ids {
                if ids.len() >= max_len - 1 {
                    break;
                }
                ids.push(id);
            }
        }

        ids.push(self.sep_id);

        let len = ids.len();
        TokenizedInput {
            input_ids: ids,
            attention_mask: vec![1; len],
            token_type_ids: vec![0; len],
        }
    }

    /// Token ids of `text` without sentence markers and without `[UNK]` —
    /// the input of a static (model2vec) embedding, which averages token
    /// vectors: an unknown piece carries no meaning to average in.
    pub fn encode_plain(&self, text: &str, max_tokens: usize) -> Vec<i32> {
        let mut ids = Vec::new();
        for word in self.pre_tokenize(text) {
            for id in self.wordpiece_encode(&word) {
                if ids.len() >= max_tokens {
                    return ids;
                }
                if id != self.unk_id {
                    ids.push(id);
                }
            }
        }
        ids
    }

    pub fn pad_id(&self) -> i32 {
        self.pad_id
    }

    pub fn vocab_size(&self) -> usize {
        self.vocab.len()
    }

    /// Split text into word-level tokens.
    /// Handles: whitespace splitting, punctuation splitting,
    /// camelCase splitting, underscore-separated identifiers, then lowercase.
    fn pre_tokenize(&self, text: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut current = String::new();

        for ch in text.chars() {
            if ch.is_whitespace() {
                if !current.is_empty() {
                    words.extend(self.split_identifier(&current));
                    current.clear();
                }
            } else if is_bert_punctuation(ch) {
                if !current.is_empty() {
                    words.extend(self.split_identifier(&current));
                    current.clear();
                }
                words.push(ch.to_string());
            } else {
                current.push(ch);
            }
        }
        if !current.is_empty() {
            words.extend(self.split_identifier(&current));
        }

        words.iter().map(|w| w.to_lowercase()).collect()
    }

    /// Split programming identifiers (camelCase, snake_case) into subwords.
    /// Called BEFORE lowercasing so case boundaries are still visible.
    fn split_identifier(&self, word: &str) -> Vec<String> {
        let lower = word.to_lowercase();
        if self.vocab.contains_key(&lower) {
            return vec![word.to_string()];
        }

        let mut parts = Vec::new();
        let mut current = String::new();
        let chars: Vec<char> = word.chars().collect();

        for (i, &ch) in chars.iter().enumerate() {
            if ch == '_' || ch == '-' {
                if !current.is_empty() {
                    parts.push(current.clone());
                    current.clear();
                }
            } else if i > 0 && ch.is_ascii_uppercase() && chars[i - 1].is_ascii_lowercase() {
                if !current.is_empty() {
                    parts.push(current.clone());
                    current.clear();
                }
                current.push(ch);
            } else {
                current.push(ch);
            }
        }
        if !current.is_empty() {
            parts.push(current);
        }

        if parts.is_empty() {
            vec![word.to_string()]
        } else {
            parts
        }
    }

    /// Apply WordPiece algorithm to a single word.
    fn wordpiece_encode(&self, word: &str) -> Vec<i32> {
        if word.chars().count() > self.max_word_chars {
            return vec![self.unk_id];
        }

        let chars: Vec<char> = word.chars().collect();
        let mut tokens = Vec::new();
        let mut start = 0;

        while start < chars.len() {
            let mut end = chars.len();
            let mut matched = false;

            while start < end {
                let substr: String = chars[start..end].iter().collect();
                let candidate = if start > 0 {
                    format!("##{substr}")
                } else {
                    substr
                };

                if let Some(&id) = self.vocab.get(&candidate) {
                    tokens.push(id);
                    matched = true;
                    start = end;
                    break;
                }
                end -= 1;
            }

            if !matched {
                tokens.push(self.unk_id);
                start += 1;
            }
        }

        tokens
    }
}

/// BERT-style punctuation detection.
fn is_bert_punctuation(ch: char) -> bool {
    if ch.is_ascii() {
        matches!(
            ch,
            '!' | '"'
                | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | '+'
                | ','
                | '-'
                | '.'
                | '/'
                | ':'
                | ';'
                | '<'
                | '='
                | '>'
                | '?'
                | '@'
                | '['
                | '\\'
                | ']'
                | '^'
                | '_'
                | '`'
                | '{'
                | '|'
                | '}'
                | '~'
        )
    } else {
        ch.is_ascii_punctuation()
    }
}

/// Wrapper for HuggingFace `tokenizer.json` files.
///
/// WordPiece and BPE files: parses the vocabulary map and delegates to the
/// existing `WordPieceTokenizer`. Unigram files (SentencePiece models such as
/// XLM-R, multilingual-e5, bge-m3): runs [`UnigramTokenizer`], a Viterbi
/// segmenter over the piece scores with the file's own normalizer,
/// Metaspace pre-tokenizer and post-processor framing.
pub struct HfTokenizerWrapper {
    inner: HfModel,
}

enum HfModel {
    WordPiece(WordPieceTokenizer),
    Unigram(UnigramTokenizer),
}

impl HfTokenizerWrapper {
    /// Load from a HuggingFace `tokenizer.json` file.
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            anyhow::anyhow!("Failed to read tokenizer.json {}: {}", path.display(), e)
        })?;
        Self::from_json(&content, true)
    }

    /// Load the tokenizer of a static embedding model, which may have no
    /// `[CLS]`/`[SEP]`; use [`Self::encode_plain`] with it.
    pub fn from_file_static(path: &Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            anyhow::anyhow!("Failed to read tokenizer.json {}: {}", path.display(), e)
        })?;
        Self::from_json(&content, false)
    }

    fn from_json(json_str: &str, require_markers: bool) -> anyhow::Result<Self> {
        let parsed: serde_json::Value = serde_json::from_str(json_str)
            .map_err(|e| anyhow::anyhow!("Invalid tokenizer.json: {e}"))?;

        let model_type = parsed
            .get("model")
            .and_then(|m| m.get("type"))
            .and_then(|t| t.as_str());
        if model_type == Some("Unigram") {
            let inner = UnigramTokenizer::from_hf_json(&parsed, require_markers)?;
            return Ok(Self {
                inner: HfModel::Unigram(inner),
            });
        }

        let vocab_obj = parsed
            .get("model")
            .and_then(|m| m.get("vocab"))
            .and_then(|v| v.as_object())
            .ok_or_else(|| match model_type {
                Some(ty) => anyhow::anyhow!(
                    "tokenizer.json missing model.vocab object (model.type {ty:?}; \
                     supported: WordPiece, BPE, Unigram)"
                ),
                None => anyhow::anyhow!("tokenizer.json missing model.vocab object"),
            })?;

        let mut vocab_lines: Vec<(String, i32)> = vocab_obj
            .iter()
            .filter_map(|(token, id)| id.as_i64().map(|id| (token.clone(), id as i32)))
            .collect();
        vocab_lines.sort_by_key(|(_, id)| *id);

        // GL #397 / #498: BPE/RoBERTa-style tokenizer.json files ship
        // different special token names than BERT's `[CLS]`, `[SEP]`, etc.
        // Remap them here so the downstream `WordPieceTokenizer` can find
        // its expected sentinel tokens — the sort-order preserves the
        // correct original IDs.
        for (token, _) in &mut vocab_lines {
            let mapped: &str = match token.as_str() {
                "<s>" => "[CLS]",
                "</s>" => "[SEP]",
                "<pad>" => "[PAD]",
                "<unk>" => "[UNK]",
                // <mask> is unused by WordPieceTokenizer; map it for completeness.
                "<mask>" => "[MASK]",
                _ => continue,
            };
            *token = mapped.to_string();
        }

        let vocab_str: String = vocab_lines
            .into_iter()
            .map(|(token, _)| token)
            .collect::<Vec<_>>()
            .join("\n");

        let inner = WordPieceTokenizer::build(&vocab_str, require_markers)?;
        Ok(Self {
            inner: HfModel::WordPiece(inner),
        })
    }

    pub fn encode_plain(&self, text: &str, max_tokens: usize) -> Vec<i32> {
        match &self.inner {
            HfModel::WordPiece(wp) => wp.encode_plain(text, max_tokens),
            HfModel::Unigram(ug) => ug.encode_plain(text, max_tokens),
        }
    }

    pub fn vocab_size(&self) -> usize {
        match &self.inner {
            HfModel::WordPiece(wp) => wp.vocab_size(),
            HfModel::Unigram(ug) => ug.vocab_size(),
        }
    }

    pub fn encode(&self, text: &str, max_len: usize) -> TokenizedInput {
        match &self.inner {
            HfModel::WordPiece(wp) => wp.encode(text, max_len),
            HfModel::Unigram(ug) => ug.encode(text, max_len),
        }
    }
}

/// Score penalty below the lowest piece score for an unknown character —
/// the `kUnkPenalty` of SentencePiece and HuggingFace `tokenizers`.
const UNIGRAM_UNK_PENALTY: f64 = 10.0;

/// One normalizer step of a `tokenizer.json` `normalizer` (Sequence flattened).
enum NormStep {
    Nfc,
    Nfd,
    Nfkc,
    Nfkd,
    Lowercase,
    StripAccents,
    Strip {
        left: bool,
        right: bool,
    },
    Replace {
        pattern: ReplacePattern,
        content: String,
    },
    /// SentencePiece `Precompiled` charsmap, approximated — see
    /// [`approximate_precompiled`].
    Precompiled,
}

enum ReplacePattern {
    Literal(String),
    Regex(regex::Regex),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrependScheme {
    Always,
    First,
    Never,
}

/// Metaspace pre-tokenizer settings (`▁` word boundaries).
struct Metaspace {
    replacement: char,
    prepend: PrependScheme,
    split: bool,
}

/// SentencePiece Unigram tokenizer loaded from a HuggingFace `tokenizer.json`.
///
/// Pipeline (mirrors `tokenizers`): normalizer → Metaspace pre-tokenizer →
/// Viterbi segmentation over the piece log-probabilities → post-processor
/// framing (`<s> … </s>` for XLM-R). Unknown characters become `unk_id`
/// (consecutive ones fused into one, like `tokenizers`), or `<0xNN>` byte
/// pieces when the model enables `byte_fallback`.
pub struct UnigramTokenizer {
    pieces: HashMap<String, (i32, f64)>,
    vocab_size: usize,
    max_piece_chars: usize,
    unk_id: i32,
    unk_score: f64,
    /// `<0x00>`..`<0xFF>` ids when `byte_fallback` is on and all 256 exist.
    byte_ids: Option<Vec<i32>>,
    normalizers: Vec<NormStep>,
    whitespace_split: bool,
    metaspace: Metaspace,
    /// `(id, type_id)` framing before / after the sequence.
    prefix: Vec<(i32, i32)>,
    suffix: Vec<(i32, i32)>,
    sequence_type_id: i32,
}

impl UnigramTokenizer {
    /// `require_markers`: transformer inputs need the post-processor framing
    /// (`<s>`/`</s>`); static models encode plain pieces and may lack it.
    pub fn from_hf_json(parsed: &serde_json::Value, require_markers: bool) -> anyhow::Result<Self> {
        let model = parsed
            .get("model")
            .ok_or_else(|| anyhow::anyhow!("tokenizer.json missing model object"))?;
        let vocab = model
            .get("vocab")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Unigram tokenizer.json missing model.vocab array of [piece, score]"
                )
            })?;

        let mut pieces: HashMap<String, (i32, f64)> = HashMap::with_capacity(vocab.len());
        let mut max_piece_chars = 1;
        let mut min_score = f64::INFINITY;
        for (i, entry) in vocab.iter().enumerate() {
            let pair = entry.as_array().filter(|a| a.len() == 2);
            let (Some(piece), Some(score)) = (
                pair.and_then(|a| a[0].as_str()),
                pair.and_then(|a| a[1].as_f64()),
            ) else {
                anyhow::bail!("Unigram model.vocab[{i}] is not a [piece, score] pair");
            };
            let id = i32::try_from(i).map_err(|_| anyhow::anyhow!("Unigram vocab too large"))?;
            max_piece_chars = max_piece_chars.max(piece.chars().count());
            min_score = min_score.min(score);
            // First occurrence wins, like `tokenizers`' token→id map.
            pieces.entry(piece.to_string()).or_insert((id, score));
        }
        if pieces.is_empty() {
            anyhow::bail!("Unigram model.vocab is empty");
        }

        let unk_id = match model.get("unk_id").and_then(serde_json::Value::as_i64) {
            Some(id) if (0..vocab.len() as i64).contains(&id) => id as i32,
            Some(id) => anyhow::bail!("Unigram unk_id {id} outside the vocabulary"),
            None => anyhow::bail!("Unigram tokenizer.json has no unk_id"),
        };

        let byte_fallback = model
            .get("byte_fallback")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let byte_ids = if byte_fallback {
            (0..=255u8)
                .map(|b| pieces.get(&format!("<0x{b:02X}>")).map(|(id, _)| *id))
                .collect::<Option<Vec<i32>>>()
        } else {
            None
        };

        let mut normalizers = Vec::new();
        if let Some(n) = parsed.get("normalizer").filter(|n| !n.is_null()) {
            collect_normalizers(n, &mut normalizers)?;
        }

        let (whitespace_split, metaspace) = parse_pre_tokenizer(parsed.get("pre_tokenizer"));

        let lookup = |token: &str| -> Option<i32> {
            added_token_id(parsed, token).or_else(|| pieces.get(token).map(|(id, _)| *id))
        };
        let (prefix, suffix, sequence_type_id) =
            match parse_post_processor(parsed.get("post_processor"), &lookup)? {
                Some(framing) => framing,
                None => match (lookup("<s>"), lookup("</s>")) {
                    // No post-processor: frame like XLM-R when its markers exist.
                    (Some(cls), Some(sep)) => (vec![(cls, 0)], vec![(sep, 0)], 0),
                    _ if require_markers => anyhow::bail!(
                        "Unigram tokenizer.json has no post_processor and no <s>/</s> tokens"
                    ),
                    _ => (Vec::new(), Vec::new(), 0),
                },
            };

        Ok(Self {
            pieces,
            vocab_size: vocab.len(),
            max_piece_chars,
            unk_id,
            unk_score: min_score - UNIGRAM_UNK_PENALTY,
            byte_ids,
            normalizers,
            whitespace_split,
            metaspace,
            prefix,
            suffix,
            sequence_type_id,
        })
    }

    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    /// Ids framed by the post-processor and truncated to `max_len` in total.
    pub fn encode(&self, text: &str, max_len: usize) -> TokenizedInput {
        let budget = max_len.saturating_sub(self.prefix.len() + self.suffix.len());
        let body = self.piece_ids(text, budget);
        let mut input_ids = Vec::with_capacity(body.len() + self.prefix.len() + self.suffix.len());
        let mut token_type_ids = Vec::with_capacity(input_ids.capacity());
        for &(id, type_id) in &self.prefix {
            input_ids.push(id);
            token_type_ids.push(type_id);
        }
        for id in body {
            input_ids.push(id);
            token_type_ids.push(self.sequence_type_id);
        }
        for &(id, type_id) in &self.suffix {
            input_ids.push(id);
            token_type_ids.push(type_id);
        }
        let len = input_ids.len();
        TokenizedInput {
            input_ids,
            attention_mask: vec![1; len],
            token_type_ids,
        }
    }

    /// Piece ids without framing and without `unk_id` (static models).
    pub fn encode_plain(&self, text: &str, max_tokens: usize) -> Vec<i32> {
        let mut ids = self.piece_ids(text, usize::MAX);
        ids.retain(|&id| id != self.unk_id);
        ids.truncate(max_tokens);
        ids
    }

    /// Normalize, pre-tokenize and segment `text`; stops after `limit` ids.
    fn piece_ids(&self, text: &str, limit: usize) -> Vec<i32> {
        let normalized = self.normalize(text);
        let mut ids = Vec::new();
        if limit == 0 {
            return ids;
        }
        let sections: Vec<&str> = if self.whitespace_split {
            normalized.split_whitespace().collect()
        } else {
            vec![normalized.as_str()]
        };
        for (i, section) in sections.into_iter().enumerate() {
            for word in self.metaspace_words(section, i == 0) {
                self.viterbi(&word, &mut ids);
                if ids.len() >= limit {
                    ids.truncate(limit);
                    return ids;
                }
            }
        }
        ids
    }

    fn normalize(&self, text: &str) -> String {
        use unicode_normalization::UnicodeNormalization as _;
        let mut s = text.to_string();
        for step in &self.normalizers {
            s = match step {
                NormStep::Nfc => s.nfc().collect(),
                NormStep::Nfd => s.nfd().collect(),
                NormStep::Nfkc => s.nfkc().collect(),
                NormStep::Nfkd => s.nfkd().collect(),
                NormStep::Lowercase => s.to_lowercase(),
                NormStep::StripAccents => s
                    .nfd()
                    .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
                    .collect(),
                NormStep::Strip { left, right } => {
                    let t = if *left { s.trim_start() } else { s.as_str() };
                    let t = if *right { t.trim_end() } else { t };
                    t.to_string()
                }
                NormStep::Replace { pattern, content } => match pattern {
                    ReplacePattern::Literal(p) if !p.is_empty() => s.replace(p.as_str(), content),
                    ReplacePattern::Literal(_) => s,
                    ReplacePattern::Regex(re) => re.replace_all(&s, content.as_str()).into_owned(),
                },
                NormStep::Precompiled => approximate_precompiled(&s),
            };
        }
        s
    }

    /// Metaspace: spaces → `▁`, optional leading `▁`, and (with `split`)
    /// one word per `▁`-started run, the `▁` merged with the next word.
    fn metaspace_words(&self, section: &str, first_section: bool) -> Vec<String> {
        let r = self.metaspace.replacement;
        let mut s: String = section
            .chars()
            .map(|c| if c == ' ' { r } else { c })
            .collect();
        let prepend = match self.metaspace.prepend {
            PrependScheme::Always => true,
            PrependScheme::First => first_section,
            PrependScheme::Never => false,
        };
        if prepend && !s.is_empty() && !s.starts_with(r) {
            s.insert(0, r);
        }
        if !self.metaspace.split {
            return if s.is_empty() { Vec::new() } else { vec![s] };
        }
        let mut words = Vec::new();
        let mut current = String::new();
        for c in s.chars() {
            if c == r && !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            current.push(c);
        }
        if !current.is_empty() {
            words.push(current);
        }
        words
    }

    /// Best-scoring segmentation of one word (Viterbi over the piece lattice).
    fn viterbi(&self, word: &str, out: &mut Vec<i32>) {
        let bounds: Vec<usize> = word
            .char_indices()
            .map(|(b, _)| b)
            .chain(std::iter::once(word.len()))
            .collect();
        let n = bounds.len() - 1;
        if n == 0 {
            return;
        }
        // best[j] = (score, start char index, piece id or None for an unknown char)
        let mut best: Vec<Option<(f64, usize, Option<i32>)>> = vec![None; n + 1];
        best[0] = Some((0.0, 0, None));
        for i in 0..n {
            let Some((base, _, _)) = best[i] else {
                continue;
            };
            let mut single_char_piece = false;
            for j in (i + 1)..=n.min(i + self.max_piece_chars) {
                let Some(&(id, score)) = self.pieces.get(&word[bounds[i]..bounds[j]]) else {
                    continue;
                };
                if j == i + 1 {
                    single_char_piece = true;
                }
                let candidate = base + score;
                if best[j].is_none_or(|(s, _, _)| candidate > s) {
                    best[j] = Some((candidate, i, Some(id)));
                }
            }
            if !single_char_piece {
                let candidate = base + self.unk_score;
                if best[i + 1].is_none_or(|(s, _, _)| candidate > s) {
                    best[i + 1] = Some((candidate, i, None));
                }
            }
        }

        let mut path: Vec<(usize, usize, Option<i32>)> = Vec::new();
        let mut j = n;
        while j > 0 {
            let Some((_, i, id)) = best[j] else {
                // Unreachable: every position has at least the unknown edge.
                return;
            };
            path.push((i, j, id));
            j = i;
        }
        path.reverse();

        let mut previous_unk = false;
        for (i, j, id) in path {
            match id {
                Some(id) if id != self.unk_id => {
                    out.push(id);
                    previous_unk = false;
                }
                _ => {
                    if let Some(bytes) = &self.byte_ids {
                        out.extend(
                            word[bounds[i]..bounds[j]]
                                .bytes()
                                .map(|b| bytes[usize::from(b)]),
                        );
                        previous_unk = false;
                    } else if !previous_unk {
                        out.push(self.unk_id);
                        previous_unk = true;
                    }
                }
            }
        }
    }
}

/// Approximation of SentencePiece's `Precompiled` charsmap (the `nmt_nfkc`
/// map shipped by XLM-R and most multilingual models): Unicode NFKC, every
/// whitespace character mapped to an ASCII space, other control characters
/// dropped. The real charsmap is a trie of explicit replacements that is
/// mostly NFKC; rare characters it maps differently can tokenize differently.
fn approximate_precompiled(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    s.nfkc()
        .filter_map(|c| {
            if c.is_whitespace() {
                Some(' ')
            } else if c.is_control() {
                None
            } else {
                Some(c)
            }
        })
        .collect()
}

fn collect_normalizers(n: &serde_json::Value, out: &mut Vec<NormStep>) -> anyhow::Result<()> {
    let ty = n.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let flag = |key: &str, default: bool| {
        n.get(key)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(default)
    };
    match ty {
        "Sequence" => {
            for child in n
                .get("normalizers")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                collect_normalizers(child, out)?;
            }
        }
        "NFC" => out.push(NormStep::Nfc),
        "NFD" => out.push(NormStep::Nfd),
        "NFKC" => out.push(NormStep::Nfkc),
        "NFKD" => out.push(NormStep::Nfkd),
        "Lowercase" => out.push(NormStep::Lowercase),
        "StripAccents" => out.push(NormStep::StripAccents),
        "Strip" => out.push(NormStep::Strip {
            left: flag("strip_left", true),
            right: flag("strip_right", true),
        }),
        "Precompiled" => out.push(NormStep::Precompiled),
        "Replace" => {
            let content = n
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pattern = n.get("pattern");
            let pattern = if let Some(lit) = pattern
                .and_then(|p| p.get("String"))
                .and_then(|v| v.as_str())
            {
                ReplacePattern::Literal(lit.to_string())
            } else if let Some(re) = pattern
                .and_then(|p| p.get("Regex"))
                .and_then(|v| v.as_str())
            {
                ReplacePattern::Regex(
                    regex::Regex::new(re)
                        .map_err(|e| anyhow::anyhow!("tokenizer.json Replace regex {re:?}: {e}"))?,
                )
            } else {
                anyhow::bail!("tokenizer.json Replace normalizer without a pattern");
            };
            out.push(NormStep::Replace { pattern, content });
        }
        other => tracing::warn!(
            normalizer = other,
            "Unigram tokenizer.json: unsupported normalizer ignored"
        ),
    }
    Ok(())
}

/// `(whitespace_split, metaspace)` from `pre_tokenizer`. Without a Metaspace
/// entry, SentencePiece defaults apply (`▁`, always prepend, split).
fn parse_pre_tokenizer(p: Option<&serde_json::Value>) -> (bool, Metaspace) {
    let mut whitespace_split = false;
    let mut metaspace = Metaspace {
        replacement: '\u{2581}',
        prepend: PrependScheme::Always,
        split: true,
    };
    let mut stack: Vec<&serde_json::Value> = p.into_iter().collect();
    while let Some(v) = stack.pop() {
        match v.get("type").and_then(|t| t.as_str()) {
            Some("Sequence") => {
                if let Some(children) = v.get("pretokenizers").and_then(|c| c.as_array()) {
                    stack.extend(children.iter());
                }
            }
            Some("WhitespaceSplit" | "Whitespace") => whitespace_split = true,
            Some("Metaspace") => {
                if let Some(c) = v
                    .get("replacement")
                    .and_then(|r| r.as_str())
                    .and_then(|r| r.chars().next())
                {
                    metaspace.replacement = c;
                }
                metaspace.prepend = match v.get("prepend_scheme").and_then(|s| s.as_str()) {
                    Some("first") => PrependScheme::First,
                    Some("never") => PrependScheme::Never,
                    Some(_) => PrependScheme::Always,
                    None => match v
                        .get("add_prefix_space")
                        .and_then(serde_json::Value::as_bool)
                    {
                        Some(false) => PrependScheme::Never,
                        _ => PrependScheme::Always,
                    },
                };
                metaspace.split = v
                    .get("split")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
            }
            Some(other) => tracing::warn!(
                pre_tokenizer = other,
                "Unigram tokenizer.json: unsupported pre_tokenizer ignored"
            ),
            None => {}
        }
    }
    (whitespace_split, metaspace)
}

/// Id of `token` among `added_tokens`.
fn added_token_id(parsed: &serde_json::Value, token: &str) -> Option<i32> {
    parsed
        .get("added_tokens")?
        .as_array()?
        .iter()
        .find(|t| t.get("content").and_then(|c| c.as_str()) == Some(token))?
        .get("id")?
        .as_i64()
        .and_then(|id| i32::try_from(id).ok())
}

type Framing = (Vec<(i32, i32)>, Vec<(i32, i32)>, i32);

/// Single-sequence framing from `post_processor`: TemplateProcessing,
/// RobertaProcessing / BertProcessing, or the first of those in a Sequence.
/// `Ok(None)` when there is no usable post-processor.
fn parse_post_processor(
    p: Option<&serde_json::Value>,
    lookup: &dyn Fn(&str) -> Option<i32>,
) -> anyhow::Result<Option<Framing>> {
    let Some(p) = p.filter(|p| !p.is_null()) else {
        return Ok(None);
    };
    match p.get("type").and_then(|t| t.as_str()) {
        Some("Sequence") => {
            for child in p
                .get("processors")
                .and_then(|c| c.as_array())
                .into_iter()
                .flatten()
            {
                if let Some(framing) = parse_post_processor(Some(child), lookup)? {
                    return Ok(Some(framing));
                }
            }
            Ok(None)
        }
        Some("RobertaProcessing" | "BertProcessing") => {
            let marker = |key: &str| -> anyhow::Result<i32> {
                p.get(key)
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.get(1))
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|id| i32::try_from(id).ok())
                    .ok_or_else(|| anyhow::anyhow!("tokenizer.json post_processor missing {key}"))
            };
            Ok(Some((
                vec![(marker("cls")?, 0)],
                vec![(marker("sep")?, 0)],
                0,
            )))
        }
        Some("TemplateProcessing") => {
            let single = p
                .get("single")
                .and_then(|s| s.as_array())
                .ok_or_else(|| anyhow::anyhow!("TemplateProcessing without a single template"))?;
            let specials = p.get("special_tokens");
            let (mut prefix, mut suffix) = (Vec::new(), Vec::new());
            let mut sequence_type_id = None;
            for item in single {
                let type_id = |v: &serde_json::Value| {
                    v.get("type_id")
                        .and_then(serde_json::Value::as_i64)
                        .and_then(|t| i32::try_from(t).ok())
                        .unwrap_or(0)
                };
                if let Some(seq) = item.get("Sequence") {
                    sequence_type_id = Some(type_id(seq));
                } else if let Some(special) = item.get("SpecialToken") {
                    let name = special.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let ids: Vec<i32> = match specials
                        .and_then(|s| s.get(name))
                        .and_then(|s| s.get("ids"))
                        .and_then(|ids| ids.as_array())
                    {
                        Some(ids) => ids
                            .iter()
                            .filter_map(serde_json::Value::as_i64)
                            .filter_map(|id| i32::try_from(id).ok())
                            .collect(),
                        None => lookup(name).into_iter().collect(),
                    };
                    if ids.is_empty() {
                        anyhow::bail!("TemplateProcessing special token {name:?} has no id");
                    }
                    let target = if sequence_type_id.is_some() {
                        &mut suffix
                    } else {
                        &mut prefix
                    };
                    target.extend(ids.into_iter().map(|id| (id, type_id(special))));
                }
            }
            Ok(Some((prefix, suffix, sequence_type_id.unwrap_or(0))))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_vocab() -> WordPieceTokenizer {
        let vocab = "[PAD]\n[UNK]\n[CLS]\n[SEP]\nhello\nworld\nfn\nvalidate\ntoken\n##s\n##ing\nauth\n##enticate\nuser\nhandle\nrequest\n##er\nprocess\ndata\n.\n,\n(\n)\n{";
        WordPieceTokenizer::from_vocab_str(vocab).unwrap()
    }

    #[test]
    fn encode_basic() {
        let tok = test_vocab();
        let input = tok.encode("hello world", 512);
        assert_eq!(input.input_ids[0], tok.cls_id);
        assert_eq!(*input.input_ids.last().unwrap(), tok.sep_id);
        assert!(input.input_ids.len() >= 4); // [CLS] hello world [SEP]
    }

    #[test]
    fn encode_attention_mask() {
        let tok = test_vocab();
        let input = tok.encode("hello", 512);
        assert!(input.attention_mask.iter().all(|&m| m == 1));
        assert_eq!(input.attention_mask.len(), input.input_ids.len());
    }

    #[test]
    fn encode_token_type_ids_are_zero() {
        let tok = test_vocab();
        let input = tok.encode("hello", 512);
        assert!(input.token_type_ids.iter().all(|&t| t == 0));
    }

    #[test]
    fn encode_respects_max_len() {
        let tok = test_vocab();
        let input = tok.encode("hello world hello world hello world", 6);
        assert!(input.input_ids.len() <= 6);
        assert_eq!(input.input_ids[0], tok.cls_id);
        assert_eq!(*input.input_ids.last().unwrap(), tok.sep_id);
    }

    #[test]
    fn wordpiece_subwords() {
        let tok = test_vocab();
        // "tokens" should split into "token" + "##s"
        let ids = tok.wordpiece_encode("tokens");
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], *tok.vocab.get("token").unwrap());
        assert_eq!(ids[1], *tok.vocab.get("##s").unwrap());
    }

    #[test]
    fn wordpiece_unknown() {
        let tok = test_vocab();
        let ids = tok.wordpiece_encode("xyzzyplugh");
        assert!(ids.contains(&tok.unk_id));
    }

    #[test]
    fn pre_tokenize_camel_case() {
        let tok = test_vocab();
        let words = tok.pre_tokenize("handleRequest");
        assert!(words.contains(&"handle".to_string()));
        assert!(words.contains(&"request".to_string()));
    }

    #[test]
    fn pre_tokenize_snake_case() {
        let tok = test_vocab();
        let words = tok.pre_tokenize("validate_token");
        assert!(words.contains(&"validate".to_string()));
        assert!(words.contains(&"token".to_string()));
    }

    #[test]
    fn pre_tokenize_punctuation() {
        let tok = test_vocab();
        let words = tok.pre_tokenize("fn(x)");
        assert!(words.contains(&"fn".to_string()));
        assert!(words.contains(&"(".to_string()));
        assert!(words.contains(&")".to_string()));
    }

    #[test]
    fn pad_to_extends() {
        let tok = test_vocab();
        let mut input = tok.encode("hello", 512);
        let original_len = input.input_ids.len();
        input.pad_to(10, tok.pad_id);
        assert_eq!(input.input_ids.len(), 10);
        assert_eq!(input.attention_mask[original_len], 0);
    }

    #[test]
    fn vocab_size() {
        let tok = test_vocab();
        assert_eq!(tok.vocab_size(), 24);
    }

    #[test]
    fn empty_input() {
        let tok = test_vocab();
        let input = tok.encode("", 512);
        assert_eq!(input.input_ids.len(), 2); // [CLS] [SEP]
    }

    #[test]
    fn bert_punctuation_detection() {
        assert!(is_bert_punctuation('.'));
        assert!(is_bert_punctuation('('));
        assert!(is_bert_punctuation('{'));
        assert!(!is_bert_punctuation('a'));
        assert!(!is_bert_punctuation('0'));
    }

    #[test]
    fn hf_tokenizer_remaps_bpe_special_tokens() {
        // BPE/RoBERTa-style tokenizer.json with <s>/</s>/<pad>/<unk>
        let json = r#"{
            "version": "1.0",
            "model": {
                "type": "BPE",
                "vocab": {
                    "<s>": 0, "<pad>": 1, "</s>": 2, "<unk>": 3,
                    "hello": 4, "world": 5, "fn": 6
                }
            }
        }"#;
        let tok = HfTokenizerWrapper::from_json(json, true).unwrap();

        // After remapping: <s>→[CLS], <pad>→[PAD], </s>→[SEP], <unk>→[UNK]
        // IDs come from sort order (0,1,2,3,4,5,6) which matches original IDs.
        let input = tok.encode("hello world", 512);
        assert_eq!(
            input.input_ids[0], 0,
            "first token should be [CLS] (remapped from <s>)"
        );
        assert_eq!(
            *input.input_ids.last().unwrap(),
            2,
            "last token should be [SEP] (remapped from </s>)"
        );
        assert_eq!(input.input_ids.len(), 4); // [CLS] hello world [SEP]
    }

    #[test]
    fn hf_tokenizer_from_json() {
        let json = r#"{
            "version": "1.0",
            "model": {
                "type": "WordPiece",
                "vocab": {
                    "[PAD]": 0, "[UNK]": 1, "[CLS]": 2, "[SEP]": 3,
                    "hello": 4, "world": 5, "fn": 6
                }
            }
        }"#;
        let tok = HfTokenizerWrapper::from_json(json, true).unwrap();
        let input = tok.encode("hello world", 512);
        assert_eq!(input.input_ids[0], 2); // [CLS]
        assert_eq!(*input.input_ids.last().unwrap(), 3); // [SEP]
        assert!(input.input_ids.len() >= 4);
    }

    #[test]
    fn hf_tokenizer_invalid_json() {
        assert!(HfTokenizerWrapper::from_json("not json", true).is_err());
    }

    #[test]
    fn hf_tokenizer_missing_vocab() {
        let json = r#"{"model": {"type": "WordPiece"}}"#;
        assert!(HfTokenizerWrapper::from_json(json, true).is_err());
    }

    /// model2vec vocabularies (potion-*) carry `[PAD]`/`[UNK]` but no sentence
    /// markers: they load for plain encoding, which drops unknown pieces, and
    /// stay rejected for transformer framing.
    #[test]
    fn static_vocab_without_markers_encodes_plain_tokens() {
        let json = r###"{"model": {"type": "WordPiece", "vocab": {
            "[PAD]": 0, "[UNK]": 1, "read": 2, "file": 3, "##s": 4}}}"###;
        assert!(HfTokenizerWrapper::from_json(json, true).is_err());
        let tok = HfTokenizerWrapper::from_json(json, false).unwrap();
        assert_eq!(tok.encode_plain("read files", 64), vec![2, 3, 4]);
        assert_eq!(tok.encode_plain("read zzz", 64), vec![2], "[UNK] dropped");
        assert_eq!(tok.encode_plain("read files", 2), vec![2, 3], "token cap");
        {
            let found = &tok.encode_plain("", 64);
            assert!(found.is_empty(), "{found:?}");
        }
    }

    /// A tiny XLM-R-shaped Unigram `tokenizer.json`: SentencePiece pieces with
    /// log-probability scores, the Precompiled + whitespace-collapse
    /// normalizer, Metaspace and `<s> … </s>` TemplateProcessing.
    const UNIGRAM_FIXTURE: &str = r#"{
        "version": "1.0",
        "added_tokens": [
            {"id": 0, "content": "<s>", "special": true},
            {"id": 1, "content": "<pad>", "special": true},
            {"id": 2, "content": "</s>", "special": true},
            {"id": 3, "content": "<unk>", "special": true},
            {"id": 16, "content": "<mask>", "special": true}
        ],
        "normalizer": {"type": "Sequence", "normalizers": [
            {"type": "Precompiled", "precompiled_charsmap": "AAAA"},
            {"type": "Replace", "pattern": {"Regex": " {2,}"}, "content": " "}
        ]},
        "pre_tokenizer": {"type": "Metaspace", "replacement": "▁",
                          "prepend_scheme": "always", "split": true},
        "post_processor": {
            "type": "TemplateProcessing",
            "single": [
                {"SpecialToken": {"id": "<s>", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "</s>", "type_id": 0}}
            ],
            "pair": [],
            "special_tokens": {
                "<s>": {"id": "<s>", "ids": [0], "tokens": ["<s>"]},
                "</s>": {"id": "</s>", "ids": [2], "tokens": ["</s>"]}
            }
        },
        "model": {
            "type": "Unigram",
            "unk_id": 3,
            "vocab": [
                ["<s>", 0.0], ["<pad>", 0.0], ["</s>", 0.0], ["<unk>", 0.0],
                ["▁", -2.0], ["▁Grüße", -3.0], ["▁aus", -2.5],
                ["▁Zürich", -4.0], ["▁Zü", -5.0], ["rich", -5.0],
                ["▁Gr", -6.0], ["ü", -4.0], ["ße", -6.0], ["ö", -3.5],
                ["▁sch", -4.0], ["ön", -4.5], ["<mask>", 0.0]
            ]
        }
    }"#;

    fn unigram_fixture() -> HfTokenizerWrapper {
        HfTokenizerWrapper::from_json(UNIGRAM_FIXTURE, true).unwrap()
    }

    /// German umlauts through the whole Unigram pipeline: NFKC composes the
    /// decomposed `u + U+0308`, the double space collapses, Viterbi prefers the
    /// whole-word piece `▁Zürich` (-4) over `▁Zü` + `rich` (-10), unknown
    /// punctuation becomes `<unk>`, and the template frames `<s> … </s>`.
    #[test]
    fn unigram_encodes_german_umlauts() {
        let tok = unigram_fixture();
        let input = tok.encode("Gru\u{308}ße  aus Zürich, schön!", 512);
        assert_eq!(input.input_ids, vec![0, 5, 6, 7, 3, 14, 15, 3, 2]);
        assert!(input.attention_mask.iter().all(|&m| m == 1));
        assert!(input.token_type_ids.iter().all(|&t| t == 0));
        assert_eq!(tok.vocab_size(), 17);
    }

    #[test]
    fn unigram_fuses_consecutive_unknowns_and_truncates_inside_framing() {
        let tok = unigram_fixture();
        // "!?" are two unknown chars in one word: one fused <unk>.
        assert_eq!(tok.encode("aus!?", 512).input_ids, vec![0, 6, 3, 2]);
        // max_len counts the framing; </s> survives truncation.
        assert_eq!(tok.encode("aus aus aus aus", 4).input_ids, vec![0, 6, 6, 2]);
        assert_eq!(tok.encode("", 512).input_ids, vec![0, 2]);
        // Static/plain encoding: no framing, no <unk>.
        assert_eq!(tok.encode_plain("Grüße, aus", 64), vec![5, 6]);
    }

    /// Older exports: RobertaProcessing + `add_prefix_space`, no normalizer,
    /// and `byte_fallback` pieces for characters outside the vocabulary.
    #[test]
    fn unigram_roberta_processing_and_byte_fallback() {
        let mut vocab = vec![
            r#"["<s>", 0.0]"#.to_string(),
            r#"["<pad>", 0.0]"#.to_string(),
            r#"["</s>", 0.0]"#.to_string(),
            r#"["<unk>", 0.0]"#.to_string(),
            r#"["▁ä", -1.0]"#.to_string(),
        ];
        vocab.extend((0..=255u8).map(|b| format!(r#"["<0x{b:02X}>", -8.0]"#)));
        let json = format!(
            r#"{{"pre_tokenizer": {{"type": "Metaspace", "replacement": "▁", "add_prefix_space": true}},
                "post_processor": {{"type": "RobertaProcessing", "sep": ["</s>", 2], "cls": ["<s>", 0]}},
                "model": {{"type": "Unigram", "unk_id": 3, "byte_fallback": true, "vocab": [{}]}}}}"#,
            vocab.join(",")
        );
        let tok = HfTokenizerWrapper::from_json(&json, true).unwrap();
        // "▁äß": ▁ä is a piece, ß (0xC3 0x9F) falls back to its UTF-8 bytes.
        assert_eq!(
            tok.encode("äß", 512).input_ids,
            vec![0, 4, 5 + 0xC3, 5 + 0x9F, 2]
        );
    }

    #[test]
    fn unigram_rejects_malformed_vocab() {
        let missing_unk = r#"{"model": {"type": "Unigram", "vocab": [["a", -1.0]]}}"#;
        assert!(HfTokenizerWrapper::from_json(missing_unk, false).is_err());
        let object_vocab = r#"{"model": {"type": "Unigram", "unk_id": 0, "vocab": {"a": 0}}}"#;
        assert!(HfTokenizerWrapper::from_json(object_vocab, false).is_err());
        // Transformer framing needs markers: no post-processor and no <s>/</s>.
        let no_markers =
            r#"{"model": {"type": "Unigram", "unk_id": 0, "vocab": [["<unk>", 0.0]]}}"#;
        assert!(HfTokenizerWrapper::from_json(no_markers, true).is_err());
        assert!(HfTokenizerWrapper::from_json(no_markers, false).is_ok());
    }
}
