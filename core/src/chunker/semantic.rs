#![allow(dead_code)]

use super::{Chunk, ChunkKind, Chunker, DEFAULT_CONTEXT_LINES};
use crate::cache::normalize_path;
use crate::chunker::extractor::{get_extractor, LanguageExtractor};
use crate::chunker::parser::CodeParser;
use crate::file::Language;
use anyhow::Result;
use std::path::Path;
use tree_sitter::Node;

/// A file with any single line longer than [`crate::constants::
/// CHUNK_MINIFIED_LINE_CHARS`] is machine-generated minified/bundled output:
/// real source never has 20 KB on one line, vendored bundles always do.
fn looks_minified(content: &str) -> bool {
    content
        .lines()
        .any(|l| l.len() > crate::constants::CHUNK_MINIFIED_LINE_CHARS)
}

#[cfg(test)]
#[path = "semantic_range_tests.rs"]
mod range_tests;

/// Smart semantic chunker using tree-sitter and language-specific extractors
pub struct SemanticChunker {
    parser: CodeParser,
    max_chunk_lines: usize,
    max_chunk_chars: usize,
    overlap_lines: usize,
    context_lines: usize,
}

impl SemanticChunker {
    pub fn new(max_chunk_lines: usize, max_chunk_chars: usize, overlap_lines: usize) -> Self {
        Self {
            parser: CodeParser::new(),
            max_chunk_lines,
            max_chunk_chars,
            overlap_lines,
            context_lines: DEFAULT_CONTEXT_LINES,
        }
    }

    /// Set the number of context lines to extract before/after each chunk
    pub fn with_context_lines(mut self, lines: usize) -> Self {
        self.context_lines = lines;
        self
    }

    /// Chunk a file using semantic analysis, guarded against pathological
    /// input: minified/bundled single-line assets (content check — the
    /// filename suffix list cannot catch `pdf.worker.js`) and files that
    /// produce an absurd chunk count regardless of cause. Both skip the file
    /// whole (0 chunks): the manager tracks it so it is not reprocessed, and
    /// search never sees machine-generated noise.
    pub fn chunk_semantic(
        &mut self,
        language: Language,
        path: &Path,
        content: &str,
    ) -> Result<Vec<Chunk>> {
        if looks_minified(content) {
            tracing::debug!(
                "skipping minified/bundled file (single line > {} chars): {}",
                crate::constants::CHUNK_MINIFIED_LINE_CHARS,
                path.display()
            );
            return Ok(Vec::new());
        }
        let chunks = self.chunk_semantic_inner(language, path, content)?;
        if chunks.len() > crate::constants::CHUNK_MAX_CHUNKS_PER_FILE {
            tracing::warn!(
                "skipping file producing {} chunks (cap {}): {}",
                chunks.len(),
                crate::constants::CHUNK_MAX_CHUNKS_PER_FILE,
                path.display()
            );
            return Ok(Vec::new());
        }
        Ok(chunks)
    }

    /// Unguarded body of [`Self::chunk_semantic`].
    fn chunk_semantic_inner(
        &mut self,
        language: Language,
        path: &Path,
        content: &str,
    ) -> Result<Vec<Chunk>> {
        // Markdown/txt are chunked by heading section rather than by definition
        // node, so they take a dedicated path (no LanguageExtractor).
        if language == Language::Markdown {
            return self.chunk_markdown(path, content);
        }

        // Jupyter notebooks are chunked by extracting cells from the JSON
        // structure (no tree-sitter grammar for .ipynb).
        if language == Language::Jupyter {
            let chunks = super::jupyter::chunk_jupyter(path, content);
            return Ok(chunks);
        }

        // 1. Check if we have an extractor for this language
        let extractor = match get_extractor(language) {
            Some(ext) => ext,
            None => {
                // Fall back to simple chunking for unsupported languages.  The
                // line-windowed fallback ignores the char budget, so route its
                // output through split_oversized to enforce max_chunk_chars and
                // avoid pathological huge single chunks (e.g. minified one-line text).
                return Ok(self
                    .fallback_chunk(path, content)
                    .into_iter()
                    .flat_map(|c| self.split_oversized(c))
                    .collect());
            }
        };

        // 2. Parse the code
        let parsed = self.parser.parse(language, content)?;

        // 3. Visit AST and extract chunks
        let mut definition_chunks = Vec::new();
        let mut gap_tracker = GapTracker::new(content);

        let file_context = format!("File: {}", normalize_path(path));
        self.visit_node(
            parsed.root_node(),
            parsed.source().as_bytes(),
            &*extractor,
            &[file_context],
            &mut definition_chunks,
            &mut gap_tracker,
        );

        // 4. Extract gap chunks (code between definitions)
        let gap_chunks = gap_tracker.extract_gaps(path);

        // 5. Combine and sort all chunks by position
        let mut all_chunks = definition_chunks;
        all_chunks.extend(gap_chunks);
        all_chunks.sort_by_key(|c| c.start_line);

        // 6. Populate context windows (lines before/after each chunk)
        let source_lines: Vec<&str> = content.lines().collect();
        self.populate_context_windows(&mut all_chunks, &source_lines);

        // 7. Split oversized chunks
        let final_chunks = all_chunks
            .into_iter()
            .flat_map(|c| self.split_if_needed(c))
            .collect();

        Ok(final_chunks)
    }

