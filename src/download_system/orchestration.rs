use crate::{
    download_system::{
        download::{DownloadDoneStatus, DownloadTargetMessage},
        transfer::Transfer,
    },
    services::putio,
    AppData,
};
use actix_web::web::Data;
use anyhow::Result;
use async_channel::{Receiver, Sender};
use colored::*;
use log::{info, warn};
use std::time::{Duration, Instant};
use tokio::{fs::metadata, time::sleep};

use super::transfer::{TargetType, TransferMessage};

#[derive(Clone)]
pub struct Worker {
    _id: usize,
    app_data: Data<AppData>,
    tx: Sender<TransferMessage>,
    rx: Receiver<TransferMessage>,
    dtx: Sender<DownloadTargetMessage>,
}

impl Worker {
    pub fn start(
        id: usize,
        app_data: Data<AppData>,
        tx: Sender<TransferMessage>,
        rx: Receiver<TransferMessage>,
        dtx: Sender<DownloadTargetMessage>,
    ) {
        let s = Self {
            _id: id,
            app_data,
            tx,
            rx,
            dtx,
        };
        let _join_handle = actix_rt::spawn(async move { s.work().await });
    }

    async fn work(&self) -> Result<()> {
        loop {
            let msg = self.rx.recv().await?;
            let app_data = self.app_data.clone();
            match msg {
                TransferMessage::QueuedForDownload(t) => {
                    // Handle each transfer in a way that can't take the worker
                    // down: a `?` here used to bubble up and end work(), which
                    // (silently) killed the worker and, via the dropped done
                    // channels, cascaded to the others until everything stalled
                    // (issue #34). Log and carry on instead.
                    match self.handle_queued(t.clone()).await {
                        Ok(true) => {}
                        Ok(false) => self.after_failed_download(t).await,
                        Err(e) => {
                            warn!("{}: download orchestration error (worker continuing): {:#}", t, e);
                            self.after_failed_download(t).await;
                        }
                    }
                }
                TransferMessage::Downloaded(t) => {
                    let tx = self.tx.clone();
                    actix_rt::spawn(async { watch_for_import(app_data, tx, t).await });
                }
                TransferMessage::Imported(t) => {
                    actix_rt::spawn(async { watch_seeding(app_data, t).await });
                }
            }
        }
    }

    /// After a transfer's download failed: a watch-folder orphan is dropped so
    /// a later scan picks it up again (issue #34). Any other transfer is queued
    /// again after a backoff. It stays on the producer's seen list for as long
    /// as it's on put.io, so without this it sat at 99% until a restart (#51).
    async fn after_failed_download(&self, t: Transfer) {
        if t.is_orphan {
            if let Some(file_id) = t.file_id {
                self.app_data.state.remove_orphan(file_id).await;
            }
            return;
        }
        if self.app_data.state.is_removed(t.hash_key()).await {
            info!("{}: removed by the *arr, not retrying", t);
            return;
        }
        let delay = retry_delay(t.retries);
        warn!("{}: retrying the download in {}", t, format_delay(delay));
        let app_data = self.app_data.clone();
        let tx = self.tx.clone();
        actix_rt::spawn(async move { requeue_after(app_data, tx, t, delay).await });
    }

