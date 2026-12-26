use std::collections::{BTreeMap, BTreeSet};

use axon_protocol::UsageProvenance;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ObservabilityError, RolloutAuditExport, TraceEventKind, TraceRecord, hex_encode,
    update_len_prefixed,
};

const BILL_AUDIT_DIGEST_DOMAIN: &[u8] = b"axon-observability/bill-reconcile/v1\0";

/// Normalized usage item extracted from a [`TraceRecord`] for bill reconciliation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutUsageItem {
    pub record_seq: u64,
    pub request_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub timestamp_ms: u64,
    pub input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    pub provenance: UsageProvenance,
}

/// Normalized external billing line item parsed from CSV or JSON for rollout auditing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutExternalBillRow {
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

/// Per-model USD pricing per 1M tokens for realized cache-savings auditing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutCachePricing {
    pub input_price_per_million_usd: f64,
    pub cached_input_price_per_million_usd: f64,
    pub cache_creation_price_per_million_usd: f64,
}

/// Matching window, tolerance, and pricing configuration for rollout bill auditing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutReconcileConfig {
    pub time_window_ms: u64,
    pub token_tolerance_pct: f64,
    pub cost_tolerance_usd: f64,
    #[serde(default)]
    pub pricing_table: BTreeMap<String, RolloutCachePricing>,
}

impl Default for RolloutReconcileConfig {
    fn default() -> Self {
        Self {
            time_window_ms: 60_000,
            token_tolerance_pct: 1.0,
            cost_tolerance_usd: 0.001,
            pricing_table: BTreeMap::new(),
        }
    }
}

/// How an external bill row matched a local trace usage item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutMatchMethod {
    ExactRequestId,
    ModelTimeWindow,
}

/// Single matched trace usage item paired with an external bill row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutMatchedItem {
    pub request_id: String,
    pub bill_item_id: String,
    pub model_id: String,
    pub method: RolloutMatchMethod,
    pub time_delta_ms: u64,
    pub local_tokens: u64,
    pub external_tokens: u64,
    pub token_delta: i64,
    pub external_cached_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_estimated_cost_usd: Option<f64>,
    pub external_billed_cost_usd: f64,
    pub cost_delta_usd: f64,
    pub within_tolerance: bool,
}

/// Alert raised when non-real provenance collides with or attempts to spoof real billing data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutProvenanceCollision {
    pub bill_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub local_provenance: Option<UsageProvenance>,
    pub reason: String,
}

/// Strict isolation counters for a rollout bill audit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutProvenanceIsolation {
    pub included_real_trace_items: usize,
    pub excluded_simulated_trace_items: usize,
    pub excluded_estimated_trace_items: usize,
    pub excluded_non_real_bill_items: usize,
    #[serde(default)]
    pub collisions: Vec<RolloutProvenanceCollision>,
}

/// Realized prompt-cache savings derived exclusively from matched real billed items.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RolloutCacheSavings {
    pub real_input_tokens: u64,
    pub real_cached_input_tokens: u64,
    pub real_cache_creation_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real_cache_hit_rate_pct: Option<f64>,
    pub gross_savings_usd: f64,
    pub cache_write_overhead_usd: f64,
    pub net_cache_savings_usd: f64,
}

/// Deterministic rollout-to-bill reconciliation report with SHA-256 audit digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutBillAuditReport {
    pub matched_items: Vec<RolloutMatchedItem>,
    pub unmatched_bill_items: Vec<RolloutExternalBillRow>,
    pub suspected_missing_local_items: Vec<RolloutExternalBillRow>,
    pub unmatched_local_real_ids: Vec<String>,
    pub excluded_non_real_bill_items: Vec<RolloutExternalBillRow>,
    pub total_local_real_cost_usd: f64,
    pub total_external_billed_cost_usd: f64,
    pub total_cost_delta_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_deviation_rate_pct: Option<f64>,
    pub total_local_real_tokens: u64,
    pub total_external_billed_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_token_deviation_rate_pct: Option<f64>,
    pub isolation: RolloutProvenanceIsolation,
    pub cache_savings: RolloutCacheSavings,
    pub audit_sha256: String,
}

