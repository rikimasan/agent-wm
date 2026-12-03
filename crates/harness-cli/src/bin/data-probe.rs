//! Native Rust zero-LLM full-file structured-data profiler (`data-probe`).
//! Scans entire CSV, TSV, JSON, NDJSON/JSONL, and SQLite files deterministically to surface
//! schema drift, mixed types/currency formats, late-appearing nulls, ragged rows, and encoding anomalies.

use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::Path,
    process,
};

use rusqlite::{types::ValueRef, Connection, OpenFlags};
use serde::Serialize;
use serde_json::{json, Map, Value};

const MAX_DISTINCT: usize = 1000;
const MAX_SQLITE_ROWS: usize = 50_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DataFormat {
    Auto,
    Csv,
    Tsv,
    Json,
    Ndjson,
    Sqlite,
}

impl DataFormat {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "csv" => Some(Self::Csv),
            "tsv" => Some(Self::Tsv),
            "json" => Some(Self::Json),
            "ndjson" => Some(Self::Ndjson),
            "sqlite" => Some(Self::Sqlite),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Json => "json",
            Self::Ndjson => "ndjson",
            Self::Sqlite => "sqlite",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ColumnProfile {
    name: String,
    present: usize,
    null_or_empty: usize,
    distinct_count: usize,
    distinct_capped: bool,
    types: BTreeMap<&'static str, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_num: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_num: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_negative: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_positive: Option<bool>,
    samples: Vec<String>,
    first_present_row: usize,
    first_null_row: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableProfile {
    name: String,
    row_count: usize,
    profiled_rows: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    columns: Vec<ColumnProfile>,
    anomalies: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MalformedLines {
    count: usize,
    sample_lines: Vec<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RaggedSample {
    row: usize,
    cols: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RaggedRows {
    count: usize,
    expected_cols: usize,
    sample_rows: Vec<RaggedSample>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FileReport {
    file: String,
    format: &'static str,
    bytes: usize,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    row_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    malformed_lines: Option<MalformedLines>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ragged_rows: Option<RaggedRows>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_level_keys: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    json_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    columns: Option<Vec<ColumnProfile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tables: Option<Vec<TableProfile>>,
    anomalies: Vec<String>,
}

struct Classified {
    val_type: &'static str,
    num: Option<f64>,
    num_style: Option<String>,
    str_val: String,
}

fn strip_currency_token(s: &str) -> Option<(&'static str, &str)> {
    let trimmed = s.trim_start();
    for (sym, label) in [
        ("$", "$"),
        ("€", "€"),
        ("£", "£"),
        ("¥", "¥"),
        ("₹", "₹"),
    ] {
        if let Some(rest) = trimmed.strip_prefix(sym) {
            return Some((label, rest));
        }
    }
    if trimmed.len() >= 3 {
        let head = &trimmed[..3];
        for (code, label) in [("USD", "USD"), ("EUR", "EUR"), ("GBP", "GBP")] {
            if head.eq_ignore_ascii_case(code) {
                return Some((label, &trimmed[3..]));
            }
        }
    }
    None
}

fn strip_currency_suffix(s: &str) -> Option<(&'static str, &str)> {
    let trimmed = s.trim_end();
    for (sym, label) in [
        ("$", "$"),
        ("€", "€"),
        ("£", "£"),
        ("¥", "¥"),
        ("₹", "₹"),
    ] {
        if let Some(rest) = trimmed.strip_suffix(sym) {
            return Some((label, rest));
        }
    }
    if trimmed.len() >= 3 {
        let start = trimmed.len() - 3;
        if trimmed.is_char_boundary(start) {
            let tail = &trimmed[start..];
            for (code, label) in [("USD", "USD"), ("EUR", "EUR"), ("GBP", "GBP")] {
                if tail.eq_ignore_ascii_case(code) {
                    return Some((label, &trimmed[..start]));
                }
            }
        }
    }
    None
}

fn parse_unsigned_grouped_or_plain(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (i, Some(f))
        }
        None => (s, None),
    };
    if int_part.is_empty() {
        return None;
    }
    let valid_int = if int_part.contains(',') {
        let mut parts = int_part.split(',');
        let first = parts.next().unwrap_or("");
        (1..=3).contains(&first.len())
            && first.bytes().all(|b| b.is_ascii_digit())
            && parts.all(|p| p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit()))
    } else {
        int_part.bytes().all(|b| b.is_ascii_digit())
    };
    if !valid_int {
        return None;
    }
    let _ = frac_part;
    s.replace(',', "").parse::<f64>().ok().filter(|n| n.is_finite())
}

fn parse_plain_number(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    if matches!(bytes.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut digits_before = 0;
    while matches!(bytes.get(i), Some(b'0'..=b'9')) {
        digits_before += 1;
        i += 1;
    }
    let mut digits_after = 0;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            digits_after += 1;
            i += 1;
        }
    }
    if digits_before == 0 && digits_after == 0 {
        return None;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        if i == exp_start {
            return None;
        }
    }
    if i != bytes.len() {
        return None;
    }
    s.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn parse_comma_number(s: &str) -> Option<f64> {
    let rest = s.strip_prefix('+').or_else(|| s.strip_prefix('-')).unwrap_or(s);
    if !rest.contains(',') {
        return None;
    }
    let val = parse_unsigned_grouped_or_plain(rest)?;
    Some(if s.starts_with('-') { -val } else { val })
}

fn is_percent_str(s: &str) -> bool {
    let Some(body) = s.strip_suffix('%') else {
        return false;
    };
    let rest = body.strip_prefix('+').or_else(|| body.strip_prefix('-')).unwrap_or(body);
    let (int_p, frac_p) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    !int_p.is_empty()
        && int_p.bytes().all(|b| b.is_ascii_digit())
        && frac_p.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 10 {
        return false;
    }
    let digs = |rng: std::ops::Range<usize>| b[rng].iter().all(|c| c.is_ascii_digit());
    if !(digs(0..4) && b[4] == b'-' && digs(5..7) && b[7] == b'-' && digs(8..10)) {
        return false;
    }
    if b.len() == 10 {
        return true;
    }
    if !matches!(b[10], b'T' | b' ') || b.len() < 16 {
        return false;
    }
    if !(digs(11..13) && b[13] == b':' && digs(14..16)) {
        return false;
    }
    let mut i = 16;
    if b.get(i) == Some(&b':') {
        if b.len() < i + 3 || !digs(i + 1..i + 3) {
            return false;
        }
        i += 3;
        if b.get(i) == Some(&b'.') {
            i += 1;
            let start = i;
            while matches!(b.get(i), Some(b'0'..=b'9')) {
                i += 1;
            }
            if i == start {
                return false;
            }
        }
    }
    if i == b.len() {
        return true;
    }
    if b[i] == b'Z' && i + 1 == b.len() {
        return true;
    }
    if matches!(b[i], b'+' | b'-') {
        let rest = &b[i + 1..];
        return (rest.len() == 4 && rest.iter().all(|c| c.is_ascii_digit()))
            || (rest.len() == 5
                && rest[0].is_ascii_digit()
                && rest[1].is_ascii_digit()
                && rest[2] == b':'
                && rest[3].is_ascii_digit()
                && rest[4].is_ascii_digit());
    }
    false
}

fn is_other_date(s: &str) -> bool {
    // 1) MM/DD/YYYY or DD-MM-YY
    for sep in ['/', '-'] {
        let parts: Vec<&str> = s.split(sep).collect();
        if parts.len() == 3
            && (1..=2).contains(&parts[0].len())
            && (1..=2).contains(&parts[1].len())
            && (2..=4).contains(&parts[2].len())
            && parts.iter().all(|p| p.bytes().all(|c| c.is_ascii_digit()))
        {
            return true;
        }
    }
    // 2) "Jan 2, 2026"
    let mut words = s.split_whitespace();
    let Some(mon) = words.next() else { return false };
    let Some(day) = words.next() else { return false };
    let Some(year) = words.next() else { return false };
    if words.next().is_some() {
        return false;
    }
    let mon_pre = if mon.len() >= 3 && mon.is_char_boundary(3) {
        &mon[..3]
    } else {
        return false;
    };
    let valid_mon = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]
        .iter()
        .any(|m| mon_pre.eq_ignore_ascii_case(m))
        && mon.bytes().all(|c| c.is_ascii_alphabetic());
    let day_clean = day.strip_suffix(',').unwrap_or(day);
    valid_mon
        && (1..=2).contains(&day_clean.len())
        && day_clean.bytes().all(|c| c.is_ascii_digit())
        && year.len() == 4
        && year.bytes().all(|c| c.is_ascii_digit())
}

fn classify_str(raw: &str) -> Classified {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") {
        return Classified { val_type: "boolean", num: None, num_style: None, str_val: s.to_string() };
    }
    if is_percent_str(s) {
        return Classified { val_type: "percent_str", num: None, num_style: None, str_val: s.to_string() };
    }
    // Accounting parens: `($1,234.56)` or `(45.00)`
    if let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        let inner = inner.trim();
        let (pre_cur, rest) = match strip_currency_token(inner) {
            Some((c, r)) => (Some(c), r.trim()),
            None => (None, inner),
        };
        let (suf_cur, num_s) = match strip_currency_suffix(rest) {
            Some((c, r)) => (Some(c), r.trim()),
            None => (None, rest),
        };
        if let Some(v) = parse_unsigned_grouped_or_plain(num_s) {
            let style = match pre_cur.or(suf_cur) {
                Some(c) => format!("parens:{c}"),
                None => "accounting_parens".into(),
            };
            return Classified {
                val_type: "currency_str",
                num: Some(-v),
                num_style: Some(style),
                str_val: s.to_string(),
            };
        }
    }
    // Prefix currency: `-$1,234.56`, `EUR 99.00`, `$-12.50`
    {
        let (neg1, after_s1) = if let Some(r) = s.strip_prefix('-') {
            (true, r.trim_start())
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r.trim_start())
        } else {
            (false, s)
        };
        if let Some((cur, after_cur)) = strip_currency_token(after_s1) {
            let after_cur = after_cur.trim_start();
            let (neg2, num_s) = if let Some(r) = after_cur.strip_prefix('-') {
                (true, r.trim_start())
            } else if let Some(r) = after_cur.strip_prefix('+') {
                (false, r.trim_start())
            } else {
                (false, after_cur)
            };
            if let Some(v) = parse_unsigned_grouped_or_plain(num_s) {
                let signed = if neg1 || neg2 { -v } else { v };
                return Classified {
                    val_type: "currency_str",
                    num: Some(signed),
                    num_style: Some(format!("currency:{cur}")),
                    str_val: s.to_string(),
                };
            }
        }
    }
    // Suffix currency: `99.00 EUR`, `-12.50$`
    {
        let (neg, after_sign) = if let Some(r) = s.strip_prefix('-') {
            (true, r.trim_start())
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r.trim_start())
        } else {
            (false, s)
        };
        if let Some((cur, num_s)) = strip_currency_suffix(after_sign) {
            if let Some(v) = parse_unsigned_grouped_or_plain(num_s.trim()) {
                return Classified {
                    val_type: "currency_str",
                    num: Some(if neg { -v } else { v }),
                    num_style: Some(format!("currency:{cur}")),
                    str_val: s.to_string(),
                };
            }
        }
    }
    if is_iso_date(s) {
        return Classified { val_type: "date_iso", num: None, num_style: None, str_val: s.to_string() };
    }
    if is_other_date(s) {
        return Classified { val_type: "date_other", num: None, num_style: None, str_val: s.to_string() };
    }
    if let Some(v) = parse_plain_number(s) {
        return Classified { val_type: "number", num: Some(v), num_style: Some("plain".into()), str_val: s.to_string() };
    }
    if let Some(v) = parse_comma_number(s) {
        return Classified { val_type: "number", num: Some(v), num_style: Some("comma_grouped".into()), str_val: s.to_string() };
    }
    Classified {
        val_type: "string",
        num: None,
        num_style: None,
        str_val: s.chars().take(80).collect(),
    }
}

