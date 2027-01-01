//! In-memory audit store runtime.
//!
//! `wanaku-types` owns the audit DTOs and the [`AuditStore`] contract. This
//! module owns the concrete store, the persistence worker, retention, and
//! checked semantic admission.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Condvar, Mutex, Weak};

use serde_json::Value;
use wanaku_types::audit::{
    AuditEvent, AuditFailureObserver, AuditHealth, AuditPage, AuditPersistence, AuditQuery,
    AuditStore, RedactionMetadata,
};
use wanaku_types::audit_redaction::AuditRedactor;

const AUDIT_STORAGE_ERROR: &str = "audit storage unavailable";

#[derive(Clone)]
pub struct InMemoryAuditStore {
    // Drop and join the persistence worker before the state it reports into.
    persistence_worker: Option<PersistenceWorker>,
    inner: Arc<Mutex<StoreState>>,
    capacity: usize,
    external_capacity: usize,
    persistence: Option<Arc<dyn AuditPersistence>>,
    redactor: AuditRedactor,
    capture_payloads: bool,
    failure_observer: Option<Arc<dyn AuditFailureObserver>>,
}

type PendingChanges = BTreeMap<u64, Option<Arc<AuditEvent>>>;

#[derive(Default)]
struct StoreState {
    events: BTreeMap<u64, Arc<AuditEvent>>,
    external: BTreeSet<u64>,
    by_source: HashMap<(String, String), u64>,
    submitted: Option<u64>,
    by_time: BTreeMap<(i128, u64), Arc<AuditEvent>>,
    by_id: HashMap<String, Arc<AuditEvent>>,
    by_operation: HashMap<String, BTreeMap<u64, Arc<AuditEvent>>>,
    pending: Option<PendingChanges>,
    next_sequence: u64,
    dropped: u64,
    last_error: Option<String>,
}

impl StoreState {
    // Freeze one generation under the admission lock. New evictions must
    // stay with their replacements, even if a previous drain is in flight.
    fn take_changes(&mut self) -> Result<PendingChanges, String> {
        let changes = std::mem::take(self.pending.as_mut().ok_or(AUDIT_STORAGE_ERROR)?);
        if let Some((&key, _)) = changes.last_key_value() {
            self.submitted = Some(self.submitted.map_or(key, |last| last.max(key)));
        }
        Ok(changes)
    }

    fn candidates(&self, query: &AuditQuery) -> Box<dyn Iterator<Item = &Arc<AuditEvent>> + '_> {
        if let Some(operation) = &query.operation {
            return Box::new(
                self.by_operation
                    .get(operation)
                    .into_iter()
                    .flat_map(|index| index.values().rev()),
            );
        }
        if query.from.is_some() || query.to.is_some() {
            let start = time_bound(query.from.as_deref(), i128::MIN);
            let end = time_bound(query.to.as_deref(), i128::MAX);
            if start > end {
                return Box::new(std::iter::empty());
            }
            // Source timestamps can arrive out of order. Preserve sequence pagination.
            let mut matches: Vec<_> = self
                .by_time
                .range((start, 0)..=(end, u64::MAX))
                .map(|(_, event)| event)
                .collect();
            matches.sort_unstable_by_key(|event| std::cmp::Reverse(event.sequence));
            return Box::new(matches.into_iter());
        }
        Box::new(self.events.values().rev())
    }

    fn insert(&mut self, event: AuditEvent) {
        let event = Arc::new(event);
        if let Some(time) = timestamp_key(&event.timestamp) {
            self.by_time.insert((time, event.sequence), event.clone());
        }
        self.by_id.insert(event.event_id.clone(), event.clone());
        self.by_operation
            .entry(event.operation.clone())
            .or_default()
            .insert(event.sequence, event.clone());
        if let Some(pending) = &mut self.pending {
            pending.insert(event.sequence, Some(event.clone()));
        }
        if let Some(source) = &event.source {
            self.external.insert(event.sequence);
            self.by_source.insert(
                (source.instance_id.clone(), source.event_id.clone()),
                event.sequence,
            );
        }
        self.events.insert(event.sequence, event);
    }

    // Native history outlives external records, at admission and at recovery.
    fn evict_next(&mut self) {
        let oldest = self.external.first().or_else(|| self.events.keys().next());
        if let Some(sequence) = oldest.copied() {
            self.evict(sequence);
        }
    }

    fn evict(&mut self, sequence: u64) {
        let Some(event) = self.events.remove(&sequence) else {
            return;
        };
        if let Some(time) = timestamp_key(&event.timestamp) {
            self.by_time.remove(&(time, event.sequence));
        }
        self.by_id.remove(&event.event_id);
        if let Some(source) = &event.source {
            self.external.remove(&sequence);
            // Recovery can hold an old row and its newer retry at the same time.
            let key = (source.instance_id.clone(), source.event_id.clone());
            if self.by_source.get(&key) == Some(&sequence) {
                self.by_source.remove(&key);
            }
        }
        if let Some(index) = self.by_operation.get_mut(&event.operation) {
            index.remove(&event.sequence);
            if index.is_empty() {
                self.by_operation.remove(&event.operation);
            }
        }
        // Only cancel inserts never submitted. An ambiguous commit can leave
        // a retried insertion both in the queue and on disk.
        if let Some(pending) = &mut self.pending
            && (pending.remove(&event.sequence).is_none()
                || self.submitted.is_some_and(|key| event.sequence <= key))
        {
            pending.insert(event.sequence, None);
        }
    }
}

struct PersistenceQueue {
    state: Mutex<PersistenceQueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct PersistenceQueueState {
    pending_generation: Option<u64>,
    producers: usize,
}

struct PersistenceWorker {
    queue: Arc<PersistenceQueue>,
    join: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    inner: Weak<Mutex<StoreState>>,
    observer: Option<Arc<dyn AuditFailureObserver>>,
}

impl PersistenceWorker {
    fn start(
        backend: Arc<dyn AuditPersistence>,
        inner: &Arc<Mutex<StoreState>>,
        observer: Option<&Arc<dyn AuditFailureObserver>>,
    ) -> Option<Self> {
        let queue = Arc::new(PersistenceQueue {
            state: Mutex::new(PersistenceQueueState {
                producers: 1,
                ..PersistenceQueueState::default()
            }),
            ready: Condvar::new(),
        });
        let join = match spawn_persistence_thread(queue.clone(), backend, inner, observer) {
            Ok(join) => join,
            Err(error) => {
                mark_failure_shared(inner, observer, &error.to_string());
                return None;
            }
        };
        Some(Self {
            queue,
            join: Arc::new(Mutex::new(Some(join))),
            inner: Arc::downgrade(inner),
            observer: observer.cloned(),
        })
    }

    fn enqueue(&self, generation: u64) -> Result<(), String> {
        let mut state = self.queue.state.lock().map_err(|error| error.to_string())?;
        state.pending_generation = Some(
            state
                .pending_generation
                .map_or(generation, |pending| pending.max(generation)),
        );
        self.queue.ready.notify_one();
        Ok(())
    }

