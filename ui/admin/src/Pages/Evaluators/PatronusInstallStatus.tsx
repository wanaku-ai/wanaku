import { InlineNotification, ProgressBar } from '@carbon/react';
import type { PatronusInstallProgress, PatronusInstallStage } from '../../models';
import type { InstallState } from './use-patronus-install';

const STAGE_LABELS: Partial<Record<PatronusInstallStage, string>> = {
  downloading_model: 'Downloading the model',
  downloading_tokenizer: 'Downloading the tokenizer',
  verifying: 'Verifying the files',
};

const megabytes = (bytes: number) => `${Math.round(bytes / 1_000_000)} MB`;

const InstallProgressBar = ({ progress }: { progress?: PatronusInstallProgress }) => {
  const label = (progress && STAGE_LABELS[progress.stage]) ?? 'Starting the installation';
  // The router downloads nothing when it only verifies installed files.
  if (!progress || (progress.stage === 'verifying' && progress.downloaded_bytes === 0)) {
    return <ProgressBar label={label} />;
  }
  return (
    <ProgressBar
      label={label}
      value={progress.downloaded_bytes}
      max={progress.total_bytes}
      helperText={`${megabytes(progress.downloaded_bytes)} of ${megabytes(progress.total_bytes)}`}
    />
  );
};

export const PatronusInstallStatus = ({ state }: { state?: InstallState }) => {
  switch (state?.status) {
    case 'installing':
      return <InstallProgressBar progress={state.progress} />;
    case 'installed':
      return (
        <InlineNotification
          kind="success"
          title="Model installed"
          subtitle={state.modelDir}
          hideCloseButton
        />
      );
    case 'failed':
      return (
        <InlineNotification
          kind="error"
          title="Model installation failed"
          subtitle={state.error}
          hideCloseButton
        />
      );
    default:
      return null;
  }
};