    /// Downloads all of a transfer's targets and, on full success, marks it
    /// complete and forwards it for import. Returns Ok(false) when some targets
    /// failed, and Err on other failures, so the caller can retry it and log
    /// without ending the worker (see issue #34).
    async fn handle_queued(&self, t: Transfer) -> Result<bool> {
        info!("{}: download {}", t, "started".yellow());
        // Reuse targets computed when the transfer was discovered if present —
        // watch-folder orphans precompute them with the correct base dir
        // (get_download_targets_in), which a plain get_download_targets() here
        // would not reproduce (no persisted state) and would mis-route. Only
        // regenerate for normal transfers, which don't carry them.
        let targets = match t.targets.clone() {
            Some(ts) => ts,
            None => t.get_download_targets().await?,
        };
        // No targets means nothing to download; don't let the `all(...)` check
        // below pass vacuously and mark the transfer complete.
        if targets.is_empty() {
            warn!("{}: no downloadable targets, skipping", t);
            return Ok(true);
        }
        // Only folders and no files: still report it complete so the *arr shows
        // why it can't import it, but it is never treated as imported, so its
        // put.io copy stays.
        if !targets.iter().any(|t| t.target_type == TargetType::File) {
            warn!(
                "{}: no video or audio files to download (archives only? see \
                 download_archives); the *arr won't find anything to import, so it stays \
                 on put.io",
                t
            );
        }
        // A status channel per target for the download workers to report back.
        let done_channels: Vec<(Sender<DownloadDoneStatus>, Receiver<DownloadDoneStatus>)> =
            targets.iter().map(|_| async_channel::unbounded()).collect();

        for (i, target) in targets.iter().enumerate() {
            let done_tx = done_channels[i].0.clone();
            self.dtx
                .send(DownloadTargetMessage {
                    download_target: target.clone(),
                    tx: done_tx,
                })
                .await?;
        }

        // Wait for all the workers having sent back their status.
        let mut all_downloaded = vec![];
        for (_, done_rx) in &done_channels {
            all_downloaded.push(done_rx.recv().await?);
        }

        let failed = all_downloaded
            .iter()
            .filter(|d| !matches!(d, DownloadDoneStatus::Success))
            .count();
        if failed == 0 {
            info!("{}: download {}", t, "done".blue());
            // The files now exist locally, so it's safe to report this transfer
            // as complete to the *arr (see issue #16).
            self.app_data.state.mark_local_complete(t.transfer_id).await;
            // Local download finished; the progress counter is no longer read
            // (torrent-get reports completion via local_complete now), so drop
            // it to keep the map bounded (issue #5).
            if let Some(hash) = &t.hash {
                self.app_data.state.clear_local_bytes(hash).await;
            }
            self.tx
                .send(TransferMessage::Downloaded(Transfer {
                    targets: Some(targets),
                    ..t
                }))
                .await?;
            Ok(true)
        } else {
            warn!(
                "{}: not all targets downloaded ({} of {} failed)",
                t,
                failed,
                all_downloaded.len()
            );
            Ok(false)
        }
    }
}

/// How long to wait before downloading a failed transfer again: 1 minute,
/// doubling with each retry, up to 30 minutes.
pub(super) fn retry_delay(retries: u32) -> Duration {
    const FIRST: Duration = Duration::from_secs(60);
    const MAX: Duration = Duration::from_secs(30 * 60);
    FIRST.saturating_mul(2u32.saturating_pow(retries)).min(MAX)
}

pub(super) fn format_delay(d: Duration) -> String {
    match d.as_secs() {
        60 => "1 minute".to_string(),
        s if s % 60 == 0 => format!("{} minutes", s / 60),
        s => format!("{s}s"),
    }
}

/// Queues a failed transfer for download again after `delay`, as long as it's
/// still on put.io and the *arr hasn't removed it. Files already on disk are
/// skipped, so this finishes what's missing, like a restart does.
async fn requeue_after(
    app_data: Data<AppData>,
    tx: Sender<TransferMessage>,
    t: Transfer,
    mut delay: Duration,
) {
    loop {
        sleep(delay).await;
        if app_data.state.is_removed(t.hash_key()).await {
            info!("{}: removed by the *arr, not retrying", t);
            return;
        }
        match putio::list_transfers(&app_data.config.putio.api_key).await {
            Ok(r) if r.transfers.iter().any(|p| p.id == t.transfer_id) => {
                info!("{}: retrying the download", t);
                // Regenerate the targets, which also fetches fresh download URLs.
                let retry = Transfer {
                    retries: t.retries + 1,
                    targets: None,
                    ..t
                };
                if tx.send(TransferMessage::QueuedForDownload(retry)).await.is_err() {
                    warn!("could not queue a retry: the orchestration workers are gone");
                }
                return;
            }
            Ok(_) => {
                info!("{}: no longer on put.io, not retrying", t);
                return;
            }
            Err(e) => {
                // Don't give up on a put.io hiccup; check again later.
                delay = retry_delay(u32::MAX);
                warn!(
                    "{}: could not check put.io before retrying ({}); trying again in {}",
                    t,
                    e,
                    format_delay(delay)
                );
            }
        }
    }
}