/// High-level totals comparison between a [`RolloutAuditExport`] and external bill rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutTotalsAuditReport {
    pub session_id: String,
    pub export_sha256: String,
    pub local_real_receipt_count: usize,
    pub external_clean_row_count: usize,
    pub excluded_non_real_bill_items: usize,
    pub local_real_input_tokens: u64,
    pub external_input_tokens: u64,
    pub local_real_cached_tokens: u64,
    pub external_cached_tokens: u64,
    pub local_real_output_tokens: u64,
    pub external_output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_token_deviation_rate_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_cache_hit_rate_pct: Option<f64>,
    pub external_billed_cost_usd: f64,
}

/// Extracts usage items from trace records while rejecting spoofed real receipts.
pub fn extract_rollout_usage_items(
    records: &[TraceRecord],
) -> Result<Vec<RolloutUsageItem>, ObservabilityError> {
    let mut items = Vec::new();
    for rec in records {
        match &rec.event {
            TraceEventKind::CallUsageRecorded {
                call_id,
                provider_id,
                model_id,
                input_tokens,
                cached_input_tokens,
                cache_creation_tokens,
                output_tokens,
                provenance,
                estimated_cost_usd,
                ..
            } => {
                items.push(RolloutUsageItem {
                    record_seq: rec.seq,
                    request_id: call_id.clone(),
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                    timestamp_ms: rec.timestamp_ms,
                    input_tokens: *input_tokens,
                    cached_input_tokens: *cached_input_tokens,
                    cache_creation_tokens: *cache_creation_tokens,
                    output_tokens: *output_tokens,
                    estimated_cost_usd: *estimated_cost_usd,
                    provenance: *provenance,
                });
            }
            TraceEventKind::UsageObserved {
                provider_id,
                model_id,
                request_id,
                receipt,
            } => {
                if receipt.provenance == UsageProvenance::RealProviderReceipt
                    && let Some(raw_source) = &receipt.raw_source
                    && is_non_real_hint(raw_source)
                {
                    return Err(ObservabilityError::ProvenanceAuditViolation {
                        reason: format!(
                            "real_provider_receipt has spoofed raw_source '{raw_source}'"
                        ),
                    });
                }
                items.push(RolloutUsageItem {
                    record_seq: rec.seq,
                    request_id: request_id.to_string(),
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                    timestamp_ms: rec.timestamp_ms,
                    input_tokens: receipt.total_input_tokens,
                    cached_input_tokens: receipt.cached_input_tokens,
                    cache_creation_tokens: receipt.cache_creation_input_tokens,
                    output_tokens: receipt.output_tokens,
                    estimated_cost_usd: None,
                    provenance: receipt.provenance,
                });
            }
            _ => {}
        }
    }
    Ok(items)
}

