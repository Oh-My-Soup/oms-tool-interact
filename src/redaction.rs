//! Zero-dependency secret redaction and terminal-safe text scrubbing (`CS-54`, `CS-55`, `R19`).
//!
//! Ensures raw credentials, private key blocks, auth headers, and registered secret literals
//! never persist in session notes, todo checklists, or `Debug` logs.

use std::fmt;

/// Replacement sentinel substituted for detected secret values.
pub const REDACTED_MARKER: &str = "[REDACTED]";

/// Minimum byte length for registered literal secret redaction (`CS-55`).
///
/// Shorter strings would garble ordinary prose (e.g. `"local"` or `"dev"`).
pub const MIN_REDACTED_LITERAL_BYTES: usize = 8;

/// Maximum number of registered secret literals retained in a [`TextRedactor`] (`CS-37`).
pub const MAX_REDACTED_LITERALS: usize = 256;

/// Redacts both explicitly registered secret literals and generic credential patterns.
///
/// Custom [`fmt::Debug`] never reveals registered secret material (`CS-54`).
#[derive(Clone, Default)]
pub struct TextRedactor {
    literals: Vec<String>,
}

impl fmt::Debug for TextRedactor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextRedactor")
            .field("literal_count", &self.literals.len())
            .finish()
    }
}

impl TextRedactor {
    /// Create a redactor applying generic credential pattern scrubbing only.
    pub const fn new() -> Self {
        Self {
            literals: Vec::new(),
        }
    }

    /// Register an exact secret literal (at least [`MIN_REDACTED_LITERAL_BYTES`] bytes) to scrub.
    ///
    /// Ignores values shorter than [`MIN_REDACTED_LITERAL_BYTES`] and caps stored literals at
    /// [`MAX_REDACTED_LITERALS`] (`CS-37`). Stored literals are maintained in longest-first order
    /// so longer overlapping secrets are never partially leaked.
    pub fn with_literal(mut self, secret: impl Into<String>) -> Self {
        let candidate = secret.into();
        if candidate.len() >= MIN_REDACTED_LITERAL_BYTES
            && self.literals.len() < MAX_REDACTED_LITERALS
            && !self.literals.iter().any(|existing| existing == &candidate)
        {
            self.literals.push(candidate);
            self.literals
                .sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
        }
        self
    }

    /// Redact all registered secret literals (longest-first with overlapping span merging) and
    /// generic secret patterns from `input`.
    ///
    /// Literal and generic redaction spans are computed against the original `input` and merged
    /// before substitution so registering a literal can never weaken generic redaction (`CS-55`).
    pub fn redact(&self, input: &str) -> String {
        let mut spans = collect_generic_secret_spans(input);
        if !self.literals.is_empty() {
            collect_literal_spans(input, &self.literals, &mut spans);
        }
        apply_redaction_spans(input, &mut spans)
    }
}

