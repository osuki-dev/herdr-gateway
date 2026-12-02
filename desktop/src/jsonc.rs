//! Zero-dependency JSONC (JSON with Comments and Trailing Commas) stripper and parser.
//!
//! Preserves original line numbers and character offsets by replacing comments
//! and trailing commas with ASCII spaces (`' '`) while retaining `\r` and `\n`
//! verbatim, so `serde_json` syntax errors report exact original lines and columns.

use std::fmt;

use serde::de::DeserializeOwned;

/// Error returned when stripping or parsing JSONC fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsoncError {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl JsoncError {
    fn from_serde(err: serde_json::Error) -> Self {
        let line = err.line();
        let column = err.column();
        let raw = err.to_string();
        let message = if line > 0 {
            let suffix = format!(" at line {line} column {column}");
            raw.strip_suffix(&suffix).unwrap_or(&raw).to_string()
        } else {
            raw
        };
        Self {
            line,
            column,
            message,
        }
    }
}

impl fmt::Display for JsoncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(
                f,
                "line {}, column {}: {}",
                self.line, self.column, self.message
            )
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for JsoncError {}

/// Strip `//` line comments, `/* ... */` block comments, and trailing commas
/// before `}` / `]` from `input`, preserving every newline so line numbers
/// never shift.
pub fn strip_jsonc(input: &str) -> Result<String, JsoncError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut line = 1usize;
    let mut col = 1usize;
    // Last significant (non-whitespace, non-comment) byte before current position.
    let mut prev_sig: Option<u8> = None;
    // Output index of a comma that may turn out to be a trailing comma.
    let mut pending_comma: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'"' => {
                // Any preceding comma was followed by a string, not `}`/`]`.
                pending_comma = None;
                prev_sig = Some(b'"');
                out.push(b'"');
                i += 1;
                col += 1;

                while i < bytes.len() {
                    let sb = bytes[i];
                    out.push(sb);
                    i += 1;
                    if sb == b'\n' {
                        line += 1;
                        col = 1;
                    } else if (sb & 0xC0) != 0x80 {
                        col += 1;
                    }
                    if sb == b'\\' {
                        if i < bytes.len() {
                            let esc = bytes[i];
                            out.push(esc);
                            i += 1;
                            if esc == b'\n' {
                                line += 1;
                                col = 1;
                            } else if (esc & 0xC0) != 0x80 {
                                col += 1;
                            }
                        }
                    } else if sb == b'"' {
                        break;
                    }
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                // Line comment: replace everything up to `\n` with spaces (preserving `\r`).
                out.push(b' ');
                out.push(b' ');
                i += 2;
                col += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    let cb = bytes[i];
                    if cb == b'\r' {
                        out.push(b'\r');
                    } else {
                        out.push(b' ');
                    }
                    i += 1;
                    if (cb & 0xC0) != 0x80 {
                        col += 1;
                    }
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                // Block comment: preserve `\r` and `\n`, replace all else with spaces.
                let start_line = line;
                let start_col = col;
                out.push(b' ');
                out.push(b' ');
                i += 2;
                col += 2;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                        col += 2;
                        closed = true;
                        break;
                    }
                    let cb = bytes[i];
                    if cb == b'\n' {
                        out.push(b'\n');
                        line += 1;
                        col = 1;
                    } else if cb == b'\r' {
                        out.push(b'\r');
                        col += 1;
                    } else {
                        out.push(b' ');
                        if (cb & 0xC0) != 0x80 {
                            col += 1;
                        }
                    }
                    i += 1;
                }
                if !closed {
                    return Err(JsoncError {
                        line: start_line,
                        column: start_col,
                        message: "unclosed block comment".into(),
                    });
                }
            }
            b' ' | b'\t' | b'\r' => {
                out.push(b);
                i += 1;
                col += 1;
            }
            b'\n' => {
                out.push(b'\n');
                i += 1;
                line += 1;
                col = 1;
            }
            b',' => {
                let idx = out.len();
                out.push(b',');
                // Only a comma after a value/object/array/string/literal can be trailing;
                // leading or doubled commas (`[,]`, `[1,,]`, `{,}`) stay invalid JSON.
                pending_comma = if matches!(prev_sig, None | Some(b'[' | b'{' | b',' | b':')) {
                    None
                } else {
                    Some(idx)
                };
                prev_sig = Some(b',');
                i += 1;
                col += 1;
            }
            b']' | b'}' => {
                if let Some(idx) = pending_comma.take() {
                    out[idx] = b' ';
                }
                out.push(b);
                prev_sig = Some(b);
                i += 1;
                col += 1;
            }
            _ => {
                pending_comma = None;
                out.push(b);
                prev_sig = Some(b);
                i += 1;
                if (b & 0xC0) != 0x80 {
                    col += 1;
                }
            }
        }
    }

    Ok(String::from_utf8(out).expect("JSONC stripper preserves valid UTF-8"))
}

