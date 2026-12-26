use std::collections::{BTreeMap, BTreeSet};

use axon_protocol::UsageProvenance;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::CallUsageRecord;

/// Errors returned while parsing external vendor billing exports (CSV or JSON).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReconcileError {
    #[error("external bill input is empty")]
    EmptyInput,
    #[error("malformed CSV at line {line}: {reason}")]
    MalformedCsv { line: usize, reason: String },
    #[error("missing required CSV column: {0}")]
    MissingColumn(&'static str),
    #[error("invalid field '{field}' at line {line}: {reason}")]
    InvalidField {
        line: usize,
        field: String,
        reason: String,
    },
    #[error("malformed JSON bill payload: {0}")]
    MalformedJson(String),
}

/// Normalized billing line item parsed from an external provider CSV or JSON export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalBillRow {
    pub bill_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub model_id: String,
    pub timestamp_ms: u64,
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub billed_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance_hint: Option<String>,
}

/// Per-model USD pricing per 1M tokens used to compute realized prompt-cache savings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCachePricing {
    pub input_price_per_million_usd: f64,
    pub cached_input_price_per_million_usd: f64,
    pub cache_creation_price_per_million_usd: f64,
}

/// Configuration controlling matching windows, tolerances, and cache-savings pricing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcileConfig {
    pub time_window_ms: u64,
    pub token_tolerance_pct: f64,
    pub cost_tolerance_usd: f64,
    #[serde(default)]
    pub pricing_table: BTreeMap<String, ModelCachePricing>,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            time_window_ms: 60_000,
            token_tolerance_pct: 1.0,
            cost_tolerance_usd: 0.001,
            pricing_table: BTreeMap::new(),
        }
    }
}

/// How an external bill row was paired with a local `RealProviderReceipt` call record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMethod {
    ExactRequestId,
    ModelTimeWindow,
}

/// Alert emitted when simulated/estimated records collide with or spoof real billing data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceCollisionAlert {
    pub bill_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub local_provenance: Option<UsageProvenance>,
    pub reason: String,
}

/// Strict accounting summary proving non-real records never contaminate real reconciliation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceIsolationSummary {
    pub included_local_real_records: usize,
    pub excluded_local_simulated_records: usize,
    pub excluded_local_estimated_records: usize,
    pub excluded_non_real_bill_items: usize,
    #[serde(default)]
    pub collision_alerts: Vec<ProvenanceCollisionAlert>,
}

/// Single reconciled pair of local real record and external bill row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchedBillItem {
    pub call_id: String,
    pub bill_item_id: String,
    pub model_id: String,
    pub method: MatchMethod,
    pub time_delta_ms: u64,
    pub local_input_tokens: u64,
    pub external_input_tokens: u64,
    pub local_cached_input_tokens: u64,
    pub external_cached_input_tokens: u64,
    pub local_output_tokens: u64,
    pub external_output_tokens: u64,
    pub token_delta: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_estimated_cost_usd: Option<f64>,
    pub external_billed_cost_usd: f64,
    pub cost_delta_usd: f64,
    pub within_tolerance: bool,
}

/// Per-model realized cache savings computed solely from matched real provider items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCacheSavings {
    pub model_id: String,
    pub matched_items: usize,
    pub real_input_tokens: u64,
    pub real_cached_input_tokens: u64,
    pub real_cache_creation_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_rate_pct: Option<f64>,
    pub priced: bool,
    pub gross_savings_usd: f64,
    pub cache_write_overhead_usd: f64,
    pub net_cache_savings_usd: f64,
}

/// Aggregate prompt-cache savings report derived strictly from real billed items.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheSavingsReport {
    pub total_real_input_tokens: u64,
    pub total_real_cached_input_tokens: u64,
    pub total_real_cache_creation_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real_cache_hit_rate_pct: Option<f64>,
    pub gross_savings_usd: f64,
    pub cache_write_overhead_usd: f64,
    pub net_cache_savings_usd: f64,
    #[serde(default)]
    pub unpriced_models: Vec<String>,
    #[serde(default)]
    pub by_model: Vec<ModelCacheSavings>,
}

/// Complete reconciliation output comparing local `CallUsageRecord` entries to an external bill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BillReconciliationReport {
    pub matched_items: Vec<MatchedBillItem>,
    pub unmatched_bill_items: Vec<ExternalBillRow>,
    pub suspected_missing_local_records: Vec<ExternalBillRow>,
    pub unmatched_local_real_records: Vec<String>,
    pub excluded_non_real_bill_items: Vec<ExternalBillRow>,
    pub total_local_real_cost_usd: f64,
    pub total_external_billed_cost_usd: f64,
    pub total_cost_delta_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_deviation_rate_pct: Option<f64>,
    pub total_local_real_tokens: u64,
    pub total_external_billed_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_token_deviation_rate_pct: Option<f64>,
    pub provenance_isolation: ProvenanceIsolationSummary,
    pub cache_savings: CacheSavingsReport,
}

