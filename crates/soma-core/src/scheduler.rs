//! Persistent pure-Rust 5-field Cron and one-shot schedule store.

use std::fs;
use std::path::PathBuf;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::SomaError;
use crate::goal_loop::{atomic_write_json, validate_permission_mode};

const MS_PER_MIN: u64 = 60_000;
const MINS_PER_DAY: u64 = 1_440;
const MINS_PER_HOUR: u64 = 60;
const MAX_SEARCH_DAYS: i64 = 4 * 366;

fn bad(msg: impl Into<String>) -> SomaError {
    SomaError::InvalidRequest(msg.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CronField {
    bits: u64,
    is_wildcard: bool,
}

impl CronField {
    fn parse(spec: &str, min: u8, max: u8, is_dow: bool) -> Result<Self, SomaError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(bad("empty cron field"));
        }
        let max_allow = if is_dow { 7 } else { max };
        let mut bits = 0u64;
        for tok in trimmed.split(',').map(str::trim) {
            let (base, step) = match tok.split_once('/') {
                Some((b, s)) => (
                    b,
                    s.parse::<usize>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| bad(format!("invalid cron step '{s}' in '{spec}'")))?,
                ),
                None => (tok, 1usize),
            };
            let (lo, hi) = if base == "*" {
                (min, max)
            } else if let Some((a, b)) = base.split_once('-') {
                let lo = parse_num(a, min, max_allow, spec)?;
                let hi = parse_num(b, min, max_allow, spec)?;
                if lo > hi {
                    return Err(bad(format!("cron range start > end in '{spec}'")));
                }
                (lo, hi)
            } else {
                let v = parse_num(base, min, max_allow, spec)?;
                (v, v)
            };
            for v in (lo..=hi).step_by(step) {
                bits |= 1u64 << if is_dow && v == 7 { 0 } else { v };
            }
        }
        if bits == 0 {
            return Err(bad(format!("cron field '{spec}' matches nothing")));
        }
        Ok(Self {
            bits,
            is_wildcard: trimmed == "*",
        })
    }

    fn matches(self, v: u8) -> bool {
        v < 64 && (self.bits & (1u64 << v)) != 0
    }
}

fn parse_num(raw: &str, min: u8, max: u8, spec: &str) -> Result<u8, SomaError> {
    let v = raw
        .parse::<u8>()
        .map_err(|_| bad(format!("invalid cron number '{raw}' in '{spec}'")))?;
    if v < min || v > max {
        return Err(bad(format!("cron {v} outside [{min},{max}] in '{spec}'")));
    }
    Ok(v)
}

/// Parsed 5-field UTC Cron expression (`min hour dom mon dow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CronSchedule {
    min: CronField,
    hour: CronField,
    dom: CronField,
    mon: CronField,
    dow: CronField,
}

impl CronSchedule {
    /// Parses and validates a 5-field Cron expression (`min hour dom mon dow`).
    pub fn parse(expr: &str) -> Result<Self, SomaError> {
        let f: Vec<&str> = expr.split_whitespace().collect();
        if f.len() != 5 {
            return Err(bad(format!(
                "cron needs 5 fields (got {}): '{expr}'",
                f.len()
            )));
        }
        Ok(Self {
            min: CronField::parse(f[0], 0, 59, false)?,
            hour: CronField::parse(f[1], 0, 23, false)?,
            dom: CronField::parse(f[2], 1, 31, false)?,
            mon: CronField::parse(f[3], 1, 12, false)?,
            dow: CronField::parse(f[4], 0, 6, true)?,
        })
    }