    /// Chunk a Markdown/text file by heading section.
    ///
    /// Uses the tree-sitter-md *block* grammar: the document is a tree of nested
    /// `section` nodes (one per heading). Each chunk is a single heading plus its
    /// own prose/code, *excluding* nested subsections (which become their own
    /// chunks). Heading text is carried in the breadcrumb context so the embedding
    /// captures the section's place in the document (e.g. `File: x.md > Title >
    /// Subsection`). Leading document content (YAML front-matter, prose before the
    /// first heading) becomes a single preamble chunk. Oversized sections are
    /// char/line-bounded via `split_oversized`, and a file with no parseable
    /// structure falls back to the line-windowed chunker (also bounded).
    fn chunk_markdown(&mut self, path: &Path, content: &str) -> Result<Vec<Chunk>> {
        let bounded_fallback = |this: &Self| -> Vec<Chunk> {
            this.fallback_chunk(path, content)
                .into_iter()
                .flat_map(|c| this.split_oversized(c))
                .collect()
        };

        let parsed = match self.parser.parse(Language::Markdown, content) {
            Ok(p) => p,
            Err(_) => return Ok(bounded_fallback(self)),
        };

        let source = content.as_bytes();
        let path_str = normalize_path(path);
        let file_context = format!("File: {}", path_str);
        let root = parsed.root_node();

        let mut cursor = root.walk();
        let top: Vec<Node> = root.named_children(&mut cursor).collect();

        let mut chunks: Vec<Chunk> = Vec::new();

        // Leading non-section nodes (front-matter / prose before the first heading)
        // form a single preamble chunk.
        let mut preamble_end = 0;
        while preamble_end < top.len() && top[preamble_end].kind() != "section" {
            preamble_end += 1;
        }
        if preamble_end > 0 {
            let start_byte = top[0].start_byte();
            let end_byte = top[preamble_end - 1].end_byte();
            if let Some(chunk) = Self::md_chunk(
                source,
                start_byte,
                end_byte,
                top[0].start_position().row,
                std::slice::from_ref(&file_context),
                &path_str,
            ) {
                chunks.push(chunk);
            }
        }

        // Each top-level section (and, recursively, its subsections) becomes a chunk.
        for node in top.iter().filter(|n| n.kind() == "section") {
            self.emit_md_section(
                *node,
                source,
                &path_str,
                std::slice::from_ref(&file_context),
                &mut chunks,
            );
        }

        if chunks.is_empty() {
            return Ok(bounded_fallback(self));
        }

        let source_lines: Vec<&str> = content.lines().collect();
        self.populate_context_windows(&mut chunks, &source_lines);

        let final_chunks = chunks
            .into_iter()
            .flat_map(|c| self.split_oversized(c))
            .collect();
        Ok(final_chunks)
    }

    /// Emit a chunk for one `section` node (heading + direct content), then iterate
    /// into nested subsections with an extended breadcrumb.
    ///
    /// Uses an explicit stack to avoid deep recursion on pathological Markdown files.
    fn emit_md_section(
        &self,
        root_section: Node,
        source: &[u8],
        path_str: &str,
        root_context: &[String],
        chunks: &mut Vec<Chunk>,
    ) {
        let mut stack: Vec<(Node, Vec<String>)> = vec![(root_section, root_context.to_vec())];

        while let Some((section, context_stack)) = stack.pop() {
            let mut cursor = section.walk();
            let children: Vec<Node> = section.named_children(&mut cursor).collect();

            // Heading text (if the section opens with one) extends the breadcrumb.
            let heading_text = children
                .first()
                .filter(|c| Self::md_is_heading(c.kind()))
                .map(|h| Self::md_heading_text(*h, source))
                .unwrap_or_default();

            let mut new_context = context_stack;
            if !heading_text.is_empty() {
                new_context.push(heading_text);
            }

            // Direct content = section start .. first nested subsection (exclusive).
            let first_sub = children.iter().find(|c| c.kind() == "section");
            let end_byte = first_sub.map_or_else(|| section.end_byte(), |s| s.start_byte());
            if let Some(chunk) = Self::md_chunk(
                source,
                section.start_byte(),
                end_byte,
                section.start_position().row,
                &new_context,
                path_str,
            ) {
                chunks.push(chunk);
            }

            // Push child sections in reverse so leftmost is processed first
            let sub_sections: Vec<Node> = children
                .iter()
                .filter(|c| c.kind() == "section")
                .copied()
                .collect();
            for child in sub_sections.into_iter().rev() {
                stack.push((child, new_context.clone()));
            }
        }
    }

    /// Build a Markdown chunk from a byte range, or None if it is blank.
    /// `start_row` is the 0-based tree-sitter row of the range start; the
    /// chunk surfaces it as a 1-based editor line.
    fn md_chunk(
        source: &[u8],
        start_byte: usize,
        end_byte: usize,
        start_row: usize,
        context: &[String],
        path_str: &str,
    ) -> Option<Chunk> {
        let text = std::str::from_utf8(source.get(start_byte..end_byte)?).ok()?;
        if text.trim().is_empty() {
            return None;
        }
        let line_count = text.lines().count().max(1);
        let mut chunk = Chunk::new(
            text.to_string(),
            start_row + 1,
            start_row + line_count,
            ChunkKind::Block,
            path_str.to_string(),
        );
        chunk.context = context.to_vec();
        Some(chunk)
    }

    /// True if a node kind is a Markdown heading.
    fn md_is_heading(kind: &str) -> bool {
        kind == "atx_heading" || kind == "setext_heading"
    }

    /// Extract clean heading text (no `#` markers / underline).
    fn md_heading_text(node: Node, source: &[u8]) -> String {
        // atx_heading exposes the text via the `heading_content` field.
        if let Some(inline) = node.child_by_field_name("heading_content") {
            if let Ok(t) = inline.utf8_text(source) {
                return t.trim().to_string();
            }
        }
        // Fallback (e.g. setext_heading): first line, stripped of '#'.
        node.utf8_text(source)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('#')
            .trim()
            .to_string()
    }

    /// Populate context_prev and context_next for each chunk
    fn populate_context_windows(&self, chunks: &mut [Chunk], source_lines: &[&str]) {
        let total_lines = source_lines.len();

        for chunk in chunks.iter_mut() {
            // Extract context_prev (N lines before start_line). Chunk lines
            // are 1-based; the slice needs the 0-based row before the chunk.
            if chunk.start_line > 1 && self.context_lines > 0 {
                let prev_end = chunk.start_line - 1;
                let prev_start = prev_end.saturating_sub(self.context_lines);
                if prev_start < prev_end && prev_end <= total_lines {
                    let prev_lines = &source_lines[prev_start..prev_end];
                    let prev_content = prev_lines.join("\n");
                    if !prev_content.trim().is_empty() {
                        chunk.context_prev = Some(prev_content);
                    }
                }
            }

            // Extract context_next (N lines after end_line)
            if chunk.end_line < total_lines && self.context_lines > 0 {
                let next_start = chunk.end_line;
                let next_end = (chunk.end_line + self.context_lines).min(total_lines);
                if next_start < next_end {
                    let next_lines = &source_lines[next_start..next_end];
                    let next_content = next_lines.join("\n");
                    if !next_content.trim().is_empty() {
                        chunk.context_next = Some(next_content);
                    }
                }
            }
        }
    }

