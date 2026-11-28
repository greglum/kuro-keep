//! Deterministic, UTF-8-safe document chunking for runtime pgvector corpus ingestion.
//! Splits text along paragraph, newline, or whitespace boundaries within caller-selected
//! character windows while enforcing strict character and chunk-count ceilings.

use kernel::{ApiError, ApiResult, config::MODEL_MAX_ITEMS};

pub const DEFAULT_CHUNK_CHARS: usize = 1_200;
pub const MIN_CHUNK_CHARS: usize = 100;
pub const MAX_CHUNK_CHARS: usize = 8_000;
pub const DEFAULT_OVERLAP_CHARS: usize = 150;
/// Bounded by `MODEL_MAX_ITEMS` so an entire document embeds in one atomic accounted call.
pub const MAX_CHUNKS_PER_DOC: usize = MODEL_MAX_ITEMS;

/// Deterministically split `text` into overlapping non-empty UTF-8 chunks.
/// Enforces character bounds, no NUL bytes, chunk count cap (`<= MAX_CHUNKS_PER_DOC`), and
/// total embedded character ceiling (`<= max_total_chars`).
pub fn chunk_text(
    text: &str,
    chunk_chars: usize,
    overlap_chars: usize,
    max_total_chars: usize,
) -> ApiResult<Vec<String>> {
    if text.contains('\0') {
        return Err(ApiError::validation("Document content cannot contain NUL bytes.").field("/content"));
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ApiError::validation("Document content must not be empty.").field("/content"));
    }
    if !(MIN_CHUNK_CHARS..=MAX_CHUNK_CHARS).contains(&chunk_chars) {
        return Err(ApiError::validation(format!(
            "chunk_chars must be between {MIN_CHUNK_CHARS} and {MAX_CHUNK_CHARS}."
        ))
        .field("/chunk_chars"));
    }
    if overlap_chars > chunk_chars / 2 {
        return Err(ApiError::validation(format!(
            "overlap_chars must be at most {} (half of chunk_chars).",
            chunk_chars / 2
        ))
        .field("/overlap_chars"));
    }
    let char_offsets: Vec<usize> = trimmed
        .char_indices()
        .map(|(idx, _)| idx)
        .chain(std::iter::once(trimmed.len()))
        .collect();
    let total_chars = char_offsets.len() - 1;
    if total_chars > max_total_chars {
        return Err(ApiError::validation(format!(
            "Document content exceeds the {max_total_chars}-character ingestion limit."
        ))
        .field("/content"));
    }

    let mut chunks = Vec::new();
    let mut embedded_chars = 0usize;
    let mut start = 0usize;
    while start < total_chars {
        if chunks.len() >= MAX_CHUNKS_PER_DOC {
            return Err(ApiError::validation(format!(
                "Document splits into more than {MAX_CHUNKS_PER_DOC} chunks; increase chunk_chars or shorten the document."
            ))
            .field("/content"));
        }
        let max_end = (start + chunk_chars).min(total_chars);
        let end = if max_end == total_chars {
            max_end
        } else {
            choose_split(trimmed, &char_offsets, start, max_end)
        };
        let slice = trimmed[char_offsets[start]..char_offsets[end]].trim();
        if !slice.is_empty() {
            let count = slice.chars().count();
            embedded_chars = embedded_chars.saturating_add(count);
            if embedded_chars > max_total_chars {
                return Err(ApiError::validation(format!(
                    "Chunked text with overlap exceeds the {max_total_chars}-character embedding limit."
                ))
                .field("/content"));
            }
            chunks.push(slice.to_owned());
        }
        if end == total_chars {
            break;
        }
        let next_start = end.saturating_sub(overlap_chars);
        start = if next_start > start { next_start } else { end };
    }
    if chunks.is_empty() {
        return Err(ApiError::validation("Document content produced no non-empty chunks.").field("/content"));
    }
    Ok(chunks)
}

/// Prefer paragraph (`\n\n`), line (`\n`), or whitespace boundaries in the second half of the
/// chunk window so sentences stay intact without creating tiny trailing slivers.
fn choose_split(text: &str, offsets: &[usize], start: usize, max_end: usize) -> usize {
    let half = start + (max_end - start) / 2;
    let window = &text[offsets[half]..offsets[max_end]];
    if let Some(rel) = window.rfind("\n\n") {
        let byte_pos = offsets[half] + rel;
        if let Ok(idx) = offsets.binary_search(&byte_pos)
            && idx > start
        {
            return idx;
        }
    }
    if let Some(rel) = window.rfind('\n') {
        let byte_pos = offsets[half] + rel;
        if let Ok(idx) = offsets.binary_search(&byte_pos)
            && idx > start
        {
            return idx;
        }
    }
    for idx in (half..max_end).rev() {
        let slice = &text[offsets[idx]..offsets[idx + 1]];
        if slice.chars().all(char::is_whitespace) && idx > start {
            return idx;
        }
    }
    max_end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_utf8_on_boundaries_with_overlap_and_strict_forward_progress() {
        let para1 = "First paragraph about KuroGate policies and security.\n\n";
        let para2 = "Second paragraph with multi-byte UTF-8: 東京の天気は晴れです 🙂🙂.\n\n";
        let para3 = "Third paragraph with final details and conclusions.";
        let doc = format!("{para1}{para2}{para3}");
        let chunks = chunk_text(&doc, 100, 20, 10_000).expect("valid chunks");
        assert!(chunks.len() >= 2, "should split into multiple chunks: {chunks:?}");
        assert!(chunks.iter().any(|c| c.contains("東京の天気は晴れです 🙂🙂")));

        // Long spaceless string makes strict forward progress without panicking.
        let solid = "é".repeat(350);
        let solid_chunks = chunk_text(&solid, 100, 25, 10_000).expect("solid utf8");
        assert_eq!(solid_chunks.len(), 5);
    }

    #[test]
    fn enforces_bounds_nul_and_chunk_cap() {
        assert!(chunk_text("   \n\t ", 100, 10, 10_000).is_err());
        assert!(chunk_text("abc\0def", 100, 10, 10_000).is_err());
        assert!(chunk_text("hello", 50, 10, 10_000).is_err(), "chunk_chars < MIN");
        assert!(chunk_text("hello", 100, 60, 10_000).is_err(), "overlap > half");
        let huge = "a ".repeat(4_000);
        assert!(
            chunk_text(&huge, 100, 0, 100_000).is_err(),
            "more than MAX_CHUNKS_PER_DOC must fail"
        );
    }
}