/// Scrub PEM private keys, `Bearer`/`Basic` credentials, sensitive key/value assignments,
/// and well-known API/cloud token prefixes from `input` (`CS-55`).
pub fn scrub_generic_secret_patterns(input: &str) -> String {
    let mut spans = collect_generic_secret_spans(input);
    apply_redaction_spans(input, &mut spans)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RedactionSpan {
    start: usize,
    end: usize,
}

fn collect_literal_spans(input: &str, literals: &[String], spans: &mut Vec<RedactionSpan>) {
    let mut index = 0usize;
    let mut active: Option<RedactionSpan> = None;

    while index < input.len() {
        let Some(tail) = input.get(index..) else {
            break;
        };
        // `literals` is sorted longest-first, so the first match at `index` is the
        // longest matching secret starting here.
        if let Some(matched) = literals
            .iter()
            .find(|literal| tail.starts_with(literal.as_str()))
        {
            let end = index.saturating_add(matched.len());
            if end <= input.len() {
                match active {
                    Some(prev) if index <= prev.end => {
                        active = Some(RedactionSpan {
                            start: prev.start,
                            end: prev.end.max(end),
                        });
                    }
                    Some(prev) => {
                        spans.push(prev);
                        active = Some(RedactionSpan { start: index, end });
                    }
                    None => {
                        active = Some(RedactionSpan { start: index, end });
                    }
                }
            }
        }
        let Some(ch) = tail.chars().next() else {
            break;
        };
        index = index.saturating_add(ch.len_utf8());
    }

    if let Some(last) = active {
        spans.push(last);
    }
}

fn collect_generic_secret_spans(input: &str) -> Vec<RedactionSpan> {
    let mut spans = Vec::new();
    let bytes = input.as_bytes();
    let mut index = 0usize;

    while index < bytes.len() {
        let Some(tail) = input.get(index..) else {
            break;
        };

        if let Some(consumed) = match_pem_block(tail) {
            let end = index.saturating_add(consumed);
            if end > index && end <= input.len() {
                spans.push(RedactionSpan { start: index, end });
            }
            index = end;
            continue;
        }
        if let Some((prefix_len, total_len)) = match_sensitive_assignment(input, index) {
            let start = index.saturating_add(prefix_len);
            let end = index.saturating_add(total_len);
            if end > start && end <= input.len() {
                spans.push(RedactionSpan { start, end });
            }
            index = end;
            continue;
        }
        if let Some((prefix_len, total_len)) = match_auth_scheme(input, index) {
            let start = index.saturating_add(prefix_len);
            let end = index.saturating_add(total_len);
            if end > start && end <= input.len() {
                spans.push(RedactionSpan { start, end });
            }
            index = end;
            continue;
        }
        if let Some(consumed) = match_known_token_prefix(input, index) {
            let end = index.saturating_add(consumed);
            if end > index && end <= input.len() {
                spans.push(RedactionSpan { start: index, end });
            }
            index = end;
            continue;
        }

        if let Some(ch) = tail.chars().next() {
            index = index.saturating_add(ch.len_utf8());
        } else {
            break;
        }
    }
    spans
}

fn apply_redaction_spans(input: &str, spans: &mut [RedactionSpan]) -> String {
    if spans.is_empty() {
        return input.to_owned();
    }
    spans.sort_unstable_by_key(|span| (span.start, span.end));

    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut current: Option<RedactionSpan> = None;

    for &span in spans.iter() {
        if span.start >= span.end || span.end > input.len() {
            continue;
        }
        match current {
            Some(active) if span.start <= active.end => {
                current = Some(RedactionSpan {
                    start: active.start,
                    end: active.end.max(span.end),
                });
            }
            Some(active) => {
                if let Some(segment) = input.get(cursor..active.start) {
                    output.push_str(segment);
                }
                output.push_str(REDACTED_MARKER);
                cursor = active.end;
                current = Some(span);
            }
            None => {
                current = Some(span);
            }
        }
    }

    if let Some(active) = current {
        if let Some(segment) = input.get(cursor..active.start) {
            output.push_str(segment);
        }
        output.push_str(REDACTED_MARKER);
        cursor = active.end;
    }
    if let Some(tail) = input.get(cursor..) {
        output.push_str(tail);
    }
    output
}

/// Truncate UTF-8 text at a valid scalar boundary without exceeding `max_bytes`.
pub(crate) fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let cut = input.floor_char_boundary(max_bytes);
    input.get(..cut).unwrap_or_default().to_owned()
}

/// Collapse multiline/tab whitespace into single spaces after stripping terminal control sequences.
pub(crate) fn sanitize_single_line(input: &str) -> String {
    let clean = oms_sdk::sanitize_terminal_text(input);
    let mut out = String::with_capacity(clean.len());
    let mut prev_space = true;
    for ch in clean.chars() {
        if matches!(ch, '\n' | '\r' | '\t' | ' ') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn match_pem_block(tail: &str) -> Option<usize> {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    const DASHES: &str = "-----";

    let after_begin = tail.strip_prefix(BEGIN_PREFIX)?;
    let line_limit = after_begin.find(['\n', '\r']).unwrap_or(after_begin.len());
    let header_segment = after_begin.get(..line_limit)?;
    let close_rel = header_segment.find(DASHES)?;
    let label = header_segment.get(..close_rel)?.trim();
    if !is_private_key_pem_label(label) {
        return None;
    }

    let header_len = BEGIN_PREFIX
        .len()
        .saturating_add(close_rel)
        .saturating_add(DASHES.len());
    let body_tail = tail.get(header_len..)?;
    let end_marker = format!("-----END {label}-----");
    if let Some(end_rel) = body_tail.find(&end_marker) {
        Some(
            header_len
                .saturating_add(end_rel)
                .saturating_add(end_marker.len()),
        )
    } else {
        // Fail closed for unterminated private key blocks.
        Some(tail.len())
    }
}

fn is_private_key_pem_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 64
        && label.contains("PRIVATE KEY")
        && label.bytes().all(|byte| {
            byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b' ' | b'-')
        })
}

