//! Domain-neutral data-driven batch loader, PII secret-column classifier,
//! row expansion metadata, and durable per-row checkpoint ledger.
//!
//! Zero external CSV or datetime crates are used: RFC 4180 CSV parsing and
//! RFC 3339 UTC timestamps are implemented directly in safe standard Rust,
//! while JSONL and YAML sequence inputs reuse the workspace `serde_json` and
//! `serde_saphyr` parsers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::case::{CaseError, LoadedCase};
use crate::core::paths;
use crate::core::report::{CaseReport, CaseStatus, StepStatus};
use crate::core::runner::CaseCompletionSink;
use crate::core::secrets::{self, Secrets};
use crate::core::sha256;

/// Supported external dataset formats detected by file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFormat {
    Csv,
    Jsonl,
    Yaml,
}

impl DataFormat {
    /// Detects the dataset format from a path's lowercase extension.
    pub fn from_path(path: &Path) -> Result<Self, String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("csv") => Ok(Self::Csv),
            Some("jsonl" | "ndjson") => Ok(Self::Jsonl),
            Some("yaml" | "yml") => Ok(Self::Yaml),
            Some(other) => Err(format!(
                "`{}`: unsupported `--data` file extension `.{other}`; expected `.csv`, `.jsonl`, `.yaml`, or `.yml`",
                paths::display(path)
            )),
            None => Err(format!(
                "`{}`: `--data` file has no extension; expected `.csv`, `.jsonl`, `.yaml`, or `.yml`",
                paths::display(path)
            )),
        }
    }
}

/// One parsed logical row from a `--data` dataset file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRow {
    /// 1-based row index in the dataset (first data row after header is `1`).
    pub row_index: usize,
    /// Literal column-name to value mapping (no environment expansion).
    pub values: BTreeMap<String, String>,
}

/// Loaded dataset ready for row expansion and PII registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSet {
    /// Source file path for diagnostics.
    pub path: PathBuf,
    /// Detected file format.
    pub format: DataFormat,
    /// Non-empty parsed rows in deterministic file order.
    pub rows: Vec<DataRow>,
}

/// Controls which dataset columns and variable names are treated as secrets/PII.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretColumnPolicy {
    /// Whether the default sensitive-column heuristic is enabled (`true` unless `--no-auto-secret-cols`).
    pub auto_detect: bool,
    /// Lowercased column/variable names explicitly marked secret via `--secret-cols`.
    explicit_lower: BTreeSet<String>,
}

impl Default for SecretColumnPolicy {
    fn default() -> Self {
        Self {
            auto_detect: true,
            explicit_lower: BTreeSet::new(),
        }
    }
}

impl SecretColumnPolicy {
    /// Builds a secret-column policy from `--no-auto-secret-cols` and `--secret-cols`.
    pub fn new(auto_detect: bool, explicit_cols: &[String]) -> Result<Self, String> {
        let mut explicit_lower = BTreeSet::new();
        for raw in explicit_cols {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("`--secret-cols` must not contain an empty column name".to_string());
            }
            explicit_lower.insert(trimmed.to_ascii_lowercase());
        }
        Ok(Self {
            auto_detect,
            explicit_lower,
        })
    }

    /// Returns whether `name` must be redacted as a secret/PII column or variable.
    pub fn is_secret_column(&self, name: &str) -> bool {
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return false;
        }
        if self.explicit_lower.contains(&lower) {
            return true;
        }
        self.auto_detect && is_auto_secret_column(name)
    }

    /// Records every non-empty value from every secret column across `dataset`
    /// into `secrets` so preflight errors, reports, bundles, summaries, and
    /// checkpoints redact them uniformly.
    pub fn register_dataset_secrets(&self, dataset: &DataSet, secrets: &mut Secrets) {
        for row in &dataset.rows {
            for (col, val) in &row.values {
                if !val.is_empty() && self.is_secret_column(col) {
                    secrets.record(val);
                }
            }
        }
    }
}

/// Default heuristic identifying personal-data and credential columns.
///
/// Uses substring matching for unambiguous multi-character stems (`password`,
/// `secret`, `token`, `cookie`, `api_key`, `id_card`, ...) and camelCase /
/// separator token-boundary matching for shorter stems (`pwd`, `pin`, `otp`,
/// `cvv`, `cvc`, `auth`, `ssn`, `phone`, `mobile`, `email`) to avoid false
/// positives on ordinary names such as `author` or `shipping`.
pub fn is_auto_secret_column(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if [
        "password",
        "passwd",
        "passcode",
        "secret",
        "token",
        "cookie",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "private-key",
        "id_card",
        "id-card",
        "idcard",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    identifier_tokens(name).iter().any(|tok| {
        matches!(
            tok.as_str(),
            "pwd" | "pin" | "otp" | "cvv" | "cvc" | "auth" | "ssn" | "phone" | "mobile" | "email"
        )
    })
}

fn identifier_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_is_lower_or_digit = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && prev_is_lower_or_digit && !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            current.push(ch.to_ascii_lowercase());
            prev_is_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            prev_is_lower_or_digit = false;
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Metadata attached to an expanded [`LoadedCase`] produced from a `--data` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRowMeta {
    /// Normalized display path of the source case file.
    pub case_file: String,
    /// Original template case name prior to appending `[row ...]`.
    pub base_case_name: String,
    /// 1-based dataset row index.
    pub row_index: usize,
    /// Non-secret row key value when `--row-key` names a non-secret column.
    pub row_key: Option<String>,
    /// Lowercase 64-character SHA-256 hex digest when `--row-key` names a secret column.
    pub row_key_sha256: Option<String>,
    /// Secret-safe display tag rendered inside `<case.name> [<display_tag>]`.
    pub display_tag: String,
}

/// Stable identity of a row independent of secret plaintext representation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowIdentity {
    Index(usize),
    Key(String),
    KeySha256(String),
}