fn classify_value(val: &Value) -> Classified {
    match val {
        Value::Number(n) => {
            let f = n.as_f64().filter(|x| x.is_finite());
            Classified {
                val_type: "number",
                num: f,
                num_style: Some("plain".into()),
                str_val: n.to_string(),
            }
        }
        Value::Bool(b) => Classified {
            val_type: "boolean",
            num: None,
            num_style: None,
            str_val: b.to_string(),
        },
        Value::Array(_) => Classified {
            val_type: "array",
            num: None,
            num_style: None,
            str_val: val.to_string().chars().take(80).collect(),
        },
        Value::Object(_) => Classified {
            val_type: "object",
            num: None,
            num_style: None,
            str_val: val.to_string().chars().take(80).collect(),
        },
        Value::String(s) => classify_str(s),
        Value::Null => Classified {
            val_type: "string",
            num: None,
            num_style: None,
            str_val: String::new(),
        },
    }
}

struct ColAcc {
    name: String,
    present: usize,
    null_or_empty: usize,
    distinct: HashSet<String>,
    distinct_capped: bool,
    types: BTreeMap<&'static str, usize>,
    type_order: Vec<&'static str>,
    num_styles: Vec<String>,
    min_num: Option<f64>,
    max_num: Option<f64>,
    has_negative: bool,
    has_positive: bool,
    samples: Vec<String>,
    first_present_row: usize,
    first_null_row: Option<usize>,
    non_null_before_null: usize,
    first_missing_row: Option<usize>,
}

