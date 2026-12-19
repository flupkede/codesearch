use crate::embed::cosine_similarity;
use proptest::prelude::*;

/// Embedding-scale components: finite, signed, includes zero; derived from
/// u8 so no float-range strategy is needed.
fn component() -> impl Strategy<Value = f32> {
    any::<u8>().prop_map(|b| (b as f32 - 128.0) / 8.0)
}

fn any_vector() -> impl Strategy<Value = Vec<f32>> {
    prop::collection::vec(component(), 0..32)
}

/// Two vectors of the SAME length — the production contract (query and
/// document embeddings share the model's dimension).
fn any_pair() -> impl Strategy<Value = (Vec<f32>, Vec<f32>)> {
    any_vector().prop_flat_map(|a| {
        let n = a.len();
        (Just(a), prop::collection::vec(component(), n..=n))
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// cos(a, b) == cos(b, a): the dot product and both magnitudes are
    /// symmetric by construction — pin it so no "optimized" rewrite can
    /// break ranking parity between query-vs-doc and doc-vs-query paths.
    #[test]
    fn cosine_is_symmetric((a, b) in any_pair()) {
        let ab = cosine_similarity(&a, &b);
        let ba = cosine_similarity(&b, &a);
        prop_assert!((ab - ba).abs() < 1e-6);
    }

    /// A cosine is a normalized dot product: it can never leave [-1, 1]
    /// however extreme the generated magnitudes are.
    #[test]
    fn cosine_stays_in_unit_bounds((a, b) in any_pair()) {
        let s = cosine_similarity(&a, &b);
        prop_assert!((-1.0 - 1e-3..=1.0 + 1e-3).contains(&s), "got {s}");
    }

    /// Every nonzero vector is its own nearest neighbour.
    #[test]
    fn a_nonzero_vector_is_most_similar_to_itself(a in any_vector()) {
        if a.iter().any(|x| *x != 0.0) {
            let s = cosine_similarity(&a, &a);
            prop_assert!((s - 1.0).abs() < 1e-3, "got {s}");
        }
    }

    /// Cosine is scale-invariant in either operand: ranking must not change
    /// when a vector is uniformly stretched.
    #[test]
    fn scaling_an_operand_never_changes_the_score(
        ((a, b), scale_byte) in (any_pair(), any::<u8>()),
    ) {
        let t = (scale_byte as f32) / 12.75 + 0.05;
        let scaled: Vec<f32> = b.iter().map(|x| x * t).collect();
        let base = cosine_similarity(&a, &b);
        let scaled_score = cosine_similarity(&a, &scaled);
        prop_assert!((base - scaled_score).abs() < 1e-3, "{base} vs {scaled_score}");
    }

    /// The zero guard: a zero vector has no direction, so the score is
    /// exactly 0.0 — never NaN. One drifted copy of this helper used to
    /// return NaN here.
    #[test]
    fn a_zero_vector_scores_exactly_zero((a, b) in any_pair()) {
        let zeros = vec![0.0_f32; a.len()];
        prop_assert_eq!(cosine_similarity(&zeros, &b), 0.0);
        prop_assert_eq!(cosine_similarity(&a, &zeros), 0.0);
        prop_assert_eq!(cosine_similarity(&zeros, &zeros), 0.0);
    }
}