    /// Computes the next UTC epoch millisecond strictly after `after_ms`.
    pub fn next_after(&self, after_ms: u64) -> Result<u64, SomaError> {
        let mut cur = (after_ms / MS_PER_MIN).saturating_add(1);
        let limit_day = (cur / MINS_PER_DAY) as i64 + MAX_SEARCH_DAYS;
        loop {
            let day = (cur / MINS_PER_DAY) as i64;
            if day > limit_day {
                return Err(SomaError::InvalidRequest(
                    "no cron match within 4 years".to_string(),
                ));
            }
            let (year, mon, dom) = civil_from_days(day);
            if !self.mon.matches(mon as u8) {
                let (ny, nm) = if mon == 12 {
                    (year + 1, 1)
                } else {
                    (year, mon + 1)
                };
                cur = (days_from_civil(ny, nm, 1) as u64) * MINS_PER_DAY;
                continue;
            }
            let dow = (day + 4).rem_euclid(7) as u8;
            let (dom_ok, dow_ok) = (self.dom.matches(dom as u8), self.dow.matches(dow));
            let day_ok = if !self.dom.is_wildcard && !self.dow.is_wildcard {
                dom_ok || dow_ok
            } else {
                dom_ok && dow_ok
            };
            if !day_ok {
                cur = ((day + 1) as u64) * MINS_PER_DAY;
                continue;
            }
            let mod_min = cur % MINS_PER_DAY;
            let hour = (mod_min / MINS_PER_HOUR) as u8;
            if !self.hour.matches(hour) {
                cur = (day as u64) * MINS_PER_DAY + (u64::from(hour) + 1) * MINS_PER_HOUR;
                continue;
            }
            if !self.min.matches((mod_min % MINS_PER_HOUR) as u8) {
                cur += 1;
                continue;
            }
            return Ok(cur * MS_PER_MIN);
        }
    }
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y } as i32, m as u32, d as u32)
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * if m > 2 { m - 3 } else { m + 9 } + 2) / 5 + u64::from(day) - 1;
    era * 146_097 + (yoe * 365 + yoe / 4 - yoe / 100 + doy) as i64 - 719_468
}

/// Persisted schedule record for recurring Cron or one-shot automation tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub id: String,
    pub name: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_at_ms: Option<u64>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    pub run_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_ms: Option<u64>,
    pub permission_mode: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// Request payload for `POST /v1/schedules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateScheduleRequest {
    pub name: String,
    pub prompt: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub run_at_ms: Option<u64>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub max_runs: Option<u32>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
}

/// Request payload for `POST /v1/schedules/{id}/toggle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToggleScheduleRequest {
    pub enabled: bool,
}

/// Thread-safe, atomically persisted store backed by `<data_dir>/schedules.json`.
#[derive(Debug)]
pub struct ScheduleStore {
    data_dir: PathBuf,
    path: PathBuf,
    records: RwLock<Vec<ScheduleRecord>>,
}

