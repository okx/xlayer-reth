//! Bounded in-memory queue and asynchronous reporting for filter and force-transaction denials.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::client::DenyRecord;
use alloy_primitives::B256;

/// Result of applying one deny-batch ACK.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AckOutcome {
    /// In-flight record IDs the ACK did not confirm; they stay queued for a later batch.
    pub unacknowledged: Vec<String>,
    /// ACKed IDs that were not part of the in-flight batch (a protocol anomaly).
    pub unknown: Vec<String>,
}

impl AckOutcome {
    /// True when every in-flight record was confirmed and the ACK named no foreign ID.
    pub fn is_complete(&self) -> bool {
        self.unacknowledged.is_empty() && self.unknown.is_empty()
    }
}

/// Selects only failed deposits from transaction-index aligned receipt observations.
/// `None` denotes a non-deposit transaction; `Some` carries its transaction and source hashes.
pub fn failed_deposit_interceptions(
    transactions: &[(B256, Option<B256>)],
    receipt_statuses: &[bool],
) -> Vec<(B256, B256)> {
    transactions
        .iter()
        .zip(receipt_statuses)
        .filter_map(|((tx_hash, source_hash), success)| {
            (!success).then(|| source_hash.map(|source| (*tx_hash, source))).flatten()
        })
        .collect()
}

#[derive(Debug)]
struct QueuedRecord {
    record: DenyRecord,
    bytes: usize,
}

/// Count and byte bounded unified queue. A batch remains in-flight until an ACK or retry transition.
#[derive(Debug)]
pub struct DenyBuffer {
    max_records: usize,
    max_bytes: usize,
    bytes: usize,
    records: HashMap<String, QueuedRecord>,
    order: VecDeque<String>,
    in_flight: Vec<String>,
}

impl DenyBuffer {
    pub fn new(max_records: usize, max_bytes: usize) -> Self {
        Self {
            max_records,
            max_bytes,
            bytes: 0,
            records: HashMap::new(),
            order: VecDeque::new(),
            in_flight: Vec::new(),
        }
    }

