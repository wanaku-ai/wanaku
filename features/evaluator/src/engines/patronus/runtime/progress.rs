use std::io::{self, Read};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{PatronusModel, TOKENIZER};
use crate::api::{PatronusInstallProgress, PatronusInstallStage};

/// The current or most recent installation of this process.
pub(super) struct ProgressRecord(Mutex<PatronusInstallProgress>);

impl ProgressRecord {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(PatronusInstallProgress {
            model: None,
            stage: PatronusInstallStage::Idle,
            downloaded_bytes: 0,
            total_bytes: 0,
            model_dir: None,
        }))
    }

    pub(super) fn snapshot(&self) -> PatronusInstallProgress {
        self.lock().clone()
    }

    pub(super) fn set_stage(&self, stage: PatronusInstallStage) {
        self.lock().stage = stage;
    }

    /// Runs `work` as the installation of `model` and records its outcome. A
    /// panic in `work` records a failure, then continues to unwind.
    pub(super) fn track(
        &self,
        model: PatronusModel,
        work: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        *self.lock() = PatronusInstallProgress {
            model: Some(model),
            stage: PatronusInstallStage::Verifying,
            downloaded_bytes: 0,
            total_bytes: (model.spec().graph.size + TOKENIZER.size) as u64,
            model_dir: None,
        };
        let outcome = catch_unwind(AssertUnwindSafe(work));
        {
            let mut progress = self.lock();
            if let Ok(Ok(model_dir)) = &outcome {
                progress.stage = PatronusInstallStage::Succeeded;
                progress.model_dir = Some(model_dir.clone());
            } else {
                progress.stage = PatronusInstallStage::Failed;
            }
        }
        outcome.unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// Adds the bytes that pass through `inner` to the downloaded total.
    pub(super) const fn count<R: Read>(&self, inner: R) -> CountingReader<'_, R> {
        CountingReader {
            inner,
            progress: self,
        }
    }

    fn lock(&self) -> MutexGuard<'_, PatronusInstallProgress> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(super) struct CountingReader<'a, R> {
    inner: R,
    progress: &'a ProgressRecord,
}

impl<R: Read> Read for CountingReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.progress.lock().downloaded_bytes += read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: PatronusModel = PatronusModel::WolfDefender;

    #[test]
    fn records_success_and_resets_for_the_next_installation() {
        let progress = ProgressRecord::new();
        assert_eq!(progress.snapshot().stage, PatronusInstallStage::Idle);

        let result = progress.track(MODEL, || {
            io::copy(&mut progress.count(&b"abc"[..]), &mut io::sink()).unwrap();
            Ok("/models/wolf".into())
        });
        assert_eq!(result.as_deref(), Ok("/models/wolf"));
        let finished = progress.snapshot();
        assert_eq!(finished.stage, PatronusInstallStage::Succeeded);
        assert_eq!(finished.model, Some(MODEL));
        assert_eq!(finished.model_dir.as_deref(), Some("/models/wolf"));
        assert_eq!(finished.downloaded_bytes, 3);
        assert_eq!(finished.total_bytes, 597_503_789);

        let result = progress.track(PatronusModel::TigerGuard, || {
            let started = progress.snapshot();
            assert_eq!(started.model, Some(PatronusModel::TigerGuard));
            assert_eq!(started.downloaded_bytes, 0);
            assert!(started.model_dir.is_none());
            Err("offline".into())
        });
        assert_eq!(result, Err("offline".into()));
        assert_eq!(progress.snapshot().stage, PatronusInstallStage::Failed);
    }

    #[test]
    fn a_panic_records_a_failure() {
        let progress = ProgressRecord::new();
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            progress.track(MODEL, || resume_unwind(Box::new("worker panic")))
        }));
        assert!(panicked.is_err());
        assert_eq!(progress.snapshot().stage, PatronusInstallStage::Failed);
    }
}