/// Parses an external vendor billing CSV export using a zero-dependency RFC-4180 parser.
pub fn parse_external_bill_csv(csv: &str) -> Result<Vec<ExternalBillRow>, ReconcileError> {
    let trimmed = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let rows = parse_rfc4180(trimmed)?;
    let Some((header, data_rows)) = rows.split_first() else {
        return Err(ReconcileError::EmptyInput);
    };

    let norm_headers: Vec<String> = header
        .iter()
        .map(|h| h.trim().to_ascii_lowercase().replace(['-', ' '], "_"))
        .collect();

    let find_col = |aliases: &[&str]| -> Option<usize> {
        norm_headers
            .iter()
            .position(|h| aliases.contains(&h.as_str()))
    };

    let col_bill_id = find_col(&["bill_item_id", "line_item_id", "invoice_item_id"]);
    let col_req_id = find_col(&["request_id", "call_id", "id", "x_request_id"]);
    let col_provider = find_col(&["provider_id", "provider"]);
    let col_model =
        find_col(&["model_id", "model"]).ok_or(ReconcileError::MissingColumn("model"))?;
    let col_ts = find_col(&["timestamp_ms", "timestamp", "created_at", "time"]);
    let col_in = find_col(&["input_tokens", "prompt_tokens", "total_input_tokens"])
        .ok_or(ReconcileError::MissingColumn("input_tokens"))?;
    let col_cached = find_col(&["cached_input_tokens", "cache_read_tokens", "cached_tokens"]);
    let col_cache_write = find_col(&[
        "cache_creation_tokens",
        "cache_write_tokens",
        "cache_creation_input_tokens",
    ]);
    let col_out = find_col(&["output_tokens", "completion_tokens"])
        .ok_or(ReconcileError::MissingColumn("output_tokens"))?;
    let col_cost = find_col(&["billed_cost_usd", "cost_usd", "amount_usd", "cost"])
        .ok_or(ReconcileError::MissingColumn("billed_cost_usd"))?;
    let col_prov = find_col(&["provenance", "provenance_hint", "source"]);

    let mut out = Vec::with_capacity(data_rows.len());
    for (idx, cols) in data_rows.iter().enumerate() {
        let line = idx + 2;
        if cols.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let get = |c: usize| cols.get(c).map(|s| s.trim()).unwrap_or("");
        let opt = |c: Option<usize>| -> Option<String> {
            c.map(get).filter(|s| !s.is_empty()).map(str::to_string)
        };

        let model_id = get(col_model);
        if model_id.is_empty() {
            return Err(ReconcileError::InvalidField {
                line,
                field: "model_id".to_string(),
                reason: "must not be empty".to_string(),
            });
        }

        let input_tokens = parse_u64_field(get(col_in), line, "input_tokens", false)?;
        let cached_input_tokens = match col_cached {
            Some(c) => parse_u64_field(get(c), line, "cached_input_tokens", true)?,
            None => 0,
        };
        let cache_creation_tokens = match col_cache_write {
            Some(c) => parse_u64_field(get(c), line, "cache_creation_tokens", true)?,
            None => 0,
        };
        let output_tokens = parse_u64_field(get(col_out), line, "output_tokens", false)?;
        let billed_cost_usd = parse_cost_field(get(col_cost), line, "billed_cost_usd")?;
        let ts_is_ms = col_ts.is_some_and(|c| norm_headers[c] == "timestamp_ms");
        let timestamp_ms = match col_ts {
            Some(c) => {
                let raw = get(c);
                if raw.is_empty() {
                    0
                } else {
                    parse_timestamp_ms(raw, ts_is_ms).map_err(|reason| {
                        ReconcileError::InvalidField {
                            line,
                            field: "timestamp_ms".to_string(),
                            reason,
                        }
                    })?
                }
            }
            None => 0,
        };

        let request_id = opt(col_req_id);
        let bill_item_id = opt(col_bill_id)
            .or_else(|| request_id.clone())
            .unwrap_or_else(|| format!("row-{line}"));

        out.push(ExternalBillRow {
            bill_item_id,
            request_id,
            provider_id: opt(col_provider),
            model_id: model_id.to_string(),
            timestamp_ms,
            input_tokens,
            cached_input_tokens,
            cache_creation_tokens,
            output_tokens,
            billed_cost_usd,
            provenance_hint: opt(col_prov),
        });
    }

    if out.is_empty() {
        return Err(ReconcileError::EmptyInput);
    }
    Ok(out)
}