    /// Iterative DFS visit of AST nodes to extract chunks.
    ///
    /// Uses an explicit `Vec` stack instead of recursion to avoid stack overflow
    /// on pathological tree-sitter ASTs. The C++ grammar, for example, represents
    /// gperf-generated `NameAndGlyph wordlist[N]` as a chain of `comma_expression`
    /// nodes with depth = N, producing AST depths of 15 000+ on real-world files.
    fn visit_node(
        &self,
        root: Node,
        source: &[u8],
        extractor: &dyn LanguageExtractor,
        root_context: &[String],
        chunks: &mut Vec<Chunk>,
        gap_tracker: &mut GapTracker,
    ) {
        // Each stack entry carries the node and the context breadcrumb to use for
        // that subtree.  The Vec is owned so the stack never borrows into itself.
        let mut stack: Vec<(Node, Vec<String>)> = vec![(root, root_context.to_vec())];

        while let Some((node, context_stack)) = stack.pop() {
            let is_definition = extractor.definition_types().contains(&node.kind());

            if is_definition {
                // Mark this range as covered (not a gap)
                gap_tracker.mark_covered(node.start_position().row, node.end_position().row);

                // Also mark preceding doc comments and attributes as covered
                // (they belong to this definition, not to a gap)
                let mut prev = node.prev_named_sibling();
                while let Some(sibling) = prev {
                    let sib_kind = sibling.kind();
                    if sib_kind == "line_comment"
                        || sib_kind == "block_comment"
                        || sib_kind == "attribute_item"
                        || sib_kind == "attribute"
                        || sib_kind == "decorator"
                    {
                        if let Ok(text) = sibling.utf8_text(source) {
                            let text = text.trim();
                            // Only mark doc comments (///, //!, /**, /*!), attributes (#[...]),
                            // and decorators (@...) as covered — not regular comments
                            if text.starts_with("///")
                                || text.starts_with("//!")
                                || text.starts_with("/**")
                                || text.starts_with("/*!")
                                || text.starts_with("#[")
                                || text.starts_with("@")
                            {
                                gap_tracker.mark_covered(
                                    sibling.start_position().row,
                                    sibling.end_position().row,
                                );
                                prev = sibling.prev_named_sibling();
                                continue;
                            }
                        }
                        break;
                    }
                    break;
                }

                // Extract metadata using the language extractor
                let kind = extractor.classify(node);
                let name = extractor.extract_name(node, source);
                let signature = extractor.extract_signature(node, source);
                let docstring = extractor.extract_docstring(node, source);

                // Build label for context breadcrumb
                let label = extractor
                    .build_label(node, source)
                    .or_else(|| name.as_ref().map(|n| format!("{:?}: {}", kind, n)))
                    .unwrap_or_else(|| format!("{:?}", kind));

                // Build new context stack
                let mut new_context = context_stack;
                new_context.push(label);

                // Extract content (without docstring if we have it separate)
                let content = match node.utf8_text(source) {
                    Ok(text) => text.to_string(),
                    Err(_) => continue, // Skip if we can't extract text
                };

                // Create chunk
                let path_str = new_context
                    .first()
                    .map(|s| s.strip_prefix("File: ").unwrap_or(s))
                    .unwrap_or("")
                    .to_string();

                let mut chunk = Chunk::new(
                    content,
                    // Chunks surface 1-based editor lines (same convention
                    // as the SCIP position index and find_impact position
                    // queries); tree-sitter rows are 0-based.
                    node.start_position().row + 1,
                    node.end_position().row + 1, // tree-sitter uses 0-based, we use line count
                    kind,
                    path_str,
                );
                chunk.context = new_context.clone();
                chunk.signature = signature;
                chunk.docstring = docstring;

                chunks.push(chunk);

                // Push children in reverse order so leftmost is processed first
                let mut cursor = node.walk();
                let children: Vec<Node> = node.named_children(&mut cursor).collect();
                for child in children.into_iter().rev() {
                    stack.push((child, new_context.clone()));
                }
            } else {
                // Not a definition — visit children with the same context
                let mut cursor = node.walk();
                let children: Vec<Node> = node.named_children(&mut cursor).collect();
                for child in children.into_iter().rev() {
                    stack.push((child, context_stack.clone()));
                }
            }
        }
    }

    /// Fallback chunking for unsupported languages
    fn fallback_chunk(&self, path: &Path, content: &str) -> Vec<Chunk> {
        let lines: Vec<&str> = content.lines().collect();
        let mut chunks = Vec::new();
        let stride = (self.max_chunk_lines - self.overlap_lines).max(1);

        let path_str = normalize_path(path);
        let context = vec![format!("File: {}", path_str)];

        let mut i = 0;
        while i < lines.len() {
            let end = (i + self.max_chunk_lines).min(lines.len());
            let chunk_lines = &lines[i..end];

            if !chunk_lines.is_empty() {
                let content = chunk_lines.join("\n");
                // i is a 0-based line index; chunks surface 1-based lines.
                let mut chunk = Chunk::new(content, i + 1, end, ChunkKind::Block, path_str.clone());
                chunk.context = context.clone();
                chunks.push(chunk);
            }

            i += stride;
        }

        chunks
    }

