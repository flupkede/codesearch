use super::{rrf_fusion, rrf_fusion_with_exact, DEFAULT_RRF_K, EXACT_MATCH_RRF_K};
use crate::fts::FtsResult;
use crate::vectordb::SearchResult;
use proptest::prelude::*;

fn make_vector_result(id: u32, score: f32) -> SearchResult {
    SearchResult {
        id,
        score,
        path: format!("file_{id}.rs"),
        content: format!("content {id}"),
        start_line: 1,
        end_line: 10,
        kind: "function".to_string(),
        signature: None,
        context_prev: None,
        context_next: None,
        distance: 0.0,
        context: None,
        docstring: None,
        hash: String::new(),
        origin: None,
        also_in: Vec::new(),
    }
}

fn make_fts_result(id: u32, score: f32) -> FtsResult {
    FtsResult {
        chunk_id: id,
        score,
    }
}

/// Search-result scores: signed, finite, arbitrary magnitude.
fn any_score() -> impl Strategy<Value = f32> {
    any::<u8>().prop_map(|b| (b as f32) / 8.0 - 16.0)
}

/// RRF k: strictly positive, spanning the tight (2.0) to flat (50) range.
fn any_k() -> impl Strategy<Value = f32> {
    any::<u8>().prop_map(|b| (b as f32) / 5.0 + 0.5)
}

/// Two lists with position-indexed unique ids and a controllable overlap
/// (fts ids are offset by 0..8, so they overlap the vector list's head when
/// the offset is small).
fn overlapping_pair() -> impl Strategy<Value = (Vec<SearchResult>, Vec<FtsResult>)> {
    (
        prop::collection::vec(any_score(), 0..12),
        prop::collection::vec(any_score(), 0..12),
        prop::sample::select(&[0u32, 1, 2, 4, 8]),
    )
        .prop_map(|(v_scores, f_scores, offset)| {
            let vector = v_scores
                .iter()
                .enumerate()
                .map(|(i, s)| make_vector_result(i as u32, *s))
                .collect();
            let fts = f_scores
                .iter()
                .enumerate()
                .map(|(i, s)| make_fts_result(offset + i as u32, *s))
                .collect();
            (vector, fts)
        })
}