impl DataRowMeta {
    /// Stable row identity for checkpoint matching.
    pub fn identity(&self) -> RowIdentity {
        if let Some(hash) = &self.row_key_sha256 {
            RowIdentity::KeySha256(hash.clone())
        } else if let Some(key) = &self.row_key {
            RowIdentity::Key(key.clone())
        } else {
            RowIdentity::Index(self.row_index)
        }
    }
}

/// Pre-validated identity template for one dataset row (before binding to a specific case).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRowIdentity {
    pub row_index: usize,
    pub row_key: Option<String>,
    pub row_key_sha256: Option<String>,
    pub display_tag: String,
}

fn normalize_case_file(path: &str) -> String {
    let mut current = path;
    while let Some(stripped) = current.strip_prefix("./") {
        current = stripped;
    }
    current.to_string()
}

impl PreparedRowIdentity {
    /// Binds this row identity to a specific template case.
    pub fn bind_to_case(&self, case_file: &Path, base_case_name: &str) -> DataRowMeta {
        DataRowMeta {
            case_file: normalize_case_file(&paths::display(case_file)),
            base_case_name: base_case_name.to_string(),
            row_index: self.row_index,
            row_key: self.row_key.clone(),
            row_key_sha256: self.row_key_sha256.clone(),
            display_tag: self.display_tag.clone(),
        }
    }
}

/// Validates `--row-key` presence and uniqueness across every row of `dataset`
/// and constructs secret-safe row display tags and checkpoint identities.
pub fn prepare_row_identities(
    dataset: &DataSet,
    row_key_col: Option<&str>,
    secret_policy: &SecretColumnPolicy,
    secrets: &Secrets,
) -> Result<Vec<PreparedRowIdentity>, CaseError> {
    let Some(raw_col) = row_key_col else {
        return Ok(dataset
            .rows
            .iter()
            .map(|row| PreparedRowIdentity {
                row_index: row.row_index,
                row_key: None,
                row_key_sha256: None,
                display_tag: format!("row {}", row.row_index),
            })
            .collect());
    };

    let col = raw_col.trim();
    if col.is_empty() {
        return Err(CaseError::invalid(
            dataset.path.clone(),
            "`--row-key` column name must not be empty",
        ));
    }
    let col_is_secret = secret_policy.is_secret_column(col);
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut prepared = Vec::with_capacity(dataset.rows.len());

    for row in &dataset.rows {
        let Some(raw_val) = row.values.get(col) else {
            return Err(CaseError::invalid(
                dataset.path.clone(),
                format!(
                    "row {} is missing `--row-key` column `{col}`",
                    row.row_index
                ),
            ));
        };
        let trimmed = raw_val.trim();
        if trimmed.is_empty() {
            return Err(CaseError::invalid(
                dataset.path.clone(),
                format!(
                    "row {} has an empty value for `--row-key` column `{col}`",
                    row.row_index
                ),
            ));
        }
        let value_is_secret = col_is_secret || secrets.redact(trimmed) != trimmed;
        if let Some(&first_row) = seen.get(trimmed) {
            let safe_key = if value_is_secret {
                let hash = sha256::hex(trimmed.as_bytes());
                format!("#{}", &hash[..8])
            } else {
                format!("`{trimmed}`")
            };
            return Err(CaseError::invalid(
                dataset.path.clone(),
                format!(
                    "duplicate `--row-key` `{col}` value {safe_key} in rows {first_row} and {}",
                    row.row_index
                ),
            ));
        }
        seen.insert(trimmed.to_string(), row.row_index);

        if value_is_secret {
            let hash = sha256::hex(trimmed.as_bytes());
            prepared.push(PreparedRowIdentity {
                row_index: row.row_index,
                row_key: None,
                row_key_sha256: Some(hash.clone()),
                display_tag: format!("row {} #{}", row.row_index, &hash[..8]),
            });
        } else {
            prepared.push(PreparedRowIdentity {
                row_index: row.row_index,
                row_key: Some(trimmed.to_string()),
                row_key_sha256: None,
                display_tag: format!("row {trimmed}"),
            });
        }
    }
    Ok(prepared)
}

