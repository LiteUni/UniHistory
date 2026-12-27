use std::ffi::OsStr;
use std::path::Path;

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde_json::Value;
use unihistory_adapter_support::{identifiers, local_time};
use unihistory_core::time;

const MAX_TITLE_CHARS: usize = 70;
const EXPORT_FAILURES: &str = "export-failures.md";
const META_COMMENT_PREFIX: &str = "<!-- unihistory:";
const META_COMMENT_SUFFIX: &str = " -->";

#[derive(Clone, Copy, Debug)]
pub(super) struct Fence {
    ch: char,
    len: usize,
}

pub(super) fn fence_open(line: &str) -> Option<Fence> {
    let trimmed = strip_up_to_three_spaces(line)?;
    let mut chars = trimmed.chars();
    let ch = chars.next()?;
    if !matches!(ch, '`' | '~') {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    if ch == '`' && trimmed[len..].contains('`') {
        return None;
    }
    Some(Fence { ch, len })
}

pub(super) fn fence_close(line: &str, open: Fence) -> bool {
    let Some(trimmed) = strip_up_to_three_spaces(line) else {
        return false;
    };
    let len = trimmed.chars().take_while(|&c| c == open.ch).count();
    len >= open.len && trimmed[len..].bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn strip_up_to_three_spaces(line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    (spaces <= 3).then(|| &line[spaces..])
}

/// Converts column-0 ATX headings outside code fences to bold lines, removing `**` outside inline-code spans.
pub(super) fn strip_hashes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut open_fence: Option<Fence> = None;

    for (index, raw_line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let (line, cr) = raw_line
            .strip_suffix('\r')
            .map_or((raw_line, ""), |stripped| (stripped, "\r"));
        if let Some(fence) = open_fence {
            if fence_close(line, fence) {
                open_fence = None;
            }
            out.push_str(raw_line);
            continue;
        }
        if let Some(fence) = fence_open(line) {
            open_fence = Some(fence);
            out.push_str(raw_line);
            continue;
        }
        if let Some(bold) = heading_to_bold(line) {
            out.push_str(&bold);
            out.push_str(cr);
        } else {
            out.push_str(raw_line);
        }
    }

    out
}

fn heading_to_bold(line: &str) -> Option<String> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after_hashes = &line[hashes..];
    let first = after_hashes.bytes().next()?;
    if !matches!(first, b' ' | b'\t') {
        return None;
    }
    let inner = after_hashes.trim();
    if inner.is_empty() {
        return None;
    }
    let cleaned = remove_double_asterisks_outside_code(inner);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("**{trimmed}**"))
}

fn remove_double_asterisks_outside_code(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'`' {
            let tick_len = bytes[index..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close_end) = find_closing_ticks(bytes, index + tick_len, tick_len) {
                out.push_str(&text[index..close_end]);
                index = close_end;
            } else {
                out.push_str(&text[index..index + tick_len]);
                index += tick_len;
            }
        } else if bytes[index..].starts_with(b"**") {
            index += 2;
        } else {
            let ch = text[index..]
                .chars()
                .next()
                .expect("index is on a UTF-8 char boundary");
            out.push(ch);
            index += ch.len_utf8();
        }
    }

    out
}

fn find_closing_ticks(bytes: &[u8], start: usize, tick_len: usize) -> Option<usize> {
    let mut index = start;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let run = bytes[index..].iter().take_while(|&&b| b == b'`').count();
            if run == tick_len {
                return Some(index + run);
            }
            index += run;
        } else {
            index += 1;
        }
    }
    None
}

fn max_backtick_run(text: &str) -> usize {
    let mut best = 0;
    let mut current = 0;
    for byte in text.bytes() {
        if byte == b'`' {
            current += 1;
            if current > best {
                best = current;
            }
        } else {
            current = 0;
        }
    }
    best
}

pub(super) fn code_fence(content: &str, lang: &str) -> String {
    let fence = "`".repeat(max_backtick_run(content).max(2) + 1);
    format!("{fence}{lang}\n{content}\n{fence}")
}

/// Formats a metadata or inline-label value as inline code when safe, or a JSON string otherwise.
pub(super) fn format_meta_value(value: &str) -> String {
    let needs_json = value.is_empty()
        || value.contains(['`', '\n', '\r'])
        || value.starts_with([' ', '\t', '"'])
        || value.ends_with([' ', '\t']);
    if needs_json {
        serde_json::to_string(value).expect("strings serialize to JSON")
    } else {
        format!("`{value}`")
    }
}

