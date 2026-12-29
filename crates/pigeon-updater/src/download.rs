use std::path::Path;

use reqwest::{Client, StatusCode};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::error::{IoContext, UpdateError};
use crate::manifest::Sha256Digest;
use crate::updater::transport_error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

impl DownloadProgress {
    pub fn fraction(self) -> f32 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.downloaded_bytes as f64 / self.total_bytes as f64) as f32
    }

    /// The archive is on disk, and Pigeon now unpacks and checks it.
    pub fn is_downloaded(self) -> bool {
        self.downloaded_bytes == self.total_bytes
    }
}

/// An archive whose URL is allowed and whose hash and size are signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignedArchive {
    pub url: Url,
    pub sha256: Sha256Digest,
    pub size_bytes: u64,
    pub signed_max_schema_version: Option<i32>,
}

impl SignedArchive {
    /// Streams the archive to `destination`. Bytes past the signed size are never written.
    pub async fn download(
        &self,
        client: &Client,
        destination: &Path,
        on_progress: impl Fn(DownloadProgress),
    ) -> Result<(), UpdateError> {
        let size_mismatch = |actual| UpdateError::SizeMismatch {
            expected: self.size_bytes,
            actual,
        };
        let report = |downloaded_bytes| {
            on_progress(DownloadProgress {
                downloaded_bytes,
                total_bytes: self.size_bytes,
            });
        };

        let mut response = client
            .get(self.url.clone())
            .send()
            .await
            .map_err(transport_error)?;
        if matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Err(UpdateError::ArchiveWithdrawn);
        }
        if !response.status().is_success() {
            return Err(UpdateError::HttpStatus(response.status().as_u16()));
        }
        if let Some(length) = response.content_length()
            && length != self.size_bytes
        {
            return Err(size_mismatch(length));
        }

        let mut file = tokio::fs::File::create_new(destination)
            .await
            .while_doing("could not create the download file")?;
        let mut hasher = Sha256::new();
        let mut downloaded_bytes = 0;
        report(downloaded_bytes);
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            downloaded_bytes += chunk.len() as u64;
            if downloaded_bytes > self.size_bytes {
                return Err(size_mismatch(downloaded_bytes));
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .while_doing("could not save the download")?;
            report(downloaded_bytes);
        }
        file.flush()
            .await
            .while_doing("could not save the download")?;

        if downloaded_bytes != self.size_bytes {
            return Err(size_mismatch(downloaded_bytes));
        }
        if Sha256Digest::finish(hasher) != self.sha256 {
            return Err(UpdateError::ChecksumMismatch);
        }
        Ok(())
    }
}
