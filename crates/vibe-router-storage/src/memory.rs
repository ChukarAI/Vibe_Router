//! An in-memory backend: no disk, nothing survives a restart.
//!
//! The default when `storage.sqlite_path` is empty, and the fixture every
//! store test uses so it can assert against a known, deterministic starting
//! state.
//!
//! Retention parity: there is no rollup here. The bounded ring
//! ([`MAX_ROWS`]) is already stricter than the SQLite retention
//! window — rows past the ring are gone and `totals` covers only
//! what the ring holds. That lossiness is acceptable precisely
//! because nothing here survives a restart; the server always runs
//! the SQLite store (even for `:memory:`), which folds expired rows
//! into its rollup and keeps aggregates exact forever.

use std::collections::VecDeque;

use parking_lot::Mutex;

use crate::{
    ComboStore, DailyUsage, ProviderStore, RuntimeCombo, RuntimeProvider, StorageResult,
    StoredUsage, Totals, UsageRecord, UsageStore,
};

/// Ring buffer of recent rows: bounded by construction, so a long-running
/// test cannot grow it without limit.
const MAX_ROWS: usize = 2048;

#[derive(Default)]
pub struct MemoryStore {
    rows: Mutex<VecDeque<StoredUsage>>,
    combos: Mutex<Vec<RuntimeCombo>>,
    providers: Mutex<Vec<RuntimeProvider>>,
    next_id: std::sync::atomic::AtomicI64,
    /// Inclusive `[min, max]` `ts_ms` span of rows the
    /// ring has evicted, so an export over that span can
    /// signal its incompleteness like the SQLite rollup
    /// does (wave 54 audit).
    evicted_range_ms: Mutex<Option<(i64, i64)>>,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

impl MemoryStore {
    fn next_row(&self, record: UsageRecord) -> StoredUsage {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        StoredUsage { id, ts_ms, record }
    }
}

impl UsageStore for MemoryStore {
    fn append(&self, mut record: UsageRecord) {
        // Same byte cap as the SQLite boundary.
        if crate::types::capped_route_explanation(&record.route_explanation).is_none() {
            record.route_explanation = None;
        }
        // Same request-id validation as the SQLite boundary.
        if crate::types::capped_request_id(&record.request_id).is_none() {
            record.request_id = None;
        }
        // Same trace-id validation as the SQLite boundary.
        if crate::types::capped_trace_id(&record.trace_id).is_none() {
            record.trace_id = None;
        }
        // Same request-tag canonicalization as the SQLite
        // boundary: a corrupt/foreign set stores untagged.
        record.tags = crate::types::canonical_request_tags(&record.tags);
        let row = self.next_row(record);
        let mut g = self.rows.lock();
        g.push_front(row);
        while g.len() > MAX_ROWS {
            if let Some(evicted) = g.pop_back() {
                let mut range = self.evicted_range_ms.lock();
                *range = Some(match *range {
                    Some((min, max)) => (min.min(evicted.ts_ms), max.max(evicted.ts_ms)),
                    None => (evicted.ts_ms, evicted.ts_ms),
                });
            }
        }
    }