impl ColAcc {
    fn new(name: String, row_num: usize) -> Self {
        Self {
            name,
            present: 0,
            null_or_empty: 0,
            distinct: HashSet::new(),
            distinct_capped: false,
            types: BTreeMap::new(),
            type_order: Vec::new(),
            num_styles: Vec::new(),
            min_num: None,
            max_num: None,
            has_negative: false,
            has_positive: false,
            samples: Vec::new(),
            first_present_row: row_num,
            first_null_row: None,
            non_null_before_null: 0,
            first_missing_row: None,
        }
    }
}

struct RowProfiler {
    cols: Vec<ColAcc>,
    col_idx: std::collections::HashMap<String, usize>,
    row_count: usize,
    max_samples: usize,
    track_drift: bool,
}

impl RowProfiler {
    fn new(max_samples: usize, track_drift: bool) -> Self {
        Self {
            cols: Vec::new(),
            col_idx: std::collections::HashMap::new(),
            row_count: 0,
            max_samples,
            track_drift,
        }
    }

    fn ensure(&mut self, name: &str, row_num: usize) -> usize {
        if let Some(&idx) = self.col_idx.get(name) {
            return idx;
        }
        let idx = self.cols.len();
        self.cols.push(ColAcc::new(name.to_string(), row_num));
        self.col_idx.insert(name.to_string(), idx);
        idx
    }

    fn init_columns(&mut self, headers: &[String]) {
        for h in headers {
            self.ensure(h, 1);
        }
    }