    fn increment_producer_count(&self) {
        let update = |state: &mut PersistenceQueueState| {
            state.producers = state.producers.saturating_add(1);
        };
        match self.queue.state.lock() {
            Ok(mut state) => update(&mut state),
            Err(error) => update(&mut error.into_inner()),
        }
    }
}

/// Starts the thread that writes queued audit generations to the backend.
fn spawn_persistence_thread(
    queue: Arc<PersistenceQueue>,
    backend: Arc<dyn AuditPersistence>,
    inner: &Arc<Mutex<StoreState>>,
    observer: Option<&Arc<dyn AuditFailureObserver>>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let weak_inner = Arc::downgrade(inner);
    let observer = observer.cloned();
    std::thread::Builder::new()
        .name("wanaku-audit-persistence".to_owned())
        .spawn(move || {
            persistence_loop(&queue, &backend, &weak_inner, observer.as_ref());
        })
}

impl Clone for PersistenceWorker {
    fn clone(&self) -> Self {
        self.increment_producer_count();
        Self {
            queue: self.queue.clone(),
            join: self.join.clone(),
            inner: self.inner.clone(),
            observer: self.observer.clone(),
        }
    }
}

impl Drop for PersistenceWorker {
    fn drop(&mut self) {
        let last_producer = match self.queue.state.lock() {
            Ok(mut state) => {
                state.producers = state.producers.saturating_sub(1);
                state.producers == 0
            }
            Err(error) => {
                let mut state = error.into_inner();
                state.producers = state.producers.saturating_sub(1);
                state.producers == 0
            }
        };
        self.queue.ready.notify_one();
        if !last_producer {
            return;
        }
        let join = match self.join.lock() {
            Ok(mut join) => join.take(),
            Err(error) => error.into_inner().take(),
        };
        if let Some(join) = join
            && join.join().is_err()
        {
            report_worker_failure(
                &self.inner,
                self.observer.as_ref(),
                "audit persistence worker failed",
            );
        }
    }
}

fn persistence_loop(
    queue: &PersistenceQueue,
    backend: &Arc<dyn AuditPersistence>,
    inner: &Weak<Mutex<StoreState>>,
    observer: Option<&Arc<dyn AuditFailureObserver>>,
) {
    let mut last_saved_generation = 0;
    while let Some(requested_generation) = wait_for_generation(queue) {
        last_saved_generation = persist_generation(
            backend,
            inner,
            observer,
            requested_generation,
            last_saved_generation,
        );
    }
}

fn wait_for_generation(queue: &PersistenceQueue) -> Option<u64> {
    let mut state = match queue.state.lock() {
        Ok(state) => state,
        Err(error) => error.into_inner(),
    };
    while state.pending_generation.is_none() && state.producers > 0 {
        state = match queue.ready.wait(state) {
            Ok(state) => state,
            Err(error) => error.into_inner(),
        };
    }
    state.pending_generation.take()
}

fn persist_generation(
    backend: &Arc<dyn AuditPersistence>,
    inner: &Weak<Mutex<StoreState>>,
    observer: Option<&Arc<dyn AuditFailureObserver>>,
    requested: u64,
    last_saved: u64,
) -> u64 {
    if requested <= last_saved && backend.append_store().is_none() {
        return last_saved;
    }
    let Some(inner_state) = inner.upgrade() else {
        report_worker_failure(
            inner,
            observer,
            "audit store unavailable during persistence",
        );
        return last_saved;
    };
    if let Some(append) = backend.append_store() {
        if let Err(error) = drain_changes(append, &inner_state) {
            report_worker_failure(inner, observer, &error);
            return last_saved;
        }
        return requested;
    }
    persist_snapshot(backend, &inner_state, observer, last_saved)
}

fn persist_snapshot(
    backend: &Arc<dyn AuditPersistence>,
    inner_state: &Arc<Mutex<StoreState>>,
    observer: Option<&Arc<dyn AuditFailureObserver>>,
    last_saved: u64,
) -> u64 {
    let (generation, retained) = snapshot_events(inner_state, observer);
    if generation <= last_saved {
        return last_saved;
    }
    let snapshot = retained
        .iter()
        .map(|event| event.as_ref().clone())
        .collect::<Vec<_>>();
    if let Err(error) = backend.save(&snapshot) {
        mark_failure_shared(inner_state, observer, &error);
    }
    generation
}

fn drain_changes(
    append: &dyn wanaku_types::audit::AuditAppend,
    inner: &Mutex<StoreState>,
) -> Result<(), String> {
    let changes = inner
        .lock()
        .map_err(|error| error.to_string())?
        .take_changes()?;
    if let Err(error) = apply_changes(append, &changes) {
        // Replaying committed rows is idempotent. Concurrent evictions win.
        let mut state = inner.lock().map_err(|error| error.to_string())?;
        let pending = state.pending.as_mut().ok_or(AUDIT_STORAGE_ERROR)?;
        for (key, value) in changes {
            pending.entry(key).or_insert(value);
        }
        return Err(error);
    }
    Ok(())
}

// A crash between transactions can leave extra rows. Startup reapplies
// retention. Never remove durable history before its replacements commit.
fn apply_changes(
    append: &dyn wanaku_types::audit::AuditAppend,
    changes: &PendingChanges,
) -> Result<(), String> {
    let inserts = changes.iter().filter(|(_, event)| event.is_some());
    let deletes = changes.iter().filter(|(_, event)| event.is_none());
    let mut encoded = Vec::with_capacity(128);
    let mut size = 0;
    for (key, event) in inserts.chain(deletes) {
        let bytes = event
            .as_deref()
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|error| error.to_string())?;
        let len = bytes.as_ref().map_or(0, Vec::len);
        if encoded.len() == 128 || (!encoded.is_empty() && size + len > 1024 * 1024) {
            append.apply(&encoded)?;
            encoded.clear();
            size = 0;
        }
        encoded.push((*key, bytes));
        size += len;
    }
    if !encoded.is_empty() {
        append.apply(&encoded)?;
    }
    Ok(())
}

fn snapshot_events(
    inner: &Arc<Mutex<StoreState>>,
    observer: Option<&Arc<dyn AuditFailureObserver>>,
) -> (u64, Vec<Arc<AuditEvent>>) {
    match inner.lock() {
        Ok(state) => (
            state.next_sequence,
            state.events.values().cloned().collect(),
        ),
        Err(error) => {
            tracing::error!(error = %error, "audit store lock poisoned");
            if let Some(observer) = observer {
                observer.record_storage_failure();
            }
            let mut state = error.into_inner();
            state.dropped = state.dropped.saturating_add(1);
            state.last_error = Some(AUDIT_STORAGE_ERROR.to_owned());
            (
                state.next_sequence,
                state.events.values().cloned().collect(),
            )
        }
    }
}