#[derive(Clone, Copy)]
struct AuthSchemePrefix {
    token_start: usize,
    quote: Option<QuoteStyle>,
}

fn parse_auth_scheme_prefix(tail: &str) -> Option<AuthSchemePrefix> {
    for scheme in ["bearer", "basic"] {
        if tail.len() <= scheme.len() {
            continue;
        }
        let Some(head) = tail.get(..scheme.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(scheme) {
            continue;
        }
        let rest = tail.get(scheme.len()..)?;
        let ws_len = rest
            .bytes()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        if ws_len == 0 {
            continue;
        }
        let mut token_start = scheme.len().saturating_add(ws_len);
        let quote = match tail.get(token_start..) {
            Some(slice) if slice.starts_with("\\\"") => {
                token_start = token_start.saturating_add(2);
                Some(QuoteStyle::EscapedDouble)
            }
            Some(slice) if slice.starts_with('"') => {
                token_start = token_start.saturating_add(1);
                Some(QuoteStyle::Single(b'"'))
            }
            Some(slice) if slice.starts_with('\'') => {
                token_start = token_start.saturating_add(1);
                Some(QuoteStyle::Single(b'\''))
            }
            _ => None,
        };
        return Some(AuthSchemePrefix { token_start, quote });
    }
    None
}

fn match_auth_scheme(input: &str, index: usize) -> Option<(usize, usize)> {
    if index > 0 {
        let prev = input.as_bytes().get(index.saturating_sub(1)).copied()?;
        if prev.is_ascii_alphanumeric() {
            return None;
        }
    }
    let tail = input.get(index..)?;
    let parsed = parse_auth_scheme_prefix(tail)?;
    let token_tail = tail.get(parsed.token_start..)?;
    if let Some(after_marker) = token_tail.strip_prefix(REDACTED_MARKER) {
        let extra_len = match parsed.quote {
            Some(style) => take_quoted_value_len(after_marker, style),
            None => after_marker
                .bytes()
                .take_while(|&byte| is_token_byte(byte))
                .count(),
        };
        if extra_len == 0 {
            return None;
        }
        return Some((
            parsed.token_start,
            parsed
                .token_start
                .saturating_add(REDACTED_MARKER.len())
                .saturating_add(extra_len),
        ));
    }
    let token_len = match parsed.quote {
        Some(style) => take_quoted_value_len(token_tail, style),
        None => token_tail
            .bytes()
            .take_while(|&byte| is_token_byte(byte))
            .count(),
    };
    if token_len >= 6 {
        Some((
            parsed.token_start,
            parsed.token_start.saturating_add(token_len),
        ))
    } else {
        None
    }
}

fn take_sensitive_auth_scheme_value_len(val_tail: &str) -> Option<usize> {
    let parsed = parse_auth_scheme_prefix(val_tail)?;
    let token_tail = val_tail.get(parsed.token_start..)?;
    if token_tail.starts_with(REDACTED_MARKER) {
        let after_marker = token_tail.get(REDACTED_MARKER.len()..).unwrap_or_default();
        let extra_len = match parsed.quote {
            Some(style) => take_quoted_value_len(after_marker, style),
            None => take_unquoted_assignment_len(after_marker),
        };
        let end = parsed
            .token_start
            .saturating_add(REDACTED_MARKER.len())
            .saturating_add(extra_len);
        return Some(match parsed.quote {
            Some(style) => consume_closing_quote(val_tail, end, style),
            None => end,
        });
    }
    let token_len = match parsed.quote {
        Some(style) => take_quoted_value_len(token_tail, style),
        None => take_unquoted_assignment_len(token_tail),
    };
    if token_len >= 4 {
        let end = parsed.token_start.saturating_add(token_len);
        Some(match parsed.quote {
            Some(style) => consume_closing_quote(val_tail, end, style),
            None => end,
        })
    } else {
        None
    }
}

fn consume_closing_quote(text: &str, end: usize, style: QuoteStyle) -> usize {
    let suffix = text.get(end..).unwrap_or_default();
    match style {
        QuoteStyle::EscapedDouble if suffix.starts_with("\\\"") => end.saturating_add(2),
        QuoteStyle::Single(quote_byte) if suffix.as_bytes().first() == Some(&quote_byte) => {
            end.saturating_add(1)
        }
        _ => end,
    }
}

fn match_known_token_prefix(input: &str, index: usize) -> Option<usize> {
    if index > 0 {
        let prev = input.as_bytes().get(index.saturating_sub(1)).copied()?;
        if prev.is_ascii_alphanumeric() {
            return None;
        }
    }
    let tail = input.get(index..)?;
    let prefixes: &[(&str, usize)] = &[
        ("github_pat_", 20),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("ghr_", 16),
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("sk-live-", 16),
        ("sk-test-", 16),
        ("sk-", 16),
        ("glpat-", 16),
        ("xai-", 16),
        ("gsk_", 16),
        ("AIza", 16),
        ("hf_", 16),
        ("AKIA", 20),
        ("ASIA", 20),
    ];
    for &(prefix, min_len) in prefixes {
        if tail.starts_with(prefix) {
            let len = tail.bytes().take_while(|&byte| is_token_byte(byte)).count();
            if len >= min_len {
                return Some(len);
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
enum QuoteStyle {
    Single(u8),
    EscapedDouble,
}

const MAX_QUOTED_KEY_BYTES: usize = 128;

const SENSITIVE_ASSIGNMENT_KEYS: &[&str] = &[
    "aws_secret_access_key",
    "awssecretaccesskey",
    "proxy-authorization",
    "aws_access_key_id",
    "awsaccesskeyid",
    "aws_session_token",
    "awssessiontoken",
    "secret_access_key",
    "secretaccesskey",
    "dpop_private_key",
    "dpop-private-key",
    "dpopprivatekey",
    "x-access-token",
    "x-secret-key",
    "x-auth-token",
    "authorization",
    "refresh_token",
    "refresh-token",
    "refreshtoken",
    "client_secret",
    "client-secret",
    "clientsecret",
    "session_token",
    "session-token",
    "sessiontoken",
    "access_token",
    "access-token",
    "accesstoken",
    "bearer_token",
    "bearer-token",
    "bearertoken",
    "private_key",
    "private-key",
    "privatekey",
    "secret_key",
    "secret-key",
    "secretkey",
    "auth_token",
    "auth-token",
    "authtoken",
    "api_secret",
    "api-secret",
    "apisecret",
    "signing_key",
    "signing-key",
    "signingkey",
    "x-api-key",
    "password",
    "api_key",
    "api-key",
    "apikey",
    "passwd",
    "secret",
    "token",
];

const fn is_quoted_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/')
}

const fn is_sensitive_prefix_boundary(prev: u8, first: u8, second: Option<u8>) -> bool {
    !prev.is_ascii_alphanumeric()
        || ((prev.is_ascii_lowercase() || prev.is_ascii_digit()) && first.is_ascii_uppercase())
        || (prev.is_ascii_uppercase()
            && first.is_ascii_uppercase()
            && matches!(second, Some(byte) if byte.is_ascii_lowercase()))
}

fn match_sensitive_assignment(input: &str, index: usize) -> Option<(usize, usize)> {
    let tail = input.get(index..)?;
    let key_quote = if tail.starts_with("\\\"") {
        Some(QuoteStyle::EscapedDouble)
    } else if tail.starts_with('"') {
        Some(QuoteStyle::Single(b'"'))
    } else if tail.starts_with('\'') {
        Some(QuoteStyle::Single(b'\''))
    } else {
        None
    };

    let quote_offset = match key_quote {
        Some(QuoteStyle::EscapedDouble) => 2,
        Some(QuoteStyle::Single(_)) => 1,
        None => 0,
    };
    let after_quote = tail.get(quote_offset..)?;

    let (matched_key, mut cursor) =
        if let Some(style) = key_quote {
            let key_len = after_quote
                .bytes()
                .take(MAX_QUOTED_KEY_BYTES.saturating_add(1))
                .take_while(|&byte| is_quoted_key_byte(byte))
                .count();
            if key_len == 0 || key_len > MAX_QUOTED_KEY_BYTES {
                return None;
            }
            let raw_key = after_quote.get(..key_len)?;
            let close_pos = quote_offset.saturating_add(key_len);
            let after_close = match style {
                QuoteStyle::EscapedDouble => {
                    if !tail.get(close_pos..)?.starts_with("\\\"") {
                        return None;
                    }
                    close_pos.saturating_add(2)
                }
                QuoteStyle::Single(quote_byte) => {
                    if tail.as_bytes().get(close_pos).copied() != Some(quote_byte) {
                        return None;
                    }
                    close_pos.saturating_add(1)
                }
            };
            let matched = match_sensitive_key_suffix(raw_key)?;
            (matched, after_close)
        } else {
            let first_key_byte = after_quote.as_bytes().first().copied()?;
            if index > 0 {
                let prev = input.as_bytes().get(index.saturating_sub(1)).copied()?;
                let second = after_quote.as_bytes().get(1).copied();
                if !is_sensitive_prefix_boundary(prev, first_key_byte, second) {
                    return None;
                }
            }
            let mut matched = None;
            for &key in SENSITIVE_ASSIGNMENT_KEYS {
                if after_quote.len() < key.len() {
                    continue;
                }
                let Some(candidate) = after_quote.get(..key.len()) else {
                    continue;
                };
                if !candidate.eq_ignore_ascii_case(key) {
                    continue;
                }
                if after_quote.as_bytes().get(key.len()).is_some_and(|next| {
                    next.is_ascii_alphanumeric() || *next == b'_' || *next == b'-'
                }) {
                    continue;
                }
                matched = Some((key, key.len()));
                break;
            }
            matched?
        };

    let ws1 = tail
        .get(cursor..)?
        .bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    cursor = cursor.saturating_add(ws1);
    let sep = tail.as_bytes().get(cursor).copied()?;
    if sep != b'=' && sep != b':' {
        return None;
    }
    cursor = cursor.saturating_add(1);
    let ws2 = tail
        .get(cursor..)?
        .bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    cursor = cursor.saturating_add(ws2);

    let val_quote = match tail.get(cursor..) {
        Some(slice) if slice.starts_with("\\\"") => {
            cursor = cursor.saturating_add(2);
            Some(QuoteStyle::EscapedDouble)
        }
        Some(slice) if slice.starts_with('"') => {
            cursor = cursor.saturating_add(1);
            Some(QuoteStyle::Single(b'"'))
        }
        Some(slice) if slice.starts_with('\'') => {
            cursor = cursor.saturating_add(1);
            Some(QuoteStyle::Single(b'\''))
        }
        _ => None,
    };
    let val_start = cursor;
    let val_tail = tail.get(val_start..)?;
    let is_auth_header = matches!(matched_key, "authorization" | "proxy-authorization");
    if let Some(after_marker) = val_tail.strip_prefix(REDACTED_MARKER) {
        let extra_len = match val_quote {
            Some(style) => take_quoted_value_len(after_marker, style),
            None if is_auth_header => take_auth_header_value_len(after_marker),
            None => take_unquoted_assignment_len(after_marker),
        };
        if extra_len == 0 {
            return None;
        }
        return Some((
            val_start,
            val_start
                .saturating_add(REDACTED_MARKER.len())
                .saturating_add(extra_len),
        ));
    }

    let val_len = match val_quote {
        Some(style) => take_quoted_value_len(val_tail, style),
        None if is_auth_header => take_auth_header_value_len(val_tail),
        None => take_sensitive_auth_scheme_value_len(val_tail)
            .unwrap_or_else(|| take_unquoted_assignment_len(val_tail)),
    };
    if val_len >= 4 {
        Some((val_start, val_start.saturating_add(val_len)))
    } else {
        None
    }
}

fn match_sensitive_key_suffix(raw_key: &str) -> Option<&'static str> {
    let raw_bytes = raw_key.as_bytes();
    for &key in SENSITIVE_ASSIGNMENT_KEYS {
        if raw_key.len() < key.len() {
            continue;
        }
        let prefix_len = raw_key.len().saturating_sub(key.len());
        let Some(suffix) = raw_key.get(prefix_len..) else {
            continue;
        };
        if !suffix.eq_ignore_ascii_case(key) {
            continue;
        }
        if prefix_len == 0 {
            return Some(key);
        }
        let prev = raw_bytes.get(prefix_len.saturating_sub(1)).copied()?;
        let first = suffix.as_bytes().first().copied()?;
        let second = suffix.as_bytes().get(1).copied();
        if is_sensitive_prefix_boundary(prev, first, second) {
            return Some(key);
        }
    }
    None
}

fn take_auth_header_value_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut in_quote: Option<u8> = None;
    while index < bytes.len() {
        let Some(&byte) = bytes.get(index) else {
            break;
        };
        if matches!(byte, b'\r' | b'\n') {
            break;
        }
        if let Some(quote_byte) = in_quote {
            if byte == b'\\' && quote_byte == b'"' {
                index = advance_escaped_char(text, index);
                continue;
            }
            index = index.saturating_add(1);
            if byte == quote_byte {
                in_quote = None;
            }
            continue;
        }
        if matches!(byte, b'}' | b']') {
            break;
        }
        if byte == b'"' || byte == b'\'' {
            in_quote = Some(byte);
            index = index.saturating_add(1);
            continue;
        }
        index = index.saturating_add(1);
    }
    let clamped = text.floor_char_boundary(index.min(bytes.len()));
    text.get(..clamped)
        .map_or(0, |slice| slice.trim_end().len())
}

fn take_quoted_value_len(text: &str, style: QuoteStyle) -> usize {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let Some(&byte) = bytes.get(index) else {
            break;
        };
        if matches!(byte, b'\n' | b'\r') {
            return text.get(..index).map_or(0, |slice| slice.trim_end().len());
        }
        match style {
            QuoteStyle::EscapedDouble => {
                if byte == b'\\' && bytes.get(index.saturating_add(1)) == Some(&b'"') {
                    return index;
                }
                if byte == b'\\' {
                    index = advance_escaped_char(text, index);
                    continue;
                }
                index = index.saturating_add(1);
            }
            QuoteStyle::Single(quote_byte) => {
                if byte == b'\\' && quote_byte == b'"' {
                    index = advance_escaped_char(text, index);
                    continue;
                }
                if byte == quote_byte {
                    return index;
                }
                index = index.saturating_add(1);
            }
        }
    }
    text.trim_end_matches(['\r', '\n']).len()
}

fn take_unquoted_assignment_len(text: &str) -> usize {
    text.bytes()
        .take_while(|&byte| {
            !byte.is_ascii_whitespace()
                && !matches!(
                    byte,
                    b',' | b';' | b'}' | b']' | b')' | b'"' | b'\'' | b'\\' | b'<' | b'>'
                )
        })
        .count()
}

fn advance_escaped_char(text: &str, backslash_idx: usize) -> usize {
    let next_idx = backslash_idx.saturating_add(1);
    let Some(rest) = text.get(next_idx..) else {
        return text.len();
    };
    match rest.chars().next() {
        Some(ch) => next_idx.saturating_add(ch.len_utf8()),
        None => text.len(),
    }
}

const fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_redactor_scrubs_registered_literals_and_generic_tokens_without_leaking_in_debug() {
        let fake_literal = "custom-fake-literal-987654321";
        let redactor = TextRedactor::new().with_literal(fake_literal);
        let debug_repr = format!("{redactor:?}");
        assert!(!debug_repr.contains(fake_literal));
        assert!(debug_repr.contains("literal_count: 1"));

        let sample = format!(
            "token={fake_literal}, key=sk-test-fake-0123456789abcdef, auth=Bearer fake_bearer_token_12345"
        );
        let scrubbed = redactor.redact(&sample);
        assert!(!scrubbed.contains(fake_literal));
        assert!(!scrubbed.contains("sk-test-fake-0123456789abcdef"));
        assert!(!scrubbed.contains("fake_bearer_token_12345"));
        assert!(scrubbed.contains(REDACTED_MARKER));
    }

    #[test]
    fn text_redactor_scrubs_pem_private_key_blocks_fail_closed() {
        let pem =
            "prefix\n-----BEGIN PRIVATE KEY-----\nFAKEBODYDATA\n-----END PRIVATE KEY-----\nsuffix";
        let scrubbed = scrub_generic_secret_patterns(pem);
        assert_eq!(scrubbed, "prefix\n[REDACTED]\nsuffix");

        let unterminated = "prefix\n-----BEGIN RSA PRIVATE KEY-----\nFAKEUNTERMINATED";
        let scrubbed_unterminated = scrub_generic_secret_patterns(unterminated);
        assert_eq!(scrubbed_unterminated, "prefix\n[REDACTED]");
    }

    #[test]
    fn text_redactor_scrubs_full_authorization_header_values() {
        let header = "Authorization: Bearer fake_bearer_secret_987654\nNext: ok";
        let scrubbed = scrub_generic_secret_patterns(header);
        assert_eq!(scrubbed, "Authorization: [REDACTED]\nNext: ok");

        let proxy = "Proxy-Authorization: Basic ZmFrZTpzZWNyZXQ=";
        let scrubbed_proxy = scrub_generic_secret_patterns(proxy);
        assert_eq!(scrubbed_proxy, "Proxy-Authorization: [REDACTED]");
    }

    #[test]
    fn text_redactor_scrubs_prefixed_env_headers_camelcase_and_escaped_json_assignments() {
        let cases = [
            (
                "OPENAI_API_KEY=fake_openai_val_12345",
                "OPENAI_API_KEY=[REDACTED]",
            ),
            (
                "DATABASE_PASSWORD=fake_db_pass_98765",
                "DATABASE_PASSWORD=[REDACTED]",
            ),
            (
                "GITHUB_TOKEN=fake_gh_token_54321",
                "GITHUB_TOKEN=[REDACTED]",
            ),
            (
                "X-Auth-Token: fake_header_token_11111",
                "X-Auth-Token: [REDACTED]",
            ),
            (
                "X-Custom-Api-Key: fake_custom_api_22222",
                "X-Custom-Api-Key: [REDACTED]",
            ),
            (
                "servicePassword=fake_camel_pw_33333",
                "servicePassword=[REDACTED]",
            ),
            (
                "HTTPPassword=fake_acronym_pw_44444",
                "HTTPPassword=[REDACTED]",
            ),
            (
                r#"{\"api_key\": \"fake_escaped_json_55555\"}"#,
                r#"{\"api_key\": \"[REDACTED]\"}"#,
            ),
            (
                r#"{\"OPENAI_API_KEY\": \"fake_escaped_env_66666\"}"#,
                r#"{\"OPENAI_API_KEY\": \"[REDACTED]\"}"#,
            ),
            (
                r#"{\"servicePassword\": \"fake_escaped_camel_77777\"}"#,
                r#"{\"servicePassword\": \"[REDACTED]\"}"#,
            ),
            (
                r#"Authorization: Bearer \"fake_escaped_bearer_88888\""#,
                "Authorization: [REDACTED]",
            ),
            (
                r#"header Bearer \"fake_escaped_bearer_88888\""#,
                r#"header Bearer \"[REDACTED]\""#,
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(
                scrub_generic_secret_patterns(input),
                expected,
                "input: {input}"
            );
        }

        // Ordinary identifiers must not trigger false positives.
        let safe = "tokenizer=gpt4 betoken=abcd1234 my_secret_count=12345";
        assert_eq!(scrub_generic_secret_patterns(safe), safe);
    }

    #[test]
    fn text_redactor_applies_overlapping_registered_literals_longest_first() {
        let short_secret = "shared-secret";
        let long_secret = "shared-secret-extended-9999";
        let staggered = "extended-9999-tail-secret";

        // Register shorter literal BEFORE longer literal to prove insertion order cannot leak tails.
        let redactor = TextRedactor::new()
            .with_literal(short_secret)
            .with_literal(long_secret)
            .with_literal(staggered);

        let scrubbed_long = redactor.redact(&format!("value={long_secret}!"));
        assert_eq!(scrubbed_long, "value=[REDACTED]!");
        assert!(!scrubbed_long.contains("extended"));
        assert!(!scrubbed_long.contains("9999"));

        let scrubbed_staggered = redactor.redact("shared-secret-extended-9999-tail-secret");
        assert_eq!(scrubbed_staggered, "[REDACTED]");
        assert!(!scrubbed_staggered.contains("tail"));
    }
}