    /// Char- *and* line-aware splitter for unstructured text (Markdown/txt and the
    /// generic fallback). Unlike `split_if_needed`, which windows purely by line
    /// count, this also enforces `max_chunk_chars`: a single physical line longer
    /// than the char budget is hard-split on UTF-8 boundaries. This is what keeps
    /// scraped HTML/markdown — which can be one 80 KB line — from producing a single
    /// enormous chunk. The structured code path keeps using `split_if_needed`, so
    /// code chunking is unchanged.
    fn split_oversized(&self, chunk: Chunk) -> Vec<Chunk> {
        if chunk.line_count() <= self.max_chunk_lines && chunk.size_bytes() <= self.max_chunk_chars
        {
            return vec![chunk];
        }

        // 1. Expand into "units": one per line, but any line over the char budget is
        //    fragmented on char boundaries so no single unit exceeds max_chunk_chars.
        let mut units: Vec<(String, usize)> = Vec::new();
        for (line_index, line) in chunk.content.lines().enumerate() {
            if line.len() <= self.max_chunk_chars {
                units.push((line.to_string(), line_index));
                continue;
            }
            let mut frag = String::new();
            for ch in line.chars() {
                if !frag.is_empty() && frag.len() + ch.len_utf8() > self.max_chunk_chars {
                    units.push((std::mem::take(&mut frag), line_index));
                }
                frag.push(ch);
            }
            if !frag.is_empty() {
                units.push((frag, line_index));
            }
        }

        if units.is_empty() {
            return vec![chunk];
        }

        // 2. Greedily window units, bounded by both max_chunk_lines and
        //    max_chunk_chars. Windows advance without overlap (context_prev/next
        //    already supply surrounding lines), so no content is duplicated.
        let mut out: Vec<Chunk> = Vec::new();
        let mut i = 0;
        let mut split_index = 0;
        while i < units.len() {
            let mut j = i;
            let mut char_count = 0usize;
            while j < units.len()
                && (j - i) < self.max_chunk_lines
                && (j == i || char_count + units[j].0.len() < self.max_chunk_chars)
            {
                char_count += units[j].0.len() + 1;
                j += 1;
            }
            let end = if j > i { j } else { i + 1 };

            let mut content = units[i].0.clone();
            for index in (i + 1)..end {
                if units[index].1 != units[index - 1].1 {
                    content.push('\n');
                }
                content.push_str(&units[index].0);
            }
            let mut piece = Chunk::new(
                content,
                chunk.start_line + units[i].1,
                chunk.start_line + units[end - 1].1,
                chunk.kind,
                chunk.path.clone(),
            );
            piece.context = chunk.context.clone();
            piece.signature = chunk.signature.clone();
            // Parity with split_if_needed: only the first piece keeps the
            // docstring (delegated code chunks must not lose it entirely).
            piece.docstring = if split_index == 0 {
                chunk.docstring.clone()
            } else {
                None
            };
            piece.is_complete = false;
            piece.split_index = Some(split_index);
            out.push(piece);

            split_index += 1;
            i = end;
        }

        // A single resulting piece means no real split happened — keep it whole.
        if out.len() == 1 {
            out[0].is_complete = true;
            out[0].split_index = None;
        }

        out
    }

    /// Split a chunk if it exceeds size limits
    fn split_if_needed(&self, chunk: Chunk) -> Vec<Chunk> {
        let line_count = chunk.line_count();
        let char_count = chunk.size_bytes();

        // Check if splitting is needed
        if line_count <= self.max_chunk_lines && char_count <= self.max_chunk_chars {
            return vec![chunk];
        }

        // A single physical line can exceed the char budget (generated code,
        // minified bundles, embedded blobs). Windowing by lines cannot shrink
        // below one line, so those windows stay megabyte-sized — observed in
        // production as 12k chunks >100 KB (max 1.1 MB) making up 97% of a
        // 3.2 GB index. Delegate to the char-aware unit path, which fragments
        // oversized lines on UTF-8 boundaries.
        if chunk
            .content
            .lines()
            .any(|line| line.len() > self.max_chunk_chars)
        {
            return self.split_oversized(chunk);
        }

        // Need to split
        let lines: Vec<&str> = chunk.content.lines().collect();
        let mut split_chunks = Vec::new();
        let stride = (self.max_chunk_lines - self.overlap_lines).max(1);

        let mut i = 0;
        let mut split_index = 0;

        while i < lines.len() {
            let end = (i + self.max_chunk_lines).min(lines.len());
            let chunk_lines = &lines[i..end];

            if !chunk_lines.is_empty() {
                let content = chunk_lines.join("\n");
                let mut split_chunk = Chunk::new(
                    content,
                    chunk.start_line + i,
                    chunk.start_line + end - 1,
                    chunk.kind,
                    chunk.path.clone(),
                );

                // Preserve metadata
                split_chunk.context = chunk.context.clone();
                split_chunk.signature = chunk.signature.clone();
                split_chunk.docstring = if split_index == 0 {
                    chunk.docstring.clone() // Only first chunk gets docstring
                } else {
                    None
                };
                split_chunk.is_complete = false;
                split_chunk.split_index = Some(split_index);

                split_chunks.push(split_chunk);
                split_index += 1;
            }

            i += stride;
        }

        // Add header to split chunks to indicate they're partial
        let total_parts = split_chunks.len();
        for chunk in &mut split_chunks {
            if let Some(idx) = chunk.split_index {
                // The header must stay one line: a multi-line signature
                // (real code splits params across lines, garbage input
                // embeds raw newlines) would leak non-source text into
                // the chunk body, breaking the content-is-source contract.
                let signature = chunk
                    .signature
                    .as_deref()
                    .unwrap_or("(continued)")
                    .lines()
                    .collect::<Vec<_>>()
                    .join(" ");
                let header = format!("// [Part {}/{}] {}\n", idx + 1, total_parts, signature);
                chunk.content = header + &chunk.content;
            }
        }

        split_chunks
    }
}

impl Chunker for SemanticChunker {
    fn chunk_file(&self, path: &Path, content: &str) -> Result<Vec<Chunk>> {
        // Detect language from path
        let language = Language::from_path(path);

        // Can't use &mut self in trait method, so we need a workaround
        // Create a temporary parser for this call
        let mut temp_chunker = SemanticChunker::new(
            self.max_chunk_lines,
            self.max_chunk_chars,
            self.overlap_lines,
        );

        temp_chunker.chunk_semantic(language, path, content)
    }
}

/// Helper to track gaps (code between definitions)
struct GapTracker<'a> {
    #[allow(dead_code)]
    content: &'a str,
    lines: Vec<&'a str>,
    covered: Vec<bool>, // covered[i] = true if line i is part of a definition
}

impl<'a> GapTracker<'a> {
    fn new(content: &'a str) -> Self {
        let lines: Vec<&str> = content.lines().collect();
        let covered = vec![false; lines.len()];

        Self {
            content,
            lines,
            covered,
        }
    }

    /// Mark a range of lines as covered by a definition
    fn mark_covered(&mut self, start_line: usize, end_line: usize) {
        for i in start_line..=end_line.min(self.covered.len().saturating_sub(1)) {
            if i < self.covered.len() {
                self.covered[i] = true;
            }
        }
    }