async fn watch_for_import(
    app_data: Data<AppData>,
    tx: Sender<TransferMessage>,
    transfer: Transfer,
) -> Result<()> {
    info!("{}: watching imports", transfer);
    // Give up watching after this long so a transfer that never fully imports
    // (e.g. one containing a sample the *arr won't import) can't loop forever
    // and accumulate until downloads stall (see issue #30). Genuine imports are
    // detected within a poll or two, so the default is generous.
    let import_timeout = Duration::from_secs(app_data.config.import_timeout_secs);
    let started = Instant::now();
    loop {
        // The *arr dropped it from its queue, so it will never import it.
        if app_data.state.is_removed(transfer.hash_key()).await {
            info!("{}: removed by the *arr, stopped watching imports", transfer);
            break;
        }
        if transfer.is_imported().await {
            info!("{}: imported", transfer);
            let top_level_target = transfer.get_top_level();

            // Remove the local copy now that it's imported, unless the user
            // opted to keep downloads (e.g. the *arr copies imports and they
            // want to keep the original).
            if app_data.config.keep_downloads {
                info!("{}: keeping local download (keep_downloads)", top_level_target);
            } else {
                // Use async fs and log failures instead of unwrap/panic: a failed
                // delete (permissions, a concurrent removal, the path already gone)
                // shouldn't take the process down, and blocking fs here could stall
                // the runtime under load.
                let result = match metadata(&top_level_target.to).await {
                    Ok(m) if m.is_dir() => {
                        tokio::fs::remove_dir_all(&top_level_target.to).await
                    }
                    Ok(m) if m.is_file() => tokio::fs::remove_file(&top_level_target.to).await,
                    // Neither a file nor a dir (e.g. already removed): nothing to do.
                    Ok(_) | Err(_) => Ok(()),
                };
                match result {
                    Ok(_) => info!("{}: deleted", top_level_target),
                    Err(e) => warn!("{}: failed to delete local copy: {}", top_level_target, e),
                }
            }
            // An orphan has no put.io transfer to remove or seed, so finish it
            // here directly instead of routing an Imported message through a
            // worker (which may be busy downloading and never pick it up),
            // deleting the now-imported file from put.io (issue #34).
            if transfer.is_orphan {
                if let Some(file_id) = transfer.file_id {
                    match putio::delete_file(&app_data.config.putio.api_key, file_id).await {
                        Ok(_) => info!("{}: deleted orphan from put.io", transfer),
                        Err(e) => {
                            warn!("{}: failed to delete orphan from put.io: {}", transfer, e)
                        }
                    }
                    app_data.state.remove_orphan(file_id).await;
                }
            } else {
                let m = transfer.clone();
                tx.send(TransferMessage::Imported(m)).await?;
            }

            info!("{}: removed", transfer);
            break;
        }
        if app_data.config.import_timeout_secs > 0 && started.elapsed() > import_timeout {
            warn!(
                "{}: still not imported after {:?}; giving up watching. It likely contains a \
                 file the *arr won't import (e.g. a sample outside a skip_directories folder), \
                 so its local/put.io copies won't be cleaned up automatically.",
                transfer, import_timeout
            );
            break;
        }
        sleep(Duration::from_secs(app_data.config.polling_interval)).await;
    }
    Ok(())
}

/// Waits for put.io to stop seeding an imported transfer, then removes the
/// transfer and deletes its files on put.io. With `max_seeding_minutes` set,
/// it stops the seeding itself once a transfer putioarr added has seeded that
/// long (#59).
async fn watch_seeding(app_data: Data<AppData>, transfer: Transfer) {
    info!("{}: watching seeding", transfer);
    let api_key = &app_data.config.putio.api_key;
    let added_by_putioarr = match &transfer.hash {
        Some(hash) => app_data.state.get_transfer(hash).await.is_some(),
        None => false,
    };
    let limit = seeding_limit(app_data.config.max_seeding_minutes, added_by_putioarr);
    let started = Instant::now();
    let mut cancelled = false;
    let mut failures: u32 = 0;
    loop {
        if app_data.state.is_removed(transfer.hash_key()).await {
            info!("{}: removed by the *arr, stopped watching seeding", transfer);
            return;
        }
        match putio::get_transfer(api_key, transfer.transfer_id).await {
            Ok(response) => {
                failures = 0;
                let putio_transfer = response.transfer;
                if putio_transfer.status != "SEEDING" {
                    info!("{}: stopped seeding", transfer);
                    if remove_from_putio(&app_data, &transfer).await {
                        break;
                    }
                } else if let (Some(limit), false) = (limit, cancelled) {
                    let seeded = seeded_for(putio_transfer.seconds_seeding, started.elapsed());
                    if seeded >= limit {
                        match putio::cancel_transfer(api_key, transfer.transfer_id).await {
                            Ok(()) => {
                                info!(
                                    "{}: seeded for {}, stopping the seeding on put.io \
                                     (max_seeding_minutes)",
                                    transfer,
                                    format_seeding_time(seeded)
                                );
                                cancelled = true;
                            }
                            Err(e) => warn!(
                                "{}: couldn't stop the seeding on put.io, trying again: {}",
                                transfer, e
                            ),
                        }
                    }
                }
            }
            // A put.io hiccup used to end this watch for good, which left the
            // transfer and its files on put.io until putioarr restarted. Only
            // stop once put.io's list shows the transfer is gone, such as after
            // a cancel or "clear completed" on put.io.
            Err(e) => match putio::list_transfers(api_key).await {
                Ok(list) if !list.transfers.iter().any(|t| t.id == transfer.transfer_id) => {
                    info!("{}: no longer on put.io", transfer);
                    delete_putio_files(&app_data, &transfer).await;
                    break;
                }
                _ => {
                    failures += 1;
                    // Every 30th failure: about every 5 minutes at the default
                    // polling interval, so an outage doesn't flood the log.
                    if failures % 30 == 1 {
                        warn!(
                            "{}: couldn't check the seeding on put.io, trying again: {}",
                            transfer, e
                        );
                    }
                }
            },
        }
        sleep(Duration::from_secs(app_data.config.polling_interval)).await;
    }

    info!("{}: done seeding", transfer);
}

