//! Standard SCIP protobuf parsing.
//!
//! Parses `.scip` files emitted by Sourcegraph indexers such as
//! `scip-typescript` into the same `ScipIndex` shape the C# JSON parser
//! (`scip_parse.rs`) produces, so all downstream storage/resolution code is
//! reusable. Unlike the C# helper's custom JSON, this reads the canonical
//! SCIP protobuf wire format via the `scip` crate (rust-protobuf bindings).
//!
//! Wired into `SymbolIndexerRegistry` via `TypeScriptSymbolIndexer::rebuild()`
//! (`typescript.rs`), which calls `parse_scip_protobuf` on the raw `.scip`
//! bytes produced by `scip-typescript index`.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use protobuf::Message;
use scip::types::Index as ScipProtoIndex;

use crate::symbols::scip_parse::{DefPosition, ScipIndex, ScipReference};

/// Standard SCIP `SymbolRole` bitmask values (see `scip.proto`).
///
/// These mirror the `scip::types::SymbolRole` enum discriminants. scip-typescript
/// sets these on each occurrence so we can classify it as definition / call /
/// import / etc. NOTE: these are the *standard* protobuf values and intentionally
/// differ from the C# helper's custom JSON role encoding in `scip_parse::roles`
/// (`READ_ACCESS=2`, `IMPORT=64` there) — do not mix the two.
mod proto_roles {
    use scip::types::SymbolRole;
    pub const DEFINITION: i32 = SymbolRole::Definition as i32;
    pub const FORWARD_DEFINITION: i32 = SymbolRole::ForwardDefinition as i32;
    pub const IMPORT: i32 = SymbolRole::Import as i32;
    pub const WRITE_ACCESS: i32 = SymbolRole::WriteAccess as i32;
    pub const READ_ACCESS: i32 = SymbolRole::ReadAccess as i32;
}

/// Parse a SCIP protobuf byte slice (a `.scip` file's contents) into a
/// symbol → references map.
///
/// Line numbers in SCIP protobuf are 0-based; the returned `ScipReference`
/// lines are 1-based (matching the C# parser and the rest of the pipeline).
/// External symbol *information* (documentation etc.) is not needed here —
/// occurrences already carry the symbol string they reference, which is all
/// the reference map keys on.
pub fn parse_scip_protobuf(data: &[u8]) -> Result<ScipIndex> {
    Ok(parse_scip_protobuf_parts(data)?.0)
}

/// [`parse_scip_protobuf`] plus the definition positions: for every symbol
/// with at least one `definition` occurrence, the position of its FIRST
/// definition — the anchor a caller needs to re-query a live language
/// server at (LSP wants 0-based line + column, which the range carries but
/// the 1-based `ScipReference` shape drops). Duplicate definitions (a known
/// rust-analyzer output quirk) keep the first occurrence.
pub fn parse_scip_protobuf_parts(data: &[u8]) -> Result<(ScipIndex, HashMap<String, DefPosition>)> {
    let index =
        ScipProtoIndex::parse_from_bytes(data).context("Failed to parse SCIP protobuf index")?;

    let mut result: ScipIndex = HashMap::new();
    let mut def_positions: HashMap<String, DefPosition> = HashMap::new();

    for document in &index.documents {
        let rel_path = document.relative_path.as_str();
        if rel_path.is_empty() {
            continue;
        }

        for occurrence in &document.occurrences {
            let symbol = occurrence.symbol.as_str();
            if symbol.is_empty() {
                continue;
            }

            let Some((start_line, start_col, end_line, _end_col)) =
                decode_range_full(&occurrence.range)
            else {
                // Newer producers MAY set `typed_range` instead of the deprecated
                // `range` Vec; that path is not handled yet (TODO). Skip silently.
                continue;
            };

            let kind = role_to_kind(occurrence.symbol_roles);

            if kind == "definition" && !def_positions.contains_key(symbol) {
                def_positions.insert(
                    symbol.to_string(),
                    DefPosition {
                        file: PathBuf::from(rel_path),
                        // 0-based: the LSP `textDocument/references` position.
                        line: start_line - 1,
                        col: start_col,
                    },
                );
            }

            result
                .entry(symbol.to_string())
                .or_default()
                .push(ScipReference {
                    file: PathBuf::from(rel_path),
                    start_line,
                    end_line,
                    kind,
                });
        }
    }

    Ok((result, def_positions))
}