fn report_worker_failure(
    inner: &Weak<Mutex<StoreState>>,
    observer: Option<&Arc<dyn AuditFailureObserver>>,
    error: &str,
) {
    tracing::error!(error = %error, "audit event storage failed");
    if let Some(observer) = observer {
        observer.record_storage_failure();
    }
    if let Some(inner) = inner.upgrade() {
        mark_failure_state(&inner);
    }
}

fn mark_failure_shared(
    inner: &Arc<Mutex<StoreState>>,
    observer: Option<&Arc<dyn AuditFailureObserver>>,
    error: &str,
) {
    tracing::error!(error = %error, "audit event storage failed");
    if let Some(observer) = observer {
        observer.record_storage_failure();
    }
    mark_failure_state(inner);
}

fn mark_failure_state(inner: &Arc<Mutex<StoreState>>) {
    match inner.lock() {
        Ok(mut state) => {
            state.dropped = state.dropped.saturating_add(1);
            state.last_error = Some(AUDIT_STORAGE_ERROR.to_owned());
        }
        Err(lock_error) => {
            tracing::error!(error = %lock_error, "audit store lock poisoned");
            let mut state = lock_error.into_inner();
            state.dropped = state.dropped.saturating_add(1);
            state.last_error = Some(AUDIT_STORAGE_ERROR.to_owned());
        }
    }
}

impl InMemoryAuditStore {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self::configured(capacity, None, AuditRedactor::default(), false, None)
    }

    #[must_use]
    pub fn with_persistence(capacity: usize, persistence: Arc<dyn AuditPersistence>) -> Self {
        Self::configured(
            capacity,
            Some(persistence),
            AuditRedactor::default(),
            false,
            None,
        )
    }

    #[must_use]
    pub fn configured(
        capacity: usize,
        persistence: Option<Arc<dyn AuditPersistence>>,
        redactor: AuditRedactor,
        capture_payloads: bool,
        failure_observer: Option<Arc<dyn AuditFailureObserver>>,
    ) -> Self {
        let mut store = Self {
            inner: Arc::new(Mutex::new(StoreState::default())),
            capacity,
            external_capacity: 1000.min(capacity.saturating_sub(1)),
            persistence,
            persistence_worker: None,
            redactor,
            capture_payloads,
            failure_observer,
        };
        // Never overwrite unreadable history with an empty runtime window.
        if let Err(error) = store.load_persisted() {
            store.mark_failure(&error);
            return store;
        }
        store.persistence_worker = store.persistence.as_ref().and_then(|backend| {
            PersistenceWorker::start(
                backend.clone(),
                &store.inner,
                store.failure_observer.as_ref(),
            )
        });
        store.flush_retention();
        store
    }

    fn flush_retention(&self) {
        let Some(worker) = &self.persistence_worker else {
            return;
        };
        let generation = self.inner.lock().ok().and_then(|state| {
            state
                .pending
                .as_ref()
                .filter(|changes| !changes.is_empty())
                .map(|_| state.next_sequence)
        });
        if let Some(generation) = generation
            && let Err(error) = worker.enqueue(generation)
        {
            self.mark_failure(&error);
        }
    }

    #[must_use]
    pub fn with_external_capacity(mut self, capacity: usize) -> Self {
        self.external_capacity = capacity.min(self.capacity.saturating_sub(1));
        if let Ok(mut state) = self.inner.lock() {
            while state.external.len() > self.external_capacity {
                if let Some(sequence) = state.external.first().copied() {
                    state.evict(sequence);
                }
            }
        }
        self.flush_retention();
        self
    }

    pub fn accept_semantic(
        &self,
        mut event: AuditEvent,
    ) -> Result<
        wanaku_types::semantic_audit::SemanticAuditAcceptance,
        wanaku_types::semantic_audit::SemanticAdmissionError,
    > {
        use wanaku_types::semantic_audit::SemanticAdmissionError;
        self.prepare_event(&mut event);
        let source = event
            .source
            .as_ref()
            .ok_or(SemanticAdmissionError::Unavailable)?;
        let mut state = self
            .inner
            .lock()
            .map_err(|_| SemanticAdmissionError::Unavailable)?;
        if let Some(accepted) = semantic_duplicate(&state, source)? {
            return Ok(accepted);
        }
        reserve_external(&mut state, self.external_capacity, self.capacity)?;
        let accepted = retain_semantic(&mut state, event);
        let generation = state.next_sequence;
        drop(state);
        let persisted = self
            .persistence_worker
            .as_ref()
            .map_or(Ok(()), |worker| worker.enqueue(generation));
        if let Err(error) = persisted {
            self.mark_failure(&error);
        }
        Ok(accepted)
    }

    fn load_persisted(&self) -> Result<(), String> {
        let Some(backend) = &self.persistence else {
            return Ok(());
        };
        let events = backend.load()?;
        let mut state = self.inner.lock().map_err(|error| error.to_string())?;
        // An interrupted commit can leave an evicted external row next to the
        // newer retry of the same source event. Keep only the newer row.
        let mut superseded = Vec::new();
        for event in events {
            state.next_sequence = state.next_sequence.max(event.sequence.saturating_add(1));
            if let Some(source) = &event.source {
                let key = (source.instance_id.clone(), source.event_id.clone());
                superseded.extend(state.by_source.get(&key).copied());
            }
            state.insert(event);
        }
        // Loaded rows are already durable. Queue only the evictions that follow.
        state.pending = backend.append_store().map(|_| PendingChanges::new());
        for sequence in superseded {
            state.evict(sequence);
        }
        // `with_external_capacity` applies the external limit later. It evicts
        // only more external rows, so no row deleted here would have been kept.
        while state.events.len() > self.capacity {
            state.evict_next();
        }
        Ok(())
    }

    fn prepare_event(&self, event: &mut AuditEvent) {
        redact_event_strings(&self.redactor, event);
        if self.capture_payloads {
            if let Some(payload) = event.payload.as_mut() {
                let metadata = self.redactor.redact(payload);
                event
                    .redaction
                    .redacted_fields
                    .extend(metadata.redacted_fields);
                event.redaction.payload_captured = metadata.payload_captured;
                event.redaction.payload_truncated = metadata.payload_truncated;
            }
        } else {
            event.payload = None;
            event.redaction.payload_captured = false;
        }
        redact_attributes(&self.redactor, event);
    }

    fn retain_event(&self, mut event: AuditEvent) -> u64 {
        let mut state = match self.inner.lock() {
            Ok(state) => state,
            Err(error) => {
                tracing::error!(error = %error, "audit store lock poisoned");
                if let Some(observer) = &self.failure_observer {
                    observer.record_storage_failure();
                }
                let mut state = error.into_inner();
                state.dropped = state.dropped.saturating_add(1);
                state.last_error = Some(AUDIT_STORAGE_ERROR.to_owned());
                state
            }
        };
        event.sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.saturating_add(1);
        event.dropped_events = state.dropped;
        event.coverage_complete = state.dropped == 0;
        if state.events.len() >= self.capacity {
            state.evict_next();
        }
        state.insert(event);
        state.next_sequence
    }

    fn mark_failure(&self, error: &str) {
        mark_failure_shared(&self.inner, self.failure_observer.as_ref(), error);
    }
}