    pub fn enqueue(&mut self, record: DenyRecord) -> Result<(), Box<DenyRecord>> {
        let id = record.record_id.clone();
        if self.records.contains_key(&id) {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&record).map_or(usize::MAX, |encoded| encoded.len());
        if self.records.len() >= self.max_records
            || self.bytes.saturating_add(bytes) > self.max_bytes
        {
            return Err(Box::new(record));
        }
        self.bytes += bytes;
        self.order.push_back(id.clone());
        self.records.insert(id, QueuedRecord { record, bytes });
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Queued and in-flight records in FIFO order, without changing their state.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn records(&self) -> Vec<DenyRecord> {
        self.order.iter().filter_map(|id| self.records.get(id)).map(|q| q.record.clone()).collect()
    }

    pub fn has_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Removes an un-sendable head record whose encoded size exceeds the per-request byte cap.
    /// Without this transition a single oversized record would permanently block later records.
    pub fn discard_oversized_head(&mut self, max_bytes: usize) -> Option<String> {
        if self.has_in_flight() {
            return None;
        }
        let id = self.order.front()?;
        if self.records.get(id)?.bytes <= max_bytes {
            return None;
        }
        let id = id.clone();
        self.remove(&id);
        Some(id)
    }

    /// Moves a bounded prefix into in-flight state, accounting for full JSON record size.
    pub fn next_batch(&mut self, max_records: usize, max_bytes: usize) -> Option<Vec<DenyRecord>> {
        if self.has_in_flight() || self.order.is_empty() {
            return None;
        }
        let mut ids = Vec::new();
        let mut records = Vec::new();
        let mut bytes = 0usize;
        for id in &self.order {
            let queued = self.records.get(id)?;
            if records.len() == max_records || bytes.saturating_add(queued.bytes) > max_bytes {
                break;
            }
            bytes += queued.bytes;
            ids.push(id.clone());
            records.push(queued.record.clone());
        }
        if records.is_empty() {
            return None;
        }
        self.in_flight = ids;
        Some(records)
    }

    /// Applies a 202 ACK to the in-flight batch and always clears the in-flight state.
    ///
    /// Records listed as accepted, duplicate or malformed are retired. In-flight records the ACK
    /// does not mention stay queued and are returned as `unacknowledged`. If the ACK names any ID
    /// outside the in-flight batch, the response is treated as a protocol anomaly: no record is
    /// removed, and the whole batch is reported as unacknowledged.
    pub fn acknowledge(
        &mut self,
        accepted: &[String],
        duplicates: &[String],
        malformed: &[String],
    ) -> AckOutcome {
        let inflight = std::mem::take(&mut self.in_flight);
        let sent = inflight.iter().collect::<HashSet<_>>();
        let mut unknown = Vec::new();
        let mut done = HashSet::new();
        for id in accepted.iter().chain(duplicates).chain(malformed) {
            if sent.contains(id) {
                done.insert(id);
            } else if !unknown.contains(id) {
                unknown.push(id.clone());
            }
        }
        if !unknown.is_empty() {
            return AckOutcome { unacknowledged: inflight, unknown };
        }
        let mut unacknowledged = Vec::new();
        for id in inflight {
            if done.contains(&id) {
                self.remove(&id);
            } else {
                unacknowledged.push(id);
            }
        }
        AckOutcome { unacknowledged, unknown }
    }

    /// Network failure retries the complete in-flight batch in its original order.
    pub fn retry(&mut self) {
        self.in_flight.clear();
    }

    /// Removes every in-flight record for a batch that must never be resent (a poison batch).
    /// Returns how many records were discarded.
    pub fn discard_in_flight(&mut self) -> usize {
        let inflight = std::mem::take(&mut self.in_flight);
        let count = inflight.len();
        for id in inflight {
            self.remove(&id);
        }
        count
    }

    fn remove(&mut self, id: &str) {
        if let Some(record) = self.records.remove(id) {
            self.bytes = self.bytes.saturating_sub(record.bytes);
            self.order.retain(|queued| queued != id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn record(id: &str) -> DenyRecord {
        DenyRecord {
            record_id: id.into(),
            record_type: "filter_deny".into(),
            tx_type: Some("normal".into()),
            deny_type: Some("deny_by_rule".into()),
            chain_id: 196,
            block_height: Some(1),
            tx_hash: Some("0x01".into()),
            source_hash: None,
            from: Some("0x02".into()),
            to: None,
            nonce: Some("0".into()),
            value: Some("0".into()),
            raw_tx: Some("0x01".into()),
            raw_tx_size: Some(1),
            rules_content_version: Some(2),
            matched_rule_ids: Some(vec!["rule".into()]),
            filter_version: Some("test".into()),
            filter_instance_id: Some("test".into()),
            reason_code: Some("filter_rule_matched".into()),
            reason: Some("matched rule".into()),
            detected_at: "2026-01-01T00:00:00Z".into(),
            attributes: Value::Object(Default::default()),
        }
    }

    #[test]
    fn splits_by_record_and_byte_limits_and_preserves_in_flight() {
        let mut buffer = DenyBuffer::new(8, 4096);
        let one = record("1");
        let size = serde_json::to_vec(&one).unwrap().len();
        buffer.enqueue(record("1")).unwrap();
        let mut interception = record("force-tx-interception:196:0xsource");
        interception.record_type = "force_tx_interception".into();
        interception.tx_type = None;
        interception.deny_type = None;
        interception.source_hash = Some("0xsource".into());
        let interception_id = interception.record_id.clone();
        let interception_size = serde_json::to_vec(&interception).unwrap().len();
        buffer.enqueue(interception).unwrap();
        buffer.enqueue(record("3")).unwrap();
        let batch = buffer.next_batch(2, size + interception_size).unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].record_type, "filter_deny");
        assert_eq!(batch[1].record_type, "force_tx_interception");
        assert!(buffer.next_batch(8, 4096).is_none());
        assert_eq!(
            buffer.acknowledge(&["1".into()], &[interception_id], &[]),
            AckOutcome::default()
        );
        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer.next_batch(8, 4096).unwrap()[0].record_id, "3");
    }

    #[test]
    fn retries_missing_ack_and_drops_malformed() {
        let mut buffer = DenyBuffer::new(4, 4096);
        for id in ["accepted", "duplicate", "bad", "missing"] {
            buffer.enqueue(record(id)).unwrap();
        }
        buffer.next_batch(4, 4096).unwrap();
        let outcome =
            buffer.acknowledge(&["accepted".into()], &["duplicate".into()], &["bad".into()]);
        assert_eq!(outcome, AckOutcome { unacknowledged: vec!["missing".into()], unknown: vec![] });
        assert!(!buffer.has_in_flight(), "a partial ACK clears the in-flight batch");
        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer.next_batch(4, 4096).unwrap()[0].record_id, "missing");
        buffer.retry();
        assert_eq!(buffer.next_batch(4, 4096).unwrap()[0].record_id, "missing");
    }