/// Parses an external vendor billing CSV export for rollout reconciliation.
pub fn parse_rollout_bill_csv(
    csv: &str,
) -> Result<Vec<RolloutExternalBillRow>, ObservabilityError> {
    let trimmed = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let rows = parse_rfc4180(trimmed)?;
    let Some((header, data_rows)) = rows.split_first() else {
        return Err(ObservabilityError::InvalidField(
            "external bill CSV is empty".to_string(),
        ));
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
    let col_model = find_col(&["model_id", "model"]).ok_or_else(|| {
        ObservabilityError::InvalidField("missing CSV column 'model'".to_string())
    })?;
    let col_ts = find_col(&["timestamp_ms", "timestamp", "created_at", "time"]);
    let col_in =
        find_col(&["input_tokens", "prompt_tokens", "total_input_tokens"]).ok_or_else(|| {
            ObservabilityError::InvalidField("missing CSV column 'input_tokens'".to_string())
        })?;
    let col_cached = find_col(&["cached_input_tokens", "cache_read_tokens", "cached_tokens"]);
    let col_cache_write = find_col(&[
        "cache_creation_tokens",
        "cache_write_tokens",
        "cache_creation_input_tokens",
    ]);
    let col_out = find_col(&["output_tokens", "completion_tokens"]).ok_or_else(|| {
        ObservabilityError::InvalidField("missing CSV column 'output_tokens'".to_string())
    })?;
    let col_cost =
        find_col(&["billed_cost_usd", "cost_usd", "amount_usd", "cost"]).ok_or_else(|| {
            ObservabilityError::InvalidField("missing CSV column 'billed_cost_usd'".to_string())
        })?;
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
            return Err(ObservabilityError::InvalidField(format!(
                "line {line}: model_id must not be empty"
            )));
        }
        let input_tokens = parse_u64(get(col_in), line, "input_tokens", false)?;
        let cached_input_tokens = match col_cached {
            Some(c) => parse_u64(get(c), line, "cached_input_tokens", true)?,
            None => 0,
        };
        let cache_creation_tokens = match col_cache_write {
            Some(c) => parse_u64(get(c), line, "cache_creation_tokens", true)?,
            None => 0,
        };
        let output_tokens = parse_u64(get(col_out), line, "output_tokens", false)?;
        let billed_cost_usd = parse_cost(get(col_cost), line)?;
        let ts_is_ms = col_ts.is_some_and(|c| norm_headers[c] == "timestamp_ms");
        let timestamp_ms = match col_ts {
            Some(c) if !get(c).is_empty() => parse_timestamp_ms(get(c), ts_is_ms)
                .map_err(|r| ObservabilityError::InvalidField(format!("line {line}: {r}")))?,
            _ => 0,
        };
        let request_id = opt(col_req_id);
        let bill_item_id = opt(col_bill_id)
            .or_else(|| request_id.clone())
            .unwrap_or_else(|| format!("row-{line}"));

        out.push(RolloutExternalBillRow {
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
        return Err(ObservabilityError::InvalidField(
            "external bill CSV has no data rows".to_string(),
        ));
    }
    Ok(out)
}

/// Parses an external vendor billing JSON array, wrapper object, or JSONL payload.
pub fn parse_rollout_bill_json(
    input: &str,
) -> Result<Vec<RolloutExternalBillRow>, ObservabilityError> {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input).trim();
    if trimmed.is_empty() {
        return Err(ObservabilityError::InvalidField(
            "external bill JSON is empty".to_string(),
        ));
    }

    let rows: Vec<RolloutExternalBillRow> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)
            .map_err(|e| ObservabilityError::Serialization(e.to_string()))?
    } else if trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(arr) = value
                .get("items")
                .or_else(|| value.get("data"))
                .or_else(|| value.get("rows"))
                .and_then(serde_json::Value::as_array)
            {
                serde_json::from_value(serde_json::Value::Array(arr.clone()))
                    .map_err(|e| ObservabilityError::Serialization(e.to_string()))?
            } else {
                vec![
                    serde_json::from_value(value)
                        .map_err(|e| ObservabilityError::Serialization(e.to_string()))?,
                ]
            }
        } else {
            let mut parsed = Vec::new();
            for (idx, line) in trimmed.lines().enumerate() {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                let row: RolloutExternalBillRow = serde_json::from_str(l).map_err(|e| {
                    ObservabilityError::Serialization(format!("line {}: {e}", idx + 1))
                })?;
                parsed.push(row);
            }
            parsed
        }
    } else {
        return Err(ObservabilityError::Serialization(
            "expected JSON array, object, or JSONL".to_string(),
        ));
    };

    if rows.is_empty() {
        return Err(ObservabilityError::InvalidField(
            "external bill JSON has no data rows".to_string(),
        ));
    }
    for (idx, row) in rows.iter().enumerate() {
        if row.model_id.trim().is_empty() {
            return Err(ObservabilityError::InvalidField(format!(
                "row {}: model_id must not be empty",
                idx + 1
            )));
        }
        if !row.billed_cost_usd.is_finite() || row.billed_cost_usd < 0.0 {
            return Err(ObservabilityError::InvalidField(format!(
                "row {}: billed_cost_usd must be finite and non-negative",
                idx + 1
            )));
        }
    }
    Ok(rows)
}