fn semantic_duplicate(
    state: &StoreState,
    source: &wanaku_types::semantic_audit::AuditSource,
) -> Result<
    Option<wanaku_types::semantic_audit::SemanticAuditAcceptance>,
    wanaku_types::semantic_audit::SemanticAdmissionError,
> {
    use wanaku_types::semantic_audit::{SemanticAdmissionError, SemanticAuditAcceptance};
    let duplicate = state
        .by_source
        .get(&(source.instance_id.clone(), source.event_id.clone()))
        .and_then(|sequence| state.events.get(sequence));
    let Some(event) = duplicate else {
        return Ok(None);
    };
    if event
        .source
        .as_ref()
        .is_none_or(|previous| previous.fingerprint != source.fingerprint)
    {
        return Err(SemanticAdmissionError::Conflict);
    }
    Ok(Some(SemanticAuditAcceptance {
        status: "accepted_in_memory".to_owned(),
        event_id: event.event_id.clone(),
        duplicate: true,
    }))
}
fn reserve_external(
    state: &mut StoreState,
    external_capacity: usize,
    total_capacity: usize,
) -> Result<(), wanaku_types::semantic_audit::SemanticAdmissionError> {
    use wanaku_types::semantic_audit::SemanticAdmissionError;
    if external_capacity == 0 {
        return Err(SemanticAdmissionError::Capacity);
    }
    if state.external.len() >= external_capacity || state.events.len() >= total_capacity {
        let sequence = state
            .external
            .first()
            .copied()
            .ok_or(SemanticAdmissionError::Capacity)?;
        state.evict(sequence);
    }
    Ok(())
}
fn retain_semantic(
    state: &mut StoreState,
    mut event: AuditEvent,
) -> wanaku_types::semantic_audit::SemanticAuditAcceptance {
    event.sequence = state.next_sequence;
    state.next_sequence = state.next_sequence.saturating_add(1);
    event.dropped_events = state.dropped;
    event.coverage_complete = state.dropped == 0;
    let event_id = event.event_id.clone();
    state.insert(event);
    wanaku_types::semantic_audit::SemanticAuditAcceptance {
        status: "accepted_in_memory".to_owned(),
        event_id,
        duplicate: false,
    }
}

impl AuditStore for InMemoryAuditStore {
    fn record(&self, mut event: AuditEvent) {
        self.prepare_event(&mut event);
        let generation = self.retain_event(event);
        if let Some(worker) = &self.persistence_worker
            && let Err(error) = worker.enqueue(generation)
        {
            self.mark_failure(&error);
        } else if self.persistence.is_some() && self.persistence_worker.is_none() {
            self.mark_failure("audit persistence worker unavailable");
        }
    }

    fn query(&self, query: &AuditQuery) -> AuditPage {
        let limit = if query.limit == 0 {
            100
        } else {
            query.limit.min(1000)
        };
        let mut page = AuditPage {
            events: Vec::new(),
            offset: query.offset,
            limit,
            total: 0,
        };
        if let Ok(state) = self.inner.lock() {
            let candidates = state.candidates(query);
            for event in candidates.filter(|event| matches_query(event, query)) {
                if page.total >= query.offset && page.events.len() < limit {
                    page.events.push(event.as_ref().clone());
                }
                page.total += 1;
            }
        }
        page
    }

    fn get(&self, event_id: &str) -> Option<AuditEvent> {
        self.inner
            .lock()
            .ok()?
            .by_id
            .get(event_id)
            .map(|event| event.as_ref().clone())
    }

    fn health(&self) -> AuditHealth {
        match self.inner.lock() {
            Ok(state) => AuditHealth {
                healthy: state.last_error.is_none(),
                dropped_events: state.dropped,
                retained_events: state.events.len(),
                capacity: self.capacity,
                last_error: state.last_error.clone(),
            },
            Err(error) => {
                tracing::error!(error = %error, "audit store lock poisoned");
                AuditHealth {
                    healthy: false,
                    dropped_events: 1,
                    retained_events: 0,
                    capacity: self.capacity,
                    last_error: Some(AUDIT_STORAGE_ERROR.to_owned()),
                }
            }
        }
    }
}

fn redact_attributes(redactor: &AuditRedactor, event: &mut AuditEvent) {
    let mut attributes = Value::Object(
        event
            .attributes
            .clone()
            .into_iter()
            .collect::<serde_json::Map<_, _>>(),
    );
    let metadata = redactor.redact(&mut attributes);
    event.redaction.redacted_fields.extend(
        metadata
            .redacted_fields
            .into_iter()
            .map(|field| format!("/attributes{field}")),
    );
    if metadata.payload_truncated {
        event
            .redaction
            .redacted_fields
            .push("/attributes".to_owned());
    }
    event.attributes = match attributes {
        Value::Object(attributes) => attributes.into_iter().collect(),
        _ => BTreeMap::from([(
            "truncated".to_owned(),
            Value::String("[REDACTED]".to_owned()),
        )]),
    };
}

fn redact_event_strings(redactor: &AuditRedactor, event: &mut AuditEvent) {
    if event.source.is_some() {
        redact_required_string(
            redactor,
            "/reason_code",
            &mut event.reason_code,
            &mut event.redaction,
        );
        redact_required_string(
            redactor,
            "/operation",
            &mut event.operation,
            &mut event.redaction,
        );
    }
    redact_tracking_strings(redactor, event);
    redact_principal_strings(redactor, event);
    redact_outcome_strings(redactor, event);
}

fn redact_tracking_strings(redactor: &AuditRedactor, event: &mut AuditEvent) {
    redact_required_string(
        redactor,
        "/stream_id",
        &mut event.stream_id,
        &mut event.redaction,
    );
    redact_required_string(
        redactor,
        "/correlation_id",
        &mut event.correlation_id,
        &mut event.redaction,
    );
    redact_optional_string(
        redactor,
        "/request_id",
        &mut event.request_id,
        &mut event.redaction,
    );
    redact_optional_string(
        redactor,
        "/conversation_id",
        &mut event.conversation_id,
        &mut event.redaction,
    );
}

fn redact_principal_strings(redactor: &AuditRedactor, event: &mut AuditEvent) {
    redact_optional_string(redactor, "/actor", &mut event.actor, &mut event.redaction);
    redact_optional_string(
        redactor,
        "/workload",
        &mut event.workload,
        &mut event.redaction,
    );
    redact_optional_string(
        redactor,
        "/namespace",
        &mut event.namespace,
        &mut event.redaction,
    );
    redact_optional_string(
        redactor,
        "/audience",
        &mut event.audience,
        &mut event.redaction,
    );
}

