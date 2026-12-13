//! The shared index-state ladder ([`SymbolIndexer::classify`]) and the
//! open-time drift decision ([`drifted_symbol_languages`], todo #329) —
//! matrix-tested against a mock adapter so a state added or reordered in
//! one consumer can never drift away from the others (the observed
//! "ready beside a degraded index" class).

use super::*;

// A fully configurable adapter: every predicate the ladder composes is a
// field, so one struct drives the whole precedence matrix.
#[derive(Clone)]
struct MockIndexer {
    language: String,
    available: bool,
    applies: bool,
    install_pending: bool,
    has_index: bool,
    restore_pending: bool,
    matches_builder: bool,
    warnings: Vec<String>,
    stored_head: Option<String>,
}

impl MockIndexer {
    fn healthy() -> Self {
        Self {
            language: "csharp".to_string(),
            available: true,
            applies: true,
            install_pending: false,
            has_index: true,
            restore_pending: false,
            matches_builder: true,
            warnings: Vec::new(),
            stored_head: None,
        }
    }
}

impl SymbolIndexer for MockIndexer {
    fn language(&self) -> &str {
        &self.language
    }

    fn rebuild(&self, _: &Path, _: &Path, _: RebuildScope) -> Result<RebuildSummary> {
        unreachable!("the ladder tests never rebuild")
    }

    fn resolve_query(&self, _: &Path, _: &ImpactQuery) -> Result<KeyMatch> {
        unreachable!("the ladder tests never resolve")
    }

    fn find_references_for_key(&self, _: &Path, _: &str) -> Result<Vec<SymbolReference>> {
        unreachable!("the ladder tests never fetch references")
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn lookup_warnings(&self, _db_path: &Path, _canonical: &str) -> Vec<String> {
        Vec::new()
    }

    fn index_age(&self, _db_path: &Path) -> u64 {
        0
    }

    fn has_index(&self, _: &Path) -> bool {
        self.has_index
    }

    fn applies_to(&self, _: &Path) -> bool {
        self.applies
    }

    fn install_pending(&self, _: &Path) -> bool {
        self.install_pending
    }

    fn restore_pending(&self, _: &Path) -> bool {
        self.restore_pending
    }

    fn index_matches_builder(&self, _: &Path) -> bool {
        self.matches_builder
    }

    fn index_warnings(&self, _: &Path) -> Vec<String> {
        self.warnings.clone()
    }

    fn index_head_sha(&self, _: &Path) -> Option<String> {
        self.stored_head.clone()
    }
}

fn registry_with(indexer: MockIndexer) -> SymbolIndexerRegistry {
    SymbolIndexerRegistry {
        indexers: vec![Box::new(indexer)],
    }
}

#[test]
fn classify_ladder_precedence_matrix() {
    let cases: &[(&str, MockIndexer, SymbolIndexState)] = &[
        (
            "not applicable",
            MockIndexer {
                applies: false,
                ..MockIndexer::healthy()
            },
            SymbolIndexState::NotApplicable,
        ),
        (
            "install pending wins over everything below",
            MockIndexer {
                install_pending: true,
                has_index: false,
                ..MockIndexer::healthy()
            },
            SymbolIndexState::InstallPending,
        ),
        (
            "absent index",
            MockIndexer {
                has_index: false,
                ..MockIndexer::healthy()
            },
            SymbolIndexState::Absent,
        ),
        (
            "restore pending",
            MockIndexer {
                restore_pending: true,
                ..MockIndexer::healthy()
            },
            SymbolIndexState::RestorePending,
        ),
        (
            "builder mismatch reads stale",
            MockIndexer {
                matches_builder: false,
                ..MockIndexer::healthy()
            },
            SymbolIndexState::Stale,
        ),
        (
            "warnings read degraded",
            MockIndexer {
                warnings: vec!["x".into()],
                ..MockIndexer::healthy()
            },
            SymbolIndexState::Degraded,
        ),
        (
            "clean index reads ready",
            MockIndexer::healthy(),
            SymbolIndexState::Ready,
        ),
    ];
    for (name, indexer, expected) in cases {
        let registry = registry_with(indexer.clone());
        let state = registry
            .get("csharp")
            .unwrap()
            .classify(Path::new("/repo"), Path::new("/repo/.codesearch.db"));
        assert_eq!(state, *expected, "case '{name}'");
    }
}

#[test]
fn as_str_preserves_the_historical_wire_strings() {
    assert_eq!(SymbolIndexState::NotApplicable.as_str(), "not-applicable");
    assert_eq!(SymbolIndexState::InstallPending.as_str(), "install-pending");
    assert_eq!(SymbolIndexState::Absent.as_str(), "absent");
    assert_eq!(SymbolIndexState::RestorePending.as_str(), "restore-pending");
    assert_eq!(SymbolIndexState::Stale.as_str(), "stale");
    assert_eq!(SymbolIndexState::Degraded.as_str(), "degraded");
    assert_eq!(SymbolIndexState::Ready.as_str(), "ready");
}

#[test]
fn symbol_index_status_projects_the_shared_ladder() {
    let degraded = MockIndexer {
        warnings: vec!["x".into()],
        ..MockIndexer::healthy()
    };
    let registry = registry_with(degraded);
    let statuses = symbol_index_status(
        &registry,
        Path::new("/repo"),
        Path::new("/repo/.codesearch.db"),
    );
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, "degraded");
    assert!(!statuses[0].not_applicable);