    fn add_field(&mut self, key: &str, val: &Value, row_num: usize) -> usize {
        let idx = self.ensure(key, row_num);
        let c = &mut self.cols[idx];
        c.present += 1;
        let is_empty = match val {
            Value::Null => true,
            Value::String(s) => s.trim().is_empty(),
            _ => false,
        };
        if is_empty {
            c.null_or_empty += 1;
            if c.first_null_row.is_none() {
                c.first_null_row = Some(row_num);
            }
            return idx;
        }
        if c.first_null_row.is_none() {
            c.non_null_before_null += 1;
        }
        let cls = classify_value(val);
        if !c.types.contains_key(cls.val_type) {
            c.type_order.push(cls.val_type);
        }
        *c.types.entry(cls.val_type).or_insert(0) += 1;
        if let Some(style) = cls.num_style {
            if !c.num_styles.contains(&style) {
                c.num_styles.push(style);
            }
        }
        if let Some(n) = cls.num {
            if n.is_finite() {
                c.min_num = Some(match c.min_num {
                    Some(prev) => prev.min(n),
                    None => n,
                });
                c.max_num = Some(match c.max_num {
                    Some(prev) => prev.max(n),
                    None => n,
                });
                if n < 0.0 {
                    c.has_negative = true;
                }
                if n > 0.0 {
                    c.has_positive = true;
                }
            }
        }
        if !c.distinct.contains(&cls.str_val) {
            if c.distinct.len() < MAX_DISTINCT {
                c.distinct.insert(cls.str_val.clone());
            } else {
                c.distinct_capped = true;
            }
            if c.samples.len() < self.max_samples {
                c.samples.push(cls.str_val);
            }
        }
        idx
    }

    fn add_object_row(&mut self, obj: &Map<String, Value>, row_num: usize) {
        self.row_count += 1;
        let mut seen = HashSet::with_capacity(obj.len());
        for (k, v) in obj {
            let idx = self.add_field(k, v, row_num);
            seen.insert(idx);
        }
        if self.track_drift {
            for (idx, c) in self.cols.iter_mut().enumerate() {
                if !seen.contains(&idx) && c.first_missing_row.is_none() {
                    c.first_missing_row = Some(row_num);
                }
            }
        }
    }

    fn add_delimited_row(&mut self, headers: &[String], fields: &[String], row_num: usize) {
        self.row_count += 1;
        for (c_i, h) in headers.iter().enumerate() {
            let v = fields.get(c_i).map(String::as_str).unwrap_or("");
            self.add_field(h, &Value::String(v.to_string()), row_num);
        }
    }

    fn finalize(self) -> (Vec<ColumnProfile>, Vec<String>) {
        let mut columns = Vec::with_capacity(self.cols.len());
        let mut anomalies = Vec::new();
        for c in self.cols {
            if c.type_order.len() > 1 {
                let summary: Vec<String> = c
                    .type_order
                    .iter()
                    .map(|t| format!("{t}({})", c.types.get(t).copied().unwrap_or(0)))
                    .collect();
                anomalies.push(format!("Mixed value types in \"{}\": {}", c.name, summary.join(", ")));
            }
            if c.num_styles.len() > 1 {
                anomalies.push(format!(
                    "Mixed numeric/currency formats in \"{}\": {}",
                    c.name,
                    c.num_styles.join(", ")
                ));
            }
            if let Some(first_null) = c.first_null_row {
                if c.non_null_before_null >= 5 {
                    anomalies.push(format!(
                        "Late-appearing null/empty in \"{}\" first at row {} (after {} populated rows)",
                        c.name, first_null, c.non_null_before_null
                    ));
                }
            }
            if self.track_drift && self.row_count > 1 {
                if c.first_present_row > 1 {
                    anomalies.push(format!(
                        "Schema drift: key \"{}\" first appears at row {} (present in {}/{} rows)",
                        c.name, c.first_present_row, c.present, self.row_count
                    ));
                } else if c.present < self.row_count {
                    if let Some(first_missing) = c.first_missing_row {
                        anomalies.push(format!(
                            "Schema drift: key \"{}\" first missing at row {} (present in {}/{} rows)",
                            c.name, first_missing, c.present, self.row_count
                        ));
                    }
                }
            }
            let has_num = c.min_num.is_some();
            columns.push(ColumnProfile {
                name: c.name,
                present: c.present,
                null_or_empty: c.null_or_empty,
                distinct_count: c.distinct.len(),
                distinct_capped: c.distinct_capped,
                types: c.types,
                min_num: c.min_num,
                max_num: c.max_num,
                has_negative: has_num.then_some(c.has_negative),
                has_positive: has_num.then_some(c.has_positive),
                samples: c.samples,
                first_present_row: c.first_present_row,
                first_null_row: c.first_null_row,
            });
        }
        (columns, anomalies)
    }
}

struct DelimitedRow {
    line: usize,
    fields: Vec<String>,
}