fn sensitive_resource_target(event: &AuditEvent) -> bool {
    // Resource identifiers are request URIs. Avoid retaining parameters, fragments
    // or user information even when the values have no known credential shape.
    event.protocol == "mcp"
        && event.operation == wanaku_types::RESOURCES_READ
        && event.target.as_deref().is_some_and(|target| {
            target.contains(['?', '#'])
                || target.split_once("://").is_some_and(|(_, rest)| {
                    rest.split('/')
                        .next()
                        .is_some_and(|authority| authority.contains('@'))
                })
        })
}

fn redact_outcome_strings(redactor: &AuditRedactor, event: &mut AuditEvent) {
    if sensitive_resource_target(event) {
        event.target = Some("[REDACTED]".to_owned());
        event.redaction.redacted_fields.push("/target".to_owned());
    }
    redact_optional_string(redactor, "/target", &mut event.target, &mut event.redaction);
    redact_required_string(
        redactor,
        "/explanation",
        &mut event.explanation,
        &mut event.redaction,
    );
    redact_optional_string(
        redactor,
        "/evaluator",
        &mut event.evaluator,
        &mut event.redaction,
    );
    redact_optional_string(
        redactor,
        "/policy_revision",
        &mut event.policy_revision,
        &mut event.redaction,
    );
    redact_optional_string(
        redactor,
        "/upstream_id",
        &mut event.upstream_id,
        &mut event.redaction,
    );
}

fn redact_optional_string(
    redactor: &AuditRedactor,
    path: &str,
    value: &mut Option<String>,
    metadata: &mut RedactionMetadata,
) {
    if let Some(value) = value {
        redact_required_string(redactor, path, value, metadata);
    }
}

fn redact_required_string(
    redactor: &AuditRedactor,
    path: &str,
    value: &mut String,
    metadata: &mut RedactionMetadata,
) {
    let field_metadata = redactor.redact_string(value);
    if !field_metadata.redacted_fields.is_empty() || field_metadata.payload_truncated {
        metadata.redacted_fields.push(path.to_owned());
    }
}

fn matches_query(event: &AuditEvent, query: &AuditQuery) -> bool {
    matches_source(event, query)
        && matches_evaluator(event, query)
        && timestamp_matches(&event.timestamp, query.from.as_deref(), query.to.as_deref())
        && query
            .namespace
            .as_ref()
            .is_none_or(|v| event.namespace.as_ref() == Some(v))
        && query
            .actor
            .as_ref()
            .is_none_or(|v| event.actor.as_ref() == Some(v))
        && query
            .operation
            .as_ref()
            .is_none_or(|v| &event.operation == v)
        && query
            .target
            .as_ref()
            .is_none_or(|v| event.target.as_ref() == Some(v))
        && query.decision.is_none_or(|v| event.decision == v)
        && query
            .reason_code
            .as_ref()
            .is_none_or(|v| &event.reason_code == v)
        && query
            .correlation_id
            .as_ref()
            .is_none_or(|v| &event.correlation_id == v)
}

fn matches_evaluator(event: &AuditEvent, query: &AuditQuery) -> bool {
    query
        .evaluator
        .as_ref()
        .is_none_or(|v| event.evaluator.as_ref() == Some(v))
        && query.failure.is_none_or(|v| {
            event
                .attributes
                .get("failure")
                .and_then(serde_json::Value::as_bool)
                == Some(v)
        })
}

fn matches_source(event: &AuditEvent, query: &AuditQuery) -> bool {
    query
        .category
        .is_none_or(|category| event.category == category)
        && query.source_instance_id.as_ref().is_none_or(|id| {
            event
                .source
                .as_ref()
                .is_some_and(|source| &source.instance_id == id)
        })
        && query.source_event_id.as_ref().is_none_or(|id| {
            event
                .source
                .as_ref()
                .is_some_and(|source| &source.event_id == id)
        })
}

fn time_bound(value: Option<&str>, fallback: i128) -> i128 {
    value.and_then(timestamp_key).unwrap_or(fallback)
}

fn timestamp_key(timestamp: &str) -> Option<i128> {
    time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(time::OffsetDateTime::unix_timestamp_nanos)
}