/// Three lists for the exact-boost variant, same id scheme with two offsets.
fn overlapping_triple() -> impl Strategy<Value = (Vec<SearchResult>, Vec<FtsResult>, Vec<FtsResult>)>
{
    (
        prop::collection::vec(any_score(), 0..10),
        prop::collection::vec(any_score(), 0..10),
        prop::collection::vec(any_score(), 0..10),
        prop::sample::select(&[0u32, 1, 3, 6]),
        prop::sample::select(&[0u32, 2, 5, 9]),
    )
        .prop_map(|(v_scores, f_scores, e_scores, f_off, e_off)| {
            let vector = v_scores
                .iter()
                .enumerate()
                .map(|(i, s)| make_vector_result(i as u32, *s))
                .collect();
            let fts = f_scores
                .iter()
                .enumerate()
                .map(|(i, s)| make_fts_result(f_off + i as u32, *s))
                .collect();
            let exact = e_scores
                .iter()
                .enumerate()
                .map(|(i, s)| make_fts_result(e_off + i as u32, *s))
                .collect();
            (vector, fts, exact)
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// The full two-list contract in one sweep: the fused ids are exactly the
    /// union, every id carries the ranks and source scores of its positions,
    /// every score equals the RRF formula sum, and the output is sorted
    /// descending by that score.
    #[test]
    fn fusion_preserves_the_union_and_rank_bookkeeping(
        ((vector, fts), k) in (overlapping_pair(), any_k()),
    ) {
        let fused = rrf_fusion(&vector, &fts, k);
        prop_assert!(fused.windows(2).all(|w| w[0].rrf_score >= w[1].rrf_score));

        let union: std::collections::BTreeSet<u32> = vector
            .iter()
            .map(|r| r.id)
            .chain(fts.iter().map(|r| r.chunk_id))
            .collect();
        let fused_ids: std::collections::BTreeSet<u32> =
            fused.iter().map(|r| r.chunk_id).collect();
        prop_assert_eq!(union, fused_ids);

        for result in &fused {
            let vr = vector.iter().position(|r| r.id == result.chunk_id);
            let fr = fts.iter().position(|r| r.chunk_id == result.chunk_id);
            prop_assert_eq!(result.vector_rank, vr.map(|i| i + 1));
            prop_assert_eq!(result.fts_rank, fr.map(|i| i + 1));
            prop_assert_eq!(result.vector_score, vr.map(|i| vector[i].score));
            prop_assert_eq!(result.fts_score, fr.map(|i| fts[i].score));

            let mut expected = 0.0_f32;
            if let Some(i) = vr {
                expected += 1.0 / (k + i as f32 + 1.0);
            }
            if let Some(i) = fr {
                expected += 1.0 / (k + i as f32 + 1.0);
            }
            prop_assert!(
                (result.rrf_score - expected).abs() < 1e-6,
                "id {}: {} vs {expected}",
                result.chunk_id,
                result.rrf_score
            );
        }
    }

    /// RRF contributions strictly decrease with rank, so a single list fuses
    /// to itself in input order — the property ranking quality rests on.
    #[test]
    fn a_single_list_fuses_to_its_own_order(vector in prop::collection::vec(any_score(), 0..12), k in any_k()) {
        let vector: Vec<SearchResult> = vector
            .iter()
            .enumerate()
            .map(|(i, s)| make_vector_result(i as u32, *s))
            .collect();
        let fused = rrf_fusion(&vector, &[], k);
        let ids: Vec<u32> = fused.iter().map(|r| r.chunk_id).collect();
        prop_assert_eq!(ids, (0..vector.len() as u32).collect::<Vec<_>>());
    }

    /// Every contribution is at most 1/(k+1) and positive, so a fused score
    /// is bounded by the number of contributing lists.
    #[test]
    fn scores_stay_within_the_list_count_bound(
        ((vector, fts), k) in (overlapping_pair(), any_k()),
    ) {
        let fused = rrf_fusion(&vector, &fts, k);
        for result in &fused {
            prop_assert!(result.rrf_score > 0.0);
            prop_assert!(result.rrf_score <= 2.0 / (k + 1.0) + 1e-6);
        }
    }

    /// k is the flattening knob: a larger k shrinks the top-to-bottom spread
    /// of a single list (1/(k+1) - 1/(k+n) is monotone in k).
    #[test]
    fn larger_k_flattens_the_single_list_spread(
        (scores, k_lo_byte, k_gap_byte) in (
            prop::collection::vec(any_score(), 2..12),
            any::<u8>(),
            any::<u8>(),
        )
    ) {
        let k_lo = (k_lo_byte as f32) / 12.0 + 0.5;
        let k_hi = k_lo + (k_gap_byte as f32) / 12.0 + 0.5;
        let vector: Vec<SearchResult> = scores
            .iter()
            .enumerate()
            .map(|(i, s)| make_vector_result(i as u32, *s))
            .collect();
        let spread = |k: f32| {
            let fused = rrf_fusion(&vector, &[], k);
            fused[0].rrf_score - fused[fused.len() - 1].rrf_score
        };
        prop_assert!(spread(k_hi) <= spread(k_lo) + 1e-9);
    }

    /// Fusion is deterministic up to tie order: HashMap iteration order is
    /// not a contract, so compare chunk_id-sorted projections of two runs.
    #[test]
    fn fusion_is_deterministic_modulo_tie_order(
        ((vector, fts), k) in (overlapping_pair(), any_k()),
    ) {
        let project = |mut results: Vec<_>| {
            results.sort_by_key(|r: &super::FusedResult| r.chunk_id);
            results
                .into_iter()
                .map(|r| {
                    (
                        r.chunk_id,
                        r.rrf_score,
                        r.vector_rank,
                        r.fts_rank,
                        r.vector_score,
                        r.fts_score,
                    )
                })
                .collect::<Vec<_>>()
        };
        let first = project(rrf_fusion(&vector, &fts, k));
        let second = project(rrf_fusion(&vector, &fts, k));
        prop_assert_eq!(first, second);
    }

    /// The exact-boost variant over three lists: union, the three-way RRF
    /// formula, the fts_rank.or(exact_rank) merge and the averaged
    /// fts_score when both lexical sources hit the same id.
    #[test]
    fn three_way_fusion_follows_the_formula_and_merges_lexical_ranks(
        ((vector, fts, exact), (vector_k, fts_k, exact_k)) in (overlapping_triple(), (any_k(), any_k(), any_k())),
    ) {
        let fused = rrf_fusion_with_exact(&vector, &fts, &exact, vector_k, fts_k, exact_k);

        let union: std::collections::BTreeSet<u32> = vector
            .iter()
            .map(|r| r.id)
            .chain(fts.iter().map(|r| r.chunk_id))
            .chain(exact.iter().map(|r| r.chunk_id))
            .collect();
        let fused_ids: std::collections::BTreeSet<u32> =
            fused.iter().map(|r| r.chunk_id).collect();
        prop_assert_eq!(union, fused_ids);

        for result in &fused {
            let vr = vector.iter().position(|r| r.id == result.chunk_id);
            let fr = fts.iter().position(|r| r.chunk_id == result.chunk_id);
            let er = exact.iter().position(|r| r.chunk_id == result.chunk_id);
            prop_assert_eq!(result.vector_rank, vr.map(|i| i + 1));
            prop_assert_eq!(result.fts_rank, fr.map(|i| i + 1).or(er.map(|i| i + 1)));

            let mut expected = 0.0_f32;
            if let Some(i) = vr {
                expected += 1.0 / (vector_k + i as f32 + 1.0);
            }
            if let Some(i) = fr {
                expected += 1.0 / (fts_k + i as f32 + 1.0);
            }
            if let Some(i) = er {
                expected += 1.0 / (exact_k + i as f32 + 1.0);
            }
            prop_assert!((result.rrf_score - expected).abs() < 1e-6);

            match (fr, er) {
                (Some(i), Some(j)) => prop_assert!(
                    (result.fts_score.unwrap() - (fts[i].score + exact[j].score) / 2.0).abs()
                        < 1e-6
                ),
                (Some(i), None) => prop_assert_eq!(result.fts_score, Some(fts[i].score)),
                (None, Some(j)) => prop_assert_eq!(result.fts_score, Some(exact[j].score)),
                (None, None) => prop_assert_eq!(result.fts_score, None),
            }
        }
    }
}

/// The boost contract in its purest form: same rank, lower exact_k — the
/// exact-only id must outrank the fts-only id.
#[test]
fn exact_hits_boost_harder_than_plain_fts() {
    let fused = rrf_fusion_with_exact(
        &[],
        &[make_fts_result(1, 5.0)],
        &[make_fts_result(2, 5.0)],
        DEFAULT_RRF_K,
        DEFAULT_RRF_K,
        EXACT_MATCH_RRF_K,
    );
    assert_eq!(fused[0].chunk_id, 2);
    assert!(fused[0].rrf_score > fused[1].rrf_score);
}