    /// Extract gap chunks (uncovered regions)
    fn extract_gaps(&self, path: &Path) -> Vec<Chunk> {
        let mut gaps = Vec::new();
        let path_str = normalize_path(path);
        let context = vec![format!("File: {}", path_str)];

        let mut gap_start: Option<usize> = None;

        for (i, &is_covered) in self.covered.iter().enumerate() {
            if !is_covered {
                // Start or continue a gap
                if gap_start.is_none() {
                    gap_start = Some(i);
                }
            } else {
                // End of gap
                if let Some(start) = gap_start {
                    // Extract gap content
                    let gap_lines = &self.lines[start..i];
                    let gap_content = gap_lines.join("\n");

                    // Only create chunk if gap is not empty/whitespace
                    if !gap_content.trim().is_empty() {
                        let kind = Self::classify_gap(&gap_content);
                        let line_count = i - start;
                        // start/i are 0-based slice bounds; chunks surface
                        // 1-based lines (i is the 1-based inclusive end).
                        let mut chunk =
                            Chunk::new(gap_content, start + 1, i, kind, path_str.clone());
                        chunk.context = context.clone();
                        chunk.signature = Some(Self::gap_signature(kind, line_count));
                        gaps.push(chunk);
                    }

                    gap_start = None;
                }
            }
        }

        // Handle final gap (if file ends with gap)
        if let Some(start) = gap_start {
            let gap_lines = &self.lines[start..];
            let gap_content = gap_lines.join("\n");

            if !gap_content.trim().is_empty() {
                let kind = Self::classify_gap(&gap_content);
                let line_count = self.lines.len() - start;
                let mut chunk = Chunk::new(
                    gap_content,
                    start + 1,
                    self.lines.len(),
                    kind,
                    path_str.clone(),
                );
                chunk.context = context.clone();
                chunk.signature = Some(Self::gap_signature(kind, line_count));
                gaps.push(chunk);
            }
        }

        gaps
    }

    /// Generate a descriptive signature for a gap chunk
    fn gap_signature(kind: ChunkKind, line_count: usize) -> String {
        match kind {
            ChunkKind::Imports => format!("imports ({} lines)", line_count),
            ChunkKind::ModuleDocs => format!("module docs ({} lines)", line_count),
            ChunkKind::Comment => format!("comment block ({} lines)", line_count),
            _ => format!("block ({} lines)", line_count),
        }
    }

    /// Classify what kind of gap this is
    fn classify_gap(content: &str) -> ChunkKind {
        let trimmed = content.trim();
        let total_lines = trimmed.lines().count();

        // Check if it's mostly imports
        let import_count = trimmed
            .lines()
            .filter(|line| {
                let line = line.trim();
                line.starts_with("import ")
                    || line.starts_with("from ")
                    || line.starts_with("use ")
                    || line.starts_with("using ")
                    || line.starts_with("#include")
            })
            .count();

        if total_lines > 0 && import_count > total_lines / 2 {
            return ChunkKind::Imports;
        }

        // Check if it's module-level docs
        if trimmed.starts_with("//!") || trimmed.starts_with("/*!") {
            return ChunkKind::ModuleDocs;
        }

        // Check if it's mostly comments (single-line or block)
        let comment_count = trimmed
            .lines()
            .filter(|line| {
                let line = line.trim();
                line.starts_with("//")
                    || line.starts_with("/*")
                    || line.starts_with("*")
                    || line.starts_with("#")  // Python/Shell comments
                    || line.is_empty() // Blank lines within comment blocks
            })
            .count();

        if total_lines > 0 && comment_count > total_lines / 2 {
            return ChunkKind::Comment;
        }

        ChunkKind::Block
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semantic_chunker_creation() {
        let chunker = SemanticChunker::new(100, 2000, 10);
        assert_eq!(chunker.max_chunk_lines, 100);
        assert_eq!(chunker.max_chunk_chars, 2000);
        assert_eq!(chunker.overlap_lines, 10);
    }

    #[test]
    fn test_chunk_rust_code() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);

        let rust_code = r#"
/// This is a doc comment
fn hello_world() {
    println!("Hello, world!");
}

fn add(a: i32, b: i32) -> i32 {
    a + b
}

struct Point {
    x: f64,
    y: f64,
}
"#;

        let path = Path::new("test.rs");
        let chunks = chunker
            .chunk_semantic(Language::Rust, path, rust_code)
            .unwrap();

        // Should have at least 3 definition chunks (2 functions + 1 struct)
        assert!(
            chunks.len() >= 3,
            "Expected at least 3 chunks, got {}",
            chunks.len()
        );

        // Check that we have function chunks
        let function_chunks: Vec<_> = chunks
            .iter()
            .filter(|c| c.kind == ChunkKind::Function)
            .collect();
        assert!(
            function_chunks.len() >= 2,
            "Expected at least 2 function chunks"
        );

        // Check that first function has signature
        let hello_chunk = function_chunks
            .iter()
            .find(|c| c.content.contains("hello_world"));
        assert!(hello_chunk.is_some(), "Should find hello_world function");

        if let Some(chunk) = hello_chunk {
            assert!(chunk.signature.is_some(), "Should have signature");
            assert!(chunk.signature.as_ref().unwrap().contains("fn hello_world"));
        }
    }

    #[test]
    fn test_chunk_python_code() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);

        let python_code = r#"
def hello():
    """Say hello"""
    print("Hello!")

class Calculator:
    """A simple calculator"""

    def add(self, a, b):
        """Add two numbers"""
        return a + b