fn timestamp_matches(timestamp: &str, from: Option<&str>, to: Option<&str>) -> bool {
    let Some(timestamp) = timestamp_key(timestamp) else {
        return false;
    };
    from.is_none_or(|value| timestamp_key(value).is_some_and(|from| timestamp >= from))
        && to.is_none_or(|value| timestamp_key(value).is_some_and(|to| timestamp <= to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::{Duration, Instant};
    use wanaku_types::audit::{AuditCategory, AuditDecision};

    fn decision_event(operation: &str) -> AuditEvent {
        AuditEvent::new(
            AuditCategory::Decision,
            AuditDecision::Allow,
            operation,
            "allowed",
            "Allowed",
        )
    }

    #[test]
    fn indexed_queries_follow_retention_and_page_order() {
        let store = InMemoryAuditStore::new(3);
        let first = decision_event("a");
        let id = first.event_id.clone();
        store.record(first);
        store.record(decision_event("a"));
        store.record(decision_event("b"));
        store.record(decision_event("a"));
        assert!(store.get(&id).is_none());
        let page = store.query(&AuditQuery {
            operation: Some("a".to_owned()),
            offset: 1,
            limit: 1,
            ..Default::default()
        });
        assert_eq!(page.total, 2);
        assert_eq!(page.events[0].sequence, 1);
        assert_eq!(store.get(&page.events[0].event_id).unwrap().sequence, 1);
    }

    #[derive(Default)]
    struct RetryBatch(Mutex<Vec<usize>>);

    impl wanaku_types::audit::AuditAppend for RetryBatch {
        fn apply(&self, changes: &[(u64, Option<Vec<u8>>)]) -> Result<(), String> {
            let mut calls = self.0.lock().unwrap();
            calls.push(changes.len());
            if calls.len() == 1 {
                return Err("retry".to_owned());
            }
            Ok(())
        }
    }

    #[test]
    fn failed_append_is_requeued_in_bounded_batches() {
        let mut state = StoreState {
            pending: Some(BTreeMap::new()),
            ..Default::default()
        };
        for sequence in 0..260 {
            let mut event = decision_event("record");
            event.sequence = sequence;
            state.insert(event);
        }
        let state = Mutex::new(state);
        let append = RetryBatch::default();
        assert!(drain_changes(&append, &state).is_err());
        assert!(drain_changes(&append, &state).is_ok());
        assert_eq!(*append.0.lock().unwrap(), vec![128, 128, 128, 4]);
    }

    struct StopAfterFirst<'a> {
        backend: &'a dyn wanaku_types::audit::AuditAppend,
        calls: AtomicU64,
    }

    impl wanaku_types::audit::AuditAppend for StopAfterFirst<'_> {
        fn apply(&self, changes: &[(u64, Option<Vec<u8>>)]) -> Result<(), String> {
            if self.calls.fetch_add(1, Ordering::Relaxed) != 0 {
                return Err("interrupted before second commit".into());
            }
            self.backend.apply(changes)
        }
    }

    fn replace_window(
        backend: &crate::redb_persistence::RedbAuditPersistence,
    ) -> Result<(), String> {
        let mut state = StoreState::default();
        for sequence in 0..128 {
            let mut event = decision_event("old");
            event.sequence = sequence;
            state.insert(event);
        }
        backend.save(
            &state
                .events
                .values()
                .map(|row| row.as_ref().clone())
                .collect::<Vec<_>>(),
        )?;
        state.pending = Some(BTreeMap::new());
        for sequence in 0..128 {
            state.evict(sequence);
            let mut event = decision_event("new");
            event.sequence = 128 + sequence;
            state.insert(event);
        }
        let append = StopAfterFirst {
            backend,
            calls: AtomicU64::new(0),
        };
        assert!(drain_changes(&append, &Mutex::new(state)).is_err());
        assert_eq!(append.calls.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[test]
    fn restart_between_replacement_and_retention_keeps_the_new_window()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::redb_persistence::{RedbAuditPersistence, RedbStore};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("audit.redb");
        replace_window(&RedbAuditPersistence::new(RedbStore::open(&path)?))?;
        let backend = Arc::new(RedbAuditPersistence::new(RedbStore::open(&path)?));
        let store = InMemoryAuditStore::with_persistence(128, backend.clone());
        let page = store.query(&AuditQuery {
            limit: 128,
            ..Default::default()
        });
        assert_eq!(page.events.len(), 128);
        assert!(page.events.iter().all(|event| event.operation == "new"));
        store.record(decision_event("after restart"));
        drop(store);
        let durable = backend.load()?;
        assert_eq!(durable.len(), 128);
        assert_eq!(durable.first().map(|row| row.sequence), Some(129));
        assert_eq!(durable.last().map(|row| row.sequence), Some(256));
        Ok(())
    }

    fn semantic_event(id: &str) -> AuditEvent {
        let body = serde_json::json!({"source":{"instance_id":"runtime-1","forward_name":"support","namespace":"default","catalog_revision":"r1","catalog_digest":"digest1"},"record":{"schemaVersion":1,"eventId":id,"timestamp":"2026-10-12T12:00:00Z","category":"evaluation"}});
        let parsed =
            serde_json::from_value::<wanaku_types::semantic_audit::SemanticAuditEnvelope>(body)
                .and_then(wanaku_types::semantic_audit::SemanticAuditEnvelope::into_event);
        assert!(parsed.is_ok());
        parsed.unwrap_or_else(|_| decision_event("invalid"))
    }

    #[test]
    fn external_capacity_reserves_native_events_and_dedup_tracks_retention() {
        let store = InMemoryAuditStore::new(3).with_external_capacity(1);
        store.record(decision_event("native-1"));
        store.record(decision_event("native-2"));
        assert!(store.accept_semantic(semantic_event("external-1")).is_ok());
        assert!(store.accept_semantic(semantic_event("external-2")).is_ok());
        let page = store.query(&AuditQuery::default());
        assert_eq!(page.total, 3);
        assert_eq!(
            page.events
                .iter()
                .filter(|event| event.source.is_none())
                .count(),
            2
        );
        assert!(
            store
                .accept_semantic(semantic_event("external-1"))
                .is_ok_and(|accepted| !accepted.duplicate)
        );
    }

    fn durable_sequences(backend: &dyn AuditPersistence) -> Result<Vec<u64>, String> {
        Ok(backend.load()?.iter().map(|row| row.sequence).collect())
    }

    // Leaves native row 0 and external rows 1 to 3 on disk. Live retention
    // evicted row 1, but its deletion did not commit.
    fn interrupt_external_eviction(
        backend: &crate::redb_persistence::RedbAuditPersistence,
    ) -> Result<(), String> {
        let mut state = StoreState {
            pending: Some(BTreeMap::new()),
            ..Default::default()
        };
        retain_semantic(&mut state, decision_event("native"));
        retain_semantic(&mut state, semantic_event("external-1"));
        retain_semantic(&mut state, semantic_event("external-2"));
        let mut state = Mutex::new(state);
        drain_changes(backend, &state)?;
        // The oversized insert commits alone, so the deletion needs a second commit.
        let mut large = semantic_event("external-3");
        large.operation = "x".repeat(1024 * 1024);
        let admitted = state.get_mut().map_err(|error| error.to_string())?;
        assert!(reserve_external(admitted, 2, 3).is_ok());
        retain_semantic(admitted, large);
        let append = StopAfterFirst {
            backend,
            calls: AtomicU64::new(0),
        };
        assert!(drain_changes(&append, &state).is_err());
        Ok(())
    }

    #[test]
    fn restart_after_interrupted_external_eviction_keeps_native_history()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::redb_persistence::{RedbAuditPersistence, RedbStore};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("audit.redb");
        {
            let backend = RedbAuditPersistence::new(RedbStore::open(&path)?);
            interrupt_external_eviction(&backend)?;
            assert_eq!(durable_sequences(&backend)?, vec![0, 1, 2, 3]);
        }
        let backend = Arc::new(RedbAuditPersistence::new(RedbStore::open(&path)?));
        let store =
            InMemoryAuditStore::with_persistence(3, backend.clone()).with_external_capacity(2);
        drop(store);
        assert_eq!(durable_sequences(backend.as_ref())?, vec![0, 2, 3]);
        Ok(())
    }

    // The live store evicted external row 1 when the same source event came
    // back as row 3. Raised limits must not bring the old row back.
    #[test]
    fn recovery_keeps_only_the_newest_row_of_a_retried_event()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::redb_persistence::{RedbAuditPersistence, RedbStore};
        let mut rows = ["native", "retried", "other", "retried"].map(semantic_event);
        rows[0] = decision_event("native");
        for (sequence, row) in (0..).zip(&mut rows) {
            row.sequence = sequence;
        }
        for (capacity, external) in [(3, 2), (4, 3)] {
            let dir = tempfile::tempdir()?;
            let store = RedbStore::open(dir.path().join("audit.redb"))?;
            let backend = Arc::new(RedbAuditPersistence::new(store));
            backend.save(&rows)?;
            let store = InMemoryAuditStore::with_persistence(capacity, backend.clone())
                .with_external_capacity(external);
            let page = store.query(&AuditQuery {
                source_event_id: Some("retried".to_owned()),
                ..Default::default()
            });
            assert_eq!(page.total, 1);
            assert_eq!(page.events[0].sequence, 3);
            let accepted = store.accept_semantic(semantic_event("retried"));
            assert!(accepted.is_ok_and(|accepted| accepted.duplicate));
            drop(store);
            assert_eq!(durable_sequences(backend.as_ref())?, vec![0, 2, 3]);
        }
        Ok(())
    }
    #[test]
    fn native_admission_evicts_external_records_first() {
        let store = InMemoryAuditStore::new(2).with_external_capacity(1);
        store.record(decision_event("native-1"));
        assert!(store.accept_semantic(semantic_event("external-1")).is_ok());
        store.record(decision_event("native-2"));
        assert!(matches!(
            store.accept_semantic(semantic_event("external-2")),
            Err(wanaku_types::semantic_audit::SemanticAdmissionError::Capacity)
        ));
        assert_eq!(
            store
                .query(&AuditQuery::default())
                .events
                .iter()
                .filter(|event| event.source.is_none())
                .count(),
            2
        );
    }

    #[test]
    fn full_retention_still_acknowledges_identical_retry() {
        let store = InMemoryAuditStore::new(2).with_external_capacity(1);
        store.record(decision_event("native"));
        assert!(store.accept_semantic(semantic_event("external-1")).is_ok());
        assert!(
            store
                .accept_semantic(semantic_event("external-1"))
                .is_ok_and(|accepted| accepted.duplicate)
        );
        assert_eq!(store.query(&AuditQuery::default()).total, 2);
    }
    #[test]
    fn concurrent_retries_retain_one_event() {
        let store = InMemoryAuditStore::new(10);
        let event = semantic_event("external-1");
        let event_id = event.event_id.clone();
        let mut joins = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let event = event.clone();
            let spawned = std::thread::Builder::new().spawn(move || store.accept_semantic(event));
            assert!(spawned.is_ok());
            if let Ok(join) = spawned {
                joins.push(join);
            }
        }
        for join in joins {
            assert!(join.join().is_ok_and(|accepted| {
                accepted.is_ok_and(|accepted| accepted.event_id == event_id)
            }));
        }
        assert_eq!(store.query(&AuditQuery::default()).total, 1);
    }
    #[test]
    fn semantic_acknowledgement_does_not_claim_durable_storage() {
        let store = InMemoryAuditStore::with_persistence(10, Arc::new(FailingPersistence));
        assert!(
            store
                .accept_semantic(semantic_event("external-1"))
                .is_ok_and(|accepted| accepted.status == "accepted_in_memory")
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while store.health().healthy && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(!store.health().healthy);
        assert!(store.accept_semantic(semantic_event("external-1")).is_ok_and(|accepted| accepted.duplicate && accepted.status == "accepted_in_memory"));
    }

    struct LoadedPersistence(Vec<AuditEvent>);
    impl AuditPersistence for LoadedPersistence {
        fn load(&self) -> Result<Vec<AuditEvent>, String> {
            Ok(self.0.clone())
        }
        fn save(&self, _events: &[AuditEvent]) -> Result<(), String> {
            Ok(())
        }
    }
    #[test]
    fn persisted_source_rebuilds_dedup_after_restart() {
        let mut retained = semantic_event("external-1");
        retained.sequence = 4;
        let previous_id = retained.event_id.clone();
        let store =
            InMemoryAuditStore::with_persistence(10, Arc::new(LoadedPersistence(vec![retained])));
        assert!(
            store
                .accept_semantic(semantic_event("external-1"))
                .is_ok_and(|accepted| accepted.duplicate && accepted.event_id == previous_id)
        );
    }
    #[test]
    fn external_admission_fails_on_poisoned_lock() {
        let store = InMemoryAuditStore::new(10);
        let inner = store.inner.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            if let Ok(_guard) = inner.lock() {
                std::panic::resume_unwind(Box::new("poison audit store"));
            }
        });
        assert!(spawned.is_ok_and(|join| join.join().is_err()));
        assert!(matches!(
            store.accept_semantic(semantic_event("external-1")),
            Err(wanaku_types::semantic_audit::SemanticAdmissionError::Unavailable)
        ));
    }

    #[test]
    fn timestamp_query_uses_inclusive_rfc3339_instants() {
        let mut event = decision_event("tools/call");
        event.timestamp = "2026-09-14T12:00:00Z".to_owned();
        let query = AuditQuery {
            from: Some("2026-09-14T09:00:00-03:00".to_owned()),
            to: Some("2026-09-14T12:00:00.000Z".to_owned()),
            ..AuditQuery::default()
        };

        assert!(matches_query(&event, &query));
    }

    #[test]
    fn evaluator_and_failure_filters_select_evaluator_outcomes() {
        let store = InMemoryAuditStore::new(10);
        for (operation, evaluator, failure) in [
            ("gate-failed", Some("gate"), Some(true)),
            ("gate-passed", Some("gate"), Some(false)),
            ("other-failed", Some("other"), Some(true)),
            ("no-attribute", None, None),
        ] {
            let mut event = decision_event(operation);
            event.evaluator = evaluator.map(str::to_owned);
            if let Some(failure) = failure {
                event
                    .attributes
                    .insert("failure".to_owned(), serde_json::json!(failure));
            }
            store.record(event);
        }
        for (evaluator, failure, expected) in [
            (Some("gate"), Some(true), vec!["gate-failed"]),
            (Some("gate"), None, vec!["gate-passed", "gate-failed"]),
            (None, Some(true), vec!["other-failed", "gate-failed"]),
            (None, Some(false), vec!["gate-passed"]),
        ] {
            let page = store.query(&AuditQuery {
                evaluator: evaluator.map(str::to_owned),
                failure,
                ..AuditQuery::default()
            });
            let operations: Vec<_> = page.events.iter().map(|e| e.operation.as_str()).collect();
            assert_eq!(operations, expected);
        }
    }

    #[test]
    fn retention_and_query_are_bounded() {
        let store = InMemoryAuditStore::new(2);
        for operation in ["one", "two", "three"] {
            store.record(AuditEvent::new(
                AuditCategory::Decision,
                AuditDecision::Allow,
                operation,
                "allowed",
                "Allowed",
            ));
        }
        let page = store.query(&AuditQuery {
            limit: 10,
            ..AuditQuery::default()
        });
        assert_eq!(page.total, 2);
        assert_eq!(page.events[0].operation, "three");
        assert_eq!(page.events[1].sequence, 1);
    }

    struct FailingPersistence;

    impl AuditPersistence for FailingPersistence {
        fn load(&self) -> Result<Vec<AuditEvent>, String> {
            Ok(Vec::new())
        }

        fn save(&self, _events: &[AuditEvent]) -> Result<(), String> {
            Err("write failed: /secret/audit-events.json".to_owned())
        }
    }

    #[derive(Default)]
    struct FailureCount(AtomicU64);

    impl AuditFailureObserver for FailureCount {
        fn record_storage_failure(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn persistence_failure_degrades_health_without_blocking_record() {
        let failures = Arc::new(FailureCount::default());
        let store = InMemoryAuditStore::configured(
            10,
            Some(Arc::new(FailingPersistence)),
            AuditRedactor::default(),
            false,
            Some(failures.clone()),
        );
        store.record(AuditEvent::new(
            AuditCategory::Decision,
            AuditDecision::Block,
            "tools/call",
            "denied",
            "Denied",
        ));
        assert_eq!(store.query(&AuditQuery::default()).total, 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        let health = loop {
            let health = store.health();
            if !health.healthy || Instant::now() >= deadline {
                break health;
            }
            std::thread::yield_now();
        };
        assert!(!health.healthy);
        assert_eq!(health.dropped_events, 1);
        assert_eq!(health.last_error.as_deref(), Some(AUDIT_STORAGE_ERROR));
        assert_eq!(failures.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn final_persistence_failure_is_observed_during_shutdown() {
        let failures = Arc::new(FailureCount::default());
        {
            let store = InMemoryAuditStore::configured(
                10,
                Some(Arc::new(FailingPersistence)),
                AuditRedactor::default(),
                false,
                Some(failures.clone()),
            );
            store.record(decision_event("tools/call"));
        }
        assert_eq!(failures.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn worker_failure_is_observed_without_store_state() {
        let failures = Arc::new(FailureCount::default());
        let observer: Arc<dyn AuditFailureObserver> = failures.clone();
        report_worker_failure(&Weak::new(), Some(&observer), "write failed");
        assert_eq!(failures.0.load(Ordering::Relaxed), 1);
    }

    /// Poisons the store lock from a thread that panics while it holds the lock.
    fn poison_store_lock(inner: Arc<Mutex<StoreState>>) {
        let poisoned = std::thread::Builder::new()
            .spawn(move || {
                let _guard = inner.lock().expect("store lock");
                std::panic::resume_unwind(Box::new("poison audit store lock"));
            })
            .expect("poison thread")
            .join();
        assert!(poisoned.is_err());
    }

    #[test]
    fn poisoned_store_lock_records_event_and_observes_failure() {
        let failures = Arc::new(FailureCount::default());
        let store = InMemoryAuditStore::configured(
            10,
            None,
            AuditRedactor::default(),
            false,
            Some(failures.clone()),
        );
        poison_store_lock(store.inner.clone());

        store.record(AuditEvent::new(
            AuditCategory::Decision,
            AuditDecision::Block,
            "tools/call",
            "denied",
            "Denied",
        ));

        let state = match store.inner.lock() {
            Ok(state) => state,
            Err(error) => error.into_inner(),
        };
        assert_eq!(state.events.len(), 1);
        assert_eq!(state.dropped, 1);
        assert_eq!(state.last_error.as_deref(), Some(AUDIT_STORAGE_ERROR));
        assert_eq!(failures.0.load(Ordering::Relaxed), 1);
    }

    struct BlockingPersistence {
        call_count: AtomicU64,
        snapshots: Mutex<Vec<Vec<AuditEvent>>>,
        first_entered: Sender<()>,
        release_first: Mutex<Receiver<()>>,
    }

    impl AuditPersistence for BlockingPersistence {
        fn load(&self) -> Result<Vec<AuditEvent>, String> {
            Ok(Vec::new())
        }

        fn save(&self, events: &[AuditEvent]) -> Result<(), String> {
            let call = self.call_count.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                self.first_entered.send(()).map_err(|e| e.to_string())?;
                self.release_first
                    .lock()
                    .map_err(|e| e.to_string())?
                    .recv()
                    .map_err(|e| e.to_string())?;
            }
            self.snapshots
                .lock()
                .map_err(|e| e.to_string())?
                .push(events.to_vec());
            Ok(())
        }
    }

    /// Records the two operations from two threads that start at the same time.
    fn record_concurrently(store: &InMemoryAuditStore, operations: [&'static str; 2]) {
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let threads = operations.map(|operation| {
            let store = store.clone();
            let barrier = barrier.clone();
            std::thread::Builder::new()
                .spawn(move || {
                    barrier.wait();
                    store.record(decision_event(operation));
                })
                .expect("record thread")
        });
        barrier.wait();
        for thread in threads {
            assert!(thread.join().is_ok());
        }
    }

    #[test]
    fn persistence_coalesces_concurrent_and_stale_generations() {
        let (first_entered_tx, first_entered_rx) = channel();
        let (release_first_tx, release_first_rx) = channel();
        let persistence = Arc::new(BlockingPersistence {
            call_count: AtomicU64::new(0),
            snapshots: Mutex::new(Vec::new()),
            first_entered: first_entered_tx,
            release_first: Mutex::new(release_first_rx),
        });
        let store = InMemoryAuditStore::with_persistence(10, persistence.clone());
        store.record(decision_event("first"));
        assert!(
            first_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .is_ok()
        );

        record_concurrently(&store, ["second", "third"]);
        if let Some(worker) = &store.persistence_worker {
            assert!(worker.enqueue(1).is_ok());
        }
        assert!(release_first_tx.send(()).is_ok());
        drop(store);

        let snapshots = persistence.snapshots.lock().expect("snapshot lock");
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].len(), 1);
        assert_eq!(snapshots[1].len(), 3);
        assert_eq!(snapshots[1][0].sequence, 0);
        assert_eq!(snapshots[1][2].sequence, 2);
    }

    #[test]
    fn poisoned_health_does_not_expose_lock_details() {
        let store = InMemoryAuditStore::new(10);
        let inner = store.inner.clone();
        let poisoned = std::thread::Builder::new()
            .spawn(move || {
                let _guard = inner.lock().expect("store lock");
                std::panic::resume_unwind(Box::new("poison audit store"));
            })
            .expect("poison thread")
            .join();
        assert!(poisoned.is_err());

        let health = store.health();
        assert!(!health.healthy);
        assert_eq!(health.last_error.as_deref(), Some(AUDIT_STORAGE_ERROR));
    }

    #[test]
    fn store_redacts_captured_payload_before_retention() {
        let store = InMemoryAuditStore::configured(10, None, AuditRedactor::default(), true, None);
        let mut event = AuditEvent::new(
            AuditCategory::Decision,
            AuditDecision::Allow,
            "tools/call",
            "allowed",
            "Allowed",
        );
        event.payload = Some(serde_json::json!({"arguments":{"api_key":"secret"}}));
        store.record(event);
        let page = store.query(&AuditQuery::default());
        assert_eq!(
            page.events[0]
                .payload
                .as_ref()
                .and_then(|value| value.pointer("/arguments/api_key")),
            Some(&Value::String("[REDACTED]".to_owned()))
        );
    }

    #[test]
    fn store_redacts_external_event_strings_before_retention() {
        let store = InMemoryAuditStore::configured(10, None, AuditRedactor::default(), true, None);
        let mut event = AuditEvent::new(
            AuditCategory::Decision,
            AuditDecision::Block,
            "tools/call",
            "evaluator_blocked",
            "Bearer evaluator-secret",
        );
        event.target = Some("ghp_target-secret".to_owned());
        event.payload = Some(serde_json::json!({"password":"also-secret"}));
        store.record(event);

        let page = store.query(&AuditQuery::default());
        assert_eq!(page.events[0].explanation, "[REDACTED]");
        assert_eq!(page.events[0].target.as_deref(), Some("[REDACTED]"));
        assert!(
            page.events[0]
                .redaction
                .redacted_fields
                .contains(&"/explanation".to_owned())
        );
        assert!(
            page.events[0]
                .redaction
                .redacted_fields
                .contains(&"/target".to_owned())
        );
    }
}
