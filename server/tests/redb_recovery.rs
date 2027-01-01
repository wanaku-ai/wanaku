//! Exercise recovery without running the database destructor in the writer.
use std::error::Error;
use std::path::PathBuf;
use std::process::Command;

use wanaku_infra::redb_persistence::{DATABASE_FILE, RedbRegistryPersistence, RedbStore};
use wanaku_types::persistence::{PersistenceBackend, RegistrySnapshot};

#[test]
fn recover_after_abrupt_exit() -> Result<(), Box<dyn Error>> {
    const CHILD_DIRECTORY: &str = "WANAKU_TEST_REDB_RECOVERY_DIRECTORY";
    const COMMITTED: i32 = 73;
    if let Some(directory) = std::env::var_os(CHILD_DIRECTORY) {
        let store = RedbStore::open(PathBuf::from(directory).join(DATABASE_FILE))?;
        let registry = RedbRegistryPersistence::new(store);
        let records: RegistrySnapshot = serde_json::from_str(
            r#"{"namespaces":[{"name":"blue"}],"forwards":[{"name":"demo","namespace":"blue","address":"https://example.org"}]}"#,
        )?;
        registry.save(&records)?;
        // Skip all Rust drop handlers, including redb's clean shutdown.
        std::process::exit(COMMITTED);
    }
    let directory = tempfile::tempdir()?;
    let status = Command::new(std::env::current_exe()?)
        .args(["--exact", "recover_after_abrupt_exit"])
        .env(CHILD_DIRECTORY, directory.path())
        .status()?;
    assert_eq!(status.code(), Some(COMMITTED));
    let store = RedbStore::open(directory.path().join(DATABASE_FILE))?;
    let records = RedbRegistryPersistence::new(store).load()?;
    assert_eq!(records.namespaces.len(), 1);
    assert_eq!(records.namespaces[0].name, "blue");
    assert_eq!(records.forwards.len(), 1);
    assert_eq!(records.forwards[0].namespace.as_deref(), Some("blue"));
    Ok(())
}

// Isolate the process-wide startup environment and the open database lock.
#[test]
fn configured_registry_backend() -> Result<(), Box<dyn Error>> {
    const CHILD: &str = "WANAKU_TEST_BACKEND_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return write_namespace();
    }
    for backend in [None, Some("file"), Some("redb"), Some("none")] {
        let directory = tempfile::tempdir()?;
        let mut child = Command::new(std::env::current_exe()?);
        child
            .args(["--exact", "configured_registry_backend"])
            .env(CHILD, "1")
            .env("WANAKU_PERSIST_PATH", directory.path())
            .env_remove("WANAKU_PERSIST_BACKEND");
        if let Some(name) = backend {
            child.env("WANAKU_PERSIST_BACKEND", name);
        }
        assert!(child.status()?.success());
        let json = directory.path().join("registry.json");
        let database = directory.path().join(DATABASE_FILE);
        assert_eq!(json.exists(), matches!(backend, None | Some("file")));
        assert_eq!(database.exists(), backend == Some("redb"));
        let records = match backend {
            Some("none") => continue,
            Some("redb") => RedbRegistryPersistence::new(RedbStore::open(database)?).load()?,
            _ => wanaku_infra::persistence::FilePersistence::new(json).load()?,
        };
        assert!(records.namespaces.iter().any(|entry| entry.name == "blue"));
    }
    Ok(())
}

fn write_namespace() -> Result<(), Box<dyn Error>> {
    use std::sync::Arc;
    use std::time::Duration;
    use wanaku_infra::credentials::CredentialBroker;
    use wanaku_server::app::{App, AppPersistence, AppResources, AppSettings};
    use wanaku_types::credentials::ResolverRegistry;
    use wanaku_types::registry::NamespaceRegistry;

    let app = App::build(
        &AppSettings {
            pipeline: &wanaku_server::load_config(None)?,
            wanaku_config: None,
            governance: Default::default(),
            identity: None,
            plugins_dir: None,
        },
        AppResources {
            persistence: AppPersistence::from_config()?,
            broker: Arc::new(CredentialBroker::new(ResolverRegistry::new())),
        },
    )?;
    app.registry
        .register_namespace(serde_json::from_str(r#"{"name":"blue"}"#)?);
    assert!(app.registry.get_namespace("blue").is_some());
    app.registry.flush_persistence(Duration::from_secs(5))?;
    Ok(())
}