"#;

        let path = Path::new("test.py");
        let chunks = chunker
            .chunk_semantic(Language::Python, path, python_code)
            .unwrap();

        // Should have at least 2 chunks (function + class)
        assert!(chunks.len() >= 2, "Expected at least 2 chunks");

        // Check for docstrings
        let chunks_with_docs: Vec<_> = chunks.iter().filter(|c| c.docstring.is_some()).collect();
        assert!(
            !chunks_with_docs.is_empty(),
            "Should have chunks with docstrings"
        );
    }

    #[test]
    fn test_chunk_markdown_sections() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);

        let md = "---\nsource: dam_help\ntitle: E-mail ordering\nurl: https://help.example.com/x\npath: dam_help/Ordering/EmailOrd\n---\n\n# E-mail ordering\n\nIntro paragraph about ordering.\n\n## Configure SMTP\n\nSteps to configure the mail server.\n\n## Troubleshooting\n\nFinal section text about errors.\n";

        let path = Path::new("EmailOrd.md");
        let chunks = chunker
            .chunk_semantic(Language::Markdown, path, md)
            .unwrap();

        // Preamble (front-matter) + h1 intro + 2 h2 sections = at least 4 chunks.
        assert!(
            chunks.len() >= 4,
            "Expected >=4 section chunks, got {}",
            chunks.len()
        );

        // No chunk should span the whole page: the "Configure SMTP" body and the
        // "Troubleshooting" body must live in *different* chunks.
        let smtp = chunks
            .iter()
            .find(|c| c.content.contains("Steps to configure"))
            .expect("should have a Configure SMTP chunk");
        assert!(
            !smtp.content.contains("Final section text"),
            "sections must not be merged into a whole-page block"
        );

        // Breadcrumb context must carry the heading path (document title + section).
        assert!(smtp.context.iter().any(|c| c.contains("E-mail ordering")));
        assert!(smtp.context.iter().any(|c| c.contains("Configure SMTP")));

        // Every chunk stays within the char budget.
        assert!(chunks.iter().all(|c| c.content.len() <= 2000));
    }

    #[test]
    fn test_chunk_markdown_nested_breadcrumb() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);
        let md = "# Top\n\nlead\n\n## Middle\n\nmid body\n\n### Deep\n\ndeep body here\n";
        let chunks = chunker
            .chunk_semantic(Language::Markdown, Path::new("n.md"), md)
            .unwrap();

        let deep = chunks
            .iter()
            .find(|c| c.content.contains("deep body here"))
            .expect("should find deep section");
        // File > Top > Middle > Deep
        assert!(deep.context.iter().any(|c| c.contains("Top")));
        assert!(deep.context.iter().any(|c| c.contains("Middle")));
        assert!(deep.context.iter().any(|c| c.contains("Deep")));
        // The deep chunk must not contain its ancestors' bodies.
        assert!(!deep.content.contains("mid body"));
        assert!(!deep.content.contains("lead"));
    }

    #[test]
    fn test_chunk_markdown_oversized_section_split() {
        let mut chunker = SemanticChunker::new(100, 200, 5);
        let big_body = (0..50)
            .map(|i| format!("line of section body number {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let md = format!("# Heading\n\n{}\n", big_body);

        let chunks = chunker
            .chunk_semantic(Language::Markdown, Path::new("big.md"), &md)
            .unwrap();

        // A single >200-char section must be split into multiple bounded parts.
        assert!(chunks.len() > 1, "oversized section should be split");
        assert!(chunks.iter().any(|c| !c.is_complete));
    }

    #[test]
    fn test_chunk_markdown_hard_splits_long_line() {
        // Mirrors real-world scraped docs: a section whose body is ONE huge line
        // (no internal newlines). Line-based splitting can't bound this; the
        // char-aware splitter must.
        let mut chunker = SemanticChunker::new(100, 500, 10);
        let long_line = "word ".repeat(2000); // ~10_000 chars, single line
        let md = format!("# Title\n\n{}\n", long_line);

        let chunks = chunker
            .chunk_semantic(Language::Markdown, Path::new("huge.md"), &md)
            .unwrap();

        assert!(chunks.len() > 1, "a single 10KB line must be hard-split");
        assert!(
            chunks.iter().all(|c| c.content.len() <= 500),
            "every piece must respect the char budget; got max {}",
            chunks.iter().map(|c| c.content.len()).max().unwrap_or(0)
        );
    }

    #[test]
    fn test_chunk_markdown_no_headings_falls_back() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);
        let md = "Just some plain text\nwith a few lines\nand no headings at all.\n";
        let chunks = chunker
            .chunk_semantic(Language::Markdown, Path::new("plain.txt"), md)
            .unwrap();

        assert!(!chunks.is_empty());
        // All content is preserved across chunks.
        let joined: String = chunks.iter().map(|c| c.content.clone()).collect();
        assert!(joined.contains("plain text"));
        assert!(joined.contains("no headings"));
    }

    #[test]
    fn test_chunk_unsupported_language() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);

        let content =
            "Some random text file\nWith multiple lines\nThat should be chunked\nAs fallback";
        let path = Path::new("test.txt");

        let chunks = chunker
            .chunk_semantic(Language::Unknown, path, content)
            .unwrap();

        // Should use fallback chunking
        assert!(!chunks.is_empty());
        assert!(chunks.iter().all(|c| c.kind == ChunkKind::Block));
    }

    #[test]
    fn test_dart_semantic_chunking() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);
        let content = r#"
int topLevel() => 1;

class Greeter {
  String greet() => "hi";
}