fn parse_delimited(text: &str, delim: char) -> (Vec<DelimitedRow>, bool) {
    let mut rows = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut line = 1usize;
    let mut start_line = 1usize;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_quotes {
            if ch == '"' {
                if chars.get(i + 1) == Some(&'"') {
                    field.push('"');
                    i += 2;
                } else {
                    in_quotes = false;
                    i += 1;
                }
            } else {
                if ch == '\n' {
                    line += 1;
                }
                field.push(ch);
                i += 1;
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
            i += 1;
        } else if ch == delim {
            fields.push(std::mem::take(&mut field));
            i += 1;
        } else if ch == '\r' || ch == '\n' {
            fields.push(std::mem::take(&mut field));
            if !(fields.len() == 1 && fields[0].is_empty()) {
                rows.push(DelimitedRow {
                    line: start_line,
                    fields: std::mem::take(&mut fields),
                });
            } else {
                fields.clear();
            }
            i += if ch == '\r' && chars.get(i + 1) == Some(&'\n') { 2 } else { 1 };
            line += 1;
            start_line = line;
        } else {
            field.push(ch);
            i += 1;
        }
    }
    if !field.is_empty() || !fields.is_empty() {
        fields.push(field);
        if !(fields.len() == 1 && fields[0].is_empty()) {
            rows.push(DelimitedRow { line: start_line, fields });
        }
    }
    (rows, in_quotes)
}

fn decode_text(buf: &[u8]) -> (String, Vec<String>) {
    let mut anomalies = Vec::new();
    let has_bom = buf.len() >= 3 && buf[0] == 0xef && buf[1] == 0xbb && buf[2] == 0xbf;
    if has_bom {
        anomalies.push("UTF-8 BOM (EF BB BF) present at start of file".into());
    }
    let slice = if has_bom { &buf[3..] } else { buf };
    let text = String::from_utf8_lossy(slice).into_owned();
    if text.contains('\u{FFFD}') {
        anomalies.push("Invalid UTF-8 byte sequence detected (U+FFFD replacement character)".into());
    }
    let ctrl_count = text
        .chars()
        .filter(|&c| {
            let cp = c as u32;
            cp <= 0x08 || cp == 0x0b || cp == 0x0c || (0x0e..=0x1f).contains(&cp)
        })
        .count();
    if ctrl_count > 0 {
        anomalies.push(format!("Contains {ctrl_count} non-whitespace control character(s)"));
    }
    (text, anomalies)
}

fn detect_format(file_path: &str, buf: &[u8]) -> DataFormat {
    if buf.len() >= 16 && &buf[..16] == b"SQLite format 3\0" {
        return DataFormat::Sqlite;
    }
    let ext = Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "tsv" | "tab" => return DataFormat::Tsv,
        "csv" => return DataFormat::Csv,
        "ndjson" | "jsonl" => return DataFormat::Ndjson,
        "json" => return DataFormat::Json,
        "sqlite" | "sqlite3" | "db" => return DataFormat::Sqlite,
        _ => {}
    }
    let head_len = buf.len().min(8192);
    let (head_raw, _) = decode_text(&buf[..head_len]);
    let head = head_raw.trim_start();
    if head.starts_with('[') || head.starts_with('{') {
        let (full, _) = decode_text(buf);
        if serde_json::from_str::<Value>(&full).is_ok() {
            return DataFormat::Json;
        }
        return DataFormat::Ndjson;
    }
    let first = head.lines().next().unwrap_or("");
    let tabs = first.matches('\t').count();
    let commas = first.matches(',').count();
    if tabs > commas { DataFormat::Tsv } else { DataFormat::Csv }
}

fn sqlite_val_to_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(format!("<blob {} B>", bytes.len())),
    }
}

fn profile_sqlite(file_path: &str, bytes: usize, max_samples: usize) -> FileReport {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(file_path, flags) {
        Ok(c) => c,
        Err(e) => {
            return FileReport {
                file: file_path.into(),
                format: "sqlite",
                bytes,
                ok: false,
                error: Some(format!("SQLite read failed: {e}")),
                row_count: None,
                malformed_lines: None,
                ragged_rows: None,
                top_level_keys: None,
                json_type: None,
                columns: None,
                tables: None,
                anomalies: Vec::new(),
            };
        }
    };

    let q_ident = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let mut table_names: Vec<String> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for name in rows.flatten() {
                table_names.push(name);
            }
        }
    }

    let mut tables = Vec::new();
    let mut anomalies = Vec::new();
    for name in table_names {
        let qn = q_ident(&name);
        let row_count: usize = conn
            .query_row(&format!("SELECT COUNT(*) FROM {qn}"), [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize;
        let mut headers = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({qn})")) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
                for col in rows.flatten() {
                    headers.push(col);
                }
            }
        }
        let mut profiler = RowProfiler::new(max_samples, false);
        if !headers.is_empty() {
            profiler.init_columns(&headers);
        }
        let mut profiled_rows = 0usize;
        if let Ok(mut stmt) = conn.prepare(&format!("SELECT * FROM {qn} LIMIT {MAX_SQLITE_ROWS}")) {
            let col_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    profiled_rows += 1;
                    let mut map = Map::new();
                    for (idx, col) in col_names.iter().enumerate() {
                        let v = row.get_ref(idx).map(sqlite_val_to_json).unwrap_or(Value::Null);
                        map.insert(col.clone(), v);
                    }
                    profiler.add_object_row(&map, profiled_rows);
                }
            }
        }
        let (cols, t_anom) = profiler.finalize();
        for a in &t_anom {
            anomalies.push(format!("[{name}] {a}"));
        }
        tables.push(TableProfile {
            name,
            row_count,
            profiled_rows,
            truncated: Some(row_count > MAX_SQLITE_ROWS),
            columns: cols,
            anomalies: t_anom,
        });
    }

    FileReport {
        file: file_path.into(),
        format: "sqlite",
        bytes,
        ok: true,
        error: None,
        row_count: None,
        malformed_lines: None,
        ragged_rows: None,
        top_level_keys: None,
        json_type: None,
        columns: None,
        tables: Some(tables),
        anomalies,
    }
}