/// Parses an external vendor billing payload formatted as a JSON array, a wrapper object
/// (`items` / `data` / `rows`), or newline-delimited JSONL.
pub fn parse_external_bill_json(input: &str) -> Result<Vec<ExternalBillRow>, ReconcileError> {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input).trim();
    if trimmed.is_empty() {
        return Err(ReconcileError::EmptyInput);
    }

    let raw_rows: Vec<ExternalBillRow> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).map_err(|e| ReconcileError::MalformedJson(e.to_string()))?
    } else if trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(arr) = value
                .get("items")
                .or_else(|| value.get("data"))
                .or_else(|| value.get("rows"))
                .and_then(serde_json::Value::as_array)
            {
                serde_json::from_value(serde_json::Value::Array(arr.clone()))
                    .map_err(|e| ReconcileError::MalformedJson(e.to_string()))?
            } else {
                vec![
                    serde_json::from_value(value)
                        .map_err(|e| ReconcileError::MalformedJson(e.to_string()))?,
                ]
            }
        } else {
            // Fall back to JSONL when multiple JSON objects appear line-by-line.
            let mut rows = Vec::new();
            for (idx, line) in trimmed.lines().enumerate() {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                let row: ExternalBillRow = serde_json::from_str(l)
                    .map_err(|e| ReconcileError::MalformedJson(format!("line {}: {e}", idx + 1)))?;
                rows.push(row);
            }
            rows
        }
    } else {
        return Err(ReconcileError::MalformedJson(
            "expected JSON array, object, or JSONL".to_string(),
        ));
    };

    if raw_rows.is_empty() {
        return Err(ReconcileError::EmptyInput);
    }
    for (idx, row) in raw_rows.iter().enumerate() {
        if row.model_id.trim().is_empty() {
            return Err(ReconcileError::InvalidField {
                line: idx + 1,
                field: "model_id".to_string(),
                reason: "must not be empty".to_string(),
            });
        }
        if !row.billed_cost_usd.is_finite() || row.billed_cost_usd < 0.0 {
            return Err(ReconcileError::InvalidField {
                line: idx + 1,
                field: "billed_cost_usd".to_string(),
                reason: "must be finite and non-negative".to_string(),
            });
        }
    }
    Ok(raw_rows)
}

