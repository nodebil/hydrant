use gpui::Context;
use hydra_core::repacks::{self, Downloader};
use hydrant::sources::{self, HosterFiles};
use serde_json::{Map, Value};

use super::super::GamePage;
use super::super::torrent_tree::{File, Tree};
use super::TorrentStep;
use crate::components::modal::ModalAnim;
use crate::services::features;

/// The option's file list for `downloader`'s links.
fn hoster_for(map: &Map<String, Value>, downloader: Downloader) -> Option<HosterFiles> {
    if !features::enabled("MULTIPART_HOSTER_DOWNLOADS") {
        return None;
    }
    sources::hoster_files(map)
        .into_iter()
        .find(|hoster| repacks::downloaders_for_uri(&hoster.uri).contains(&downloader))
}

impl GamePage {
    /// The links to download for `downloader`: the required files and the
    /// selected optional ones (None: the option lists no files for it).
    pub(crate) fn hoster_urls(
        map: &Map<String, Value>,
        downloader: Downloader,
        selected: Option<&[i64]>,
    ) -> Option<Vec<String>> {
        let hoster = hoster_for(map, downloader)?;
        Some(sources::selected_urls(&hoster.files, selected))
    }

    fn selected_hoster_files(&self) -> Option<(Downloader, HosterFiles)> {
        let s = self.download.settings.as_ref()?;
        let downloader = s.selected?;
        let hoster = hoster_for(s.repack.as_object()?, downloader)?;
        Some((downloader, hoster))
    }

    /// Only an option with something to pick gets the step.
    pub(crate) fn can_open_hoster_step(&self) -> bool {
        self.selected_hoster_files()
            .is_some_and(|(_, hoster)| hoster.files.iter().any(|file| file.optional))
    }

    pub(crate) fn open_hoster_files(&mut self, cx: &mut Context<Self>) {
        let Some((downloader, hoster)) = self.selected_hoster_files() else {
            return;
        };
        let saved = self
            .download
            .settings
            .as_ref()
            .and_then(|s| s.hoster_files_selected.clone());
        if self.download.torrent.is_none() {
            self.download.torrent = Some(TorrentStep::new(cx));
        }
        let t = self.download.torrent.as_mut().expect("torrent step");
        t.request += 1;
        t.key = format!("hoster:{}:{}", downloader as i64, hoster.uri);
        t.hoster = Some(downloader);
        t.loading = false;
        t.error = None;
        t.files = hoster
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| File {
                index: index as i64,
                path: file.name.clone(),
                length: file.size.unwrap_or(0),
            })
            .collect();
        t.tree = Tree::build(&t.files);
        t.required = sources::required_files(&hoster.files).into_iter().collect();
        t.selected = saved
            .unwrap_or_default()
            .into_iter()
            .filter(|index| usize::try_from(*index).is_ok_and(|i| i < hoster.files.len()))
            .collect();
        t.expanded = t.tree.root_folders().into_iter().collect();
        t.search_text.clear();
        let search = t.search.clone();
        search.update(cx, |search, cx| search.emplace("", cx));
        if t.anim.as_ref().is_none_or(|anim| anim.closing) {
            t.anim = Some(ModalAnim::opening());
        }
        cx.notify();
    }

    /// Keeps the step's selection for the download settings.
    pub(crate) fn sync_hoster_selection(&mut self) {
        let Some(t) = self
            .download
            .torrent
            .as_ref()
            .filter(|t| t.hoster.is_some())
        else {
            return;
        };
        let mut selected: Vec<i64> = t.selected.iter().copied().collect();
        selected.sort_unstable();
        if let Some(s) = self.download.settings.as_mut() {
            s.hoster_files_selected = Some(selected);
        }
    }
}
