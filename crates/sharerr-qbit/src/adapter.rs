//! [`TorrentClient`] for qBittorrent.
//!
//! A thin translation rather than a rewrite: this crate's own types predate the
//! trait and stay as they are, because they mirror qBittorrent's wire format and
//! that is what makes them easy to check against its documentation. The mapping
//! lives here so neither side has to compromise.
//!
//! Tests for this translation live in `tests/adapter.rs`, alongside the
//! trait-behavior tests for the rest of the crate — nothing here is private
//! to this module, so there is no reason to keep a second, in-crate test
//! harness driving the same mocked-server-plus-trait-call pattern.

use async_trait::async_trait;
use sharerr_client::{
    AddRequest, ClientError, ClientKind, Result, SeedingLimits, TorrentClient, TorrentFileEntry,
    TorrentSummary,
};

use crate::QbitClient;
use crate::error::QbitError;

impl QbitClient {
    fn lift<T>(&self, result: std::result::Result<T, QbitError>) -> Result<T> {
        result.map_err(translate)
    }
}

/// Translate a qBittorrent error into the shared shape, variant for variant:
/// each shared message names the client itself, so each carries only the
/// detail, and the key rejection's hint comes back from
/// [`ClientKind::rejection_hint`].
fn translate(err: QbitError) -> ClientError {
    let kind = ClientKind::QBittorrent;
    match err {
        QbitError::Unreachable { url, detail } => ClientError::Unreachable { kind, url, detail },
        QbitError::ApiKeyRejected | QbitError::MalformedApiKey => {
            ClientError::AuthRejected { kind }
        }
        QbitError::Status { status, path, body } => ClientError::Api {
            kind,
            detail: format!("HTTP {status} from {path}: {body}"),
        },
        QbitError::InvalidTorrent { name } => ClientError::Api {
            kind,
            detail: format!("the .torrent file for {name} is not valid"),
        },
        QbitError::Decode { path, source } => sharerr_client::malformed(kind, &path, source),
        err @ (QbitError::Url { .. } | QbitError::Client(_)) => {
            ClientError::Config(err.to_string())
        }
    }
}

#[async_trait]
impl TorrentClient for QbitClient {
    fn kind(&self) -> ClientKind {
        ClientKind::QBittorrent
    }

    /// Nothing to establish: the key is stateless and `auth/login` rejects it
    /// outright, so proving the key is left to the first real call.
    async fn login(&self) -> Result<()> {
        Ok(())
    }

    async fn version(&self) -> Result<String> {
        self.lift(QbitClient::version(self).await)
    }

    async fn list(&self) -> Result<Vec<TorrentSummary>> {
        let torrents = self.lift(self.torrents_info(None).await)?;

        Ok(torrents
            .into_iter()
            .map(|t| TorrentSummary {
                is_seeding: t.is_seeding(),
                is_stopped: t.is_stopped(),
                ratio: Some(t.ratio),
                ratio_limit: t.ratio_limit_reported(),
                upload_limit_kib: t.upload_limit_kib_reported(),
                // The shared summary's hash is lowercase, as every adapter folds it.
                hash: t.hash.to_ascii_lowercase(),
                name: t.name,
                save_path: t.save_path,
                content_path: t.content_path,
            })
            .collect())
    }

    async fn files(&self, hash: &str) -> Result<Vec<TorrentFileEntry>> {
        let files = self.lift(self.torrent_files(hash).await)?;

        Ok(files
            .into_iter()
            .map(|f| TorrentFileEntry {
                name: f.name,
                size: f.size,
            })
            .collect())
    }

    async fn add(&self, request: &AddRequest<'_>) -> Result<()> {
        self.lift(self.add_torrent(request).await)
    }

    async fn remove(&self, hash: &str) -> Result<()> {
        // `remove_torrent` already passes `deleteFiles=false`; the media is the
        // operator's and predates sharerr knowing about it.
        self.lift(self.remove_torrent(hash).await)
    }

    async fn set_trackers(&self, hash: &str, urls: &[url::Url]) -> Result<()> {
        self.lift(self.set_torrent_trackers(hash, urls).await)
    }

    async fn add_trackers(&self, hash: &str, urls: &[url::Url]) -> Result<()> {
        self.lift(self.add_torrent_trackers(hash, urls).await)
    }

    async fn apply_limits(&self, hashes: &[&str], limits: &SeedingLimits) -> Result<()> {
        // qBittorrent takes several hashes in one call, `|`-joined.
        self.lift(self.set_torrent_limits(&hashes.join("|"), limits).await)
    }

    async fn export(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        self.lift(self.export_torrent(hash).await.map(Some))
    }

    async fn has_category(&self, name: &str) -> Result<Option<bool>> {
        self.lift(self.categories().await)
            .map(|categories| Some(categories.contains(name)))
    }

    async fn create_category(&self, name: &str) -> Result<()> {
        self.lift(QbitClient::create_category(self, name).await)
    }
}
