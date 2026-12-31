//! Run in isolation. The allocation and Linux I/O counters are process-wide.
use std::alloc::System;
use std::error::Error;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};
use wanaku_feature_audit::persistence::FileAuditPersistence;
use wanaku_infra::audit::InMemoryAuditStore;
use wanaku_infra::persistence::FilePersistence;
use wanaku_infra::redb_persistence::{RedbAuditPersistence, RedbRegistryPersistence, RedbStore};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::audit::{
    AuditCategory, AuditDecision, AuditEvent, AuditPersistence, AuditQuery, AuditStore,
};
use wanaku_types::persistence::{PersistenceBackend, RegistrySnapshot};
use wanaku_types::registry::NamespaceEntry;

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn written() -> Result<u64> {
    let io = std::fs::read_to_string("/proc/self/io")?;
    Ok(io
        .lines()
        .find_map(|line| line.strip_prefix("write_bytes: "))
        .ok_or("missing Linux write counter")?
        .parse()?)
}

fn size(dir: &Path) -> Result<u64> {
    let mut bytes = 0;
    for entry in dir.read_dir()? {
        bytes += entry?.metadata()?.len();
    }
    Ok(bytes)
}

fn measure<T>(dir: &Path, label: &str, count: usize, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let before = size(dir)?;
    let writes = written()?;
    let region = Region::new(ALLOCATOR);
    let start = Instant::now();
    let result = run()?;
    let elapsed = start.elapsed().as_nanos();
    let stats = region.change();
    let volume = written()?.saturating_sub(writes);
    let growth = i128::from(size(dir)?) - i128::from(before);
    println!(
        "{label},{count},{},{},{},{volume},{growth}",
        elapsed / count as u128,
        stats.allocations,
        stats.bytes_allocated
    );
    Ok(result)
}

fn run(backend: &str, count: usize) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let (registry, audit): (Box<dyn PersistenceBackend>, Arc<dyn AuditPersistence>) =
        if backend == "redb" {
            let store = RedbStore::open(path.join("wanaku.redb"))?;
            (
                Box::new(RedbRegistryPersistence::new(store.clone())),
                Arc::new(RedbAuditPersistence::new(store)),
            )
        } else {
            (
                Box::new(FilePersistence::new(path.join("registry.json"))),
                Arc::new(FileAuditPersistence::new(path.join("audit-events.json"))),
            )
        };
    measure_registry(path, backend, count, registry)?;
    measure_ingestion(path, backend, count, &audit)?;
    measure_queries(path, backend, count, audit)
}

fn measure_registry(
    path: &Path,
    backend: &str,
    count: usize,
    registry: Box<dyn PersistenceBackend>,
) -> Result<()> {
    let mut snapshot = RegistrySnapshot::default();
    for i in 0..count {
        snapshot.namespaces.push(NamespaceEntry {
            name: format!("ns-{i}"),
            members: None,
            labels: Default::default(),
            auth_required: None,
            audience: None,
        });
    }
    registry.save(&snapshot)?;
    let runtime = RuntimeRegistry::with_persistence(Arc::from(registry));
    runtime.load_persisted()?;
    measure(path, &format!("{backend},{count},registry"), 32, || {
        for i in 0..32 {
            snapshot.namespaces[0].audience = Some(i.to_string());
            let transaction = runtime.begin_transaction();
            transaction
                .registry()
                .try_register_namespace(snapshot.namespaces[0].clone())?;
            transaction.commit()?;
        }
        Ok(())
    })
}

fn measure_ingestion(
    path: &Path,
    backend: &str,
    count: usize,
    audit: &Arc<dyn AuditPersistence>,
) -> Result<()> {
    measure(path, &format!("{backend},{count},ingest"), count, || {
        let store = InMemoryAuditStore::with_persistence(count, audit.clone());
        for i in 0..count {
            store.record(AuditEvent::new(
                AuditCategory::Routing,
                AuditDecision::Allow,
                format!("op-{}", i % 16),
                "allowed",
                "benchmark",
            ));
        }
        drop(store);
        Ok(())
    })?;
    if audit.load()?.len() != count {
        return Err("audit drain failed".into());
    }
    Ok(())
}

fn measure_queries(
    path: &Path,
    backend: &str,
    count: usize,
    audit: Arc<dyn AuditPersistence>,
) -> Result<()> {
    let store = InMemoryAuditStore::with_persistence(count, audit);
    let query = AuditQuery {
        operation: Some("op-1".to_owned()),
        limit: 20,
        ..Default::default()
    };
    measure(path, &format!("{backend},{count},query"), 200, || {
        for _ in 0..200 {
            black_box(store.query(&query));
        }
        Ok(())
    })
}

fn main() -> Result<()> {
    println!(
        "backend,records,workload,operations,ns_per_op,allocations,allocated_bytes,write_bytes,growth_bytes"
    );
    for count in [128, 1024] {
        for backend in ["file", "redb"] {
            run(backend, count)?;
        }
    }
    Ok(())
}