    fn recent(&self, limit: u32) -> StorageResult<Vec<StoredUsage>> {
        Ok(self
            .rows
            .lock()
            .iter()
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn recent_by_request_id(
        &self,
        request_id: &str,
        limit: u32,
    ) -> StorageResult<Vec<StoredUsage>> {
        Ok(self
            .rows
            .lock()
            .iter()
            .filter(|row| row.record.request_id.as_deref() == Some(request_id))
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn recent_by_trace_id(&self, trace_id: &str, limit: u32) -> StorageResult<Vec<StoredUsage>> {
        Ok(self
            .rows
            .lock()
            .iter()
            .filter(|row| row.record.trace_id.as_deref() == Some(trace_id))
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn recent_by_tags(&self, tags: &[String], limit: u32) -> StorageResult<Vec<StoredUsage>> {
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .rows
            .lock()
            .iter()
            .filter(|row| {
                row.record
                    .tags
                    .as_ref()
                    .is_some_and(|row_tags| tags.iter().all(|tag| row_tags.contains(tag)))
            })
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn export_range(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        limit: u32,
    ) -> StorageResult<Vec<StoredUsage>> {
        // Ring is newest-first; export is chronological.
        let mut rows: Vec<StoredUsage> = self
            .rows
            .lock()
            .iter()
            .filter(|row| {
                from_ms.is_none_or(|from| row.ts_ms >= from)
                    && to_ms.is_none_or(|to| row.ts_ms <= to)
            })
            .cloned()
            .collect();
        rows.reverse();
        rows.truncate(limit as usize);
        Ok(rows)
    }

    fn export_folded_in_range(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
    ) -> StorageResult<bool> {
        Ok(self.evicted_range_ms.lock().is_some_and(|(min, max)| {
            from_ms.is_none_or(|from| max >= from) && to_ms.is_none_or(|to| min <= to)
        }))
    }

    fn totals(&self) -> StorageResult<Totals> {
        let g = self.rows.lock();
        let mut t = Totals {
            requests: g.len() as u64,
            ..Totals::default()
        };
        for row in g.iter() {
            let r = &row.record;
            if (200..300).contains(&r.status) {
                t.succeeded = t.succeeded.saturating_add(1);
            }
            // 499 = client disconnected mid-stream: neither a
            // success nor a provider failure (sqlite twin agrees).
            if r.status >= 400 && r.status != 499 {
                t.failed = t.failed.saturating_add(1);
            }
            t.prompt_tokens = t.prompt_tokens.saturating_add(r.prompt_tokens as u64);
            t.completion_tokens = t
                .completion_tokens
                .saturating_add(r.completion_tokens as u64);
            t.cache_read_input_tokens = t
                .cache_read_input_tokens
                .saturating_add(r.cache_read_input_tokens as u64);
            t.cache_creation_input_tokens = t
                .cache_creation_input_tokens
                .saturating_add(r.cache_creation_input_tokens as u64);
            if r.usage_estimated {
                t.estimated_usage_rows = t.estimated_usage_rows.saturating_add(1);
            }
        }
        Ok(t)
    }

    fn daily_usage(
        &self,
        from_day_start_ts: i64,
        to_day_start_ts_exclusive: i64,
    ) -> StorageResult<Vec<DailyUsage>> {
        // Same day key and outcome classification as the
        // SQLite raw+rollup query; `record.ts` is the
        // stored timestamp there, so it keys the day here
        // too. Ring-evicted rows are simply absent, like
        // `totals` (see the module docs).
        let g = self.rows.lock();
        let mut by_day: std::collections::BTreeMap<i64, DailyUsage> =
            std::collections::BTreeMap::new();
        for row in g.iter() {
            let r = &row.record;
            if r.ts < from_day_start_ts || r.ts >= to_day_start_ts_exclusive {
                continue;
            }
            let day = r.ts - r.ts.rem_euclid(86_400);
            let d = by_day.entry(day).or_insert(DailyUsage {
                day_start_ts: day,
                ..DailyUsage::default()
            });
            d.requests = d.requests.saturating_add(1);
            if (200..300).contains(&r.status) {
                d.succeeded = d.succeeded.saturating_add(1);
            }
            if r.status >= 400 && r.status != 499 {
                d.failed = d.failed.saturating_add(1);
            }
            d.prompt_tokens = d.prompt_tokens.saturating_add(r.prompt_tokens as u64);
            d.completion_tokens = d
                .completion_tokens
                .saturating_add(r.completion_tokens as u64);
            if r.usage_estimated {
                d.estimated_rows = d.estimated_rows.saturating_add(1);
            }
            // Priced sum only, matching the SQLite
            // `cost_micros > 0` case (a u64 here is never
            // negative, so this is the stored value).
            d.cost_micros = d.cost_micros.saturating_add(r.cost_micros);
            if r.unpriced {
                d.unpriced_rows = d.unpriced_rows.saturating_add(1);
            }
        }
        Ok(by_day.into_values().collect())
    }
}

impl ComboStore for MemoryStore {
    fn list_combos(&self) -> StorageResult<Vec<RuntimeCombo>> {
        Ok(self.combos.lock().clone())
    }

    fn upsert_combo(&self, combo: &RuntimeCombo) -> StorageResult<()> {
        let mut combo = combo.clone();
        let now = now_secs();
        let mut g = self.combos.lock();
        // Same preservation contract as the SQLite store: an edit
        // without created_at keeps the stored one.
        if combo.created_at.is_none() {
            combo.created_at = g
                .iter()
                .find(|c| c.name == combo.name)
                .and_then(|c| c.created_at)
                .or(Some(now));
        }
        combo.updated_at = Some(now);
        match g.iter_mut().find(|c| c.name == combo.name) {
            Some(existing) => *existing = combo,
            None => g.push(combo),
        }
        Ok(())
    }

    fn delete_combo(&self, name: &str) -> StorageResult<bool> {
        let mut g = self.combos.lock();
        let before = g.len();
        g.retain(|c| c.name != name);
        Ok(g.len() < before)
    }
}

impl ProviderStore for MemoryStore {
    fn list_providers(&self) -> StorageResult<Vec<RuntimeProvider>> {
        Ok(self.providers.lock().clone())
    }

    fn upsert_provider(&self, provider: &RuntimeProvider) -> StorageResult<()> {
        let mut provider = provider.clone();
        let mut g = self.providers.lock();
        // Unspecified `enabled` / `last_health_check` preserve the
        // stored values (SQLite parity); a new provider defaults to
        // enabled.
        if let Some(existing) = g.iter().find(|p| p.id == provider.id) {
            if provider.enabled.is_none() {
                provider.enabled = existing.enabled;
            }
            if provider.last_health_check.is_none() {
                provider.last_health_check = existing.last_health_check;
            }
        } else if provider.enabled.is_none() {
            provider.enabled = Some(true);
        }
        match g.iter_mut().find(|p| p.id == provider.id) {
            Some(existing) => *existing = provider,
            None => g.push(provider),
        }
        Ok(())
    }

    fn delete_provider(&self, id: &str) -> StorageResult<bool> {
        let mut g = self.providers.lock();
        let before = g.len();
        g.retain(|p| p.id != id);
        Ok(g.len() < before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn record(model: &str) -> UsageRecord {
        UsageRecord {
            requested_model: model.into(),
            served_model: "p/m1".into(),
            provider: "p".into(),
            combo: None,
            status: 200,
            streamed: false,
            prompt_tokens: 3,
            completion_tokens: 4,
            usage_estimated: false,
            latency: Duration::from_millis(10),
            failovers: 0,
            ..UsageRecord::default()
        }
    }

    #[test]
    fn usage_round_trips_newest_first() {
        let s = MemoryStore::default();
        s.append(record("a"));
        let mut b = record("b");
        b.ttft_ms = Some(77);
        s.append(b);
        let rows = s.recent(10).unwrap();
        assert_eq!(rows[0].record.requested_model, "b");
        assert_eq!(rows[0].record.ttft_ms, Some(77), "ttft round-trips");
        assert_eq!(rows[1].record.ttft_ms, None, "unknown stays null");
        assert_eq!(s.totals().unwrap().requests, 2);
    }

    #[test]
    fn daily_usage_groups_by_utc_day_with_totals_classification() {
        // Wave 65 batch B: day key is the UTC day of
        // `record.ts`; 302/499 count in requests only;
        // cost is the priced sum and unpriced rows ride
        // along so the caller can label it a floor.
        let s = MemoryStore::default();
        let day = 1_700_006_400; // a UTC day start
        let mut ok = record("ok");
        ok.ts = day + 3_600;
        ok.cost_micros = 250;
        ok.usage_estimated = true;
        s.append(ok);
        let mut disconnect = record("disconnect");
        disconnect.ts = day + 86_399;
        disconnect.status = 499;
        s.append(disconnect);
        let mut failed = record("failed");
        failed.ts = day + 86_400;
        failed.status = 500;
        failed.unpriced = true;
        s.append(failed);
        let mut outside = record("outside");
        outside.ts = day - 1;
        s.append(outside);

        let daily = s.daily_usage(day, day + 2 * 86_400).unwrap();
        assert_eq!(daily.len(), 2, "sparse, ascending, range-bounded");
        assert_eq!(daily[0].day_start_ts, day);
        assert_eq!(
            (daily[0].requests, daily[0].succeeded, daily[0].failed),
            (2, 1, 0),
            "499 is neither succeeded nor failed"
        );
        assert_eq!((daily[0].prompt_tokens, daily[0].completion_tokens), (6, 8));
        assert_eq!(daily[0].estimated_rows, 1);
        assert_eq!(daily[0].cost_micros, 250);
        assert_eq!(daily[0].unpriced_rows, 0);
        assert_eq!(daily[1].day_start_ts, day + 86_400);
        assert_eq!(
            (daily[1].requests, daily[1].succeeded, daily[1].failed),
            (1, 0, 1)
        );
        assert_eq!(daily[1].unpriced_rows, 1);
        assert!(s.daily_usage(day, day).unwrap().is_empty(), "empty range");
    }

    #[test]
    fn export_range_is_chronological_and_bounded() {
        let s = MemoryStore::default();
        for name in ["a", "b", "c"] {
            s.append(record(name));
        }
        let all = s.export_range(None, None, 10).unwrap();
        let names: Vec<&str> = all
            .iter()
            .map(|r| r.record.requested_model.as_str())
            .collect();
        assert_eq!(names, ["a", "b", "c"], "oldest first");
        // Inclusive bounds on ts_ms; cap truncates the tail.
        let mid = all[1].ts_ms;
        let ranged = s.export_range(Some(mid), Some(mid), 10).unwrap();
        assert!(ranged.iter().all(|r| r.ts_ms == mid));
        assert_eq!(s.export_range(None, None, 2).unwrap().len(), 2);
        assert!(s
            .export_range(Some(mid + 60_000), None, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn recent_by_request_id_is_exact_and_validates_at_boundary() {
        let s = MemoryStore::default();
        let mut a = record("a");
        a.request_id = Some("vr_0123456789abcdef0123456789abcdef".into());
        s.append(a);
        s.append(record("b")); // no id: never matches
        let mut bad = record("c");
        bad.request_id = Some("client-minted".into());
        s.append(bad);
        let found = s
            .recent_by_request_id("vr_0123456789abcdef0123456789abcdef", 10)
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].record.requested_model, "a");
        assert!(s
            .recent_by_request_id("vr_0123456789abcdef", 10)
            .unwrap()
            .is_empty());
        // Malformed id refused at the boundary, like SQLite.
        assert_eq!(s.recent(1).unwrap()[0].record.request_id, None);
    }

    #[test]
    fn recent_by_trace_id_returns_every_row_of_the_trace() {
        let s = MemoryStore::default();
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        for name in ["a", "b"] {
            let mut r = record(name);
            r.trace_id = Some(trace.into());
            s.append(r);
        }
        s.append(record("c")); // no trace: never matches
        let mut bad = record("d");
        bad.trace_id = Some("not-a-trace".into());
        s.append(bad);
        let found = s.recent_by_trace_id(trace, 10).unwrap();
        assert_eq!(found.len(), 2, "all rows of the trace");
        assert!(found
            .iter()
            .all(|r| r.record.trace_id.as_deref() == Some(trace)));
        assert!(s
            .recent_by_trace_id("ffffffffffffffffffffffffffffffff", 10)
            .unwrap()
            .is_empty());
        // Malformed trace id refused at the boundary.
        assert_eq!(s.recent(1).unwrap()[0].record.trace_id, None);
    }

    #[test]
    fn recent_by_tags_is_and_exact_and_validates_at_boundary() {
        let s = MemoryStore::default();
        let mut a = record("a");
        a.tags = Some(vec!["env=prod".into(), "feature=x".into()]);
        s.append(a);
        let mut b = record("b");
        b.tags = Some(vec!["env=prod".into()]);
        s.append(b);
        s.append(record("c")); // untagged: never matches
        let mut bad = record("d");
        bad.tags = Some(vec!["user@example.com".into()]);
        s.append(bad);
        // AND semantics: both tags required.
        let found = s
            .recent_by_tags(&["env=prod".into(), "feature=x".into()], 10)
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].record.requested_model, "a");
        assert_eq!(
            found[0].record.tags.as_deref(),
            Some(["env=prod".to_string(), "feature=x".to_string()].as_slice()),
            "canonical sorted set round-trips"
        );
        assert_eq!(s.recent_by_tags(&["env=prod".into()], 10).unwrap().len(), 2);
        assert!(s
            .recent_by_tags(&["env=staging".into()], 10)
            .unwrap()
            .is_empty());
        assert!(s.recent_by_tags(&[], 10).unwrap().is_empty());
        // Malformed set refused at the boundary, like SQLite.
        assert_eq!(s.recent(1).unwrap()[0].record.tags, None);
    }

    #[test]
    fn estimated_flag_is_preserved() {
        let s = MemoryStore::default();
        let mut r = record("a");
        r.usage_estimated = true;
        s.append(r);
        assert!(s.recent(10).unwrap()[0].record.usage_estimated);
        assert_eq!(s.totals().unwrap().estimated_usage_rows, 1);
    }

    #[test]
    fn ring_buffer_stays_bounded() {
        let s = MemoryStore::default();
        for i in 0..(MAX_ROWS as u32 + 500) {
            s.append(record(&format!("m{i}")));
        }
        assert_eq!(s.rows.lock().len(), MAX_ROWS);
        // The newest row is still first.
        assert_eq!(s.recent(1).unwrap()[0].record.requested_model, "m2547");
        // Wave 54 audit: evicted history is signalled to
        // an export over its span, not silently absent.
        assert!(s.export_folded_in_range(None, None).unwrap());
        let far_future = now_secs() * 1000 + 86_400_000;
        assert!(!s.export_folded_in_range(Some(far_future), None).unwrap());
    }

    #[test]
    fn combos_upsert_and_delete() {
        let s = MemoryStore::default();
        let c = RuntimeCombo {
            name: "cheap".into(),
            description: None,
            models: vec!["a/x".into()],
            created_at: None,
            updated_at: None,
            ..Default::default()
        };
        s.upsert_combo(&c).unwrap();
        assert_eq!(s.list_combos().unwrap().len(), 1);
        let updated = RuntimeCombo {
            models: vec!["a/x".into(), "b/y".into()],
            ..c.clone()
        };
        s.upsert_combo(&updated).unwrap();
        let listed = s.list_combos().unwrap();
        assert_eq!(listed.len(), 1, "upsert must replace, not append");
        assert_eq!(listed[0].models.len(), 2);
        assert!(s.delete_combo("cheap").unwrap());
        assert!(
            !s.delete_combo("cheap").unwrap(),
            "second delete finds nothing"
        );
        assert!(s.list_combos().unwrap().is_empty());
    }
    #[test]
    fn upserts_preserve_unspecified_fields() {
        use crate::{ComboStore, ProviderStore, RuntimeProvider};
        let s = MemoryStore::default();
        let mut p = RuntimeProvider {
            id: "p".into(),
            display_name: None,
            base_url: "https://p.test/v1".into(),
            format: None,
            auth_scheme: None,
            auth_secret: None,
            api_keys: vec![],
            key_strategy: None,
            headers: vec![],
            models: vec![],
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(false),
            last_health_check: Some(42),
        };
        s.upsert_provider(&p).unwrap();
        p.enabled = None;
        p.last_health_check = None;
        s.upsert_provider(&p).unwrap();
        let listed = s.list_providers().unwrap();
        assert_eq!(listed[0].enabled, Some(false));
        assert_eq!(listed[0].last_health_check, Some(42));

        let mut c = RuntimeCombo {
            name: "cheap".into(),
            description: None,
            models: vec!["a/x".into()],
            created_at: Some(1000),
            updated_at: None,
            ..Default::default()
        };
        s.upsert_combo(&c).unwrap();
        c.created_at = None;
        c.models = vec!["b/y".into()];
        s.upsert_combo(&c).unwrap();
        assert_eq!(s.list_combos().unwrap()[0].created_at, Some(1000));
    }
}