/// Strip JSONC comments/trailing commas and deserialize into `T`.
pub fn parse_jsonc<T: DeserializeOwned>(input: &str) -> Result<T, JsoncError> {
    let stripped = strip_jsonc(input)?;
    serde_json::from_str(&stripped).map_err(JsoncError::from_serde)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Deserialize)]
    struct Sample {
        url: String,
        #[serde(default)]
        list: Vec<i32>,
        #[serde(default)]
        nested: Option<Nested>,
        #[serde(default)]
        note: String,
    }

    #[derive(Debug, PartialEq, Deserialize)]
    struct Nested {
        flag: bool,
    }

    #[test]
    fn strips_line_and_block_comments_and_trailing_commas() {
        let input = r#"{
            // URL containing comment-like sequences must stay untouched
            "url": "https://example.com/a/*b*/c//d",
            /* trailing comma in array + nested object */
            "list": [
                1, // first
                2, /* middle */
                3, // trailing
            ],
            "nested": {
                "flag": true, /* before brace */
            },
            "note": "escaped \"quote\" and \\ slash, }", // trailing comma after string
        }"#;
        let parsed: Sample = parse_jsonc(input).unwrap();
        assert_eq!(parsed.url, "https://example.com/a/*b*/c//d");
        assert_eq!(parsed.list, vec![1, 2, 3]);
        assert_eq!(parsed.nested, Some(Nested { flag: true }));
        assert_eq!(parsed.note, "escaped \"quote\" and \\ slash, }");
    }

    #[test]
    fn preserves_escaped_quotes_and_unicode_escapes_in_strings() {
        let input = r#"{
            "url": "foo\\\"bar//not-a-comment",
            "note": "\u002f\u002a still inside string */",
        }"#;
        let parsed: Sample = parse_jsonc(input).unwrap();
        assert_eq!(parsed.url, "foo\\\"bar//not-a-comment");
        assert_eq!(parsed.note, "/* still inside string */");
    }

    #[test]
    fn multiline_block_comments_preserve_exact_line_and_column_numbers() {
        let input = concat!(
            "{\n",                               // line 1
            "  /* line 2 comment\n",             // line 2
            "     line 3 comment\n",             // line 3
            "     line 4 comment */\n",          // line 4
            "  \"url\": \"ok\",\n",              // line 5
            "  /* inline */ \"list\": [1, ],\n", // line 6
            "  \"nested\": {\n",                 // line 7
            "    \"flag\": bad_bool\n",          // line 8, error starts at col 13 (`bad_bool`)
            "  }\n",                             // line 9
            "}\n",                               // line 10
        );
        let stripped = strip_jsonc(input).unwrap();
        assert_eq!(
            stripped.lines().count(),
            input.lines().count(),
            "line count must stay identical"
        );
        let err = parse_jsonc::<Sample>(input).unwrap_err();
        assert_eq!(err.line, 8, "error line shifted: {err}");
        assert!(err.column >= 13, "expected column >= 13, got {err}");
        assert!(
            err.to_string().starts_with("line 8, column "),
            "unexpected display format: {err}"
        );
    }

    #[test]
    fn inline_comment_before_error_preserves_column() {
        let input = "{\n  /* pad */ \"bad\": @\n}\n";
        let err = parse_jsonc::<serde_json::Value>(input).unwrap_err();
        assert_eq!(err.line, 2);
        assert_eq!(err.column, 20, "column should match original input: {err}");
    }

    #[test]
    fn rejects_unclosed_block_comment_with_start_position() {
        let input = "{\n  \"a\": 1,\n  /* starts on line 3\n  never closes";
        let err = strip_jsonc(input).unwrap_err();
        assert_eq!(err.line, 3);
        assert_eq!(err.column, 3);
        assert!(err.message.contains("unclosed block comment"));
    }

    #[test]
    fn rejects_invalid_leading_or_double_commas() {
        assert!(parse_jsonc::<serde_json::Value>("[,]").is_err());
        assert!(parse_jsonc::<serde_json::Value>("{,}").is_err());
        assert!(parse_jsonc::<serde_json::Value>("[1, ,]").is_err());
        assert!(parse_jsonc::<serde_json::Value>(r#"{"a": ,}"#).is_err());
    }

    #[test]
    fn keeps_non_trailing_comma_before_comment_containing_closing_brace() {
        let input = r#"{
            "url": "a", /* } */
            "note": "b",
        }"#;
        let parsed: Sample = parse_jsonc(input).unwrap();
        assert_eq!(parsed.url, "a");
        assert_eq!(parsed.note, "b");
    }

    #[test]
    fn handles_crlf_and_multibyte_utf8_in_comments() {
        let input = "{\r\n  // 中文注释\r\n  /* 块注释 */ \"url\": \"ok\",\r\n}\r\n";
        let parsed: Sample = parse_jsonc(input).unwrap();
        assert_eq!(parsed.url, "ok");

        let broken = "{\r\n  /* 中文 */ \"url\": @\r\n}\r\n";
        let err = parse_jsonc::<Sample>(broken).unwrap_err();
        assert_eq!(err.line, 2);
    }
}
