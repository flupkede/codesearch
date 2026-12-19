//! DirectML adapter selection support: DXGI enumeration plus name-based
//! resolution for `CODESEARCH_DIRECTML_DEVICE`.

/// Enumerate the machine's DXGI adapters as `(index, description)` pairs.
/// Best-effort: a machine without DXGI (or a factory-creation failure)
/// yields an empty list, and name resolution then fails listing zero
/// candidates instead of guessing an adapter.
#[cfg(all(windows, feature = "directml"))]
pub fn enumerate_adapters() -> Vec<(i32, String)> {
    use windows::Win32::Graphics::Dxgi::CreateDXGIFactory1;
    use windows::Win32::Graphics::Dxgi::IDXGIFactory1;

    let mut adapters = Vec::new();
    // Safety: plain COM factory creation; no pointers escape the calls.
    let factory = match unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        Ok(factory) => factory,
        Err(_) => return adapters,
    };
    for index in 0.. {
        // Safety: reads the adapter's static description; the handle is
        // released at the end of the iteration.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            // DXGI_ERROR_NOT_FOUND: end of the adapter list.
            Err(_) => break,
        };
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(desc) => desc,
            Err(_) => break,
        };
        let name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .to_string();
        adapters.push((index as i32, name));
    }
    adapters
}

/// Resolve a `CODESEARCH_DIRECTML_DEVICE` name substring against the
/// enumerated adapters, returning the matching `(index, description)`.
/// Case-insensitive substring match; zero matches and ambiguity are errors
/// listing the candidates — never a silent pick.
// Gated like its only caller (embedder.rs's DirectML block) and its sibling
// above: without the gate the fn compiles on every platform/feature combo
// while nothing references it there, and -D dead_code turns CI red (the
// linux job never unifies the directml feature in).
#[cfg(all(windows, feature = "directml"))]
pub fn resolve_name(name: &str, adapters: &[(i32, String)]) -> anyhow::Result<(i32, String)> {
    let needle = name.to_lowercase();
    let matches: Vec<(i32, String)> = adapters
        .iter()
        .filter(|(_, desc)| desc.to_lowercase().contains(&needle))
        .cloned()
        .collect();
    let candidates = |pairs: &[(i32, String)]| {
        pairs
            .iter()
            .map(|(i, desc)| format!("{i}: {desc}"))
            .collect::<Vec<_>>()
            .join("; ")
    };
    match matches.as_slice() {
        [] => anyhow::bail!(
            "{}='{name}' matches no DXGI adapter (available: {})",
            crate::limits::DIRECTML_DEVICE_ENV,
            candidates(adapters)
        ),
        [only] => Ok(only.clone()),
        many => anyhow::bail!(
            "{}='{name}' matches {} DXGI adapters ({}); use a more specific substring",
            crate::limits::DIRECTML_DEVICE_ENV,
            many.len(),
            candidates(&matches)
        ),
    }
}

// Tests compile the fns above: same gate, or the module references fns that
// do not exist on this platform/feature combo (linux CI, core-only builds).
#[cfg(all(test, windows, feature = "directml"))]
#[path = "adapter_tests.rs"]
mod tests;