/// Loads and validates a `--data` dataset from `.csv`, `.jsonl`, or `.yaml`/`.yml`.
pub fn load_dataset(path: &Path) -> Result<DataSet, String> {
    let format = DataFormat::from_path(path)?;
    let raw = fs::read_to_string(path).map_err(|err| {
        format!(
            "could not read `--data` file `{}`: {err}; check that the file exists and is UTF-8",
            paths::display(path)
        )
    })?;
    let rows = match format {
        DataFormat::Csv => parse_csv(&raw),
        DataFormat::Jsonl => parse_jsonl(&raw),
        DataFormat::Yaml => parse_yaml_sequence(&raw),
    }
    .map_err(|msg| format!("{}: {msg}", paths::display(path)))?;

    if rows.is_empty() {
        return Err(format!(
            "{}: `--data` file contains no rows",
            paths::display(path)
        ));
    }
    Ok(DataSet {
        path: path.to_path_buf(),
        format,
        rows,
    })
}

/// Parses an RFC 4180 CSV document with a required header row into [`DataRow`]s.
///
/// Supports UTF-8 BOM, CRLF/LF/CR endings, double-quoted fields containing
/// commas, escaped double quotes (`""`), and embedded newlines.
pub fn parse_csv(raw: &str) -> Result<Vec<DataRow>, String> {
    let input = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let records = parse_csv_records(input)?;
    let Some((header_line, header_fields)) = records.first() else {
        return Err(
            "CSV file is empty; expected a header row and at least one data row".to_string(),
        );
    };
    if header_fields.is_empty() {
        return Err(format!("CSV header on line {header_line} is empty"));
    }

    let mut headers = Vec::with_capacity(header_fields.len());
    let mut seen_headers = BTreeSet::new();
    for (idx, col) in header_fields.iter().enumerate() {
        let name = col.trim();
        if name.is_empty() {
            return Err(format!(
                "CSV header on line {header_line} has an empty column name at position {}",
                idx + 1
            ));
        }
        if !seen_headers.insert(name.to_string()) {
            return Err(format!(
                "CSV header on line {header_line} contains duplicate column `{name}`"
            ));
        }
        headers.push(name.to_string());
    }

    let mut rows = Vec::with_capacity(records.len().saturating_sub(1));
    for (data_idx, (line_no, fields)) in records.iter().skip(1).enumerate() {
        if fields.len() != headers.len() {
            return Err(format!(
                "CSV row {} (line {line_no}) has {} column(s), expected {} matching header",
                data_idx + 1,
                fields.len(),
                headers.len()
            ));
        }
        let mut values = BTreeMap::new();
        for (name, val) in headers.iter().zip(fields.iter()) {
            values.insert(name.clone(), val.clone());
        }
        rows.push(DataRow {
            row_index: data_idx + 1,
            values,
        });
    }
    Ok(rows)
}

fn parse_csv_records(input: &str) -> Result<Vec<(usize, Vec<String>)>, String> {
    let mut records: Vec<(usize, Vec<String>)> = Vec::new();
    let mut chars = input.chars().peekable();
    let mut line_no = 1usize;

    while chars.peek().is_some() {
        let record_start_line = line_no;
        let mut fields: Vec<String> = Vec::new();
        let mut field = String::new();
        let mut in_quotes = false;
        let mut field_started = false;
        let mut after_closing_quote = false;

        loop {
            match chars.next() {
                Some('"') => {
                    if in_quotes {
                        if chars.peek() == Some(&'"') {
                            let _ = chars.next();
                            field.push('"');
                        } else {
                            in_quotes = false;
                            after_closing_quote = true;
                        }
                    } else if !field_started {
                        in_quotes = true;
                        field_started = true;
                    } else {
                        return Err(format!(
                            "line {line_no}: unexpected quote inside unquoted CSV field"
                        ));
                    }
                }
                Some(',') if !in_quotes => {
                    fields.push(std::mem::take(&mut field));
                    field_started = false;
                    after_closing_quote = false;
                }
                Some('\r') if !in_quotes => {
                    if chars.peek() == Some(&'\n') {
                        let _ = chars.next();
                    }
                    line_no += 1;
                    fields.push(std::mem::take(&mut field));
                    break;
                }
                Some('\n') if !in_quotes => {
                    line_no += 1;
                    fields.push(std::mem::take(&mut field));
                    break;
                }
                Some(ch) => {
                    if after_closing_quote {
                        return Err(format!(
                            "line {line_no}: unexpected character `{ch}` after closing quote in CSV field"
                        ));
                    }
                    if ch == '\n' || (ch == '\r' && chars.peek() != Some(&'\n')) {
                        line_no += 1;
                    }
                    field_started = true;
                    field.push(ch);
                }
                None => {
                    if in_quotes {
                        return Err(format!(
                            "line {record_start_line}: unterminated quoted CSV field"
                        ));
                    }
                    if field_started || !fields.is_empty() {
                        fields.push(std::mem::take(&mut field));
                    }
                    break;
                }
            }
        }

        if !fields.is_empty() {
            records.push((record_start_line, fields));
        }
    }

    Ok(records)
}