/// Reconciles session trace records against external billing rows with strict provenance isolation.
pub fn reconcile_trace_records(
    records: &[TraceRecord],
    external_rows: &[RolloutExternalBillRow],
    config: &RolloutReconcileConfig,
) -> Result<RolloutBillAuditReport, ObservabilityError> {
    let usage_items = extract_rollout_usage_items(records)?;
    let mut isolation = RolloutProvenanceIsolation::default();
    let mut real_local: Vec<&RolloutUsageItem> = Vec::new();
    let mut non_real_by_id: BTreeMap<&str, UsageProvenance> = BTreeMap::new();

    for item in &usage_items {
        match item.provenance {
            UsageProvenance::RealProviderReceipt => {
                isolation.included_real_trace_items += 1;
                real_local.push(item);
            }
            UsageProvenance::SimulatedMockServer => {
                isolation.excluded_simulated_trace_items += 1;
                non_real_by_id.insert(item.request_id.as_str(), item.provenance);
            }
            UsageProvenance::EstimatedUnavailable => {
                isolation.excluded_estimated_trace_items += 1;
                non_real_by_id.insert(item.request_id.as_str(), item.provenance);
            }
        }
    }

    let mut clean_ext: Vec<&RolloutExternalBillRow> = Vec::new();
    let mut excluded_non_real_bill_items = Vec::new();
    for row in external_rows {
        if let Some(hint) = row.provenance_hint.as_deref()
            && is_non_real_hint(hint)
        {
            isolation.excluded_non_real_bill_items += 1;
            isolation.collisions.push(RolloutProvenanceCollision {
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
            isolation.collisions.push(RolloutProvenanceCollision {
                bill_item_id: row.bill_item_id.clone(),
                request_id: Some(req_id.to_string()),
                local_provenance: Some(prov),
                reason: format!("external bill request_id collides with local {prov:?} record"),
            });
        }
        clean_ext.push(row);
    }

    let mut matched_local: BTreeSet<usize> = BTreeSet::new();
    let mut matched_ext: BTreeSet<usize> = BTreeSet::new();
    let mut matched_items: Vec<RolloutMatchedItem> = Vec::new();
    let mut matched_pairs: Vec<(&RolloutUsageItem, &RolloutExternalBillRow)> = Vec::new();

    let mut local_by_id: BTreeMap<&str, usize> = BTreeMap::new();
    for (li, item) in real_local.iter().enumerate() {
        local_by_id.entry(item.request_id.as_str()).or_insert(li);
    }
    for (ei, row) in clean_ext.iter().enumerate() {
        if let Some(req_id) = row.request_id.as_deref()
            && let Some(&li) = local_by_id.get(req_id)
            && !matched_local.contains(&li)
        {
            matched_local.insert(li);
            matched_ext.insert(ei);
            let item = real_local[li];
            matched_items.push(build_matched(
                item,
                row,
                RolloutMatchMethod::ExactRequestId,
                config,
            ));
            matched_pairs.push((item, row));
        }
    }

    let mut candidates: Vec<(u64, u64, &str, usize, usize)> = Vec::new();
    for (ei, row) in clean_ext.iter().enumerate() {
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
        let ext_tok = row.input_tokens.saturating_add(row.output_tokens);
        for (li, item) in real_local.iter().enumerate() {
            if matched_local.contains(&li) {
                continue;
            }
            if !item.model_id.eq_ignore_ascii_case(&row.model_id) {
                continue;
            }
            if let Some(ext_prov) = row.provider_id.as_deref()
                && !item.provider_id.eq_ignore_ascii_case(ext_prov)
            {
                continue;
            }
            let ts_diff = item.timestamp_ms.abs_diff(row.timestamp_ms);
            if ts_diff > config.time_window_ms {
                continue;
            }
            let loc_tok = item
                .input_tokens
                .unwrap_or(0)
                .saturating_add(item.output_tokens.unwrap_or(0));
            candidates.push((
                ts_diff,
                loc_tok.abs_diff(ext_tok),
                item.request_id.as_str(),
                li,
                ei,
            ));
        }
    }
    candidates.sort_unstable();
    for (_ts, _tok, _id, li, ei) in candidates {
        if matched_local.contains(&li) || matched_ext.contains(&ei) {
            continue;
        }
        matched_local.insert(li);
        matched_ext.insert(ei);
        let item = real_local[li];
        let row = clean_ext[ei];
        matched_items.push(build_matched(
            item,
            row,
            RolloutMatchMethod::ModelTimeWindow,
            config,
        ));
        matched_pairs.push((item, row));
    }

    let min_ts = real_local.iter().map(|i| i.timestamp_ms).min();
    let max_ts = real_local.iter().map(|i| i.timestamp_ms).max();
    let mut unmatched_bill_items = Vec::new();
    let mut suspected_missing_local_items = Vec::new();
    for (ei, row) in clean_ext.iter().enumerate() {
        if matched_ext.contains(&ei) {
            continue;
        }
        unmatched_bill_items.push((*row).clone());
        if let (Some(lo), Some(hi)) = (min_ts, max_ts) {
            let start = lo.saturating_sub(config.time_window_ms);
            let end = hi.saturating_add(config.time_window_ms);
            if row.timestamp_ms >= start && row.timestamp_ms <= end {
                suspected_missing_local_items.push((*row).clone());
            }
        }
    }

    let unmatched_local_real_ids: Vec<String> = real_local
        .iter()
        .enumerate()
        .filter(|(li, _)| !matched_local.contains(li))
        .map(|(_, item)| item.request_id.clone())
        .collect();

    let total_local_real_cost_usd: f64 =
        real_local.iter().filter_map(|i| i.estimated_cost_usd).sum();
    let total_external_billed_cost_usd: f64 = clean_ext.iter().map(|r| r.billed_cost_usd).sum();
    let total_cost_delta_usd = total_external_billed_cost_usd - total_local_real_cost_usd;
    let total_cost_deviation_rate_pct =
        deviation_pct_f64(total_local_real_cost_usd, total_external_billed_cost_usd);

    let total_local_real_tokens: u64 = real_local
        .iter()
        .map(|i| {
            i.input_tokens
                .unwrap_or(0)
                .saturating_add(i.output_tokens.unwrap_or(0))
        })
        .sum();
    let total_external_billed_tokens: u64 = clean_ext
        .iter()
        .map(|r| r.input_tokens.saturating_add(r.output_tokens))
        .sum();
    let total_token_deviation_rate_pct =
        deviation_pct_u64(total_local_real_tokens, total_external_billed_tokens);

    let cache_savings = compute_cache_savings(&matched_pairs, &config.pricing_table);

    let mut report = RolloutBillAuditReport {
        matched_items,
        unmatched_bill_items,
        suspected_missing_local_items,
        unmatched_local_real_ids,
        excluded_non_real_bill_items,
        total_local_real_cost_usd,
        total_external_billed_cost_usd,
        total_cost_delta_usd,
        total_cost_deviation_rate_pct,
        total_local_real_tokens,
        total_external_billed_tokens,
        total_token_deviation_rate_pct,
        isolation,
        cache_savings,
        audit_sha256: String::new(),
    };
    let digest_payload = serde_json::to_vec(&report)
        .map_err(|e| ObservabilityError::Serialization(e.to_string()))?;
    let mut hasher = Sha256::new();
    hasher.update(BILL_AUDIT_DIGEST_DOMAIN);
    update_len_prefixed(&mut hasher, &digest_payload);
    report.audit_sha256 = hex_encode(&hasher.finalize());
    Ok(report)
}

/// Convenience wrapper parsing an external CSV export and reconciling `records`.
pub fn reconcile_trace_records_with_csv(
    records: &[TraceRecord],
    csv: &str,
    config: &RolloutReconcileConfig,
) -> Result<RolloutBillAuditReport, ObservabilityError> {
    let rows = parse_rollout_bill_csv(csv)?;
    reconcile_trace_records(records, &rows, config)
}

/// Convenience wrapper parsing an external JSON/JSONL export and reconciling `records`.
pub fn reconcile_trace_records_with_json(
    records: &[TraceRecord],
    json: &str,
    config: &RolloutReconcileConfig,
) -> Result<RolloutBillAuditReport, ObservabilityError> {
    let rows = parse_rollout_bill_json(json)?;
    reconcile_trace_records(records, &rows, config)
}

/// Compares aggregate real-provider totals from a [`RolloutAuditExport`] against external bill rows.
#[must_use]
pub fn reconcile_rollout_export_totals(
    export: &RolloutAuditExport,
    rows: &[RolloutExternalBillRow],
) -> RolloutTotalsAuditReport {
    let real = &export.provenance_audit.real_provider;
    let local_in = real.total_input_tokens.unwrap_or(0);
    let local_cached = real.cached_input_tokens.unwrap_or(0);
    let local_out = real.output_tokens.unwrap_or(0);

    let mut clean_count = 0usize;
    let mut excluded = 0usize;
    let mut ext_in = 0u64;
    let mut ext_cached = 0u64;
    let mut ext_out = 0u64;
    let mut ext_cost = 0.0f64;

    for row in rows {
        if row.provenance_hint.as_deref().is_some_and(is_non_real_hint) {
            excluded += 1;
            continue;
        }
        clean_count += 1;
        ext_in = ext_in.saturating_add(row.input_tokens);
        ext_cached = ext_cached.saturating_add(row.cached_input_tokens);
        ext_out = ext_out.saturating_add(row.output_tokens);
        ext_cost += row.billed_cost_usd;
    }

    let local_total = local_in.saturating_add(local_out);
    let ext_total = ext_in.saturating_add(ext_out);
    let external_cache_hit_rate_pct = if ext_in == 0 {
        None
    } else {
        Some((ext_cached as f64 / ext_in as f64) * 100.0)
    };

    RolloutTotalsAuditReport {
        session_id: export.session_id.clone(),
        export_sha256: export.export_sha256.clone(),
        local_real_receipt_count: real.receipt_count,
        external_clean_row_count: clean_count,
        excluded_non_real_bill_items: excluded,
        local_real_input_tokens: local_in,
        external_input_tokens: ext_in,
        local_real_cached_tokens: local_cached,
        external_cached_tokens: ext_cached,
        local_real_output_tokens: local_out,
        external_output_tokens: ext_out,
        total_token_deviation_rate_pct: deviation_pct_u64(local_total, ext_total),
        external_cache_hit_rate_pct,
        external_billed_cost_usd: ext_cost,
    }
}

fn build_matched(
    item: &RolloutUsageItem,
    row: &RolloutExternalBillRow,
    method: RolloutMatchMethod,
    config: &RolloutReconcileConfig,
) -> RolloutMatchedItem {
    let local_tokens = item
        .input_tokens
        .unwrap_or(0)
        .saturating_add(item.output_tokens.unwrap_or(0));
    let external_tokens = row.input_tokens.saturating_add(row.output_tokens);
    let token_delta = i64::try_from(external_tokens)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::try_from(local_tokens).unwrap_or(i64::MAX));
    let cost_delta_usd = row.billed_cost_usd - item.estimated_cost_usd.unwrap_or(0.0);
    let token_ok = match deviation_pct_u64(local_tokens, external_tokens) {
        Some(pct) => pct.abs() <= config.token_tolerance_pct,
        None => external_tokens == 0,
    };
    let cost_ok = cost_delta_usd.abs() <= config.cost_tolerance_usd;

    RolloutMatchedItem {
        request_id: item.request_id.clone(),
        bill_item_id: row.bill_item_id.clone(),
        model_id: row.model_id.clone(),
        method,
        time_delta_ms: item.timestamp_ms.abs_diff(row.timestamp_ms),
        local_tokens,
        external_tokens,
        token_delta,
        external_cached_tokens: row.cached_input_tokens,
        local_estimated_cost_usd: item.estimated_cost_usd,
        external_billed_cost_usd: row.billed_cost_usd,
        cost_delta_usd,
        within_tolerance: token_ok && cost_ok,
    }
}

fn compute_cache_savings(
    pairs: &[(&RolloutUsageItem, &RolloutExternalBillRow)],
    pricing_table: &BTreeMap<String, RolloutCachePricing>,
) -> RolloutCacheSavings {
    let mut real_in = 0u64;
    let mut real_cached = 0u64;
    let mut real_write = 0u64;
    let mut gross = 0.0f64;
    let mut overhead = 0.0f64;

    for (_item, row) in pairs {
        real_in = real_in.saturating_add(row.input_tokens);
        real_cached = real_cached.saturating_add(row.cached_input_tokens);
        real_write = real_write.saturating_add(row.cache_creation_tokens);
        if let Some(p) = pricing_table.get(&row.model_id) {
            gross += (row.cached_input_tokens as f64 / 1_000_000.0)
                * (p.input_price_per_million_usd - p.cached_input_price_per_million_usd).max(0.0);
            overhead += (row.cache_creation_tokens as f64 / 1_000_000.0)
                * (p.cache_creation_price_per_million_usd - p.input_price_per_million_usd).max(0.0);
        }
    }

    let real_cache_hit_rate_pct = if real_in == 0 {
        None
    } else {
        Some((real_cached as f64 / real_in as f64) * 100.0)
    };

    RolloutCacheSavings {
        real_input_tokens: real_in,
        real_cached_input_tokens: real_cached,
        real_cache_creation_tokens: real_write,
        real_cache_hit_rate_pct,
        gross_savings_usd: gross,
        cache_write_overhead_usd: overhead,
        net_cache_savings_usd: gross - overhead,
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
        Some(((external as f64 - local as f64) / local as f64) * 100.0)
    }
}

fn is_non_real_hint(hint: &str) -> bool {
    let lower = hint.to_ascii_lowercase();
    ["mock", "simulated", "estimated"]
        .iter()
        .any(|tag| lower.contains(tag))
}

fn parse_u64(
    raw: &str,
    line: usize,
    field: &str,
    allow_empty: bool,
) -> Result<u64, ObservabilityError> {
    if raw.is_empty() {
        if allow_empty {
            return Ok(0);
        }
        return Err(ObservabilityError::InvalidField(format!(
            "line {line}: '{field}' must not be empty"
        )));
    }
    raw.parse::<u64>()
        .map_err(|e| ObservabilityError::InvalidField(format!("line {line}: '{field}': {e}")))
}

fn parse_cost(raw: &str, line: usize) -> Result<f64, ObservabilityError> {
    let cleaned = raw.strip_prefix('$').unwrap_or(raw).trim();
    let val = cleaned
        .parse::<f64>()
        .map_err(|e| ObservabilityError::InvalidField(format!("line {line}: cost: {e}")))?;
    if !val.is_finite() || val < 0.0 {
        return Err(ObservabilityError::InvalidField(format!(
            "line {line}: billed_cost_usd must be finite and non-negative"
        )));
    }
    Ok(val)
}

fn parse_rfc4180(input: &str) -> Result<Vec<Vec<String>>, ObservabilityError> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut line = 1usize;
    let mut chars = input.chars().peekable();
    let mut saw_any = false;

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
                    saw_any = true;
                }
                '"' => {
                    return Err(ObservabilityError::InvalidField(format!(
                        "line {line}: unexpected quote in CSV field"
                    )));
                }
                ',' => {
                    row.push(std::mem::take(&mut field));
                    saw_any = true;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if saw_any || !field.is_empty() {
                        row.push(std::mem::take(&mut field));
                        rows.push(std::mem::take(&mut row));
                    }
                    saw_any = false;
                    line += 1;
                }
                '\n' => {
                    if saw_any || !field.is_empty() {
                        row.push(std::mem::take(&mut field));
                        rows.push(std::mem::take(&mut row));
                    }
                    saw_any = false;
                    line += 1;
                }
                other => {
                    field.push(other);
                    saw_any = true;
                }
            }
        }
    }

    if in_quotes {
        return Err(ObservabilityError::InvalidField(format!(
            "line {line}: unclosed quoted CSV field"
        )));
    }
    if saw_any || !field.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