fn profile_file(file_path: &str, forced: DataFormat, max_samples: usize) -> FileReport {
    let buf = match fs::read(file_path) {
        Ok(b) => b,
        Err(e) => {
            return FileReport {
                file: file_path.into(),
                format: forced.as_str(),
                bytes: 0,
                ok: false,
                error: Some(format!("Read error: {e}")),
                row_count: None,
                malformed_lines: None,
                ragged_rows: None,
                top_level_keys: None,
                json_type: None,
                columns: None,
                tables: None,
                anomalies: Vec::new(),
            };
        }
    };
    let bytes = buf.len();
    let fmt = if forced == DataFormat::Auto {
        detect_format(file_path, &buf)
    } else {
        forced
    };
    if fmt == DataFormat::Sqlite {
        return profile_sqlite(file_path, bytes, max_samples);
    }

    let (text, mut anomalies) = decode_text(&buf);
    if matches!(fmt, DataFormat::Csv | DataFormat::Tsv) {
        let (rows, unclosed) = parse_delimited(&text, if fmt == DataFormat::Tsv { '\t' } else { ',' });
        if unclosed {
            anomalies.push("Unclosed double-quoted field at end of file".into());
        }
        if rows.is_empty() {
            anomalies.push("File has 0 rows".into());
            return FileReport {
                file: file_path.into(),
                format: fmt.as_str(),
                bytes,
                ok: true,
                error: None,
                row_count: Some(0),
                malformed_lines: None,
                ragged_rows: None,
                top_level_keys: None,
                json_type: None,
                columns: Some(Vec::new()),
                tables: None,
                anomalies,
            };
        }
        let mut used: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let headers: Vec<String> = rows[0]
            .fields
            .iter()
            .enumerate()
            .map(|(idx, h)| {
                let t = h.trim();
                let base = if t.is_empty() { format!("col_{}", idx + 1) } else { t.to_string() };
                let n = *used.get(&base).unwrap_or(&0);
                used.insert(base.clone(), n + 1);
                if n == 0 { base } else { format!("{base}_{}", n + 1) }
            })
            .collect();
        let mut profiler = RowProfiler::new(max_samples, false);
        profiler.init_columns(&headers);
        let mut ragged_count = 0usize;
        let mut ragged_samples = Vec::new();
        for (i, r) in rows.iter().enumerate().skip(1) {
            if r.fields.len() != headers.len() {
                ragged_count += 1;
                if ragged_samples.len() < 5 {
                    ragged_samples.push(RaggedSample { row: r.line, cols: r.fields.len() });
                }
            }
            profiler.add_delimited_row(&headers, &r.fields, i);
        }
        if ragged_count > 0 {
            let desc: Vec<String> = ragged_samples
                .iter()
                .map(|s| format!("line {} ({} cols)", s.row, s.cols))
                .collect();
            anomalies.push(format!(
                "Ragged rows: {} row(s) with field count != {} ({})",
                ragged_count,
                headers.len(),
                desc.join(", ")
            ));
        }
        let (cols, col_anom) = profiler.finalize();
        anomalies.extend(col_anom);
        return FileReport {
            file: file_path.into(),
            format: fmt.as_str(),
            bytes,
            ok: true,
            error: None,
            row_count: Some(rows.len() - 1),
            malformed_lines: None,
            ragged_rows: (ragged_count > 0).then_some(RaggedRows {
                count: ragged_count,
                expected_cols: headers.len(),
                sample_rows: ragged_samples,
            }),
            top_level_keys: None,
            json_type: None,
            columns: Some(cols),
            tables: None,
            anomalies,
        };
    }

    if fmt == DataFormat::Ndjson {
        let mut profiler = RowProfiler::new(max_samples, true);
        let mut malformed_count = 0usize;
        let mut malformed_samples = Vec::new();
        let mut non_object_count = 0usize;
        for (i, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(Value::Object(obj)) => profiler.add_object_row(&obj, i + 1),
                Ok(_) => non_object_count += 1,
                Err(_) => {
                    malformed_count += 1;
                    if malformed_samples.len() < 5 {
                        malformed_samples.push(i + 1);
                    }
                }
            }
        }
        if malformed_count > 0 {
            let ls: Vec<String> = malformed_samples.iter().map(|n| n.to_string()).collect();
            anomalies.push(format!("Malformed JSON lines: {} (lines: {})", malformed_count, ls.join(", ")));
        }
        if non_object_count > 0 {
            anomalies.push(format!("Contains {non_object_count} non-object JSON line(s)"));
        }
        let row_count = profiler.row_count;
        let (cols, col_anom) = profiler.finalize();
        anomalies.extend(col_anom);
        return FileReport {
            file: file_path.into(),
            format: "ndjson",
            bytes,
            ok: true,
            error: None,
            row_count: Some(row_count),
            malformed_lines: (malformed_count > 0).then_some(MalformedLines {
                count: malformed_count,
                sample_lines: malformed_samples,
            }),
            ragged_rows: None,
            top_level_keys: None,
            json_type: None,
            columns: Some(cols),
            tables: None,
            anomalies,
        };
    }

    // Standard JSON
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return FileReport {
                file: file_path.into(),
                format: "json",
                bytes,
                ok: false,
                error: Some(format!("Invalid JSON: {e}")),
                row_count: None,
                malformed_lines: None,
                ragged_rows: None,
                top_level_keys: None,
                json_type: None,
                columns: None,
                tables: None,
                anomalies,
            };
        }
    };
    match parsed {
        Value::Array(arr) => {
            let obj_count = arr.iter().filter(|v| v.is_object()).count();
            if obj_count > 0 && obj_count * 2 >= arr.len() {
                let mut profiler = RowProfiler::new(max_samples, true);
                for (i, v) in arr.iter().enumerate() {
                    if let Value::Object(obj) = v {
                        profiler.add_object_row(obj, i + 1);
                    }
                }
                if obj_count < arr.len() {
                    anomalies.push(format!("Array contains {} non-object element(s)", arr.len() - obj_count));
                }
                let (cols, col_anom) = profiler.finalize();
                anomalies.extend(col_anom);
                FileReport {
                    file: file_path.into(),
                    format: "json",
                    bytes,
                    ok: true,
                    error: None,
                    row_count: Some(obj_count),
                    malformed_lines: None,
                    ragged_rows: None,
                    top_level_keys: None,
                    json_type: Some("array<object>".into()),
                    columns: Some(cols),
                    tables: None,
                    anomalies,
                }
            } else {
                FileReport {
                    file: file_path.into(),
                    format: "json",
                    bytes,
                    ok: true,
                    error: None,
                    row_count: Some(arr.len()),
                    malformed_lines: None,
                    ragged_rows: None,
                    top_level_keys: None,
                    json_type: Some("array".into()),
                    columns: None,
                    tables: None,
                    anomalies,
                }
            }
        }
        Value::Object(map) => {
            let top_level_keys: Vec<String> = map.keys().cloned().collect();
            let mut tables = Vec::new();
            for (k, v) in &map {
                if let Value::Array(arr) = v {
                    if !arr.is_empty() && arr.iter().any(|x| x.is_object()) {
                        let mut profiler = RowProfiler::new(max_samples, true);
                        for (i, item) in arr.iter().enumerate() {
                            if let Value::Object(obj) = item {
                                profiler.add_object_row(obj, i + 1);
                            }
                        }
                        let profiled_rows = profiler.row_count;
                        let (cols, t_anom) = profiler.finalize();
                        for a in &t_anom {
                            anomalies.push(format!("[{k}] {a}"));
                        }
                        tables.push(TableProfile {
                            name: k.clone(),
                            row_count: arr.len(),
                            profiled_rows,
                            truncated: None,
                            columns: cols,
                            anomalies: t_anom,
                        });
                    }
                }
            }
            FileReport {
                file: file_path.into(),
                format: "json",
                bytes,
                ok: true,
                error: None,
                row_count: None,
                malformed_lines: None,
                ragged_rows: None,
                top_level_keys: Some(top_level_keys),
                json_type: Some("object".into()),
                columns: None,
                tables: (!tables.is_empty()).then_some(tables),
                anomalies,
            }
        }
        other => {
            let jt = match other {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                _ => "unknown",
            };
            FileReport {
                file: file_path.into(),
                format: "json",
                bytes,
                ok: true,
                error: None,
                row_count: None,
                malformed_lines: None,
                ragged_rows: None,
                top_level_keys: None,
                json_type: Some(jt.into()),
                columns: None,
                tables: None,
                anomalies,
            }
        }
    }
}