/// Parses a JSON Lines (`.jsonl` / `.ndjson`) dataset of flat scalar objects.
pub fn parse_jsonl(raw: &str) -> Result<Vec<DataRow>, String> {
    let input = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let mut rows = Vec::new();
    for (idx, line) in input.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("line {line_no}: invalid JSON object: {err}"))?;
        let obj = value.as_object().ok_or_else(|| {
            format!("line {line_no}: expected a JSON object mapping column names to scalar values")
        })?;
        let row_index = rows.len() + 1;
        let values = object_to_row_values(obj, &format!("row {row_index} (line {line_no})"))?;
        rows.push(DataRow { row_index, values });
    }
    Ok(rows)
}

/// Parses a YAML dataset consisting of a top-level sequence of scalar mappings.
pub fn parse_yaml_sequence(raw: &str) -> Result<Vec<DataRow>, String> {
    let input = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_saphyr::from_str(input).map_err(|err| format!("invalid YAML dataset: {err}"))?;
    let items = value.as_array().ok_or_else(|| {
        "YAML `--data` file must be a top-level sequence of mappings (for example `- email: a@b.test`)".to_string()
    })?;
    let mut rows = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let row_index = idx + 1;
        let obj = item.as_object().ok_or_else(|| {
            format!("row {row_index}: expected a YAML mapping of column names to scalar values")
        })?;
        let values = object_to_row_values(obj, &format!("row {row_index}"))?;
        rows.push(DataRow { row_index, values });
    }
    Ok(rows)
}

fn object_to_row_values(
    obj: &Map<String, Value>,
    context: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (key, val) in obj {
        let clean_key = key.trim();
        if clean_key.is_empty() {
            return Err(format!("{context}: column name must not be empty"));
        }
        let rendered = match val {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => String::new(),
            Value::Array(_) | Value::Object(_) => {
                return Err(format!(
                    "{context}: column `{clean_key}` must be a scalar (string, number, boolean, or null)"
                ));
            }
        };
        if out.insert(clean_key.to_string(), rendered).is_some() {
            return Err(format!("{context}: duplicate column `{clean_key}`"));
        }
    }
    Ok(out)
}

/// Expands one template [`LoadedCase`] across every row in `dataset`, applying
/// strict variable precedence: `higher_overrides` (`CLI --var > --vars-file`)
/// beat `--data` row values, which beat `template.case.vars`.
pub fn expand_case_with_dataset(
    template: &LoadedCase,
    dataset: &DataSet,
    identities: &[PreparedRowIdentity],
    higher_overrides: &[(String, String)],
    higher_overridden_names: &[String],
) -> Vec<LoadedCase> {
    let mut expanded = Vec::with_capacity(dataset.rows.len());
    for (row, id) in dataset.rows.iter().zip(identities.iter()) {
        let mut cloned = template.clone();
        let meta = id.bind_to_case(&template.path, &template.case.name);
        cloned.case.name = format!("{} [{}]", template.case.name, meta.display_tag);

        let mut merged_names: BTreeSet<String> = higher_overridden_names.iter().cloned().collect();
        for (col, val) in &row.values {
            cloned.case.vars.insert(col.clone(), val.clone());
            merged_names.insert(col.clone());
        }
        for (col, val) in higher_overrides {
            cloned.case.vars.insert(col.clone(), val.clone());
        }
        cloned.overridden_vars = merged_names.into_iter().collect();
        cloned.data_row = Some(meta);
        expanded.push(cloned);
    }
    expanded
}

/// One durable JSONL record written to `--checkpoint <FILE.jsonl>` per completed row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_name: Option<String>,
    pub row_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_key_sha256: Option<String>,
    pub status: String,
    pub attempts: usize,
    pub duration_ms: u64,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exports: BTreeMap<String, String>,
}

impl CheckpointEntry {
    fn identity(&self) -> RowIdentity {
        if let Some(hash) = &self.row_key_sha256 {
            RowIdentity::KeySha256(hash.clone())
        } else if let Some(key) = &self.row_key {
            RowIdentity::Key(key.clone())
        } else {
            RowIdentity::Index(self.row_index)
        }
    }
}

/// Parsed checkpoint ledger used by `--resume` to skip already-passed rows.
#[derive(Debug, Clone, Default)]
pub struct CheckpointLedger {
    /// Latest recorded status per `(case_file, base_case_name, row_identity)`.
    exact_status: BTreeMap<(String, String, RowIdentity), String>,
    /// Fallback latest recorded status for entries without `case_file`/`case_name`.
    row_only_status: BTreeMap<RowIdentity, String>,
}

