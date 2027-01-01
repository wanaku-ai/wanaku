use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http::{Response, StatusCode};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, SemaphorePermit};
use wanaku_types::http_response::{json_err, json_ok};

use super::progress::ProgressRecord;
use super::{Artifact, ModelSpec, PatronusModel, TOKENIZER};
use crate::api::{PatronusDownloads, PatronusInstallResponse, PatronusInstallStage};
use crate::routes::PatronusRoute;

static INSTALL_SLOT: Semaphore = Semaphore::const_new(1);
static PROGRESS: ProgressRecord = ProgressRecord::new();

pub(crate) async fn dispatch(
    route: PatronusRoute,
    downloads: &AtomicBool,
    body: &str,
) -> Response<Vec<u8>> {
    match route {
        PatronusRoute::GetDownloads => settings(downloads),
        PatronusRoute::UpdateDownloads => update(downloads, body),
        PatronusRoute::InstallModel(model) => handle(model, downloads).await,
        PatronusRoute::InstallProgress => no_store(&PROGRESS.snapshot()),
    }
}

pub(crate) fn settings(downloads: &AtomicBool) -> Response<Vec<u8>> {
    no_store(&PatronusDownloads {
        enabled: downloads.load(Ordering::Relaxed),
    })
}

pub(crate) fn update(downloads: &AtomicBool, body: &str) -> Response<Vec<u8>> {
    let Ok(policy) = serde_json::from_str::<PatronusDownloads>(body) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected a boolean enabled setting",
        );
    };
    downloads.store(policy.enabled, Ordering::SeqCst);
    no_store(&policy)
}

fn no_store(data: &impl serde::Serialize) -> Response<Vec<u8>> {
    let mut response = json_ok(&serde_json::json!(data));
    response.headers_mut().insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    response
}

fn downloads_disabled() -> Response<Vec<u8>> {
    json_err(
        StatusCode::FORBIDDEN,
        "Patronus downloads are disabled on this router",
    )
}

pub(crate) async fn handle(model: PatronusModel, downloads: &AtomicBool) -> Response<Vec<u8>> {
    if !downloads.load(Ordering::SeqCst) {
        return downloads_disabled();
    }
    let Ok(permit) = INSTALL_SLOT.try_acquire() else {
        return json_err(
            StatusCode::CONFLICT,
            "a Patronus installation is already running",
        );
    };
    run_install(model, downloads, permit).await
}

async fn run_install(
    model: PatronusModel,
    downloads: &AtomicBool,
    permit: SemaphorePermit<'static>,
) -> Response<Vec<u8>> {
    // The check with the slot held is the admission point.
    if !downloads.load(Ordering::SeqCst) {
        return downloads_disabled();
    }
    match tokio::task::spawn_blocking(move || {
        // An HTTP disconnect must not admit a second worker.
        let _permit = permit;
        PROGRESS.track(model, || install(model, &PROGRESS))
    })
    .await
    {
        Ok(Ok(model_dir)) => json_ok(&serde_json::json!(PatronusInstallResponse { model_dir })),
        Ok(Err(error)) => {
            tracing::warn!(?model, %error, "Patronus installation failed");
            json_err(
                StatusCode::BAD_GATEWAY,
                "Patronus installation failed. Check the router logs.",
            )
        }
        Err(error) => {
            tracing::error!(%error, "Patronus installation worker failed");
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Patronus installation worker failed",
            )
        }
    }
}

fn install(model: PatronusModel, progress: &ProgressRecord) -> Result<String, String> {
    let root = std::env::var_os("WANAKU_PATRONUS_MODEL_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            wanaku_types::config::ENV
                .persist
                .as_ref()
                .map(|p| p.dir.join("patronus"))
        })
        .ok_or("set WANAKU_PATRONUS_MODEL_DIR when persistence is disabled")?;
    let spec = model.spec();
    let client = Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|error| error.to_string())?;
    let path = install_pair(
        &root,
        &spec,
        [&spec.graph, &TOKENIZER],
        progress,
        |artifact, destination| {
            let body = download(&client, &spec, artifact)?;
            save(progress.count(body), artifact, destination)
        },
    )?;
    path.into_os_string()
        .into_string()
        .map_err(|_| "Patronus model directory must be UTF-8".into())
}

fn install_pair(
    root: &Path,
    spec: &ModelSpec,
    artifacts: [&Artifact; 2],
    progress: &ProgressRecord,
    mut fetch: impl FnMut(&Artifact, &Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    fs::create_dir_all(root).map_err(|error| error.to_string())?;
    let root = root.canonicalize().map_err(|error| error.to_string())?;
    let destination = root.join(format!("{}-{}", spec.name, spec.revision));
    if destination
        .try_exists()
        .map_err(|error| error.to_string())?
    {
        for artifact in artifacts {
            verify(&destination, artifact)?;
        }
        return Ok(destination);
    }

    let staging = tempfile::Builder::new()
        .prefix(".patronus-")
        .tempdir_in(&root)
        .map_err(|error| error.to_string())?;
    let stages = [
        PatronusInstallStage::DownloadingModel,
        PatronusInstallStage::DownloadingTokenizer,
    ];
    for (artifact, stage) in artifacts.into_iter().zip(stages) {
        progress.set_stage(stage);
        fetch(artifact, staging.path())?;
        progress.set_stage(PatronusInstallStage::Verifying);
        verify(staging.path(), artifact)?;
    }
    fs::rename(staging.path(), &destination).map_err(|error| error.to_string())?;
    Ok(destination)
}

fn download(
    client: &Client,
    spec: &ModelSpec,
    artifact: &Artifact,
) -> Result<reqwest::blocking::Response, String> {
    let url = format!(
        "https://huggingface.co/patronus-studio/{}/resolve/{}/{}",
        spec.repository, spec.revision, artifact.remote_path
    );
    client
        .get(url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("download {}: {}", artifact.name, error.without_url()))
}

fn save(body: impl Read, artifact: &Artifact, directory: &Path) -> Result<(), String> {
    let mut file = File::create(directory.join(artifact.name)).map_err(|e| e.to_string())?;
    io::copy(&mut body.take(artifact.size as u64 + 1), &mut file)
        .map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())
}

