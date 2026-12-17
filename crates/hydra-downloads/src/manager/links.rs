//! Links resolved ahead or again: the next part's while the current part
//! finishes, so a multi-part download goes on without a pause between parts,
//! and a single link's again when it stops working.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use super::Manager;
use super::batches::{Batch, Provider};
use crate::debrid::real_debrid::PreparedLink;
use crate::http::{HttpDownloader, Phase, RefreshUrl, Refreshed};
use crate::layout::Download;

/// Within this of the current part's end; comfortably inside the time a
/// prepared link is reused for.
const AHEAD: Duration = Duration::from_secs(30);
const CHECK: Duration = Duration::from_secs(1);

impl Manager {
    /// Resolves a single link's download again, like a batch part's.
    pub(crate) fn refresh_single_link(self: &Arc<Self>, download: &Download) -> RefreshUrl {
        let (this, download) = (self.clone(), download.clone());
        let runtime = tokio::runtime::Handle::current();
        Arc::new(move || {
            let options = runtime
                .block_on(this.js_options(&mut download.clone(), None))
                .map_err(|e| e.message())?
                .ok_or("The download link is unavailable.")?;
            Ok(Refreshed {
                url: options.url,
                headers: Some(options.headers),
                parallel_range_connections: options.parallel_range_connections,
            })
        })
    }

    /// Starts resolving the link of the part after `index`, when its link
    /// is one that is resolved before use.
    pub(crate) fn prefetch_next_link(
        self: &Arc<Self>,
        batch: &Batch,
        downloader: &HttpDownloader,
        index: usize,
    ) -> Option<JoinHandle<()>> {
        let next = index + 1;
        let generation = {
            let state = batch.lock().unwrap_or_else(|e| e.into_inner());
            let entry = state.entries.get(next)?;
            let resolved = match state.provider {
                Provider::Hoster => true,
                Provider::RealDebrid => entry.is_locked && entry.url.is_some(),
                _ => false,
            };
            if !resolved || entry.prepared_link.is_some() {
                return None;
            }
            state.generation
        };
        let (this, batch, downloader) = (self.clone(), batch.clone(), downloader.clone());
        Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(CHECK).await;
                if !this.is_current_batch(&batch, &downloader, generation) {
                    return;
                }
                let Some(status) = downloader.status() else {
                    continue;
                };
                let left = status.file_size.saturating_sub(status.bytes_downloaded) as f64;
                let soon = status.download_speed > 0.0
                    && left / status.download_speed < AHEAD.as_secs_f64();
                match status.phase {
                    Phase::Error => return,
                    Phase::Active if !soon => continue,
                    _ => break,
                }
            }
            match this.resolve_batch_entry_url(&batch, next, false).await {
                Ok(url) if !url.is_empty() => {
                    let mut state = batch.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = state.entries.get_mut(next) {
                        entry.prepared_link = Some(PreparedLink {
                            url,
                            resolved_at: Instant::now(),
                        });
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    log::info!("[DownloadManager] Could not prepare the next part's link: {error}")
                }
            }
        }))
    }
}