/// Removes a transfer that stopped seeding and deletes its files on put.io.
/// Returns false if the transfer couldn't be removed, to try again later.
async fn remove_from_putio(app_data: &Data<AppData>, transfer: &Transfer) -> bool {
    if let Err(e) = putio::remove_transfer(&app_data.config.putio.api_key, transfer.transfer_id).await
    {
        warn!("{}: couldn't remove the transfer from put.io, trying again: {}", transfer, e);
        return false;
    }
    info!("{}: removed from put.io", transfer);
    delete_putio_files(app_data, transfer).await;
    true
}

async fn delete_putio_files(app_data: &Data<AppData>, transfer: &Transfer) {
    let Some(file_id) = transfer.file_id else {
        warn!("{}: no put.io file to delete", transfer);
        return;
    };
    match putio::delete_file(&app_data.config.putio.api_key, file_id).await {
        Ok(_) => info!("{}: deleted remote files", transfer),
        Err(e) => warn!("{}: unable to delete remote files: {}", transfer, e),
    }
}

/// How long put.io may seed a transfer before putioarr stops it, or None to
/// leave it to put.io (#59). Only transfers putioarr added get a limit, so one
/// added on put.io by hand keeps seeding, even with `download_unmanaged` on.
fn seeding_limit(max_seeding_minutes: Option<u64>, added_by_putioarr: bool) -> Option<Duration> {
    if !added_by_putioarr {
        return None;
    }
    max_seeding_minutes.map(|m| Duration::from_secs(m.saturating_mul(60)))
}

/// How long put.io has seeded a transfer: put.io's own count, which survives a
/// restart of putioarr, or else how long putioarr has been watching it.
fn seeded_for(seconds_seeding: Option<i64>, watched: Duration) -> Duration {
    match seconds_seeding {
        Some(s) => Duration::from_secs(s.max(0) as u64),
        None => watched,
    }
}

fn format_seeding_time(d: Duration) -> String {
    let plural = |n: u64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    let minutes = d.as_secs() / 60;
    match minutes {
        m if m < 60 => plural(m, "minute"),
        m if m < 48 * 60 => plural(m / 60, "hour"),
        m => plural(m / (24 * 60), "day"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_doubles_up_to_half_an_hour() {
        let minutes: Vec<u64> = (0..7).map(|r| retry_delay(r).as_secs() / 60).collect();
        assert_eq!(minutes, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(retry_delay(u32::MAX), Duration::from_secs(30 * 60));
    }

    #[test]
    fn only_transfers_putioarr_added_get_a_seeding_limit() {
        assert_eq!(seeding_limit(None, true), None);
        assert_eq!(seeding_limit(Some(90), false), None);
        assert_eq!(seeding_limit(Some(0), true), Some(Duration::ZERO));
        assert_eq!(seeding_limit(Some(90), true), Some(Duration::from_secs(90 * 60)));
        assert_eq!(seeding_limit(Some(u64::MAX), true), Some(Duration::from_secs(u64::MAX)));
    }

    #[test]
    fn seeding_time_is_put_ios_count_or_how_long_putioarr_watched() {
        let watched = Duration::from_secs(30);
        assert_eq!(seeded_for(Some(5400), watched), Duration::from_secs(5400));
        assert_eq!(seeded_for(None, watched), watched);
        assert_eq!(seeded_for(Some(-1), watched), Duration::ZERO);
    }

    #[test]
    fn seeding_time_reads_naturally() {
        let mins = |m: u64| format_seeding_time(Duration::from_secs(m * 60));
        assert_eq!(mins(0), "0 minutes");
        assert_eq!(mins(1), "1 minute");
        assert_eq!(mins(90), "1 hour");
        assert_eq!(mins(47 * 60), "47 hours");
        assert_eq!(mins(15 * 24 * 60), "15 days");
    }

    #[test]
    fn delays_read_naturally() {
        assert_eq!(format_delay(Duration::from_secs(60)), "1 minute");
        assert_eq!(format_delay(Duration::from_secs(16 * 60)), "16 minutes");
    }
}