    let registry = registry_with(MockIndexer {
        applies: false,
        ..MockIndexer::healthy()
    });
    let statuses = symbol_index_status(
        &registry,
        Path::new("/repo"),
        Path::new("/repo/.codesearch.db"),
    );
    assert_eq!(statuses[0].state, "not-applicable");
    assert!(statuses[0].not_applicable);
}

#[test]
fn drifted_languages_fire_only_on_a_proven_mismatch() {
    let cases: &[(&str, Option<&str>, Option<&str>, bool)] = &[
        (
            "stored differs from current",
            Some("aaa"),
            Some("bbb"),
            true,
        ),
        ("stored equals current", Some("aaa"), Some("aaa"), false),
        ("current unknown", Some("aaa"), None, false),
        ("no stored stamp", None, Some("bbb"), false),
    ];
    for (name, stored, current, expect_drift) in cases {
        let indexer = MockIndexer {
            stored_head: stored.map(str::to_string),
            ..MockIndexer::healthy()
        };
        let registry = registry_with(indexer);
        let drifted = drifted_symbol_languages(
            &registry,
            Path::new("/repo"),
            Path::new("/repo/.codesearch.db"),
            *current,
        );
        assert_eq!(
            drifted.is_empty(),
            !*expect_drift,
            "case '{name}': drifted={drifted:?}"
        );
        if *expect_drift {
            assert_eq!(drifted, vec!["csharp".to_string()]);
        }
    }
}

#[test]
fn drifted_languages_skip_non_applicable_and_absent_indexes() {
    let registry = registry_with(MockIndexer {
        applies: false,
        stored_head: Some("aaa".into()),
        ..MockIndexer::healthy()
    });
    assert!(drifted_symbol_languages(
        &registry,
        Path::new("/repo"),
        Path::new("/repo/.codesearch.db"),
        Some("bbb")
    )
    .is_empty());

    let registry = registry_with(MockIndexer {
        has_index: false,
        stored_head: Some("aaa".into()),
        ..MockIndexer::healthy()
    });
    assert!(drifted_symbol_languages(
        &registry,
        Path::new("/repo"),
        Path::new("/repo/.codesearch.db"),
        Some("bbb")
    )
    .is_empty());
}

#[test]
fn drifted_languages_skip_unavailable_helpers() {
    // A rebuild without a helper cannot converge, so its drift is not
    // actionable — the old inline loop polled installed_languages().
    let registry = registry_with(MockIndexer {
        available: false,
        stored_head: Some("aaa".into()),
        ..MockIndexer::healthy()
    });
    assert!(drifted_symbol_languages(
        &registry,
        Path::new("/repo"),
        Path::new("/repo/.codesearch.db"),
        Some("bbb")
    )
    .is_empty());
}