/// Reconciles local [`CallUsageRecord`] entries against external vendor billing rows,
/// strictly isolating [`UsageProvenance::RealProviderReceipt`] from mock or estimated records.
#[must_use]
pub fn reconcile_call_usage(
    local_records: &[CallUsageRecord],
    external_rows: &[ExternalBillRow],
    config: &ReconcileConfig,
) -> BillReconciliationReport {
    let mut isolation = ProvenanceIsolationSummary::default();
    let mut real_local: Vec<&CallUsageRecord> = Vec::new();
    let mut non_real_by_id: BTreeMap<&str, UsageProvenance> = BTreeMap::new();

    for rec in local_records {
        match rec.provenance {
            UsageProvenance::RealProviderReceipt => {
                isolation.included_local_real_records += 1;
                real_local.push(rec);
            }
            UsageProvenance::SimulatedMockServer => {
                isolation.excluded_local_simulated_records += 1;
                non_real_by_id.insert(rec.call_id.as_str(), rec.provenance);
            }
            UsageProvenance::EstimatedUnavailable => {
                isolation.excluded_local_estimated_records += 1;
                non_real_by_id.insert(rec.call_id.as_str(), rec.provenance);
            }
        }
    }

    let mut clean_external: Vec<&ExternalBillRow> = Vec::new();
    let mut excluded_non_real_bill_items: Vec<ExternalBillRow> = Vec::new();
    for row in external_rows {
        if let Some(hint) = row.provenance_hint.as_deref()
            && is_non_real_hint(hint)
        {
            isolation.excluded_non_real_bill_items += 1;
            isolation.collision_alerts.push(ProvenanceCollisionAlert {
                bill_item_id: row.bill_item_id.clone(),
                request_id: row.request_id.clone(),
                local_provenance: None,
                reason: format!("bill provenance_hint '{hint}' indicates non-real usage"),
            });
            excluded_non_real_bill_items.push(row.clone());
            continue;
        }
        if let Some(req_id) = row.request_id.as_deref()
            && let Some(&prov) = non_real_by_id.get(req_id)
        {
            isolation.collision_alerts.push(ProvenanceCollisionAlert {
                bill_item_id: row.bill_item_id.clone(),
                request_id: Some(req_id.to_string()),
                local_provenance: Some(prov),
                reason: format!("external bill request_id collides with local {prov:?} record"),
            });
        }
        clean_external.push(row);
    }

    let mut matched_local: BTreeSet<usize> = BTreeSet::new();
    let mut matched_ext: BTreeSet<usize> = BTreeSet::new();
    let mut matched_items: Vec<MatchedBillItem> = Vec::new();
    let mut matched_pairs: Vec<(&CallUsageRecord, &ExternalBillRow)> = Vec::new();

    // Phase 1: exact request_id == call_id match.
    let mut local_by_id: BTreeMap<&str, usize> = BTreeMap::new();
    for (li, rec) in real_local.iter().enumerate() {
        local_by_id.entry(rec.call_id.as_str()).or_insert(li);
    }
    for (ei, row) in clean_external.iter().enumerate() {
        if let Some(req_id) = row.request_id.as_deref()
            && let Some(&li) = local_by_id.get(req_id)
            && !matched_local.contains(&li)
        {
            matched_local.insert(li);
            matched_ext.insert(ei);
            let rec = real_local[li];
            matched_items.push(build_matched_item(
                rec,
                row,
                MatchMethod::ExactRequestId,
                config,
            ));
            matched_pairs.push((rec, row));
        }
    }

    // Phase 2: greedy deterministic (model_id, optional provider_id, time_window_ms) match.
    let mut candidates: Vec<(u64, u64, &str, usize, usize)> = Vec::new();
    for (ei, row) in clean_external.iter().enumerate() {
        if matched_ext.contains(&ei) {
            continue;
        }
        // Never fuzzy-match a bill row whose explicit request_id collides with a non-real record.
        if row
            .request_id
            .as_deref()
            .is_some_and(|id| non_real_by_id.contains_key(id))
        {
            continue;
        }
        let ext_tokens = row.input_tokens.saturating_add(row.output_tokens);
        for (li, rec) in real_local.iter().enumerate() {
            if matched_local.contains(&li) {
                continue;
            }
            if !rec.model_id.eq_ignore_ascii_case(&row.model_id) {
                continue;
            }
            if let Some(ext_prov) = row.provider_id.as_deref()
                && !rec.provider_id.eq_ignore_ascii_case(ext_prov)
            {
                continue;
            }
            let ts_diff = rec.timestamp_ms.abs_diff(row.timestamp_ms);
            if ts_diff > config.time_window_ms {
                continue;
            }
            let loc_tokens = rec
                .input_tokens
                .unwrap_or(0)
                .saturating_add(rec.output_tokens.unwrap_or(0));
            let tok_diff = loc_tokens.abs_diff(ext_tokens);
            candidates.push((ts_diff, tok_diff, rec.call_id.as_str(), li, ei));
        }
    }
    candidates.sort_unstable();
    for (_ts_diff, _tok_diff, _call_id, li, ei) in candidates {
        if matched_local.contains(&li) || matched_ext.contains(&ei) {
            continue;
        }
        matched_local.insert(li);
        matched_ext.insert(ei);
        let rec = real_local[li];
        let row = clean_external[ei];
        matched_items.push(build_matched_item(
            rec,
            row,
            MatchMethod::ModelTimeWindow,
            config,
        ));
        matched_pairs.push((rec, row));
    }

    let min_local_ts = real_local.iter().map(|r| r.timestamp_ms).min();
    let max_local_ts = real_local.iter().map(|r| r.timestamp_ms).max();

    let mut unmatched_bill_items = Vec::new();
    let mut suspected_missing_local_records = Vec::new();
    for (ei, row) in clean_external.iter().enumerate() {
        if matched_ext.contains(&ei) {
            continue;
        }
        unmatched_bill_items.push((*row).clone());
        if let (Some(min_ts), Some(max_ts)) = (min_local_ts, max_local_ts) {
            let start = min_ts.saturating_sub(config.time_window_ms);
            let end = max_ts.saturating_add(config.time_window_ms);
            if row.timestamp_ms >= start && row.timestamp_ms <= end {
                suspected_missing_local_records.push((*row).clone());
            }
        }
    }

    let unmatched_local_real_records: Vec<String> = real_local
        .iter()
        .enumerate()
        .filter(|(li, _)| !matched_local.contains(li))
        .map(|(_, rec)| rec.call_id.clone())
        .collect();

    let total_local_real_cost_usd: f64 =
        real_local.iter().filter_map(|r| r.estimated_cost_usd).sum();
    let total_external_billed_cost_usd: f64 =
        clean_external.iter().map(|r| r.billed_cost_usd).sum();
    let total_cost_delta_usd = total_external_billed_cost_usd - total_local_real_cost_usd;
    let total_cost_deviation_rate_pct =
        deviation_pct_f64(total_local_real_cost_usd, total_external_billed_cost_usd);

    let total_local_real_tokens: u64 = real_local
        .iter()
        .map(|r| {
            r.input_tokens
                .unwrap_or(0)
                .saturating_add(r.output_tokens.unwrap_or(0))
        })
        .sum();
    let total_external_billed_tokens: u64 = clean_external
        .iter()
        .map(|r| r.input_tokens.saturating_add(r.output_tokens))
        .sum();
    let total_token_deviation_rate_pct =
        deviation_pct_u64(total_local_real_tokens, total_external_billed_tokens);

    let cache_savings = compute_cache_savings(&matched_pairs, &config.pricing_table);

    BillReconciliationReport {
        matched_items,
        unmatched_bill_items,
        suspected_missing_local_records,
        unmatched_local_real_records,
        excluded_non_real_bill_items,
        total_local_real_cost_usd,
        total_external_billed_cost_usd,
        total_cost_delta_usd,
        total_cost_deviation_rate_pct,
        total_local_real_tokens,
        total_external_billed_tokens,
        total_token_deviation_rate_pct,
        provenance_isolation: isolation,
        cache_savings,
    }
}

