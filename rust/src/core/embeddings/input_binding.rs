// SPDX-License-Identifier: Apache-2.0
//! Binding of transformer ONNX inputs to their roles by name (GH #2343).

/// Graph input names of a transformer, bound to their role (GH #2343).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TransformerBinding {
    pub(super) input_ids: String,
    pub(super) attention_mask: String,
    pub(super) token_type_ids: Option<String>,
    /// The name binding differs from the positional one older releases used
    /// (`[0]` ids, `[1]` mask, `[2]` token types), so vectors indexed before
    /// the fix are wrong and must be rebuilt.
    pub(super) differs_from_positional: bool,
}

/// Transformer input roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransformerRole {
    InputIds,
    AttentionMask,
    TokenTypeIds,
}

/// The role a graph input name denotes, case-insensitively and ignoring
/// separators (`attention_mask`, `attentionMask`, `input_mask`, …).
fn transformer_role(name: &str) -> Option<TransformerRole> {
    let norm: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match norm.as_str() {
        "inputids" | "ids" | "tokenids" => Some(TransformerRole::InputIds),
        "attentionmask" | "inputmask" | "mask" => Some(TransformerRole::AttentionMask),
        "tokentypeids" | "tokentype" | "segmentids" | "inputtypeids" | "typeids" => {
            Some(TransformerRole::TokenTypeIds)
        }
        _ => None,
    }
}

/// Bind transformer inputs by name (GH #2343): nomic-embed-text-v1.5 declares
/// `input_ids, token_type_ids, attention_mask`, so positional binding fed the
/// mask into `token_type_ids`. Recognised names win; roles without a
/// recognised name take the remaining inputs in declaration order, which is
/// the old positional behaviour for fully unnamed graphs. A token-type input
/// is bound whenever the graph has one, whatever `needs_token_type_ids` says
/// (the tokenizer feeds zeros for a single segment). The caller guarantees at
/// least two inputs.
pub(super) fn bind_transformer_inputs(input_names: &[String]) -> TransformerBinding {
    let mut ids: Option<&String> = None;
    let mut mask: Option<&String> = None;
    let mut types: Option<&String> = None;
    let mut unclaimed: Vec<&String> = Vec::new();
    for name in input_names {
        let slot = match transformer_role(name) {
            Some(TransformerRole::InputIds) => &mut ids,
            Some(TransformerRole::AttentionMask) => &mut mask,
            Some(TransformerRole::TokenTypeIds) => &mut types,
            None => {
                unclaimed.push(name);
                continue;
            }
        };
        if slot.is_none() {
            *slot = Some(name);
        } else {
            unclaimed.push(name);
        }
    }
    let mut rest = unclaimed.into_iter();
    let input_ids = ids.or_else(|| rest.next()).cloned().unwrap_or_default();
    let attention_mask = mask.or_else(|| rest.next()).cloned().unwrap_or_default();
    let token_type_ids = types.or_else(|| rest.next()).cloned();

    let differs_from_positional = input_names.first() != Some(&input_ids)
        || input_names.get(1) != Some(&attention_mask)
        || input_names.get(2) != token_type_ids.as_ref();
    TransformerBinding {
        input_ids,
        attention_mask,
        token_type_ids,
        differs_from_positional,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    /// GH #2343: nomic-embed-text-v1.5 declares the mask last; it must still
    /// reach `attention_mask`, and the changed binding re-keys the index.
    #[test]
    fn bind_inputs_by_name_nomic_order() {
        let b = bind_transformer_inputs(&names(&["input_ids", "token_type_ids", "attention_mask"]));
        assert_eq!(b.input_ids, "input_ids");
        assert_eq!(b.attention_mask, "attention_mask");
        assert_eq!(b.token_type_ids.as_deref(), Some("token_type_ids"));
        assert!(b.differs_from_positional);
    }

    /// all-MiniLM-L6-v2 order: same as positional, so existing indexes stay.
    #[test]
    fn bind_inputs_by_name_minilm_order() {
        let b = bind_transformer_inputs(&names(&["input_ids", "attention_mask", "token_type_ids"]));
        assert_eq!(b.input_ids, "input_ids");
        assert_eq!(b.attention_mask, "attention_mask");
        assert_eq!(b.token_type_ids.as_deref(), Some("token_type_ids"));
        assert!(!b.differs_from_positional);

        let two = bind_transformer_inputs(&names(&["input_ids", "attention_mask"]));
        assert_eq!(two.token_type_ids, None);
        assert!(!two.differs_from_positional);
    }

    /// Name variants match case-insensitively; unknown names fall back to
    /// the remaining positions in declaration order.
    #[test]
    fn bind_inputs_variants_and_positional_fallback() {
        let b = bind_transformer_inputs(&names(&["Input_IDs", "segment_ids", "attentionMask"]));
        assert_eq!(b.input_ids, "Input_IDs");
        assert_eq!(b.attention_mask, "attentionMask");
        assert_eq!(b.token_type_ids.as_deref(), Some("segment_ids"));
        assert!(b.differs_from_positional);

        let unknown = bind_transformer_inputs(&names(&["a", "b", "c"]));
        assert_eq!(unknown.input_ids, "a");
        assert_eq!(unknown.attention_mask, "b");
        assert_eq!(unknown.token_type_ids.as_deref(), Some("c"));
        assert!(!unknown.differs_from_positional);

        // Mask recognised, the rest unnamed: ids and token types take the
        // free slots in order.
        let mixed = bind_transformer_inputs(&names(&["x", "y", "attention_mask"]));
        assert_eq!(mixed.input_ids, "x");
        assert_eq!(mixed.attention_mask, "attention_mask");
        assert_eq!(mixed.token_type_ids.as_deref(), Some("y"));
        assert!(mixed.differs_from_positional);
    }
}