impl CheckpointLedger {
    /// Loads an existing JSONL checkpoint ledger. Missing files yield an empty ledger.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(format!(
                    "could not read `--checkpoint` file `{}`: {err}",
                    paths::display(path)
                ));
            }
        };
        let mut ledger = Self::default();
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: CheckpointEntry = serde_json::from_str(trimmed).map_err(|err| {
                format!(
                    "{}: line {}: invalid checkpoint JSONL entry: {err}",
                    paths::display(path),
                    idx + 1
                )
            })?;
            let id = entry.identity();
            if let (Some(file), Some(name)) = (entry.case_file, entry.case_name) {
                ledger
                    .exact_status
                    .insert((normalize_case_file(&file), name, id), entry.status);
            } else {
                ledger.row_only_status.insert(id, entry.status);
            }
        }
        Ok(ledger)
    }

    /// Returns whether the row identified by `meta` already completed with `status == "passed"`.
    pub fn is_passed(&self, meta: &DataRowMeta) -> bool {
        let id = meta.identity();
        if let Some(status) = self.exact_status.get(&(
            meta.case_file.clone(),
            meta.base_case_name.clone(),
            id.clone(),
        )) {
            return status == "passed";
        }
        self.row_only_status
            .get(&id)
            .is_some_and(|status| status == "passed")
    }
}

/// Thread-safe per-row JSONL checkpoint writer invoked immediately as each row finishes.
pub struct CheckpointSink {
    path: PathBuf,
    writer: Mutex<BufWriter<File>>,
    export_vars: Vec<String>,
    secret_policy: SecretColumnPolicy,
}

impl CheckpointSink {
    /// Opens or creates the checkpoint JSONL ledger in append mode.
    pub fn open(
        path: PathBuf,
        export_vars: Vec<String>,
        secret_policy: SecretColumnPolicy,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "could not create directory for `--checkpoint` `{}`: {err}",
                    paths::display(parent)
                )
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| {
                format!(
                    "could not open `--checkpoint` file `{}`: {err}",
                    paths::display(&path)
                )
            })?;
        Ok(Self {
            path,
            writer: Mutex::new(BufWriter::new(file)),
            export_vars,
            secret_policy,
        })
    }

    fn build_entry(
        &self,
        meta: &DataRowMeta,
        report: &CaseReport,
        secrets: &Secrets,
        interrupted: bool,
    ) -> CheckpointEntry {
        let status = match report.status {
            CaseStatus::Passed => "passed",
            CaseStatus::Failed => "failed",
            CaseStatus::Error if interrupted => "interrupted",
            CaseStatus::Error => "error",
        };

        let error = if report.status == CaseStatus::Passed {
            None
        } else {
            summarize_case_error(report).map(|msg| secrets.redact(&msg))
        };

        let raw_exports =
            collect_safe_exports(report, &self.export_vars, &self.secret_policy, secrets);
        let exports = raw_exports
            .into_iter()
            .map(|(k, v)| (secrets.redact(&k), secrets.redact(&v)))
            .collect();
        let duration_ms = u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX);

        // Redact free-text fields without running numeric/hash/enum/timestamp
        // fields through `redact_json` (which turns JSON numbers into strings
        // when a short secret such as a 1-digit PIN matches a digit).
        CheckpointEntry {
            case_file: Some(secrets.redact(&meta.case_file)),
            case_name: Some(secrets.redact(&meta.base_case_name)),
            row_index: meta.row_index,
            row_key: meta.row_key.as_ref().map(|k| secrets.redact(k)),
            row_key_sha256: meta.row_key_sha256.clone(),
            status: status.to_string(),
            attempts: report.attempts,
            duration_ms,
            timestamp: now_utc_rfc3339(),
            error,
            exports,
        }
    }
}

impl CaseCompletionSink for CheckpointSink {
    fn on_case_completed(
        &self,
        loaded: &LoadedCase,
        report: &CaseReport,
        secrets: &Secrets,
        interrupted: bool,
    ) -> Result<(), String> {
        let Some(meta) = &loaded.data_row else {
            return Ok(());
        };
        let entry = self.build_entry(meta, report, secrets, interrupted);
        let line = serde_json::to_string(&entry)
            .map_err(|err| format!("could not format checkpoint JSONL: {err}"))?;

        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writeln!(writer, "{line}").map_err(|err| {
            format!(
                "could not write checkpoint `{}`: {err}",
                paths::display(&self.path)
            )
        })?;
        writer.flush().map_err(|err| {
            format!(
                "could not flush checkpoint `{}`: {err}",
                paths::display(&self.path)
            )
        })?;
        let _ = writer.get_ref().sync_data();
        Ok(())
    }
}