fn build_matched_item(
    rec: &CallUsageRecord,
    row: &ExternalBillRow,
    method: MatchMethod,
    config: &ReconcileConfig,
) -> MatchedBillItem {
    let local_in = rec.input_tokens.unwrap_or(0);
    let local_cached = rec.cached_input_tokens.unwrap_or(0);
    let local_out = rec.output_tokens.unwrap_or(0);
    let local_total = local_in.saturating_add(local_out);
    let ext_total = row.input_tokens.saturating_add(row.output_tokens);
    let token_delta = i64::try_from(ext_total)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::try_from(local_total).unwrap_or(i64::MAX));
    let cost_delta_usd = row.billed_cost_usd - rec.estimated_cost_usd.unwrap_or(0.0);

    let token_ok = match deviation_pct_u64(local_total, ext_total) {
        Some(pct) => pct.abs() <= config.token_tolerance_pct,
        None => ext_total == 0,
    };
    let cost_ok = cost_delta_usd.abs() <= config.cost_tolerance_usd;

    MatchedBillItem {
        call_id: rec.call_id.clone(),
        bill_item_id: row.bill_item_id.clone(),
        model_id: row.model_id.clone(),
        method,
        time_delta_ms: rec.timestamp_ms.abs_diff(row.timestamp_ms),
        local_input_tokens: local_in,
        external_input_tokens: row.input_tokens,
        local_cached_input_tokens: local_cached,
        external_cached_input_tokens: row.cached_input_tokens,
        local_output_tokens: local_out,
        external_output_tokens: row.output_tokens,
        token_delta,
        local_estimated_cost_usd: rec.estimated_cost_usd,
        external_billed_cost_usd: row.billed_cost_usd,
        cost_delta_usd,
        within_tolerance: token_ok && cost_ok,
    }
}

fn compute_cache_savings(
    matched_pairs: &[(&CallUsageRecord, &ExternalBillRow)],
    pricing_table: &BTreeMap<String, ModelCachePricing>,
) -> CacheSavingsReport {
    let mut by_model_map: BTreeMap<String, (usize, u64, u64, u64)> = BTreeMap::new();
    for (_rec, row) in matched_pairs {
        let entry = by_model_map
            .entry(row.model_id.clone())
            .or_insert((0, 0, 0, 0));
        entry.0 += 1;
        entry.1 = entry.1.saturating_add(row.input_tokens);
        entry.2 = entry.2.saturating_add(row.cached_input_tokens);
        entry.3 = entry.3.saturating_add(row.cache_creation_tokens);
    }

    let mut total_in = 0u64;
    let mut total_cached = 0u64;
    let mut total_write = 0u64;
    let mut total_gross = 0.0f64;
    let mut total_overhead = 0.0f64;
    let mut unpriced_models = Vec::new();
    let mut by_model = Vec::new();

    for (model_id, (count, in_tok, cached_tok, write_tok)) in by_model_map {
        total_in = total_in.saturating_add(in_tok);
        total_cached = total_cached.saturating_add(cached_tok);
        total_write = total_write.saturating_add(write_tok);

        let cache_hit_rate_pct = if in_tok == 0 {
            None
        } else {
            Some((cached_tok as f64 / in_tok as f64) * 100.0)
        };

        let (priced, gross, overhead) = match pricing_table.get(&model_id) {
            Some(p) => {
                let g = (cached_tok as f64 / 1_000_000.0)
                    * (p.input_price_per_million_usd - p.cached_input_price_per_million_usd)
                        .max(0.0);
                let o = (write_tok as f64 / 1_000_000.0)
                    * (p.cache_creation_price_per_million_usd - p.input_price_per_million_usd)
                        .max(0.0);
                (true, g, o)
            }
            None => {
                unpriced_models.push(model_id.clone());
                (false, 0.0, 0.0)
            }
        };

        total_gross += gross;
        total_overhead += overhead;
        by_model.push(ModelCacheSavings {
            model_id,
            matched_items: count,
            real_input_tokens: in_tok,
            real_cached_input_tokens: cached_tok,
            real_cache_creation_tokens: write_tok,
            cache_hit_rate_pct,
            priced,
            gross_savings_usd: gross,
            cache_write_overhead_usd: overhead,
            net_cache_savings_usd: gross - overhead,
        });
    }

    let real_cache_hit_rate_pct = if total_in == 0 {
        None
    } else {
        Some((total_cached as f64 / total_in as f64) * 100.0)
    };

    CacheSavingsReport {
        total_real_input_tokens: total_in,
        total_real_cached_input_tokens: total_cached,
        total_real_cache_creation_tokens: total_write,
        real_cache_hit_rate_pct,
        gross_savings_usd: total_gross,
        cache_write_overhead_usd: total_overhead,
        net_cache_savings_usd: total_gross - total_overhead,
        unpriced_models,
        by_model,
    }
}

fn deviation_pct_f64(local: f64, external: f64) -> Option<f64> {
    if local.abs() <= f64::EPSILON {
        if external.abs() <= f64::EPSILON {
            Some(0.0)
        } else {
            None
        }
    } else {
        Some(((external - local) / local.abs()) * 100.0)
    }
}

fn deviation_pct_u64(local: u64, external: u64) -> Option<f64> {
    if local == 0 {
        if external == 0 { Some(0.0) } else { None }
    } else {
        let diff = external as f64 - local as f64;
        Some((diff / local as f64) * 100.0)
    }
}

fn is_non_real_hint(hint: &str) -> bool {
    let lower = hint.to_ascii_lowercase();
    ["mock", "simulated", "estimated"]
        .iter()
        .any(|tag| lower.contains(tag))
}

