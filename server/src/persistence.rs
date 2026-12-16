//! Feature adapters share the database opened by the startup adapter.
use wanaku_feature_action_policy::revision_persistence as policy;
use wanaku_feature_evaluator::revision_persistence as evaluator;
use wanaku_feature_plugins::persistence::{PluginConfigPersistence, PluginsConfigSnapshot};
use wanaku_infra::redb_persistence::{RedbStore, RevisionStream};
use wanaku_types::persistence::PersistenceError;

pub struct GovernanceStore(pub RedbStore);

impl policy::RevisionPersistence for GovernanceStore {
    fn load(&self) -> Result<policy::RevisionsSnapshot, PersistenceError> {
        self.0.load_revisions(RevisionStream::Policy)
    }
    fn save(&self, snapshot: &policy::RevisionsSnapshot) -> Result<(), PersistenceError> {
        self.0.save_revisions(RevisionStream::Policy, snapshot)
    }
}
impl evaluator::RevisionPersistence for GovernanceStore {
    fn load(&self) -> Result<evaluator::RevisionsSnapshot, PersistenceError> {
        self.0.load_revisions(RevisionStream::Evaluator)
    }
    fn save(&self, snapshot: &evaluator::RevisionsSnapshot) -> Result<(), PersistenceError> {
        self.0.save_revisions(RevisionStream::Evaluator, snapshot)
    }
}
impl PluginConfigPersistence for GovernanceStore {
    fn load(&self) -> Result<PluginsConfigSnapshot, PersistenceError> {
        self.0.load_plugins()
    }
    fn save(&self, snapshot: &PluginsConfigSnapshot) -> Result<(), PersistenceError> {
        self.0.save_plugins(snapshot)
    }
}

impl crate::app::AppPersistence {
    /// Resolve all adapters once, before startup overlays or discovery can write.
    pub fn from_config() -> Result<Self, String> {
        use std::sync::Arc;
        use wanaku_infra::redb_persistence::{RedbAuditPersistence, RedbRegistryPersistence};
        let Some(config) = &wanaku_types::config::ENV.persist else {
            return Ok(Self::default());
        };
        let tool_handlers = Some(config.dir.join("tool-handlers.json"));
        let adapters = match RedbStore::from_config().map_err(|error| error.to_string())? {
            Some(store) => {
                let governance = Arc::new(GovernanceStore(store.clone()));
                Self {
                    tool_handlers,
                    registry: Some(Arc::new(RedbRegistryPersistence::new(store.clone()))),
                    audit: Some(Arc::new(RedbAuditPersistence::new(store))),
                    action_policy: Some(governance.clone()),
                    evaluator: Some(governance.clone()),
                    plugins: Some(governance),
                }
            }
            None => Self {
                tool_handlers,
                registry: wanaku_infra::persistence::FilePersistence::from_config(),
                audit: wanaku_feature_audit::persistence::FileAuditPersistence::from_config(),
                action_policy: policy::FileRevisionPersistence::from_config(),
                evaluator: evaluator::FileRevisionPersistence::from_config(),
                plugins:
                    wanaku_feature_plugins::persistence::FilePluginConfigPersistence::from_config(),
            },
        };
        adapters.check_readable()?;
        Ok(adapters)
    }

    fn check_readable(&self) -> Result<(), String> {
        if let Some(backend) = &self.registry {
            backend
                .load()
                .map_err(|error| format!("cannot read registry: {error}"))?;
        }
        if let Some(backend) = &self.audit {
            backend
                .load()
                .map_err(|error| format!("cannot read audit events: {error}"))?;
        }
        if let Some(backend) = &self.action_policy {
            backend
                .load()
                .map_err(|error| format!("cannot read action policy revisions: {error}"))?;
        }
        if let Some(backend) = &self.evaluator {
            backend
                .load()
                .map_err(|error| format!("cannot read evaluator revisions: {error}"))?;
        }
        if let Some(backend) = &self.plugins {
            backend
                .load()
                .map_err(|error| format!("cannot read plugin configuration: {error}"))?;
        }
        Ok(())
    }
}