fn format_col(c: &ColumnProfile) -> String {
    let types_str: Vec<String> = c.types.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    let range = match (c.min_num, c.max_num) {
        (Some(lo), Some(hi)) => format!(" range=[{lo}..{hi}]"),
        _ => String::new(),
    };
    let signs = if c.has_negative == Some(true) && c.has_positive == Some(true) {
        " signs=+/-"
    } else {
        ""
    };
    let samp = if c.samples.is_empty() {
        String::new()
    } else {
        let s: Vec<String> = c
            .samples
            .iter()
            .map(|x| serde_json::to_string(x).unwrap_or_else(|_| format!("\"{x}\"")))
            .collect();
        format!(" samples=[{}]", s.join(", "))
    };
    format!(
        "    - {}: present={} null={} distinct={}{} types={{{}}}{range}{signs}{samp}",
        c.name,
        c.present,
        c.null_or_empty,
        c.distinct_count,
        if c.distinct_capped { "+" } else { "" },
        types_str.join(", ")
    )
}

fn print_human(reports: &[FileReport]) {
    for r in reports {
        let meta = if let Some(t) = &r.tables {
            format!("tables={}", t.len())
        } else if let Some(rc) = r.row_count {
            format!("rows={rc}")
        } else {
            format!("type={}", r.json_type.as_deref().unwrap_or("unknown"))
        };
        println!(
            "data-probe | {} | format={} | {} B | {}{}",
            r.file,
            r.format,
            r.bytes,
            meta,
            if r.ok { "" } else { " | ERROR" }
        );
        if let Some(err) = &r.error {
            println!("  Error: {err}");
            continue;
        }
        if let Some(keys) = &r.top_level_keys {
            if !keys.is_empty() {
                println!("  Top-level keys ({}): {}", keys.len(), keys.join(", "));
            }
        }
        if r.anomalies.is_empty() {
            println!("  Anomalies: none");
        } else {
            println!("  Anomalies ({}):", r.anomalies.len());
            for a in &r.anomalies {
                println!("    ! {a}");
            }
        }
        if let Some(cols) = &r.columns {
            if !cols.is_empty() {
                println!("  Columns ({}):", cols.len());
                for c in cols {
                    println!("{}", format_col(c));
                }
            }
        }
        if let Some(tables) = &r.tables {
            for t in tables {
                let trunc = if t.truncated == Some(true) {
                    format!(", profiled={}", t.profiled_rows)
                } else {
                    String::new()
                };
                println!("  Table \"{}\" (rows={}{trunc}, cols={}):", t.name, t.row_count, t.columns.len());
                for c in &t.columns {
                    println!("{}", format_col(c));
                }
            }
        }
    }
}