fn parse_u64_field(
    raw: &str,
    line: usize,
    field: &str,
    allow_empty: bool,
) -> Result<u64, ReconcileError> {
    if raw.is_empty() {
        if allow_empty {
            return Ok(0);
        }
        return Err(ReconcileError::InvalidField {
            line,
            field: field.to_string(),
            reason: "must not be empty".to_string(),
        });
    }
    raw.parse::<u64>()
        .map_err(|err| ReconcileError::InvalidField {
            line,
            field: field.to_string(),
            reason: err.to_string(),
        })
}

fn parse_cost_field(raw: &str, line: usize, field: &str) -> Result<f64, ReconcileError> {
    let cleaned = raw.strip_prefix('$').unwrap_or(raw).trim();
    let val = cleaned
        .parse::<f64>()
        .map_err(|err| ReconcileError::InvalidField {
            line,
            field: field.to_string(),
            reason: err.to_string(),
        })?;
    if !val.is_finite() || val < 0.0 {
        return Err(ReconcileError::InvalidField {
            line,
            field: field.to_string(),
            reason: "must be finite and non-negative".to_string(),
        });
    }
    Ok(val)
}

fn parse_rfc4180(input: &str) -> Result<Vec<Vec<String>>, ReconcileError> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut line = 1usize;
    let mut chars = input.chars().peekable();
    let mut saw_any_in_row = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                    }
                }
                '\n' => {
                    line += 1;
                    field.push('\n');
                }
                other => field.push(other),
            }
        } else {
            match ch {
                '"' if field.is_empty() => {
                    in_quotes = true;
                    saw_any_in_row = true;
                }
                '"' => {
                    return Err(ReconcileError::MalformedCsv {
                        line,
                        reason: "unexpected quote inside unquoted field".to_string(),
                    });
                }
                ',' => {
                    row.push(std::mem::take(&mut field));
                    saw_any_in_row = true;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if saw_any_in_row || !field.is_empty() {
                        row.push(std::mem::take(&mut field));
                        rows.push(std::mem::take(&mut row));
                    }
                    saw_any_in_row = false;
                    line += 1;
                }
                '\n' => {
                    if saw_any_in_row || !field.is_empty() {
                        row.push(std::mem::take(&mut field));
                        rows.push(std::mem::take(&mut row));
                    }
                    saw_any_in_row = false;
                    line += 1;
                }
                other => {
                    field.push(other);
                    saw_any_in_row = true;
                }
            }
        }
    }

    if in_quotes {
        return Err(ReconcileError::MalformedCsv {
            line,
            reason: "unclosed quoted field".to_string(),
        });
    }
    if saw_any_in_row || !field.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

fn parse_timestamp_ms(raw: &str, is_ms_column: bool) -> Result<u64, String> {
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let num = raw.parse::<u64>().map_err(|e| e.to_string())?;
        // Treat 10-digit unix timestamps as seconds unless the column is explicitly `timestamp_ms`.
        if !is_ms_column && (1_000_000_000..10_000_000_000).contains(&num) {
            return num
                .checked_mul(1_000)
                .ok_or_else(|| "timestamp overflow".to_string());
        }
        return Ok(num);
    }

    // Strict ISO-8601 UTC: YYYY-MM-DDTHH:MM:SS(.fff)?(Z|+00:00)
    let without_tz = raw
        .strip_suffix('Z')
        .or_else(|| raw.strip_suffix('z'))
        .or_else(|| raw.strip_suffix("+00:00"))
        .ok_or_else(|| format!("unsupported timestamp format '{raw}'"))?;
    let (date_part, time_part) = without_tz
        .split_once('T')
        .or_else(|| without_tz.split_once(' '))
        .ok_or_else(|| format!("missing time separator in '{raw}'"))?;
    let mut d_it = date_part.split('-');
    let (Some(ys), Some(ms), Some(ds), None) = (d_it.next(), d_it.next(), d_it.next(), d_it.next())
    else {
        return Err(format!("invalid date in '{raw}'"));
    };
    let year: i64 = ys.parse().map_err(|_| format!("invalid year in '{raw}'"))?;
    let month: u32 = ms
        .parse()
        .map_err(|_| format!("invalid month in '{raw}'"))?;
    let day: u32 = ds.parse().map_err(|_| format!("invalid day in '{raw}'"))?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("date out of range in '{raw}'"));
    }

    let (hms, frac) = match time_part.split_once('.') {
        Some((a, b)) => (a, b),
        None => (time_part, ""),
    };
    let mut t_it = hms.split(':');
    let (Some(hs), Some(mins), Some(secs), None) =
        (t_it.next(), t_it.next(), t_it.next(), t_it.next())
    else {
        return Err(format!("invalid time in '{raw}'"));
    };
    let hour: u64 = hs.parse().map_err(|_| format!("invalid hour in '{raw}'"))?;
    let minute: u64 = mins
        .parse()
        .map_err(|_| format!("invalid minute in '{raw}'"))?;
    let second: u64 = secs
        .parse()
        .map_err(|_| format!("invalid second in '{raw}'"))?;
    if hour > 23 || minute > 59 || second > 59 {
        return Err(format!("time out of range in '{raw}'"));
    }
    let millis: u64 = if frac.is_empty() {
        0
    } else {
        let mut digits = String::with_capacity(3);
        for b in frac.bytes().take(3) {
            if !b.is_ascii_digit() {
                return Err(format!("invalid fractional seconds in '{raw}'"));
            }
            digits.push(b as char);
        }
        while digits.len() < 3 {
            digits.push('0');
        }
        digits.parse().map_err(|_| "invalid millis".to_string())?
    };

    let days = days_from_civil(year, month, day);
    if days < 0 {
        return Err(format!("timestamp precedes unix epoch: '{raw}'"));
    }
    let total_secs = (days as u64)
        .checked_mul(86_400)
        .and_then(|d| d.checked_add(hour * 3_600 + minute * 60 + second))
        .ok_or_else(|| "timestamp overflow".to_string())?;
    total_secs
        .checked_mul(1_000)
        .and_then(|ms| ms.checked_add(millis))
        .ok_or_else(|| "timestamp overflow".to_string())
}