fn summarize_case_error(report: &CaseReport) -> Option<String> {
    for step in report
        .before_each
        .iter()
        .chain(&report.steps)
        .chain(&report.finally)
        .chain(&report.after_each)
    {
        if step.status == StepStatus::Skipped {
            continue;
        }
        if let Some(assertion) = step.assertions.iter().find(|a| !a.passed) {
            return Some(format!(
                "{}: {} {}",
                step.name, assertion.path, assertion.comparison
            ));
        }
        if let Some(problem) = &step.error {
            let first = problem.message.lines().next().unwrap_or("").trim();
            return Some(format!("{}: {first}", step.name));
        }
    }
    if let Some(problem) = &report.error {
        return Some(
            problem
                .message
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string(),
        );
    }
    report
        .close_errors
        .first()
        .map(|err| format!("close: {}", err.lines().next().unwrap_or("").trim()))
}

fn collect_safe_exports(
    report: &CaseReport,
    requested_vars: &[String],
    secret_policy: &SecretColumnPolicy,
    secrets: &Secrets,
) -> BTreeMap<String, String> {
    if requested_vars.is_empty() {
        return BTreeMap::new();
    }
    let mut latest_saved: BTreeMap<&str, &str> = BTreeMap::new();
    for step in report
        .before_each
        .iter()
        .chain(&report.steps)
        .chain(&report.finally)
        .chain(&report.after_each)
    {
        for (name, val) in &step.saved {
            latest_saved.insert(name.as_str(), val.as_str());
        }
    }

    let mut exports = BTreeMap::new();
    for req in requested_vars {
        let name = req.trim();
        if name.is_empty() || secret_policy.is_secret_column(name) {
            continue;
        }
        if let Some(&val) = latest_saved.get(name) {
            // Never write redacted saved values or anything containing a recorded secret.
            if val.contains(secrets::MARKER) {
                continue;
            }
            let redacted = secrets.redact(val);
            if redacted != val {
                continue;
            }
            exports.insert(name.to_string(), val.to_string());
        }
    }
    exports
}

/// Formats the current wall-clock time as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn now_utc_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_utc_rfc3339(secs)
}