/// Decode a SCIP compact range (`repeated int32`) into
/// `(start_line, start_col, end_line, end_col)` — lines 1-based, columns
/// 0-based (the wire format is 0-based throughout; lines get +1 to match
/// the rest of the pipeline, columns stay raw for LSP use).
///
/// Encoding (0-based, half-open `[start, end)`):
/// - 3 elements `[startLine, startChar, endChar]` → single line.
/// - 4 elements `[startLine, startChar, endLine, endChar]` → possibly multi-line.
fn decode_range_full(range: &[i32]) -> Option<(u32, u32, u32, u32)> {
    match range.len() {
        3 => {
            let line = range[0];
            let col = range[1];
            if line < 0 || col < 0 {
                return None;
            }
            Some((
                (line + 1) as u32,
                col as u32,
                (line + 1) as u32,
                range[2] as u32,
            ))
        }
        4 => {
            let start_line = range[0];
            let end_line = range[2];
            if start_line < 0 || end_line < start_line || range[1] < 0 || range[3] < 0 {
                return None;
            }
            Some((
                (start_line + 1) as u32,
                range[1] as u32,
                (end_line + 1) as u32,
                range[3] as u32,
            ))
        }
        _ => None,
    }
}

/// Map a standard SCIP `SymbolRole` bitmask to a kind string.
///
/// Mirrors the priority used by the C# JSON parser (`scip_parse::role_to_kind`)
/// but uses the *standard* protobuf role values. Forward definitions count as
/// definitions; a bare read access is reported as `"call"` (function/property
/// usage) to match the existing convention.
fn role_to_kind(roles: i32) -> String {
    if roles & (proto_roles::DEFINITION | proto_roles::FORWARD_DEFINITION) != 0 {
        "definition".to_string()
    } else if roles & proto_roles::IMPORT != 0 {
        "import".to_string()
    } else if roles & proto_roles::WRITE_ACCESS != 0 {
        "write".to_string()
    } else if roles & proto_roles::READ_ACCESS != 0 {
        "call".to_string()
    } else {
        "reference".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scip::types::{Document, Index, Occurrence};

    fn occ(symbol: &str, range: Vec<i32>, roles: i32) -> Occurrence {
        let mut o = Occurrence::new();
        o.symbol = symbol.to_string();
        o.range = range;
        o.symbol_roles = roles;
        o
    }

    #[test]
    fn test_parse_scip_protobuf_defs_and_refs() {
        // `add` is defined once and called three times across two files.
        let sym = "typescript ts-sample add().";
        let mut doc_a = Document::new();
        doc_a.relative_path = "src/math.ts".to_string();
        doc_a
            .occurrences
            .push(occ(sym, vec![3, 0, 3, 10], proto_roles::DEFINITION));

        let mut doc_b = Document::new();
        doc_b.relative_path = "src/consumer.ts".to_string();
        doc_b
            .occurrences
            .push(occ(sym, vec![5, 0, 8], proto_roles::READ_ACCESS));
        doc_b
            .occurrences
            .push(occ(sym, vec![6, 4, 6, 12], proto_roles::READ_ACCESS));

        let mut doc_c = Document::new();
        doc_c.relative_path = "src/other.ts".to_string();
        doc_c
            .occurrences
            .push(occ(sym, vec![9, 10, 9, 18], proto_roles::READ_ACCESS));

        let mut index = Index::new();
        index.documents.push(doc_a);
        index.documents.push(doc_b);
        index.documents.push(doc_c);

        let bytes = index.write_to_bytes().expect("serialize index");
        let parsed = parse_scip_protobuf(&bytes).expect("parse index");

        let refs = parsed.get(sym).expect("symbol present");
        assert_eq!(refs.len(), 4, "1 definition + 3 call-sites");

        let defs: Vec<_> = refs.iter().filter(|r| r.kind == "definition").collect();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].file.to_str().unwrap(), "src/math.ts");
        assert_eq!(defs[0].start_line, 4, "0-based line 3 -> 1-based line 4");
        assert_eq!(defs[0].end_line, 4);

        let calls: Vec<_> = refs.iter().filter(|r| r.kind == "call").collect();
        assert_eq!(calls.len(), 3);
        let files: Vec<&str> = calls.iter().map(|r| r.file.to_str().unwrap()).collect();
        assert!(files.contains(&"src/consumer.ts"));
        assert!(files.contains(&"src/other.ts"));

        let (_, defpos) = parse_scip_protobuf_parts(&bytes).expect("parse with positions");
        let pos = defpos.get(sym).expect("definition position recorded");
        assert_eq!(pos.file.to_str().unwrap(), "src/math.ts");
        assert_eq!(pos.line, 3, "0-based, LSP-ready");
        assert_eq!(pos.col, 0, "start column from the 4-element range");

        // A symbol with NO definition occurrence gets no anchor.
        assert!(!defpos.contains_key("typescript ts-sample nonexistent()."));
    }

    #[test]
    fn test_parse_def_positions_first_definition_wins() {
        let sym = "rust-analyzer cargo probe 0.1.0 dup().";
        let mut doc = Document::new();
        doc.relative_path = "src/lib.rs".to_string();
        // Two definition occurrences (the known rust-analyzer duplicate
        // quirk) plus a call: the FIRST definition is the anchor.
        doc.occurrences
            .push(occ(sym, vec![9, 4, 9, 7], proto_roles::DEFINITION));
        doc.occurrences
            .push(occ(sym, vec![20, 8, 20, 11], proto_roles::DEFINITION));
        doc.occurrences
            .push(occ(sym, vec![30, 0, 30, 3], proto_roles::READ_ACCESS));

        let mut index = Index::new();
        index.documents.push(doc);
        let bytes = index.write_to_bytes().expect("serialize index");

        let (_, defpos) = parse_scip_protobuf_parts(&bytes).expect("parse");
        let pos = defpos.get(sym).expect("anchor present");
        assert_eq!(pos.line, 9, "first definition wins");
        assert_eq!(pos.col, 4);
    }

    #[test]
    fn test_decode_range_single_and_multi_line() {
        // 3-element single-line: [line 2, col 0, ..] -> line 3, col 0.
        assert_eq!(decode_range_full(&[2, 0, 5]), Some((3, 0, 3, 5)));
        // 4-element multi-line: [line 2, col 1, line 4, col 9] -> lines 3..5.
        assert_eq!(decode_range_full(&[2, 1, 4, 9]), Some((3, 1, 5, 9)));
        // 4-element same-line: [line 7, col 0, line 7, col 9] -> line 8.
        assert_eq!(decode_range_full(&[7, 0, 7, 9]), Some((8, 0, 8, 9)));
    }

    #[test]
    fn test_decode_range_rejects_bad() {
        assert_eq!(decode_range_full(&[]), None);
        assert_eq!(decode_range_full(&[1]), None);
        assert_eq!(decode_range_full(&[1, 2, 3, 4, 5]), None);
        // Negative line or column.
        assert_eq!(decode_range_full(&[-1, 0, 0]), None);
        assert_eq!(decode_range_full(&[1, -2, 3]), None);
        // end_line < start_line.
        assert_eq!(decode_range_full(&[5, 0, 2, 9]), None);
    }

    #[test]
    fn test_role_to_kind_priority() {
        assert_eq!(role_to_kind(proto_roles::DEFINITION), "definition");
        assert_eq!(role_to_kind(proto_roles::FORWARD_DEFINITION), "definition");
        assert_eq!(role_to_kind(proto_roles::IMPORT), "import");
        assert_eq!(role_to_kind(proto_roles::WRITE_ACCESS), "write");
        assert_eq!(role_to_kind(proto_roles::READ_ACCESS), "call");
        assert_eq!(role_to_kind(0), "reference");
        // Definition wins over read access when both set.
        assert_eq!(
            role_to_kind(proto_roles::DEFINITION | proto_roles::READ_ACCESS),
            "definition"
        );
    }

    #[test]
    fn test_parse_skips_empty_symbol_and_bad_range() {
        let mut doc = Document::new();
        doc.relative_path = "src/a.ts".to_string();
        // Empty symbol -> skipped.
        doc.occurrences
            .push(occ("", vec![1, 0], proto_roles::DEFINITION));
        // Bad range (1 element) -> skipped.
        doc.occurrences.push(occ("typescript x foo().", vec![1], 0));
        // Well-formed definition survives.
        doc.occurrences.push(occ(
            "typescript x bar().",
            vec![2, 0, 5],
            proto_roles::DEFINITION,
        ));

        let mut index = Index::new();
        index.documents.push(doc);
        let bytes = index.write_to_bytes().unwrap();

        let parsed = parse_scip_protobuf(&bytes).unwrap();
        assert_eq!(parsed.len(), 1, "only the well-formed occurrence survives");
        assert!(parsed.contains_key("typescript x bar()."));
    }

    #[test]
    fn test_parse_empty_bytes_returns_empty() {
        // Empty input parses as a default (empty) Index, yielding an empty map.
        let parsed = parse_scip_protobuf(&[]).expect("empty bytes are a valid empty index");
        assert!(parsed.is_empty());
    }

    #[test]
    fn test_parse_skips_document_with_empty_relative_path() {
        let mut doc = Document::new();
        doc.relative_path = String::new(); // no path -> document skipped
        doc.occurrences.push(occ(
            "typescript x ghost().",
            vec![1, 0],
            proto_roles::DEFINITION,
        ));

        let mut index = Index::new();
        index.documents.push(doc);
        let bytes = index.write_to_bytes().unwrap();

        let parsed = parse_scip_protobuf(&bytes).unwrap();
        assert!(
            parsed.is_empty(),
            "occurrences in path-less documents are dropped"
        );
    }
}