/// Formats an inline code span, widening the delimiter run when `value` contains backticks.
pub(super) fn inline_code(value: &str) -> String {
    let tick_len = max_backtick_run(value) + 1;
    let ticks = "`".repeat(tick_len);
    let pad = value.starts_with('`')
        || value.ends_with('`')
        || (value.starts_with(' ') && value.ends_with(' ') && !value.trim().is_empty());
    if pad {
        format!("{ticks} {value} {ticks}")
    } else {
        format!("{ticks}{value}{ticks}")
    }
}

pub(super) fn parse_meta_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(decoded) = parse_inline_code_span(trimmed) {
        return decoded;
    }
    if trimmed.starts_with('"')
        && let Ok(decoded) = serde_json::from_str::<String>(trimmed)
    {
        return decoded;
    }
    trimmed.to_owned()
}

fn parse_inline_code_span(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'`') {
        return None;
    }
    let tick_len = bytes.iter().take_while(|&&b| b == b'`').count();
    let close_end = find_closing_ticks(bytes, tick_len, tick_len)?;
    if close_end != bytes.len() {
        return None;
    }
    let inner = &text[tick_len..bytes.len() - tick_len];
    let stripped = if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && inner.bytes().any(|b| b != b' ')
    {
        &inner[1..inner.len() - 1]
    } else {
        inner
    };
    Some(stripped.to_owned())
}

pub(super) fn sanitize_filename(title: &str) -> String {
    let filtered: String = title
        .chars()
        .filter(|&ch| {
            !matches!(
                ch,
                '\\' | '/' | '*' | '?' | ':' | '"' | '<' | '>' | '|' | '\x00'..='\x1f'
            )
        })
        .collect();
    let trimmed = filtered.trim().trim_end_matches(['.', ' ']);
    let truncated: String = trimmed.chars().take(MAX_TITLE_CHARS).collect();
    let final_stem = truncated.trim().trim_end_matches(['.', ' ']);
    if final_stem.is_empty() {
        "Untitled".to_owned()
    } else {
        final_stem.to_owned()
    }
}

pub(super) fn clean_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "Untitled" | "Untitled_Conversation") {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub(super) fn strip_filename_prefix(stem: &str) -> &str {
    // Match `YYYYMMDD-HHmmss-` before the shorter `NNN-` fallback.
    if stem.len() >= 16 {
        let bytes = stem.as_bytes();
        let is_timestamp = bytes[..8].iter().all(u8::is_ascii_digit)
            && bytes[8] == b'-'
            && bytes[9..15].iter().all(u8::is_ascii_digit)
            && bytes[15] == b'-';
        if is_timestamp {
            return &stem[16..];
        }
    }
    let digits = stem.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && stem.as_bytes().get(digits) == Some(&b'-') {
        return &stem[digits + 1..];
    }
    stem
}

pub(super) fn parse_filename_timestamp(stem: &str) -> Option<String> {
    if stem.len() < 15 {
        return None;
    }
    let bytes = stem.as_bytes();
    let valid_prefix = bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'-'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && (stem.len() == 15 || bytes[15] == b'-');
    if !valid_prefix {
        return None;
    }
    let local = DateTime::strptime("%Y%m%d-%H%M%S", &stem[..15]).ok()?;
    let timestamp = local_zone()
        .to_ambiguous_timestamp(local)
        .compatible()
        .ok()?;
    time::from_unix_millis(timestamp.as_millisecond())
}

pub(super) fn local_zone() -> TimeZone {
    TimeZone::try_system().unwrap_or(TimeZone::UTC)
}

pub(super) fn format_afterchat_time(rfc3339: &str) -> String {
    let timestamp = time::parse(rfc3339).unwrap_or_else(Timestamp::now);
    let zone = local_zone();
    let local = zone.to_datetime(timestamp);
    let offset = zone.to_offset(timestamp).seconds();
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.unsigned_abs();
    let hours = abs / 3600;
    let minutes = (abs % 3600) / 60;
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {sign}{hours:02}:{minutes:02}",
        local.year(),
        local.month(),
        local.day(),
        local.hour(),
        local.minute(),
        local.second(),
    )
}

pub(super) fn format_filename_timestamp(rfc3339: &str) -> String {
    let timestamp = time::parse(rfc3339).unwrap_or_else(Timestamp::now);
    let local = local_zone().to_datetime(timestamp);
    local.strftime("%Y%m%d-%H%M%S").to_string()
}

pub(super) fn zip_dos_time(rfc3339: &str) -> zip::DateTime {
    let Some(timestamp) = time::parse(rfc3339) else {
        return zip::DateTime::default();
    };
    let local = local_zone().to_datetime(timestamp);
    let Ok(year) = u16::try_from(local.year()) else {
        return zip::DateTime::default();
    };
    if !(1980..=2107).contains(&year) {
        return zip::DateTime::default();
    }
    let (Ok(month), Ok(day), Ok(hour), Ok(minute), Ok(second)) = (
        u8::try_from(local.month()),
        u8::try_from(local.day()),
        u8::try_from(local.hour()),
        u8::try_from(local.minute()),
        u8::try_from(local.second()),
    ) else {
        return zip::DateTime::default();
    };
    zip::DateTime::from_date_and_time(year, month, day, hour, minute, second).unwrap_or_default()
}

