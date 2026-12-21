use index_engine::{FolderChange, MultiVolumeEngine, folder_volume_guid, scan_directory_tree};
use ntfs_core::UsnCancelHandle;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(windows)]
pub fn run_folder_watcher(
    root: PathBuf,
    volume_idx: u8,
    engine: MultiVolumeEngine,
    folder_cancel: UsnCancelHandle,
    global_cancel: UsnCancelHandle,
    on_exit: impl FnOnce(),
) {
    struct ExitGuard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for ExitGuard<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    let _exit = ExitGuard(Some(on_exit));
    let guid = folder_volume_guid(&root);
    let (tx, rx) = mpsc::channel::<Vec<FolderChange>>();
    let watch_root = root.clone();
    let child_cancel = folder_cancel.clone();

    let watch_thread = match std::thread::Builder::new()
        .name(format!(
            "folder-watch-{}",
            root.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "dir".into())
        ))
        .spawn(move || {
            let mut backoff_secs = 2u64;
            while !child_cancel.is_cancelled() {
                let tx_inner = tx.clone();
                match index_engine::watch_directory_changes(
                    &watch_root,
                    child_cancel.clone(),
                    move |batch| {
                        let _ = tx_inner.send(batch);
                    },
                ) {
                    Ok(()) => break,
                    Err(e) => {
                        tracing::warn!(
                            folder = %watch_root.display(),
                            error = %e,
                            retry_secs = backoff_secs,
                            "folder watcher error; retrying"
                        );
                        if child_cancel.wait_timeout(Duration::from_secs(backoff_secs)) {
                            break;
                        }
                        backoff_secs = (backoff_secs * 2).min(30);
                    }
                }
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(folder = %root.display(), error = %e, "failed to spawn folder watcher");
            return;
        }
    };

    let mut pending: Vec<FolderChange> = Vec::new();
    let mut last_event: Option<Instant> = None;

    while !folder_cancel.is_cancelled() && !global_cancel.is_cancelled() {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(batch) => {
                pending.extend(batch);
                last_event = Some(Instant::now());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !pending.is_empty()
                    && last_event.is_some_and(|t| t.elapsed() >= Duration::from_millis(400))
                {
                    let batch = std::mem::take(&mut pending);
                    last_event = None;
                    let incremental_ok = engine
                        .with_volume_by_guid_mut(&guid, |vol| {
                            vol.apply_folder_changes(&root, &batch)
                        })
                        .unwrap_or(Ok(false))
                        .unwrap_or(false);

                    if !incremental_ok {
                        match scan_directory_tree(&root, volume_idx, None) {
                            Ok(fresh) => {
                                engine.upsert_volume(fresh);
                                tracing::info!(folder = %root.display(), "rescanned folder index (structural change/overflow)");
                            }
                            Err(e) => {
                                tracing::warn!(folder = %root.display(), error = %e, "folder rescan failed");
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    folder_cancel.cancel();
    let _ = watch_thread.join();
}
