import { Button, InlineLoading, InlineNotification, Modal, TextInput } from '@carbon/react';
import React, { useEffect, useState } from 'react';
import type { PluginManifest } from '../../plugins/types';
import { usePlugins } from '../../hooks/api/use-plugins';

interface PluginConfigModalProps {
  plugin: PluginManifest;
  onSave: (pluginId: string, services: Record<string, { target: string }>) => Promise<void>;
  onRequestClose: () => void;
  isSaving?: boolean;
  errorMessage?: string | null;
}

type LoadState = 'loading' | 'ready' | 'error';

const INVALID_URL_TEXT = 'Must be a valid HTTP or HTTPS address, e.g. http://localhost:8080';

function isHttpUrlValid(url: string): boolean {
  try {
    return /^https?:\/\//.test(url) && new URL(url).hostname !== '';
  } catch {
    return false;
  }
}

function isTargetInvalid(target: string): boolean {
  const trimmed = target.trim();
  return trimmed !== '' && !isHttpUrlValid(trimmed);
}

export const PluginConfigModal: React.FC<PluginConfigModalProps> = ({
  plugin,
  onSave,
  onRequestClose,
  isSaving = false,
  errorMessage,
}) => {
  const { getPluginConfig } = usePlugins();
  const serviceRequirements = plugin.requires?.services || [];
  const [serviceTargets, setServiceTargets] = useState<Record<string, string>>({});
  const [configuredServiceIds, setConfiguredServiceIds] = useState<string[]>([]);
  const [loadState, setLoadState] = useState<LoadState>('loading');
  const [loadError, setLoadError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);

  useEffect(() => {
    let cancelled = false;
    setLoadState('loading');
    setLoadError(null);
    void getPluginConfig(plugin.id)
      .then((response) => {
        if (cancelled) return;
        if (response.status !== 200) {
          throw new Error('Failed to load plugin configuration');
        }
        // Use a null prototype so service IDs like "__proto__" stay own properties.
        const targets = Object.create(null) as Record<string, string>;
        for (const [svcId, svc] of Object.entries(response.data?.services ?? {})) {
          targets[svcId] = svc.target;
        }
        setServiceTargets(targets);
        setConfiguredServiceIds(Object.keys(targets).sort());
        setLoadState('ready');
      })
      .catch((error: unknown) => {
        if (cancelled) return;
        setServiceTargets({});
        setConfiguredServiceIds([]);
        setLoadError(
          error instanceof Error ? error.message : 'Failed to load plugin configuration',
        );
        setLoadState('error');
      });
    return () => {
      cancelled = true;
    };
  }, [plugin.id, getPluginConfig, reloadKey]);

  const requiredServiceIds = new Set(serviceRequirements.map((svc) => svc.id));
  const serviceRows = [
    ...serviceRequirements.map((svc) => ({
      id: svc.id,
      label: `Service: ${svc.id} (v${svc.version})`,
    })),
    ...configuredServiceIds
      .filter((id) => !requiredServiceIds.has(id))
      .map((id) => ({ id, label: `Service: ${id}` })),
  ];

  const handleTargetChange = (serviceId: string, value: string) => {
    setServiceTargets((prev) => {
      const next = Object.create(null) as Record<string, string>;
      Object.assign(next, prev);
      next[serviceId] = value;
      return next;
    });
  };

  const hasInvalidTarget = Object.values(serviceTargets).some(isTargetInvalid);
  const canSubmit = loadState === 'ready' && !isSaving && !hasInvalidTarget;

  const handleSubmit = async () => {
    if (!canSubmit) {
      return;
    }
    const formatted = Object.create(null) as Record<string, { target: string }>;
    for (const [svcId, target] of Object.entries(serviceTargets)) {
      if (target.trim()) {
        formatted[svcId] = { target: target.trim() };
      }
    }
    await onSave(plugin.id, formatted);
  };

  return (
    <Modal
      open
      modalHeading={`Configure Services: ${plugin.name}`}
      primaryButtonText={isSaving ? 'Saving...' : 'Save Configuration'}
      primaryButtonDisabled={!canSubmit}
      secondaryButtonText="Cancel"
      onRequestSubmit={handleSubmit}
      onRequestClose={onRequestClose}
    >
      {errorMessage && (
        <InlineNotification
          kind="error"
          title="Failed to save configuration"
          subtitle={errorMessage}
          hideCloseButton
        />
      )}
      <div className="stack-vertical">
        <p style={{ marginBottom: '0.5rem' }}>
          Configure target URLs for backend services required by this plugin:
        </p>
        {loadState === 'loading' && (
          <InlineLoading description="Loading current configuration..." />
        )}
        {loadState === 'error' && (
          <>
            <InlineNotification
              kind="error"
              title="Failed to load current configuration"
              subtitle={loadError ?? 'The current plugin configuration is unavailable.'}
              hideCloseButton
            />
            <Button kind="tertiary" size="sm" onClick={() => setReloadKey((key) => key + 1)}>
              Retry
            </Button>
          </>
        )}
        {loadState === 'ready' &&
          (serviceRows.length === 0 ? (
            <p style={{ fontStyle: 'italic', color: 'var(--cds-text-secondary, #525252)' }}>
              This plugin has no required or configured services.
            </p>
          ) : (
            serviceRows.map((svc) => (
              <TextInput
                key={svc.id}
                id={`service-target-${svc.id}`}
                labelText={svc.label}
                placeholder="e.g. http://localhost:8080"
                value={serviceTargets[svc.id] || ''}
                invalid={isTargetInvalid(serviceTargets[svc.id] || '')}
                invalidText={INVALID_URL_TEXT}
                onChange={(e) => handleTargetChange(svc.id, e.target.value)}
              />
            ))
          ))}
      </div>
    </Modal>
  );
};