pub(super) fn parse_afterchat_time(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(rfc3339) = afterchat_time_to_rfc3339(trimmed)
        && let Some(normalized) = time::normalize(&rfc3339)
    {
        return Some(normalized);
    }
    time::normalize(trimmed).or_else(|| local_time::parse(trimmed).ok())
}

fn afterchat_time_to_rfc3339(raw: &str) -> Option<String> {
    // Matches `YYYY-MM-DD HH:mm:ss ±HH:MM` (or without the space before offset / with `Z`).
    let bytes = raw.as_bytes();
    if bytes.len() < 19 || !bytes[..19].is_ascii() || bytes[10] != b' ' {
        return None;
    }
    let date = &raw[..10];
    let clock = &raw[11..19];
    let rest = raw[19..].trim_start();
    if rest.is_empty() {
        return None;
    }
    Some(format!("{date}T{clock}{rest}"))
}

/// Encodes JSON as a single-line HTML comment, escaping `-` before `-` or `>` so `--` and `-->` never appear.
pub(super) fn encode_meta_comment(value: &Value) -> String {
    let compact = serde_json::to_string(value).expect("metadata comment serializes to JSON");
    let escaped = escape_html_comment_dashes(&compact);
    format!("{META_COMMENT_PREFIX}{escaped}{META_COMMENT_SUFFIX}")
}

fn escape_html_comment_dashes(compact: &str) -> String {
    if !compact.contains('-') {
        return compact.to_owned();
    }
    let bytes = compact.as_bytes();
    let mut out = String::with_capacity(compact.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'-' && matches!(bytes.get(index + 1), Some(b'-' | b'>')) {
            out.push_str("\\u002d");
            index += 1;
        } else {
            let ch = compact[index..]
                .chars()
                .next()
                .expect("index is on a UTF-8 char boundary");
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

pub(super) fn decode_meta_comment(line: &str) -> Option<Value> {
    let trimmed = line.trim_end_matches([' ', '\t']);
    let inner = trimmed
        .strip_prefix(META_COMMENT_PREFIX)?
        .strip_suffix(META_COMMENT_SUFFIX)?;
    serde_json::from_str(inner).ok()
}

pub(super) fn digest_body(body: &str) -> String {
    let trimmed = body.trim_end_matches('\n');
    identifiers::sha256_hex(trimmed.as_bytes())[..16].to_owned()
}

pub(super) fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = strip_ascii_prefix_ignore_case(trimmed, "https://")
        .or_else(|| strip_ascii_prefix_ignore_case(trimmed, "http://"))
        .unwrap_or(trimmed);
    let without_www =
        strip_ascii_prefix_ignore_case(without_scheme, "www.").unwrap_or(without_scheme);
    let without_trailing = without_www.trim_end_matches('/');
    if let Some(rest) = strip_ascii_prefix_ignore_case(without_trailing, "gemini.google.com/u/") {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            let after_digits = &rest[digits..];
            if after_digits.is_empty() {
                return "gemini.google.com".to_owned();
            }
            if let Some(path) = after_digits.strip_prefix('/') {
                return format!("gemini.google.com/{path}");
            }
        }
    }
    without_trailing.to_owned()
}

pub(super) fn is_generic_root_url(normalized: &str) -> bool {
    let without_query = match normalized.split_once('?') {
        Some((_, query)) if !query.is_empty() => return false,
        Some((before, _)) => before,
        None => normalized,
    };
    let without_fragment = without_query
        .split_once('#')
        .map_or(without_query, |(before, _)| before);
    let Some((_, path)) = without_fragment.split_once('/') else {
        return true;
    };
    let path = path.trim_end_matches('/');
    path.is_empty()
        || matches!(
            path.to_ascii_lowercase().as_str(),
            "app" | "chat" | "chats" | "c" | "new" | "home" | "conversation" | "conversations"
        )
}

fn strip_ascii_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

pub(super) fn is_export_failures_name(path_str: &str) -> bool {
    let name = path_str.rsplit(['/', '\\']).next().unwrap_or(path_str);
    name.eq_ignore_ascii_case(EXPORT_FAILURES)
}

pub(super) fn has_markdown_extension(name: impl AsRef<OsStr>) -> bool {
    Path::new(name.as_ref())
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

pub(super) fn has_zip_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}