// Howard Hinnant's civil-from/to-days algorithm (pure std, exact for Gregorian calendar).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let m = i64::from(m);
    let d = i64::from(d);
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BudgetLedger, BudgetLimits, CallUsagePurpose};

    fn real_call(
        id: &str,
        model: &str,
        ts: u64,
        input: u64,
        cached: u64,
        output: u64,
        cost: f64,
    ) -> CallUsageRecord {
        CallUsageRecord {
            call_id: id.to_string(),
            session_id: "s1".to_string(),
            turn_index: 1,
            round_index: 1,
            purpose: CallUsagePurpose::Turn,
            provider_id: "anthropic".to_string(),
            model_id: model.to_string(),
            api_format: "messages".to_string(),
            input_tokens: Some(input),
            cached_input_tokens: Some(cached),
            cache_creation_tokens: Some(0),
            output_tokens: Some(output),
            reasoning_tokens: None,
            latency_ms: 120,
            provenance: UsageProvenance::RealProviderReceipt,
            estimated_cost_usd: Some(cost),
            timestamp_ms: ts,
        }
    }

    #[test]
    fn parses_rfc4180_csv_with_bom_quotes_and_iso8601() {
        let csv = "\u{feff}bill_item_id,request_id,provider,model,timestamp,input_tokens,cached_input_tokens,cache_creation_tokens,output_tokens,cost_usd,provenance\r\n\
                   \"item,1\",\"req-1\",anthropic,claude-sonnet-4,2026-01-01T00:00:10.250Z,1000,600,100,200,$0.0123,\"real_provider\"\r\n\
                   \"item\"\"2\",,anthropic,claude-sonnet-4,1767225620,500,0,0,50,0.005,\r\n";

        let rows = parse_external_bill_csv(csv).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].bill_item_id, "item,1");
        assert_eq!(rows[0].request_id.as_deref(), Some("req-1"));
        assert_eq!(rows[0].cached_input_tokens, 600);
        assert_eq!(rows[0].cache_creation_tokens, 100);
        assert_eq!(rows[0].timestamp_ms, 1_767_225_610_250);
        assert!((rows[0].billed_cost_usd - 0.0123).abs() < 1e-9);
        assert_eq!(rows[1].bill_item_id, "item\"2");
        assert_eq!(rows[1].timestamp_ms, 1_767_225_620_000);
    }

    #[test]
    fn parses_json_array_wrapper_and_jsonl() {
        let sample = r#"{"bill_item_id":"b1","request_id":"r1","model_id":"m1","timestamp_ms":1000,"input_tokens":100,"cached_input_tokens":50,"output_tokens":20,"billed_cost_usd":0.01}"#;
        assert_eq!(
            parse_external_bill_json(&format!("[{sample}]"))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            parse_external_bill_json(&format!(r#"{{"items":[{sample}]}}"#))
                .unwrap()
                .len(),
            1
        );
        let jsonl = format!("{sample}\n{sample}\n");
        assert_eq!(parse_external_bill_json(&jsonl).unwrap().len(), 2);
        assert!(matches!(
            parse_external_bill_json("   "),
            Err(ReconcileError::EmptyInput)
        ));
    }

    #[test]
    fn rejects_malformed_csv_and_negative_cost() {
        let bad_quote = "model,input_tokens,output_tokens,cost_usd\n\"unclosed,10,5,0.1\n";
        assert!(matches!(
            parse_external_bill_csv(bad_quote),
            Err(ReconcileError::MalformedCsv { .. })
        ));
        let neg_cost = "model,input_tokens,output_tokens,cost_usd\nm1,10,5,-0.1\n";
        assert!(matches!(
            parse_external_bill_csv(neg_cost),
            Err(ReconcileError::InvalidField { .. })
        ));
    }

    #[test]
    fn reconciles_exact_and_window_matches_isolates_mock_and_computes_cache_savings() {
        let mut ledger = BudgetLedger::new(BudgetLimits::default()).unwrap();
        ledger.record_call_usage(real_call(
            "req-1",
            "claude-sonnet-4",
            10_000,
            100_000,
            80_000,
            2_000,
            0.10,
        ));
        ledger.record_call_usage(real_call(
            "local-2",
            "claude-sonnet-4",
            20_000,
            50_000,
            25_000,
            1_000,
            0.08,
        ));
        // Unmatched local real record.
        ledger.record_call_usage(real_call(
            "local-unmatched",
            "claude-sonnet-4",
            25_000,
            10_000,
            0,
            500,
            0.02,
        ));
        // Simulated mock record sharing an id with a bill row must NEVER be matched.
        let mut mock = real_call(
            "sim-1",
            "claude-sonnet-4",
            30_000,
            999_999,
            999_000,
            999,
            9.99,
        );
        mock.provenance = UsageProvenance::SimulatedMockServer;
        ledger.record_call_usage(mock);

        let ext = vec![
            ExternalBillRow {
                bill_item_id: "b-exact".to_string(),
                request_id: Some("req-1".to_string()),
                provider_id: Some("anthropic".to_string()),
                model_id: "claude-sonnet-4".to_string(),
                timestamp_ms: 10_500,
                input_tokens: 100_000,
                cached_input_tokens: 80_000,
                cache_creation_tokens: 10_000,
                output_tokens: 2_000,
                billed_cost_usd: 0.10,
                provenance_hint: None,
            },
            ExternalBillRow {
                bill_item_id: "b-window".to_string(),
                request_id: None,
                provider_id: Some("anthropic".to_string()),
                model_id: "claude-sonnet-4".to_string(),
                timestamp_ms: 21_000,
                input_tokens: 50_000,
                cached_input_tokens: 25_000,
                cache_creation_tokens: 0,
                output_tokens: 1_000,
                billed_cost_usd: 0.09,
                provenance_hint: None,
            },
            // Inside local session time window -> suspected missing local record.
            ExternalBillRow {
                bill_item_id: "b-missing".to_string(),
                request_id: Some("sim-1".to_string()),
                provider_id: Some("anthropic".to_string()),
                model_id: "claude-sonnet-4".to_string(),
                timestamp_ms: 30_000,
                input_tokens: 20_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 500,
                billed_cost_usd: 0.03,
                provenance_hint: None,
            },
            // Spoofed/mock bill row must be excluded from totals and matching.
            ExternalBillRow {
                bill_item_id: "b-mock".to_string(),
                request_id: Some("m-1".to_string()),
                provider_id: Some("anthropic".to_string()),
                model_id: "claude-sonnet-4".to_string(),
                timestamp_ms: 31_000,
                input_tokens: 500_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                billed_cost_usd: 5.00,
                provenance_hint: Some("simulated_mock".to_string()),
            },
        ];

        let mut pricing_table = BTreeMap::new();
        pricing_table.insert(
            "claude-sonnet-4".to_string(),
            ModelCachePricing {
                input_price_per_million_usd: 3.0,
                cached_input_price_per_million_usd: 0.3,
                cache_creation_price_per_million_usd: 3.75,
            },
        );
        let config = ReconcileConfig {
            time_window_ms: 15_000,
            token_tolerance_pct: 1.0,
            cost_tolerance_usd: 0.005,
            pricing_table,
        };

        let report = ledger.reconcile_external_bill(&ext, &config);
        assert_eq!(report.matched_items.len(), 2);
        assert_eq!(report.matched_items[0].method, MatchMethod::ExactRequestId);
        assert!(report.matched_items[0].within_tolerance);
        assert_eq!(report.matched_items[1].method, MatchMethod::ModelTimeWindow);
        assert!(!report.matched_items[1].within_tolerance);
        assert_eq!(report.unmatched_bill_items.len(), 1);
        assert_eq!(report.suspected_missing_local_records.len(), 1);
        assert_eq!(report.unmatched_local_real_records, vec!["local-unmatched"]);
        assert_eq!(report.excluded_non_real_bill_items.len(), 1);

        assert_eq!(report.provenance_isolation.included_local_real_records, 3);
        assert_eq!(
            report.provenance_isolation.excluded_local_simulated_records,
            1
        );
        assert_eq!(report.provenance_isolation.excluded_non_real_bill_items, 1);
        assert_eq!(report.provenance_isolation.collision_alerts.len(), 2);

        // Local real cost = 0.20, external clean cost = 0.22 -> +10% deviation.
        assert!((report.total_local_real_cost_usd - 0.20).abs() < 1e-9);
        assert!((report.total_external_billed_cost_usd - 0.22).abs() < 1e-9);
        assert!((report.total_cost_deviation_rate_pct.unwrap() - 10.0).abs() < 1e-6);

        // Cache savings on matched real items: cached=105k, input=150k (70%), write=10k.
        assert!((report.cache_savings.real_cache_hit_rate_pct.unwrap() - 70.0).abs() < 1e-6);
        let expected_gross = (105_000.0 / 1_000_000.0) * (3.0 - 0.3);
        let expected_overhead = (10_000.0 / 1_000_000.0) * (3.75 - 3.0);
        assert!((report.cache_savings.gross_savings_usd - expected_gross).abs() < 1e-9);
        assert!((report.cache_savings.cache_write_overhead_usd - expected_overhead).abs() < 1e-9);
        assert!(
            (report.cache_savings.net_cache_savings_usd - (expected_gross - expected_overhead))
                .abs()
                < 1e-9
        );
    }
}
