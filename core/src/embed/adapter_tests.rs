use super::resolve_name;
use crate::limits::DIRECTML_DEVICE_ENV;

/// Hybrid-laptop shape: index order is whatever the driver enumerated this
/// boot, descriptions are real DXGI strings.
const ADAPTERS: &[(i32, &str)] = &[
    (0, "Intel(R) UHD Graphics 770"),
    (1, "NVIDIA GeForce RTX 3000 Ada Generation Laptop GPU"),
];

fn owned(pairs: &[(i32, &str)]) -> Vec<(i32, String)> {
    pairs.iter().map(|(i, d)| (*i, d.to_string())).collect()
}

/// Table-driven resolution: case-insensitive substring against the adapter
/// description, so a name pin survives DXGI re-ordering across boots.
#[test]
fn resolve_name_matches_substrings() {
    let adapters = owned(ADAPTERS);
    for (needle, expected_index) in [
        ("intel", 0),
        ("INTEL", 0),
        ("uhd", 0),
        ("nvidia", 1),
        ("rtx 3000", 1),
    ] {
        let (index, desc) = resolve_name(needle, &adapters)
            .unwrap_or_else(|e| panic!("'{needle}' must resolve: {e:#}"));
        assert_eq!(
            index, expected_index,
            "'{needle}' must hit index {expected_index}"
        );
        assert!(
            desc.to_lowercase().contains(&needle.to_lowercase()),
            "the resolved description must contain the needle"
        );
    }
}

#[test]
fn resolve_name_rejects_zero_and_ambiguous_matches() {
    let adapters = owned(ADAPTERS);
    let err = resolve_name("radeon", &adapters).unwrap_err().to_string();
    assert!(
        err.contains(DIRECTML_DEVICE_ENV) && err.contains("radeon"),
        "zero matches must name the env var and the value: {err}"
    );
    assert!(
        err.contains("Intel(R) UHD Graphics 770") && err.contains("NVIDIA"),
        "zero matches must list the available adapters: {err}"
    );

    let twin = vec![
        (0, "Intel(R) UHD Graphics 770".to_string()),
        (1, "Intel(R) UHD Graphics 770 (Secondary)".to_string()),
    ];
    let err = resolve_name("uhd", &twin).unwrap_err().to_string();
    assert!(
        err.contains("2") && err.contains("more specific"),
        "ambiguity must name the match count and the way out: {err}"
    );

    let err = resolve_name("uhd", &[]).unwrap_err().to_string();
    assert!(
        err.contains(DIRECTML_DEVICE_ENV),
        "an empty enumeration must still name the env var: {err}"
    );
}
