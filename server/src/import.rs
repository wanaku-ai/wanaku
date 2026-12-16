//! Offline import. Only a complete, closed database gets the production name.

use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use clap::Parser;
use serde::de::DeserializeOwned;
use wanaku_feature_action_policy::revision::ActionPolicyRevision;
use wanaku_feature_action_policy::revision_persistence::RevisionPersistence as PolicyPersistence;
use wanaku_feature_evaluator::revision::Revision;
use wanaku_feature_evaluator::revision_persistence::RevisionPersistence as EvaluatorPersistence;
use wanaku_feature_plugins::persistence::{PluginConfigPersistence, PluginsConfigSnapshot};
use wanaku_infra::redb_persistence::{
    DATABASE_FILE, RedbAuditPersistence, RedbRegistryPersistence, RedbStore,
};
use wanaku_server::persistence::GovernanceStore;
use wanaku_types::audit::{AUDIT_SCHEMA_VERSION, AuditEvent, AuditPersistence};
use wanaku_types::persistence::{PersistenceBackend, RegistrySnapshot};
use wanaku_types::revision::{ActivationStatus, RevisionRecord, RevisionSnapshot};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(about = "Import JSON into a new wanaku.redb while Wanaku is stopped")]
struct Args {
    /// Existing Wanaku persistence directory
    directory: PathBuf,
    /// Offline redb database with registry and audit records only
    #[arg(long)]
    base_database: Option<PathBuf>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    import(&args.directory, args.base_database.as_deref())
}

fn read<T: DeserializeOwned + Default>(directory: &Path, name: &str) -> Result<T> {
    let data = match fs::read(directory.join(name)) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(error.into()),
    };
    let mut decoder = serde_json::Deserializer::from_slice(&data);
    let mut unknown = false;
    let value = serde_ignored::deserialize(&mut decoder, |_| unknown = true).map_err(|error| {
        format!(
            "invalid {name} at line {}, column {}",
            error.line(),
            error.column()
        )
    })?;
    decoder.end()?;
    if unknown {
        return Err(format!("unsupported fields in {name}").into());
    }
    Ok(value)
}

fn validate_history<R: RevisionRecord>(history: &RevisionSnapshot<R>) -> Result<()> {
    let mut previous = 0;
    let mut active = None;
    for revision in &history.revisions {
        let metadata = revision.metadata();
        if metadata.id <= previous
            || metadata.id >= history.next_id
            || (metadata.status == ActivationStatus::Active)
                != (Some(metadata.id) == history.active_id)
        {
            return Err("inconsistent revision history".into());
        }
        previous = metadata.id;
        if metadata.status == ActivationStatus::Active {
            active = Some(metadata.id);
        }
    }
    if history.active_id != active {
        return Err("active revision is missing".into());
    }
    Ok(())
}

fn validate_events(events: &[AuditEvent]) -> Result<()> {
    let mut previous = None;
    let mut ids = HashSet::new();
    let mut sources = HashSet::new();
    for event in events {
        if event.schema_version != AUDIT_SCHEMA_VERSION
            || event.event_id.is_empty()
            || !ids.insert(&event.event_id)
            || event.sequence == u64::MAX
            || previous.is_some_and(|sequence| sequence >= event.sequence)
            || event
                .source
                .as_ref()
                .is_some_and(|source| !sources.insert((&source.instance_id, &source.event_id)))
        {
            return Err("invalid or duplicate audit event".into());
        }
        previous = Some(event.sequence);
    }
    Ok(())
}

const fn registry_count(snapshot: &RegistrySnapshot) -> usize {
    snapshot.agents.len()
        + snapshot.tools.len()
        + snapshot.resources.len()
        + snapshot.prompts.len()
        + snapshot.forwards.len()
        + snapshot.namespaces.len()
        + snapshot.bindings.len()
}

fn prepare_registry(registry: &mut RegistrySnapshot) -> Result<()> {
    for binding in &mut registry.bindings {
        binding.normalize_and_validate()?;
    }
    registry
        .tools
        .retain(|entry| entry.forward_id.is_none() || !entry.enabled);
    registry
        .resources
        .retain(|entry| entry.forward_id.is_none() || !entry.enabled);
    registry
        .prompts
        .retain(|entry| entry.forward_id.is_none() || !entry.enabled);
    for forward in &mut registry.forwards {
        for (purpose, id) in &forward.credential_bindings {
            // A missing binding can be supplied by startup YAML.
            if registry.bindings.iter().any(|binding| {
                binding.id == *id
                    && (binding.forward_id != forward.name
                        || !binding.allowed_purposes.contains(purpose))
            }) {
                return Err("inconsistent forward credential binding".into());
            }
        }
        forward.available = false;
        forward.is_static = false;
    }
    Ok(())
}