/// Formats a Unix epoch timestamp in seconds as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`)
/// using Howard Hinnant's exact civil-from-days algorithm.
pub fn format_utc_rfc3339(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::case;
    use crate::core::report::{Problem, ProblemKind, StepReport};
    use std::time::Duration;

    #[test]
    fn parses_rfc4180_csv_with_bom_quotes_escaped_quotes_and_embedded_newlines() {
        let raw = "\u{FEFF}id,email,bio,notes\r\n\
1,alice@example.test,\"Line 1\r\nLine \"\"2\"\", quoted\",plain\r\n\
2,bob@example.test,\"simple, comma\",\r\n";
        let rows = parse_csv(raw).expect("parse csv");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].row_index, 1);
        assert_eq!(rows[0].values.get("id").map(String::as_str), Some("1"));
        assert_eq!(
            rows[0].values.get("email").map(String::as_str),
            Some("alice@example.test")
        );
        assert_eq!(
            rows[0].values.get("bio").map(String::as_str),
            Some("Line 1\r\nLine \"2\", quoted")
        );
        assert_eq!(
            rows[0].values.get("notes").map(String::as_str),
            Some("plain")
        );
        assert_eq!(rows[1].row_index, 2);
        assert_eq!(
            rows[1].values.get("bio").map(String::as_str),
            Some("simple, comma")
        );
        assert_eq!(rows[1].values.get("notes").map(String::as_str), Some(""));
    }

    #[test]
    fn rejects_malformed_csv_inputs() {
        assert!(parse_csv("").is_err());
        assert!(parse_csv("a,a\n1,2\n").is_err());
        assert!(parse_csv("a,b\n1\n").is_err());
        assert!(parse_csv("a,b\n\"unterminated,2\n").is_err());
        assert!(parse_csv("a,b\nfoo\"bar,2\n").is_err());
        assert!(parse_csv("a,b\n\"ok\"extra,2\n").is_err());
    }

    #[test]
    fn parses_jsonl_and_yaml_sequence_datasets() {
        let jsonl = "\u{FEFF}\n{\"id\": 101, \"active\": true, \"note\": null, \"email\": \"a@b.test\"}\n\n{\"id\": 102, \"active\": false, \"email\": \"c@d.test\"}\n";
        let rows = parse_jsonl(jsonl).expect("parse jsonl");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].row_index, 1);
        assert_eq!(rows[0].values.get("id").map(String::as_str), Some("101"));
        assert_eq!(
            rows[0].values.get("active").map(String::as_str),
            Some("true")
        );
        assert_eq!(rows[0].values.get("note").map(String::as_str), Some(""));
        assert!(parse_jsonl("{\"nested\": {\"x\": 1}}\n").is_err());
        assert!(parse_jsonl("[1, 2]\n").is_err());

        let yaml = "- id: 1\n  plan: pro\n  flag: true\n- id: 2\n  plan: free\n  note: null\n";
        let yrows = parse_yaml_sequence(yaml).expect("parse yaml");
        assert_eq!(yrows.len(), 2);
        assert_eq!(yrows[0].values.get("plan").map(String::as_str), Some("pro"));
        assert_eq!(yrows[1].values.get("note").map(String::as_str), Some(""));
        assert!(parse_yaml_sequence("key: value\n").is_err());
    }

    #[test]
    fn secret_column_policy_covers_auto_heuristic_explicit_and_opt_out() {
        let default_policy = SecretColumnPolicy::default();
        for col in [
            "password",
            "userPasswd",
            "login_pwd",
            "client_secret",
            "access_token",
            "session_cookie",
            "user_auth",
            "api_key",
            "apiKey",
            "private_key",
            "ssn",
            "userSsn",
            "id_card",
            "phone",
            "mobileNumber",
            "email",
            "userEmail",
            "vault_pin",
            "cardCvv",
        ] {
            assert!(
                default_policy.is_secret_column(col),
                "expected `{col}` to be auto-classified as secret"
            );
        }
        for col in [
            "id",
            "row_id",
            "plan",
            "author",
            "shipping_address",
            "reg_url",
            "username",
        ] {
            assert!(
                !default_policy.is_secret_column(col),
                "expected `{col}` NOT to trigger false positive"
            );
        }

        let explicit = SecretColumnPolicy::new(false, &["custom_pii".to_string()]).expect("policy");
        assert!(!explicit.is_secret_column("email"));
        assert!(!explicit.is_secret_column("password"));
        assert!(explicit.is_secret_column("CUSTOM_PII"));
    }

    #[test]
    fn row_key_validation_hashes_secret_keys_and_rejects_duplicates_without_leaking() {
        let dataset = DataSet {
            path: PathBuf::from("users.csv"),
            format: DataFormat::Csv,
            rows: vec![
                DataRow {
                    row_index: 1,
                    values: BTreeMap::from([
                        ("id".to_string(), "u-1".to_string()),
                        ("email".to_string(), "alice@example.test".to_string()),
                    ]),
                },
                DataRow {
                    row_index: 2,
                    values: BTreeMap::from([
                        ("id".to_string(), "u-2".to_string()),
                        ("email".to_string(), "bob@example.test".to_string()),
                    ]),
                },
            ],
        };
        let policy = SecretColumnPolicy::default();
        let mut secrets = Secrets::new();
        policy.register_dataset_secrets(&dataset, &mut secrets);

        // Non-secret `--row-key id` keeps readable key.
        let non_secret =
            prepare_row_identities(&dataset, Some("id"), &policy, &secrets).expect("ok");
        assert_eq!(non_secret[0].row_key.as_deref(), Some("u-1"));
        assert_eq!(non_secret[0].row_key_sha256, None);
        assert_eq!(non_secret[0].display_tag, "row u-1");

        // Secret `--row-key email` hashes key and keeps display tag free of plaintext PII.
        let secret_ids =
            prepare_row_identities(&dataset, Some("email"), &policy, &secrets).expect("ok");
        let expected_hash = sha256::hex(b"alice@example.test");
        assert_eq!(secret_ids[0].row_key, None);
        assert_eq!(
            secret_ids[0].row_key_sha256.as_deref(),
            Some(expected_hash.as_str())
        );
        assert!(!secret_ids[0].display_tag.contains("alice@example.test"));
        assert!(secret_ids[0].display_tag.contains(&expected_hash[..8]));

        // Duplicate secret `--row-key` must reject WITHOUT printing the plaintext email!
        let dup = DataSet {
            path: PathBuf::from("dup.csv"),
            format: DataFormat::Csv,
            rows: vec![
                DataRow {
                    row_index: 1,
                    values: BTreeMap::from([(
                        "email".to_string(),
                        "secret.dup@example.test".to_string(),
                    )]),
                },
                DataRow {
                    row_index: 2,
                    values: BTreeMap::from([(
                        "email".to_string(),
                        "secret.dup@example.test".to_string(),
                    )]),
                },
            ],
        };
        let err = prepare_row_identities(&dup, Some("email"), &policy, &secrets)
            .expect_err("must reject duplicate row-key");
        assert!(
            err.message.contains("duplicate `--row-key`"),
            "{}",
            err.message
        );
        assert!(
            !err.message.contains("secret.dup@example.test"),
            "duplicate error leaked plaintext secret key: {}",
            err.message
        );
    }

    #[test]
    fn variable_precedence_and_checkpoint_exports_exclude_secrets() {
        let parsed = case::parse(
            "name: Signup\nvars:\n  email: default@example.test\n  plan: starter\n  env: dev\nsteps:\n  - sample.call:\n      x: \"${email}\"\n",
        )
        .expect("parse case");
        let template = LoadedCase::new(PathBuf::from("cases/signup.yaml"), parsed);
        let dataset = DataSet {
            path: PathBuf::from("rows.csv"),
            format: DataFormat::Csv,
            rows: vec![DataRow {
                row_index: 1,
                values: BTreeMap::from([
                    ("email".to_string(), "row@example.test".to_string()),
                    ("plan".to_string(), "pro".to_string()),
                    ("env".to_string(), "row-env".to_string()),
                ]),
            }],
        };
        let policy = SecretColumnPolicy::default();
        let mut secrets = Secrets::new();
        policy.register_dataset_secrets(&dataset, &mut secrets);
        let ids = prepare_row_identities(&dataset, None, &policy, &secrets).expect("ids");
        let higher = vec![("env".to_string(), "prod-cli".to_string())];
        let higher_names = vec!["env".to_string()];
        let expanded = expand_case_with_dataset(&template, &dataset, &ids, &higher, &higher_names);
        assert_eq!(expanded.len(), 1);
        assert_eq!(expanded[0].case.name, "Signup [row 1]");
        assert_eq!(
            expanded[0].case.vars.get("email").map(String::as_str),
            Some("row@example.test")
        );
        assert_eq!(
            expanded[0].case.vars.get("plan").map(String::as_str),
            Some("pro")
        );
        assert_eq!(
            expanded[0].case.vars.get("env").map(String::as_str),
            Some("prod-cli")
        );

        let report = CaseReport {
            file: PathBuf::from("cases/signup.yaml"),
            case_sha256: None,
            name: expanded[0].case.name.clone(),
            project: None,
            suite: None,
            layer: None,
            tags: Vec::new(),
            overridden_vars: Vec::new(),
            status: CaseStatus::Passed,
            duration: Duration::from_millis(25),
            before_each: Vec::new(),
            steps: vec![StepReport {
                name: "sample.call".to_string(),
                status: StepStatus::Passed,
                duration: Duration::from_millis(25),
                args: None,
                result: None,
                target_bounds: None,
                saved: BTreeMap::from([
                    ("order_id".to_string(), "ORD-42".to_string()),
                    ("auth_token".to_string(), "tok-secret-99".to_string()),
                    ("echo_email".to_string(), "***".to_string()),
                ]),
                assertions: Vec::new(),
                healed: false,
                overlays_dismissed: Vec::new(),
                error: Some(Problem {
                    kind: ProblemKind::Execution,
                    message: "unused".to_string(),
                }),
            }],
            finally: Vec::new(),
            after_each: Vec::new(),
            error: None,
            close_errors: Vec::new(),
            bundle: None,
            local_only: false,
            local_only_reason: None,
            attempts: 1,
            flaky: false,
        };
        let requested = vec![
            "order_id".to_string(),
            "auth_token".to_string(),
            "echo_email".to_string(),
        ];
        let exports = collect_safe_exports(&report, &requested, &policy, &secrets);
        assert_eq!(
            exports,
            BTreeMap::from([("order_id".to_string(), "ORD-42".to_string())])
        );
    }

    #[test]
    fn formats_utc_rfc3339_timestamps_accurately() {
        assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(format_utc_rfc3339(1_709_251_200), "2024-03-01T00:00:00Z");
    }

    #[test]
    fn checkpoint_sink_preserves_numeric_schema_with_short_secrets_and_roundtrips_resume() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "da-ckpt-short-secret-{}-{unique}.jsonl",
            std::process::id()
        ));
        let mut secrets = Secrets::new();
        secrets.record("1");
        secrets.record("alice@example.test");

        let parsed = case::parse("name: ShortPin\nsteps:\n  - sample.call: {}\n").expect("parse");
        let mut loaded = LoadedCase::new(PathBuf::from("./cases/signup.yaml"), parsed);
        let hash = sha256::hex(b"alice@example.test");
        let meta = DataRowMeta {
            case_file: normalize_case_file("./cases/signup.yaml"),
            base_case_name: "ShortPin".to_string(),
            row_index: 1,
            row_key: None,
            row_key_sha256: Some(hash),
            display_tag: "row 1 #hash".to_string(),
        };
        loaded.data_row = Some(meta.clone());

        let report = CaseReport {
            file: PathBuf::from("./cases/signup.yaml"),
            case_sha256: None,
            name: "ShortPin [row 1 #hash]".to_string(),
            project: None,
            suite: None,
            layer: None,
            tags: Vec::new(),
            overridden_vars: Vec::new(),
            status: CaseStatus::Passed,
            duration: Duration::from_millis(12),
            before_each: Vec::new(),
            steps: Vec::new(),
            finally: Vec::new(),
            after_each: Vec::new(),
            error: None,
            close_errors: Vec::new(),
            bundle: None,
            local_only: false,
            local_only_reason: None,
            attempts: 1,
            flaky: false,
        };

        let sink = CheckpointSink::open(path.clone(), Vec::new(), SecretColumnPolicy::default())
            .expect("open sink");
        sink.on_case_completed(&loaded, &report, &secrets, false)
            .expect("write checkpoint");
        drop(sink);

        let ledger = CheckpointLedger::load(&path).expect("reload ledger with short secret");
        assert!(ledger.is_passed(&meta));
        let _ = fs::remove_file(&path);
    }
}
