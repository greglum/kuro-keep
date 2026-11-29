//! RFC 4180 CSV serialization with OWASP spreadsheet formula-injection neutralization.
//!
//! Shared by operator metadata exports (`requests` and `audit`). Only metadata is exported;
//! this module ensures arbitrary text values cannot break CSV framing or execute spreadsheet
//! formulas (including ASCII and full-width formula prefixes) when opened in spreadsheets.

use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

/// Maximum escaped CSV payload size for a single operator metadata export (4 MiB).
pub const MAX_EXPORT_BYTES: usize = 4 * 1024 * 1024;

fn is_formula_prefix(ch: char) -> bool {
    matches!(
        ch,
        '=' | '+'
            | '-'
            | '@'
            | '\u{FF1D}' // full-width ＝
            | '\u{FF0B}' // full-width ＋
            | '\u{FF0D}' // full-width －
            | '\u{FF20}' // full-width ＠
            | '\u{2212}' // mathematical minus −
            | '\u{FE62}' // small plus ﹢
            | '\u{FE63}' // small minus ﹣
            | '\u{FE66}' // small equals ﹦
            | '\u{FE6B}' // small at ﹫
    )
}

fn is_ignorable_leading(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{FEFF}' | '\u{200B}' | '\u{200C}' | '\u{200D}')
}

/// Returns `true` when `value` could be interpreted as a spreadsheet formula or command.
fn needs_formula_guard(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return false;
    };
    if is_formula_prefix(first) || matches!(first, '\t' | '\r' | '\n') {
        return true;
    }
    value
        .trim_start_matches(is_ignorable_leading)
        .chars()
        .next()
        .is_some_and(is_formula_prefix)
}

/// Incremental RFC 4180 CSV writer using CRLF line endings.
pub struct CsvWriter {
    buf: String,
    col: usize,
}

impl CsvWriter {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: String::with_capacity(cap),
            col: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.col = 0;
    }

    pub fn as_str(&self) -> &str {
        &self.buf
    }

    /// Append a pre-formatted row from another `CsvWriter` only when the total CSV stays within
    /// `max_bytes`. Enforced on every row (including the first).
    pub fn try_push_row(&mut self, row: &Self, max_bytes: usize) -> bool {
        if self.buf.len().saturating_add(row.buf.len()) > max_bytes {
            return false;
        }
        self.buf.push_str(&row.buf);
        true
    }

    pub fn header(&mut self, cols: &[&str]) {
        for col in cols {
            self.cell(col);
        }
        self.row_end();
    }

    pub fn cell(&mut self, value: &str) {
        if self.col > 0 {
            self.buf.push(',');
        }
        self.col += 1;
        let guard = needs_formula_guard(value);
        let quote = guard || value.bytes().any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n'));
        if quote {
            self.buf.push('"');
            if guard {
                self.buf.push('\'');
            }
            for ch in value.chars() {
                if ch == '"' {
                    self.buf.push_str("\"\"");
                } else {
                    self.buf.push(ch);
                }
            }
            self.buf.push('"');
        } else {
            self.buf.push_str(value);
        }
    }

    pub fn opt_cell(&mut self, value: Option<&str>) {
        self.cell(value.unwrap_or(""));
    }

    /// Write a signed integer literal (digits only; safe from formula evaluation).
    pub fn int(&mut self, value: i64) {
        use std::fmt::Write as _;
        if self.col > 0 {
            self.buf.push(',');
        }
        self.col += 1;
        let _ = write!(self.buf, "{value}");
    }

    pub fn opt_int(&mut self, value: Option<i64>) {
        match value {
            Some(v) => self.int(v),
            None => self.cell(""),
        }
    }

    pub fn row_end(&mut self) {
        self.buf.push_str("\r\n");
        self.col = 0;
    }

    pub fn finish(self) -> String {
        self.buf
    }
}

/// Build an operator CSV download response with `no-store`, `nosniff`, and truncation header.
pub fn csv_response(filename: &'static str, body: String, truncated: bool) -> Response {
    let disp = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"));
    let trunc = if truncated {
        HeaderValue::from_static("true")
    } else {
        HeaderValue::from_static("false")
    };
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            ),
            (header::CONTENT_DISPOSITION, disp),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::HeaderName::from_static("x-kurokeep-truncated"),
                trunc.clone(),
            ),
            (header::HeaderName::from_static("x-kurogate-truncated"), trunc),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_rfc4180_and_neutralizes_ascii_and_fullwidth_formulas() {
        let mut w = CsvWriter::with_capacity(128);
        w.header(&["plain", "quoted", "formula", "spaced", "fullwidth", "num"]);
        w.cell("hello");
        w.cell("a, \"b\"\nc");
        w.cell("=CMD|' /C calc'!A0");
        w.cell("  +1+1");
        w.cell("\u{3000}\u{FF1D}CMD|calc!A0");
        w.opt_int(Some(42));
        w.row_end();

        w.cell("-2+3");
        w.opt_cell(None);
        w.cell("\u{FEFF}\u{FF0B}1+1");
        w.cell("\t@SUM(A1:A2)");
        w.cell("\u{FF20}import");
        w.opt_int(None);
        w.row_end();

        let out = w.finish();
        assert_eq!(
            out,
            "plain,quoted,formula,spaced,fullwidth,num\r\n\
             hello,\"a, \"\"b\"\"\nc\",\"'=CMD|' /C calc'!A0\",\"'  +1+1\",\"'\u{3000}\u{FF1D}CMD|calc!A0\",42\r\n\
             \"'-2+3\",,\"'\u{FEFF}\u{FF0B}1+1\",\"'\t@SUM(A1:A2)\",\"'\u{FF20}import\",\r\n"
        );
    }

    #[test]
    fn try_push_row_enforces_byte_cap_on_every_row() {
        let mut out = CsvWriter::with_capacity(64);
        out.header(&["a"]);
        let mut row = CsvWriter::with_capacity(32);
        row.cell("1234567890");
        row.row_end();
        assert!(!out.try_push_row(&row, 10));
        assert!(out.try_push_row(&row, 20));
        assert!(!out.try_push_row(&row, 20));
    }
}