fn verify(directory: &Path, artifact: &Artifact) -> Result<(), String> {
    let path = directory.join(artifact.name);
    let metadata = fs::metadata(&path).map_err(|error| error.to_string())?;
    let mismatch = || format!("Patronus artifact identity mismatch: {}", artifact.name);
    let size = artifact.size as u64;
    if !metadata.is_file() || metadata.len() != size {
        return Err(mismatch());
    }
    let file = File::open(path).map_err(|error| error.to_string())?;
    let (copied, digest) = sha256(file.take(size + 1)).map_err(|error| error.to_string())?;
    if copied != size || digest != artifact.digest {
        return Err(mismatch());
    }
    Ok(())
}

fn sha256(mut reader: impl Read) -> io::Result<(u64, String)> {
    let mut digest = Sha256::new();
    let mut buffer = [0; 8192];
    let mut copied = 0;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok((copied, hex::encode(digest.finalize())));
        }
        digest.update(&buffer[..read]);
        copied += read as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRAPH: Artifact = Artifact {
        name: "model.onnx",
        remote_path: "unused",
        size: 3,
        digest: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    };
    const TEST_TOKENIZER: Artifact = Artifact {
        name: "tokenizer.json",
        ..GRAPH
    };

    #[tokio::test]
    async fn disable_before_slot_acquisition_rejects_install() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let downloads = AtomicBool::new(true);
        assert!(downloads.load(Ordering::SeqCst));
        assert_eq!(
            update(&downloads, r#"{"enabled":false}"#).status(),
            StatusCode::OK
        );

        let permit = SLOT.try_acquire().unwrap();
        let response = run_install(PatronusModel::WolfDefender, &downloads, permit).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(SLOT.available_permits(), 1);
    }

    fn install_test_pair(
        root: &Path,
        progress: &ProgressRecord,
        fetch: impl FnMut(&Artifact, &Path) -> Result<(), String>,
    ) -> Result<PathBuf, String> {
        let spec = PatronusModel::WolfDefender.spec();
        install_pair(root, &spec, [&GRAPH, &TEST_TOKENIZER], progress, fetch)
    }

    #[test]
    fn publishes_both_verified_files_and_reuses_installation() {
        let root = tempfile::tempdir().unwrap();
        let progress = ProgressRecord::new();
        let no_download = |_: &Artifact, _: &Path| Err("unexpected download".into());
        let destination = install_test_pair(root.path(), &progress, |artifact, directory| {
            fs::write(directory.join(artifact.name), b"abc").map_err(|error| error.to_string())
        })
        .unwrap();
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        let reused = install_test_pair(root.path(), &progress, no_download);
        assert_eq!(reused, Ok(destination.clone()));
        fs::write(destination.join(TEST_TOKENIZER.name), b"abd").unwrap();
        assert!(
            install_test_pair(root.path(), &progress, no_download)
                .unwrap_err()
                .contains("artifact identity mismatch")
        );
        assert_eq!(
            fs::read(destination.join(TEST_TOKENIZER.name)).unwrap(),
            b"abd"
        );
    }

    #[test]
    fn failed_second_artifact_leaves_no_installation() {
        let root = tempfile::tempdir().unwrap();
        let progress = ProgressRecord::new();
        let error = install_test_pair(root.path(), &progress, |artifact, directory| {
            let bytes = if artifact.name == GRAPH.name {
                b"abc"
            } else {
                b"abd"
            };
            fs::write(directory.join(artifact.name), bytes).map_err(|error| error.to_string())
        })
        .unwrap_err();
        assert!(error.contains("artifact identity mismatch"));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn reports_each_stage_and_accumulates_bytes_across_files() {
        let root = tempfile::tempdir().unwrap();
        let progress = ProgressRecord::new();
        let mut fetched = Vec::new();
        install_test_pair(root.path(), &progress, |artifact, directory| {
            let before = progress.snapshot();
            save(progress.count(&b"abc"[..]), artifact, directory)?;
            let downloaded = progress.snapshot().downloaded_bytes;
            fetched.push((before.stage, before.downloaded_bytes, downloaded));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fetched,
            [
                (PatronusInstallStage::DownloadingModel, 0, 3),
                (PatronusInstallStage::DownloadingTokenizer, 3, 6),
            ]
        );
        assert_eq!(progress.snapshot().stage, PatronusInstallStage::Verifying);
    }
}
