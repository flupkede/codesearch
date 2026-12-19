use super::*;
use crate::constants::{CHUNK_MAX_CHUNKS_PER_FILE, CHUNK_MINIFIED_LINE_CHARS};
use crate::file::Language;
use proptest::prelude::*;
use std::path::PathBuf;

/// One line of printable ASCII (no \n, no \r): braces, quotes and backslashes
/// included, so generated "code" exercises the extractors' text handling.
fn ascii_line() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<u8>().prop_map(|b| (b % 95 + 32) as char), 0..60)
        .prop_map(|chars| chars.into_iter().collect())
}

/// Line-soup source: 0..40 ASCII lines, never minified, so the real chunking
/// paths (tree-sitter, markdown, fallback) always run.
fn line_soup() -> impl Strategy<Value = String> {
    prop::collection::vec(ascii_line(), 0..40).prop_map(|lines| lines.join("\n"))
}

/// Any valid UTF-8: BOM, CRLF, control chars, astral-plane code points.
fn arbitrary_source() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => line_soup(),
        2 => any::<String>(),
        1 => Just(String::new()),
        1 => line_soup().prop_map(|s| format!("\u{feff}{s}")),
    ]
}

/// A (language, path) pair derived the way production derives it: from the
/// file name's extension.
fn any_language_and_path() -> impl Strategy<Value = (Language, PathBuf)> {
    prop::sample::select(&[
        "src/main.rs",
        "wwwroot/app.js",
        "scripts/run.py",
        "docs/guide.md",
        "scripts/deploy.sh",
        "lib/a.dart",
        "data/blob.unknownext",
    ])
    .prop_map(|name| {
        let path = PathBuf::from(name);
        (Language::from_path(&path), path)
    })
}

fn any_path() -> impl Strategy<Value = PathBuf> {
    prop_oneof![
        2 => Just(PathBuf::from("src/main.rs")),
        1 => Just(PathBuf::from("docs/guide.md")),
        1 => ascii_line().prop_map(PathBuf::from),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// The chunker must survive any input; on success the structural contract
    /// holds: 1-based ranges inside the file, hash consistency, the per-file
    /// chunk cap.
    #[test]
    fn chunking_arbitrary_content_never_panics_and_keeps_ranges_sane(
        ((language, path), content) in (any_language_and_path(), arbitrary_source()),
    ) {
        let mut chunker = SemanticChunker::new(100, 2000, 10);
        if let Ok(chunks) = chunker.chunk_semantic(language, &path, &content) {
            let total_lines = content.lines().count().max(1);
            // Backstop only: generated files stay far below the cap — the
            // guard itself is pinned by the example test
            // `file_exceeding_the_per_file_chunk_cap_is_skipped_whole`.
            prop_assert!(chunks.len() <= CHUNK_MAX_CHUNKS_PER_FILE);
            for chunk in &chunks {
                prop_assert!(chunk.start_line >= 1, "lines are 1-based");
                prop_assert!(chunk.start_line <= chunk.end_line, "start <= end");
                prop_assert!(chunk.end_line <= total_lines, "end stays inside the file");
                prop_assert_eq!(&chunk.hash, &Chunk::compute_hash(&chunk.content));
            }
        }
    }

    /// A file with any single line over the minified threshold is skipped
    /// whole (0 chunks), whatever the rest of the file looks like.
    #[test]
    fn a_single_oversized_line_skips_the_file_whole(
        ((language, path), content) in (any_language_and_path(), line_soup()),
    ) {
        let minified = format!("{content}\n{}\n", "x".repeat(CHUNK_MINIFIED_LINE_CHARS + 1));
        let mut chunker = SemanticChunker::new(100, 2000, 10);
        let chunks = chunker
            .chunk_semantic(language, &path, &minified)
            .expect("the minified guard returns before any parsing");
        prop_assert!(chunks.is_empty());
    }

    /// Chunking is a pure function of (language, path, content): two fresh
    /// chunkers produce identical output.
    #[test]
    fn chunking_the_same_source_twice_is_deterministic(
        ((language, path), content) in (any_language_and_path(), arbitrary_source()),
    ) {
        let project = |chunks: &[Chunk]| {
            chunks
                .iter()
                .map(|c| (c.start_line, c.end_line, c.kind, c.content.clone(), c.hash.clone()))
                .collect::<Vec<_>>()
        };
        let mut first = SemanticChunker::new(100, 2000, 10);
        let mut second = SemanticChunker::new(100, 2000, 10);
        if let (Ok(a), Ok(b)) = (
            first.chunk_semantic(language, &path, &content),
            second.chunk_semantic(Language::from_path(&path), &path, &content),
        ) {
            prop_assert_eq!(project(&a), project(&b));
        }
    }

    /// Every chunk's body is the source's own text, never invented: a
    /// verbatim substring, or a split piece after its synthetic
    /// `// [Part i/n]` header line. \r-free sources only — `str::lines()`
    /// consumes \r\n, so CRLF chunk bodies are legitimately not verbatim.
    #[test]
    fn chunk_content_is_a_substring_of_the_source(
        ((language, path), content) in (any_language_and_path(), line_soup()),
    ) {
        let mut chunker = SemanticChunker::new(40, 300, 5);
        if let Ok(chunks) = chunker.chunk_semantic(language, &path, &content) {
            for chunk in &chunks {
                let body = chunk
                    .content
                    .strip_prefix("// [Part ")
                    .and_then(|rest| rest.split_once('\n').map(|(_, tail)| tail))
                    .unwrap_or(chunk.content.as_str());
                prop_assert!(
                    content.contains(body),
                    "chunk body must be source text, got: {:?}",
                    body.chars().take(80).collect::<String>()
                );
            }
        }
    }

    /// The `Chunker` trait entry (language detected from the path) survives
    /// arbitrary paths and content without panicking.
    #[test]
    fn the_chunker_trait_survives_arbitrary_input(
        (path, content) in (any_path(), arbitrary_source()),
    ) {
        let chunker = SemanticChunker::new(100, 2000, 10);
        let dyn_chunker: &dyn Chunker = &chunker;
        let _ = dyn_chunker.chunk_file(&path, &content);
    }
}

/// Direct pin for the per-file cap guard: a file whose chunking exceeds
/// CHUNK_MAX_CHUNKS_PER_FILE is skipped whole — 0 chunks, never a truncated
/// set. The cap clause in the property above only backstops this.
#[test]
fn file_exceeding_the_per_file_chunk_cap_is_skipped_whole() {
    let content = "x\n".repeat(CHUNK_MAX_CHUNKS_PER_FILE + 1);
    let mut chunker = SemanticChunker::new(1, 1000, 0);
    let path = PathBuf::from("data/blob.unknownext");
    let chunks = chunker
        .chunk_semantic(Language::from_path(&path), &path, &content)
        .expect("the cap guard skips, never errors");
    assert!(chunks.is_empty());
}