fn copy_base(
    source: &Path,
    temp: &mut tempfile::NamedTempFile,
) -> Result<(RegistrySnapshot, Vec<AuditEvent>)> {
    let mut file = fs::File::open(source)?;
    if !file.metadata()?.is_file() || std::io::copy(&mut file, temp)? == 0 {
        return Err("expected a nonempty base database".into());
    }
    let store = RedbStore::open(temp.path())?;
    let governance = GovernanceStore(store.clone());
    let policy = PolicyPersistence::load(&governance)?;
    let evaluators = EvaluatorPersistence::load(&governance)?;
    if !policy.revisions.is_empty()
        || policy.next_id != 0
        || !evaluators.revisions.is_empty()
        || evaluators.next_id != 0
        || !PluginConfigPersistence::load(&governance)?.is_empty()
    {
        return Err("base database already contains governance records".into());
    }
    Ok((
        RedbRegistryPersistence::new(store.clone()).load()?,
        RedbAuditPersistence::new(store).load()?,
    ))
}

fn import(directory: &Path, base: Option<&Path>) -> Result<()> {
    let destination = directory.join(DATABASE_FILE);
    if destination.try_exists()? {
        return Err("wanaku.redb already exists; no records imported".into());
    }
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    let (mut registry, events) = read_inventory(directory, base, &mut temp)?;
    prepare_registry(&mut registry)?;
    validate_events(&events)?;
    write_database(directory, temp.path(), &registry, &events)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(destination)?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

fn read_inventory(
    directory: &Path,
    base: Option<&Path>,
    temp: &mut tempfile::NamedTempFile,
) -> Result<(RegistrySnapshot, Vec<AuditEvent>)> {
    match base {
        Some(source) => {
            if directory.join("registry.json").try_exists()?
                || directory.join("audit-events.json").try_exists()?
            {
                return Err("base database conflicts with registry or audit JSON".into());
            }
            copy_base(source, temp)
        }
        None => Ok((
            read(directory, "registry.json")?,
            read(directory, "audit-events.json")?,
        )),
    }
}

fn validate_plugins(plugins: &PluginsConfigSnapshot) -> Result<()> {
    if plugins.iter().any(|(plugin, services)| {
        plugin.trim().is_empty()
            || services.iter().any(|(service, target)| {
                service.trim().is_empty() || target.target.trim().is_empty()
            })
    }) {
        return Err("invalid plugin service target".into());
    }
    Ok(())
}

fn write_database(
    directory: &Path,
    path: &Path,
    registry: &RegistrySnapshot,
    events: &[AuditEvent],
) -> Result<()> {
    let policy: RevisionSnapshot<ActionPolicyRevision> =
        read(directory, "action-policy-revisions.json")?;
    let evaluators: RevisionSnapshot<Revision> = read(directory, "evaluator-revisions.json")?;
    let plugins: PluginsConfigSnapshot = read(directory, "plugins-config.json")?;
    if registry_count(registry) == 0
        && events.is_empty()
        && policy.revisions.is_empty()
        && evaluators.revisions.is_empty()
        && plugins.is_empty()
    {
        return Err("no records to import".into());
    }
    validate_history(&policy)?;
    validate_history(&evaluators)?;
    validate_plugins(&plugins)?;
    let store = RedbStore::open(path)?;
    let records = RedbRegistryPersistence::new(store.clone());
    records.save(registry)?;
    // Run the production agent and namespace graph checks before publication.
    records.load()?;
    RedbAuditPersistence::new(store.clone()).save(events)?;
    let governance = GovernanceStore(store);
    PolicyPersistence::save(&governance, &policy)?;
    EvaluatorPersistence::save(&governance, &evaluators)?;
    PluginConfigPersistence::save(&governance, &plugins)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_preserves_source_and_refuses_replacement() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("registry.json");
        let data = r#"{"forwards":[{"name":"demo","address":"https://example.org"}],
            "prompts":[{"name":"transient","forwardId":"demo"},
                {"name":"override","forwardId":"demo","enabled":false}]}"#;
        fs::write(&source, data)?;
        import(directory.path(), None)?;
        assert_eq!(fs::read_to_string(source)?, data);
        assert!(import(directory.path(), None).is_err());
        let store = RedbStore::open(directory.path().join(DATABASE_FILE))?;
        let snapshot = RedbRegistryPersistence::new(store).load()?;
        assert_eq!(snapshot.forwards.len(), 1);
        assert!(!snapshot.forwards[0].available);
        assert_eq!(snapshot.prompts.len(), 1);
        assert_eq!(snapshot.prompts[0].name, "override");
        Ok(())
    }

    fn write_event(path: &Path) -> Result<AuditEvent> {
        use wanaku_types::audit::{AuditCategory, AuditDecision};

        let event = AuditEvent::new(
            AuditCategory::Decision,
            AuditDecision::Allow,
            "op",
            "ok",
            "allowed",
        );
        fs::write(
            path.join("audit-events.json"),
            serde_json::to_vec(&[&event])?,
        )?;
        Ok(event)
    }

    #[test]
    fn import_restores_events_plugin_overrides_and_revision_cursor() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path();
        let event = write_event(path)?;
        fs::write(
            path.join("plugins-config.json"),
            r#"{"demo":{"server":{"target":"demo-target"}}}"#,
        )?;
        fs::write(
            path.join("evaluator-revisions.json"),
            r#"{"revisions":[{"metadata":{"id":3,"created_at":"2026-01-01T00:00:00Z","status":"active","checksum":"abc","origin":"api"},"evaluators":[]}],"active_id":3,"next_id":4}"#,
        )?;
        import(path, None)?;
        let store = RedbStore::open(path.join(DATABASE_FILE))?;
        let events = RedbAuditPersistence::new(store.clone()).load()?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, event.event_id);
        let governance = GovernanceStore(store);
        let plugins = PluginConfigPersistence::load(&governance)?;
        assert_eq!(plugins["demo"]["server"].target, "demo-target");
        let history = EvaluatorPersistence::load(&governance)?;
        assert_eq!(history.active_id, Some(3));
        assert_eq!(history.next_id, 4);
        Ok(())
    }

    #[test]
    fn upgrade_preserves_the_base_and_rejects_conflicting_sources() -> Result<()> {
        let backup = tempfile::tempdir()?;
        let base = backup.path().join(DATABASE_FILE);
        let records = RedbRegistryPersistence::new(RedbStore::open(&base)?);
        records.save(&serde_json::from_str(r#"{"prompts":[{"name":"legacy"}]}"#)?)?;
        drop(records);
        let original = fs::read(&base)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path();
        fs::write(
            path.join("plugins-config.json"),
            r#"{"demo":{"server":{"target":"demo-target"}}}"#,
        )?;
        fs::write(path.join("registry.json"), "{}")?;
        assert!(import(path, Some(&base)).is_err());
        fs::remove_file(path.join("registry.json"))?;
        import(path, Some(&base))?;
        assert_eq!(original, fs::read(&base)?);
        let upgraded = path.join(DATABASE_FILE);
        let records = RedbRegistryPersistence::new(RedbStore::open(&upgraded)?);
        assert_eq!(records.load()?.prompts[0].name, "legacy");
        drop(records);
        let retry = tempfile::tempdir()?;
        assert!(import(retry.path(), Some(&upgraded)).is_err());
        assert!(!retry.path().join(DATABASE_FILE).exists());
        Ok(())
    }

    #[test]
    fn invalid_sources_never_publish_a_database() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("registry.json");
        for data in [
            "{",
            r#"{"future":1}"#,
            r#"{"forwards":[{"name":"a","address":"a"},{"name":"a","address":"b"}]}"#,
        ] {
            fs::write(&source, data)?;
            assert!(import(directory.path(), None).is_err());
            assert!(!directory.path().join(DATABASE_FILE).exists());
        }
        fs::write(&source, r#"{"forwards":[{"name":"a","address":"a"}]}"#)?;
        fs::write(
            directory.path().join("evaluator-revisions.json"),
            r#"{"active_id":1}"#,
        )?;
        assert!(import(directory.path(), None).is_err());
        assert!(!directory.path().join(DATABASE_FILE).exists());
        Ok(())
    }
}