impl ScheduleStore {
    /// Opens or initializes the schedule store under `data_dir`.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&data_dir).map_err(|e| SomaError::Io(e.to_string()))?;
        let path = data_dir.join("schedules.json");
        let records = if path.exists() {
            let raw = fs::read(&path).map_err(|e| SomaError::Io(e.to_string()))?;
            serde_json::from_slice(&raw).map_err(|e| SomaError::Serialization(e.to_string()))?
        } else {
            Vec::new()
        };
        Ok(Self {
            data_dir,
            path,
            records: RwLock::new(records),
        })
    }

    /// Returns the backing directory path for schedules storage.
    #[must_use]
    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    /// Lists all persisted schedules.
    #[must_use]
    pub fn list(&self) -> Vec<ScheduleRecord> {
        self.records.read().clone()
    }

    /// Validates and persists a new Cron or one-shot schedule.
    pub fn create(
        &self,
        req: CreateScheduleRequest,
        now_ms: u64,
    ) -> Result<ScheduleRecord, SomaError> {
        let (name, prompt) = (req.name.trim().to_string(), req.prompt.trim().to_string());
        if name.is_empty() || prompt.is_empty() {
            return Err(bad("name and prompt required"));
        }
        let permission_mode = validate_permission_mode(req.permission_mode.as_deref())?;
        if req.max_runs == Some(0) {
            return Err(bad("max_runs must be >= 1"));
        }
        let cron_expr = req
            .cron_expr
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let computed = match (&cron_expr, req.run_at_ms) {
            (Some(_), Some(_)) => return Err(bad("cron_expr or run_at_ms, not both")),
            (Some(expr), None) => Some(CronSchedule::parse(expr)?.next_after(now_ms)?),
            (None, Some(ts)) => Some(ts),
            (None, None) => return Err(bad("cron_expr or run_at_ms required")),
        };
        let enabled = req.enabled.unwrap_or(true);
        let record = ScheduleRecord {
            id: format!("sched_{}", &Uuid::new_v4().simple().to_string()[..12]),
            name,
            prompt,
            session_id: req.session_id.filter(|s| !s.trim().is_empty()),
            cron_expr,
            run_at_ms: req.run_at_ms,
            enabled,
            max_runs: req.max_runs,
            run_count: 0,
            last_run_ms: None,
            next_run_ms: if enabled { computed } else { None },
            permission_mode,
            created_at_ms: now_ms,
            owner_id: req
                .owner_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            project_id: req
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        };
        let mut guard = self.records.write();
        guard.push(record.clone());
        atomic_write_json(&self.path, &*guard)?;
        Ok(record)
    }

    /// Enables or disables a schedule, recomputing `next_run_ms` when enabled.
    pub fn toggle(
        &self,
        id: &str,
        enabled: bool,
        now_ms: u64,
    ) -> Result<ScheduleRecord, SomaError> {
        let mut guard = self.records.write();
        let rec = guard
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| SomaError::SessionNotFound(format!("schedule not found: {id}")))?;
        if enabled {
            if rec.max_runs.is_some_and(|m| rec.run_count >= m) {
                return Err(bad("schedule reached max_runs"));
            }
            rec.next_run_ms = match rec.cron_expr.as_deref() {
                Some(expr) => Some(CronSchedule::parse(expr)?.next_after(now_ms)?),
                None if rec.run_count > 0 => return Err(bad("one-shot schedule completed")),
                None => rec.run_at_ms,
            };
        } else {
            rec.next_run_ms = None;
        }
        rec.enabled = enabled;
        let updated = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(updated)
    }

    /// Records a triggered run, advances `next_run_ms` past `now_ms`, and auto-disables on completion.
    pub fn trigger_run(&self, id: &str, now_ms: u64) -> Result<ScheduleRecord, SomaError> {
        let mut guard = self.records.write();
        let rec = guard
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| SomaError::SessionNotFound(format!("schedule not found: {id}")))?;
        rec.run_count = rec.run_count.saturating_add(1);
        rec.last_run_ms = Some(now_ms);
        let exhausted = rec.max_runs.is_some_and(|m| rec.run_count >= m);
        match (exhausted, rec.cron_expr.as_deref(), rec.enabled) {
            (false, Some(expr), true) => {
                rec.next_run_ms = Some(CronSchedule::parse(expr)?.next_after(now_ms)?)
            }
            (false, Some(_), false) => rec.next_run_ms = None,
            _ => {
                rec.enabled = false;
                rec.next_run_ms = None;
            }
        }
        let updated = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(updated)
    }

    /// Deletes a schedule by `id`.
    pub fn delete(&self, id: &str) -> Result<String, SomaError> {
        let mut guard = self.records.write();
        let pos = guard
            .iter()
            .position(|r| r.id == id)
            .ok_or_else(|| SomaError::SessionNotFound(format!("schedule not found: {id}")))?;
        guard.remove(pos);
        atomic_write_json(&self.path, &*guard)?;
        Ok(id.to_string())
    }

    /// Returns at most one due item per enabled schedule, skipping missed backlog storms.
    #[must_use]
    pub fn due_jobs(&self, now_ms: u64) -> Vec<ScheduleRecord> {
        self.records
            .read()
            .iter()
            .filter(|r| r.enabled && r.next_run_ms.is_some_and(|ts| ts <= now_ms))
            .cloned()
            .collect()
    }
}