mixin Walker {
  void walk() {}
}
"#;
        let chunks = chunker
            .chunk_semantic(Language::Dart, Path::new("a.dart"), content)
            .unwrap();
        assert!(!chunks.is_empty());

        // A chunk with the given text and exact kind must exist. (We use `any`
        // rather than `find` because the enclosing class/mixin chunk also
        // contains its members' text — we want the member-level chunk.)
        let has_kind = |needle: &str, kind: ChunkKind| {
            chunks
                .iter()
                .any(|c| c.content.contains(needle) && c.kind == kind)
        };
        // Top-level function → Function; class & mixin members → Method.
        assert!(has_kind("int topLevel", ChunkKind::Function));
        assert!(has_kind("String greet", ChunkKind::Method));
        // Regression for the mixin_application misclassification: mixin members
        // must be Method (their parent is class_body, not mixin_application).
        assert!(has_kind("void walk", ChunkKind::Method));
    }

    #[test]
    fn test_dart_unparseable_still_chunks() {
        // A .dart file that is not valid Dart must still yield fallback chunks
        // rather than producing nothing (grammar-failure resilience).
        let mut chunker = SemanticChunker::new(100, 2000, 10);
        let content = "@@@ not valid dart @@@\n{{{ ][ )(\nlorem ipsum dolor sit amet\n";
        let chunks = chunker
            .chunk_semantic(Language::Dart, Path::new("broken.dart"), content)
            .unwrap();
        assert!(
            !chunks.is_empty(),
            "unparseable Dart should still produce fallback chunks"
        );
        let joined: String = chunks.iter().map(|c| c.content.clone()).collect();
        assert!(joined.contains("lorem ipsum"));
    }

    #[test]
    fn test_gap_tracking() {
        let content = "line 0\nline 1\nline 2\nline 3\nline 4";
        let mut tracker = GapTracker::new(content);

        // Mark lines 1-2 as covered
        tracker.mark_covered(1, 2);

        // Should have gaps: [0], [3-4] — surfaces as 1-based editor lines.
        let path = Path::new("test.txt");
        let gaps = tracker.extract_gaps(path);

        assert_eq!(gaps.len(), 2, "Should have 2 gaps");
        assert_eq!(gaps[0].start_line, 1);
        assert_eq!(gaps[0].end_line, 1);
        assert_eq!(gaps[1].start_line, 4);
        assert_eq!(gaps[1].end_line, 5);
    }

    /// Definition chunks surface 1-based editor lines — the same convention
    /// as the find_impact position index. The pre-fix 0-based leak made
    /// agents query find_impact with lines that could never resolve.
    #[test]
    fn definition_chunks_report_one_based_lines() {
        let mut chunker = SemanticChunker::new(100, 2000, 0);
        let content = "// leading comment\nvoid hello() {\n  print('hi');\n}\n";
        let chunks = chunker
            .chunk_semantic(Language::Dart, Path::new("a.dart"), content)
            .unwrap();
        let hello = chunks
            .iter()
            .find(|c| c.content.contains("void hello"))
            .expect("hello chunk");
        assert_eq!(hello.start_line, 2, "1-based line of the declaration");
        assert_eq!(hello.end_line, 4, "1-based inclusive end");
    }

    #[test]
    fn test_chunk_splitting() {
        let chunker = SemanticChunker::new(5, 100, 1); // Very small limit

        let large_content = (0..20)
            .map(|i| format!("line {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let chunk = Chunk::new(
            large_content,
            0,
            20,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        let splits = chunker.split_if_needed(chunk);

        // Should be split into multiple chunks
        assert!(splits.len() > 1, "Should split large chunk");

        // All splits should be marked as incomplete
        for split in &splits {
            assert!(
                !split.is_complete,
                "Split chunks should be marked incomplete"
            );
            assert!(
                split.split_index.is_some(),
                "Split chunks should have index"
            );
        }
    }

    #[test]
    fn split_header_flattens_a_multiline_signature_to_one_line() {
        // A signature spanning lines (real code or garbage input) must not
        // leak its newlines into the [Part] header — the header is one line
        // so the chunk body stays verbatim source text. Found by the
        // chunk_content_is_a_substring_of_the_source property (Dart seed).
        let chunker = SemanticChunker::new(3, 1000, 0);
        let body = "line a\nline b\nline c\nline d";
        let mut chunk = Chunk::new(
            body.to_string(),
            1,
            4,
            ChunkKind::Function,
            "src/lib.rs".to_string(),
        );
        chunk.signature = Some("fn foo(\n    a: u32,\n)".to_string());

        let splits = chunker.split_if_needed(chunk);
        assert!(splits.len() > 1, "4 lines over a 3-line budget must split");
        for split in &splits {
            let mut lines = split.content.splitn(2, '\n');
            let header = lines.next().unwrap();
            assert!(
                header.starts_with("// [Part "),
                "split pieces carry the header, got {:?}",
                header
            );
            assert_eq!(
                header,
                header.trim_end(),
                "the header is exactly one line — no embedded newline"
            );
            let rest = lines.next().unwrap_or("");
            assert!(
                body.contains(rest),
                "the body after the header is verbatim source text, got {:?}",
                rest
            );
        }
    }

    #[test]
    fn test_split_if_needed_fragments_oversized_lines() {
        // One physical line can exceed the char budget (generated code,
        // minified bundles). Line windowing cannot shrink below one line, so
        // split_if_needed must delegate to the char-aware unit path —
        // pinned after a production index carried 12k chunks >100 KB (max
        // 1.1 MB) that made up 97% of a 3.2 GB LMDB.
        let chunker = SemanticChunker::new(5, 100, 1);

        let one_huge_line = "x".repeat(500);
        let chunk = Chunk::new(
            one_huge_line.clone(),
            1,
            1,
            ChunkKind::Function,
            "generated.cs".to_string(),
        );

        let splits = chunker.split_if_needed(chunk);
        assert!(splits.len() > 1, "a 500-char line must be fragmented");
        for split in &splits {
            assert!(
                split.size_bytes() <= 100,
                "every piece must respect the char budget (got {})",
                split.size_bytes()
            );
        }
        // No content lost: the pieces concatenated equal the original.
        let reassembled: String = splits.iter().map(|c| c.content.clone()).collect();
        assert_eq!(reassembled.replace('\n', ""), one_huge_line);

        // The first piece keeps the docstring (parity with the line-window
        // path).
        let mut doc_chunk = Chunk::new(
            one_huge_line.clone(),
            1,
            1,
            ChunkKind::Function,
            "generated.cs".to_string(),
        );
        doc_chunk.docstring = Some("what this does".to_string());
        let doc_splits = chunker.split_if_needed(doc_chunk);
        assert_eq!(
            doc_splits[0].docstring.as_deref(),
            Some("what this does"),
            "first fragment keeps the docstring"
        );
        assert!(
            doc_splits[1].docstring.is_none(),
            "later fragments drop the docstring"
        );
    }

    #[test]
    fn minified_single_line_file_is_skipped_whole() {
        // The measured production case: pdf.worker.js is one ~1 MB line and
        // chunked into 8491 chunks (hundreds of MB of index). The content
        // guard must skip the file whole, suffix or no suffix.
        let mut chunker = SemanticChunker::new(100, 2000, 10);
        let minified = format!("!function(){{{}}}();\n", "x".repeat(40_000));
        let chunks = chunker
            .chunk_semantic(
                Language::JavaScript,
                Path::new("wwwroot/pdf-viewer/pdf.worker.js"),
                &minified,
            )
            .expect("minified skip must not error");
        assert!(
            chunks.is_empty(),
            "a file with a >20k-char line must produce 0 chunks, got {}",
            chunks.len()
        );

        // Control: the same volume spread over real lines is indexed.
        let normal = format!("// header\n{}\n", "let a = 1;\n".repeat(500));
        let chunks = chunker
            .chunk_semantic(Language::JavaScript, Path::new("src/normal.js"), &normal)
            .expect("normal file must not error");
        assert!(!chunks.is_empty(), "a normal file must still chunk");
    }

    #[test]
    fn file_exceeding_the_per_file_chunk_cap_is_skipped_whole() {
        // Tiny budgets make every line its own chunk: 3000 lines → 3000
        // chunks, over the 2000 cap → the file is dropped whole (not
        // truncated, so no partial ghost enters the index).
        let mut chunker = SemanticChunker::new(1, 10, 0);
        let content = "let a = 1;\n".repeat(3000);
        let chunks = chunker
            .chunk_semantic(
                Language::JavaScript,
                Path::new("src/pathological.js"),
                &content,
            )
            .expect("cap skip must not error");
        assert!(
            chunks.is_empty(),
            "a file over the chunk cap must produce 0 chunks, got {}",
            chunks.len()
        );
    }

    #[test]
    fn test_chunk_bash_script_fallback() {
        // Shell has a tree-sitter grammar but no BashExtractor,
        // so it falls back to fallback_chunk (sliding window).
        // This test verifies bash files are still indexed with usable chunks.
        let mut chunker = SemanticChunker::new(100, 2000, 10);

        let bash_script = r#"#!/usr/bin/env bash
set -euo pipefail

# Deploy script for the application
DEPLOY_DIR="/opt/app"
VERSION=""

deploy_application() {
    echo "Deploying version $VERSION to $DEPLOY_DIR"
    mkdir -p "$DEPLOY_DIR"
    cp -r ./dist/* "$DEPLOY_DIR/"
    systemctl restart app
}

rollback() {
    echo "Rolling back to previous version"
    cp -r ./backup/* "$DEPLOY_DIR/"
    systemctl restart app
}

main() {
    VERSION="$1"
    deploy_application
    echo "Deployment complete"
}

main "$@"
"#;

        let path = Path::new("deploy.sh");

        // Verify language detection
        assert_eq!(
            crate::file::Language::from_path(path),
            crate::file::Language::Shell,
            ".sh files should be detected as Shell language"
        );

        let chunks = chunker
            .chunk_semantic(crate::file::Language::Shell, path, bash_script)
            .unwrap();

        // Should produce chunks (via fallback)
        assert!(
            !chunks.is_empty(),
            "Shell files should produce chunks via fallback, got 0"
        );

        // All chunks should be Block kind (fallback chunking)
        assert!(
            chunks.iter().all(|c| c.kind == ChunkKind::Block),
            "Fallback chunks should all be Block kind"
        );

        // Chunks should cover the bash content
        let all_content: String = chunks.iter().map(|c| c.content.as_str()).collect();
        assert!(
            all_content.contains("deploy_application"),
            "Chunks should contain deploy_application function"
        );
        assert!(
            all_content.contains("rollback"),
            "Chunks should contain rollback function"
        );
        assert!(
            all_content.contains("main"),
            "Chunks should contain main function"
        );
    }

    #[test]
    fn test_chunk_php_fallback() {
        // PHP has a tree-sitter grammar but no extractor, so it falls back
        // to fallback_chunk (sliding window) like Shell does.
        let mut chunker = SemanticChunker::new(100, 2000, 10);

        let php_source = r#"<?php

namespace App\Services;

class OrderService
{
    public function createOrder(array $items): int
    {
        return count($items);
    }

    public function cancelOrder(int $orderId): bool
    {
        return $orderId > 0;
    }
}

function formatPrice(float $amount): string
{
    return number_format($amount, 2);
}
"#;

        let path = Path::new("Service.php");

        // Verify language detection
        assert_eq!(
            crate::file::Language::from_path(path),
            crate::file::Language::Php,
            ".php files should be detected as PHP language"
        );

        let chunks = chunker
            .chunk_semantic(crate::file::Language::Php, path, php_source)
            .unwrap();

        // Should produce chunks (via fallback)
        assert!(
            !chunks.is_empty(),
            "PHP files should produce chunks via fallback, got 0"
        );

        // All chunks should be Block kind (fallback chunking)
        assert!(
            chunks.iter().all(|c| c.kind == ChunkKind::Block),
            "Fallback chunks should all be Block kind"
        );

        // Chunks should cover the PHP content
        let all_content: String = chunks.iter().map(|c| c.content.as_str()).collect();
        assert!(
            all_content.contains("createOrder"),
            "Chunks should contain createOrder method"
        );
        assert!(
            all_content.contains("cancelOrder"),
            "Chunks should contain cancelOrder method"
        );
    }

    #[test]
    fn test_context_breadcrumbs() {
        let mut chunker = SemanticChunker::new(100, 2000, 10);

        let rust_code = r#"
impl MyStruct {
    fn method(&self) {
        println!("method");
    }
}
"#;

        let path = Path::new("test.rs");
        let chunks = chunker
            .chunk_semantic(Language::Rust, path, rust_code)
            .unwrap();

        // Find method chunk
        let method_chunk = chunks.iter().find(|c| c.kind == ChunkKind::Method);

        if let Some(chunk) = method_chunk {
            // Should have context: File > Impl > Method
            assert!(chunk.context.len() >= 2, "Should have nested context");
            assert!(chunk.context[0].contains("File:"));
        }
    }

    /// Build source whose tree-sitter AST is `depth` levels deep, using nested
    /// parenthesized expressions (`((( ... 0 ... )))`). Each pair of parens adds
    /// one AST level, so this deterministically produces a very deep tree
    /// regardless of grammar-specific list/comma representations.
    fn deeply_nested_rust_source(depth: usize) -> String {
        let mut src = String::with_capacity(depth * 2 + 32);
        src.push_str("fn deep() -> i32 {\n    ");
        for _ in 0..depth {
            src.push('(');
        }
        src.push('0');
        for _ in 0..depth {
            src.push(')');
        }
        src.push_str("\n}\n");
        src
    }

    /// Regression test for #112: indexing a file with a pathologically deep AST
    /// (the original report was a ClickHouse gperf table ~17.7k nodes deep) used
    /// to overflow the stack in the recursive `visit_node`. The traversal is now
    /// iterative (heap-allocated stack), so it must complete even on a tiny
    /// thread stack. We run it on a 1 MiB stack with a 50k-deep AST: the
    /// iterative walk lives on the heap and succeeds, while any reintroduction of
    /// recursion would blow this stack and fail the test deterministically.
    #[test]
    fn test_deeply_nested_ast_does_not_overflow() {
        let src = deeply_nested_rust_source(50_000);

        let handle = std::thread::Builder::new()
            .stack_size(1024 * 1024) // 1 MiB — far too small for 50k recursive frames
            .spawn(move || {
                let mut chunker = SemanticChunker::new(100, 2000, 10);
                let path = Path::new("deep.rs");
                chunker
                    .chunk_semantic(Language::Rust, path, &src)
                    .map(|chunks| chunks.len())
            })
            .expect("spawn chunker thread");

        let result = handle
            .join()
            .expect("chunker thread must not overflow the stack on a deep AST");
        assert!(
            result.is_ok(),
            "deep-AST semantic chunking should succeed, got {result:?}"
        );
    }
}
