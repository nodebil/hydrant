//! A single link resolved again when it stops working.

use std::sync::Arc;

use super::Manager;
use crate::http::{RefreshUrl, Refreshed};
use crate::layout::Download;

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
}