fn parse_timestamp_ms(raw: &str, is_ms_column: bool) -> Result<u64, String> {
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let num = raw.parse::<u64>().map_err(|e| e.to_string())?;
        if !is_ms_column && (1_000_000_000..10_000_000_000).contains(&num) {
            return num
                .checked_mul(1_000)
                .ok_or_else(|| "timestamp overflow".to_string());
        }
        return Ok(num);
    }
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
    use axon_protocol::ProviderUsageReceipt;
    use uuid::Uuid;

    use super::*;
    use crate::{MemoryTraceSink, TraceLevel, TraceSink};

    #[test]
    fn reconciles_trace_records_csv_and_json_with_deterministic_digest() {
        let mut sink = MemoryTraceSink::new("sess-audit-1").unwrap();
        sink.emit(
            TraceLevel::Info,
            10_000,
            TraceEventKind::CallUsageRecorded {
                call_id: "call-real-1".to_string(),
                turn_index: 1,
                round_index: 1,
                purpose: "turn".to_string(),
                provider_id: "anthropic".to_string(),
                model_id: "claude-sonnet-4".to_string(),
                api_format: "messages".to_string(),
                input_tokens: Some(40_000),
                cached_input_tokens: Some(30_000),
                cache_creation_tokens: Some(0),
                output_tokens: Some(1_000),
                reasoning_tokens: None,
                latency_ms: 80,
                provenance: UsageProvenance::RealProviderReceipt,
                estimated_cost_usd: Some(0.05),
            },
        )
        .unwrap();
        sink.emit(
            TraceLevel::Info,
            12_000,
            TraceEventKind::CallUsageRecorded {
                call_id: "call-mock-1".to_string(),
                turn_index: 1,
                round_index: 2,
                purpose: "turn".to_string(),
                provider_id: "anthropic".to_string(),
                model_id: "claude-sonnet-4".to_string(),
                api_format: "messages".to_string(),
                input_tokens: Some(90_000),
                cached_input_tokens: Some(0),
                cache_creation_tokens: Some(0),
                output_tokens: Some(5_000),
                reasoning_tokens: None,
                latency_ms: 10,
                provenance: UsageProvenance::SimulatedMockServer,
                estimated_cost_usd: Some(1.00),
            },
        )
        .unwrap();

        let csv = "bill_item_id,request_id,provider,model,timestamp_ms,input_tokens,cached_input_tokens,cache_creation_tokens,output_tokens,cost_usd,provenance\n\
                   b1,call-real-1,anthropic,claude-sonnet-4,10200,40000,30000,0,1000,0.05,\n\
                   b2,call-mock-1,anthropic,claude-sonnet-4,12100,10000,0,0,200,0.01,\n\
                   b3,fake-row,anthropic,claude-sonnet-4,13000,99999,0,0,999,9.99,mock_server\n";

        let mut pricing_table = BTreeMap::new();
        pricing_table.insert(
            "claude-sonnet-4".to_string(),
            RolloutCachePricing {
                input_price_per_million_usd: 3.0,
                cached_input_price_per_million_usd: 0.3,
                cache_creation_price_per_million_usd: 3.75,
            },
        );
        let config = RolloutReconcileConfig {
            time_window_ms: 5_000,
            token_tolerance_pct: 1.0,
            cost_tolerance_usd: 0.001,
            pricing_table,
        };

        let report1 = reconcile_trace_records_with_csv(sink.records(), csv, &config).unwrap();
        let report2 = reconcile_trace_records_with_csv(sink.records(), csv, &config).unwrap();
        assert_eq!(report1.audit_sha256, report2.audit_sha256);
        assert_eq!(report1.matched_items.len(), 1);
        assert_eq!(report1.suspected_missing_local_items.len(), 1);
        assert_eq!(report1.excluded_non_real_bill_items.len(), 1);
        assert_eq!(report1.isolation.included_real_trace_items, 1);
        assert_eq!(report1.isolation.excluded_simulated_trace_items, 1);
        assert_eq!(report1.isolation.collisions.len(), 2);
        assert!((report1.cache_savings.real_cache_hit_rate_pct.unwrap() - 75.0).abs() < 1e-6);
        assert!(report1.cache_savings.net_cache_savings_usd > 0.0);

        let export = sink.export_rollout_audit().unwrap();
        let rows = parse_rollout_bill_json(
            r#"[{"bill_item_id":"b1","request_id":"call-real-1","model_id":"claude-sonnet-4","timestamp_ms":10200,"input_tokens":40000,"cached_input_tokens":30000,"output_tokens":1000,"billed_cost_usd":0.05}]"#,
        )
        .unwrap();
        let totals = reconcile_rollout_export_totals(&export, &rows);
        assert_eq!(totals.local_real_receipt_count, 1);
        assert_eq!(totals.external_clean_row_count, 1);
        assert_eq!(totals.total_token_deviation_rate_pct, Some(0.0));
        assert!((totals.external_cache_hit_rate_pct.unwrap() - 75.0).abs() < 1e-6);
    }

    #[test]
    fn rejects_spoofed_real_usage_observed_receipt() {
        let mut sink = MemoryTraceSink::new("sess-spoof").unwrap();
        sink.emit(
            TraceLevel::Warn,
            1_000,
            TraceEventKind::UsageObserved {
                provider_id: "openai".to_string(),
                model_id: "gpt-4o".to_string(),
                request_id: Uuid::from_u128(1),
                receipt: ProviderUsageReceipt {
                    total_input_tokens: Some(100),
                    cached_input_tokens: Some(50),
                    uncached_input_tokens: Some(50),
                    cache_creation_input_tokens: None,
                    output_tokens: Some(20),
                    provenance: UsageProvenance::RealProviderReceipt,
                    raw_source: Some("simulated-fixture".to_string()),
                },
            },
        )
        .unwrap();

        let err = extract_rollout_usage_items(sink.records()).unwrap_err();
        assert!(matches!(
            err,
            ObservabilityError::ProvenanceAuditViolation { .. }
        ));
    }
}