fn main() {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let as_json_flag = raw_args.iter().any(|a| a == "--json");
    let die = |msg: &str| -> ! {
        if as_json_flag {
            println!("{}", json!({ "ok": false, "error": msg }));
        } else {
            eprintln!("{msg}");
        }
        process::exit(2);
    };
    if raw_args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "data-probe — Zero-LLM full-file structured-data profiler (native Rust)\n\nPurpose:\n  Scan entire CSV, TSV, JSON, NDJSON/JSONL, and SQLite files deterministically (never sample prefixes).\n\nUsage:\n  data-probe <file...> [--format auto|csv|tsv|json|ndjson|sqlite] [--max-samples 5] [--json] [-h|--help]\n\nProduces:\n  Column types, mixed number/currency styles, late-appearing nulls, schema drift,\n  ragged rows, malformed lines, and exact row/table counts.\n\nNot for:\n  Arbitrary source code or unstructured prose inspection."
        );
        process::exit(0);
    }

    let mut files: Vec<String> = Vec::new();
    let mut format = DataFormat::Auto;
    let mut max_samples = 5usize;
    let mut as_json = false;
    let mut i = 0;
    while i < raw_args.len() {
        let a = &raw_args[i];
        if a == "--format" {
            i += 1;
            let v = raw_args.get(i).map(String::as_str).unwrap_or("");
            match DataFormat::parse(v) {
                Some(f) => format = f,
                None => die(&format!("Invalid --format \"{v}\". Expected: auto, csv, tsv, json, ndjson, sqlite")),
            }
        } else if a == "--max-samples" {
            i += 1;
            let n: isize = raw_args
                .get(i)
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f.floor() as isize)
                .unwrap_or(-1);
            if n < 0 {
                die("Invalid --max-samples value");
            }
            max_samples = (n as usize).min(50);
        } else if a == "--json" {
            as_json = true;
        } else if a.starts_with('-') {
            die(&format!("Unknown option: {a}"));
        } else {
            files.push(a.clone());
        }
        i += 1;
    }

    if files.is_empty() {
        die("Requires at least one <file> path. Run `data-probe --help`.");
    }
    for f in &files {
        if !Path::new(f).is_file() {
            die(&format!("File not found or not a regular file: {f}"));
        }
    }

    let reports: Vec<FileReport> = files
        .iter()
        .map(|f| profile_file(f, format, max_samples))
        .collect();
    let all_ok = reports.iter().all(|r| r.ok);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "ok": all_ok, "files": reports }))
                .unwrap_or_else(|_| "{}".into())
        );
    } else {
        print_human(&reports);
    }
    process::exit(if all_ok { 0 } else { 1 });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_currencies_numbers_dates_and_accounting_parens() {
        let c1 = classify_str("$1,234.56");
        assert_eq!(c1.val_type, "currency_str");
        assert_eq!(c1.num, Some(1234.56));
        let c2 = classify_str("(45.00)");
        assert_eq!(c2.val_type, "currency_str");
        assert_eq!(c2.num, Some(-45.0));
        let c3 = classify_str("EUR 99.00");
        assert_eq!(c3.val_type, "currency_str");
        assert_eq!(c3.num, Some(99.0));
        assert_eq!(classify_str("2026-01-01").val_type, "date_iso");
        assert_eq!(classify_str("01/02/2026").val_type, "date_other");
    }
}