    /// ACK lists: (accepted, duplicates, malformed).
    type AckCase = (&'static [&'static str], &'static [&'static str], &'static [&'static str]);

    #[test]
    fn acknowledge_reports_unacknowledged_records_and_keeps_them_queued() {
        let cases: [(&str, AckCase, &[&str]); 4] = [
            ("empty ACK", (&[], &[], &[]), &["a", "b", "c"]),
            ("partial ACK", (&["a"], &[], &["c"]), &["b"]),
            ("all duplicates", (&[], &["a", "b", "c"], &[]), &[]),
            ("full ACK", (&["a", "b"], &["c"], &[]), &[]),
        ];
        for (name, (accepted, duplicates, malformed), unacked) in cases {
            let mut buffer = DenyBuffer::new(4, 4096);
            for id in ["a", "b", "c"] {
                buffer.enqueue(record(id)).unwrap();
            }
            buffer.next_batch(4, 4096).unwrap();
            let owned = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
            let outcome =
                buffer.acknowledge(&owned(accepted), &owned(duplicates), &owned(malformed));
            assert_eq!(outcome.unacknowledged, owned(unacked), "{name}");
            assert!(outcome.unknown.is_empty(), "{name}");
            assert!(!buffer.has_in_flight(), "{name}: in-flight must be cleared");
            let remaining = buffer.records().into_iter().map(|r| r.record_id).collect::<Vec<_>>();
            assert_eq!(remaining, owned(unacked), "{name}: only unacknowledged records remain");
        }
    }

    #[test]
    fn ack_with_an_id_outside_the_in_flight_batch_removes_nothing() {
        let mut buffer = DenyBuffer::new(4, 4096);
        for id in ["a", "b", "queued-not-sent"] {
            buffer.enqueue(record(id)).unwrap();
        }
        buffer.next_batch(2, 4096).unwrap();
        let outcome =
            buffer.acknowledge(&["a".into(), "queued-not-sent".into()], &["ghost".into()], &[]);
        assert_eq!(outcome.unknown, vec!["queued-not-sent".to_owned(), "ghost".to_owned()]);
        assert_eq!(outcome.unacknowledged, vec!["a".to_owned(), "b".to_owned()]);
        assert!(!buffer.has_in_flight());
        assert_eq!(buffer.len(), 3, "a protocol-anomalous ACK must not delete any record");
    }

    #[test]
    fn discarding_the_in_flight_batch_frees_the_reporter_for_later_records() {
        let mut buffer = DenyBuffer::new(4, 4096);
        for id in ["poison-1", "poison-2", "later"] {
            buffer.enqueue(record(id)).unwrap();
        }
        buffer.next_batch(2, 4096).unwrap();
        assert_eq!(buffer.discard_in_flight(), 2);
        assert!(!buffer.has_in_flight());
        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer.next_batch(4, 4096).unwrap()[0].record_id, "later");
    }

    #[test]
    fn capacity_overflow_drops_without_growing_queue() {
        let sample = record("1");
        let size = serde_json::to_vec(&sample).unwrap().len();
        let mut buffer = DenyBuffer::new(1, size);
        buffer.enqueue(record("1")).unwrap();
        assert!(buffer.enqueue(record("2")).is_err());
        assert!(buffer.enqueue(record("3")).is_err());
        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer.bytes(), size);
    }

    #[test]
    fn an_oversized_record_is_discarded_without_blocking_later_records() {
        let sample = record("large");
        let too_small = serde_json::to_vec(&sample).unwrap().len() - 1;
        let mut buffer = DenyBuffer::new(4, 4096);
        buffer.enqueue(sample).unwrap();
        buffer.enqueue(record("sendable")).unwrap();

        assert_eq!(buffer.discard_oversized_head(too_small).as_deref(), Some("large"));
        assert_eq!(buffer.next_batch(4, 4096).unwrap()[0].record_id, "sendable");
    }

    #[test]
    fn only_failed_deposits_are_selected_and_indices_stay_aligned() {
        let tx = B256::with_last_byte(1);
        let deposit_source = B256::with_last_byte(2);
        let selected = failed_deposit_interceptions(
            &[(tx, Some(deposit_source)), (B256::with_last_byte(3), None)],
            &[false, false],
        );
        assert_eq!(selected, vec![(tx, deposit_source)]);
        assert!(failed_deposit_interceptions(&[(tx, Some(deposit_source))], &[true]).is_empty());
        assert!(failed_deposit_interceptions(&[(tx, None)], &[false]).is_empty());
    }
}
