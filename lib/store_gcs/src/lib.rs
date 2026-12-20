//! store_gcs: Google Cloud Storage backend for the `store` component.
//!
//! URL: `gs://bucket[/prefix][?credentials=/path/key.json]`.
//!
//! All HTTP goes through the C runtime's `llm_fetch`, so transfers run on
//! the task reactor and the calling task parks while they are in flight.
//!
//! Credentials (Application Default Credentials order): the URL's
//! `credentials` key file, then `GOOGLE_APPLICATION_CREDENTIALS`, then the
//! metadata server (`GCE_METADATA_HOST`, default metadata.google.internal).
//! Access tokens are cached per store and refreshed single-flight; no lock
//! is held while a token is fetched.
//!
//! Uploads at or below `STORE_GCS_RESUMABLE_THRESHOLD` (default 8 MiB) use
//! one request; larger ones use a resumable session in
//! `STORE_GCS_CHUNK_BYTES` chunks (default 8 MiB, rounded to 256 KiB), and a
//! failed chunk resumes from the offset GCS reports. After every upload the
//! CRC32C GCS computed is compared with ours; on mismatch the object is
//! deleted and the put fails (MD5 is not available under the FIPS
//! provider, CRC32C is).
//!
//! Testing hooks: `STORE_GCS_ENDPOINT` (default
//! https://storage.googleapis.com), `STORE_GCS_RETRY_BASE_MS` (100).

#[cfg(test)]
extern crate llm_bytes;
#[cfg(test)]
extern crate llm_memory;
use llm_store::{PutSource, StoreBackend, StoreError};
use std::sync::Arc;

mod auth;
mod ops;
mod sign;

use auth::{endpoint, fail, now_s, Creds, Fail};
use ops::{delete, get, list, open, put, stat, Content};

pub use auth::{crc32c_b64, pct};
pub use ops::{parse_location, Gcs};
pub use sign::{sign_url, utc};

// ------------------------------------------------------------------ StoreBackend impl

impl From<Fail> for StoreError {
    fn from(f: Fail) -> Self {
        StoreError { code: f.code, msg: f.msg }
    }
}

impl StoreBackend for Gcs {
    fn scheme(&self) -> &'static str {
        "gs"
    }

    fn put(&self, key: &str, src: PutSource<'_>, ctype: &str, crc: u32) -> Result<(), StoreError> {
        let content = match src {
            PutSource::Spool(spool) => {
                let file = llm_spool::try_clone_file(spool)
                    .map_err(|e| StoreError::new(500, format!("gcs: cannot read spool file: {}", e)))?;
                let size = llm_spool::size(spool)
                    .ok_or_else(|| StoreError::new(400, "gcs: invalid spool handle"))?;
                Content::Spool { file, size }
            }
            PutSource::Bytes(data) => Content::Mem(data),
        };
        put(self, key, content, ctype, crc).map_err(Into::into)
    }

    fn get(
        &self,
        key: &str,
        offset: i64,
        len: i64,
        max: i64,
        generation: Option<&str>,
    ) -> Result<Vec<u8>, StoreError> {
        get(self, key, offset, len, max, generation.unwrap_or("")).map_err(Into::into)
    }

    fn stat(&self, key: &str) -> Result<String, StoreError> {
        stat(self, key).map_err(Into::into)
    }

    fn list(&self, prefix: &str, token: &str, max: i64) -> Result<String, StoreError> {
        list(self, prefix, token, max).map_err(Into::into)
    }

    fn delete(&self, key: &str) -> Result<(), StoreError> {
        delete(self, key).map_err(Into::into)
    }

    fn signed_url(&self, key: &str, method: &str, expires_s: i64) -> Result<String, StoreError> {
        let r = match &self.creds {
            Creds::Key(k) => sign_url(
                &k.client_email,
                k.private_key.as_bytes(),
                &endpoint(),
                &self.bucket,
                &self.object(key),
                method,
                expires_s,
                now_s(),
            )
            .map_err(|e| Fail { code: 500, msg: format!("signed_url: {}", e) }),
            Creds::Metadata(_) => fail(
                501,
                "signed URLs need a service-account key (metadata-server credentials cannot sign locally)",
            ),
        };
        r.map_err(Into::into)
    }
}

/// Called from the generated component constructor (manifest `init`).
#[no_mangle]
pub extern "C" fn store_gcs_register() {
    llm_store::register_backend("gs", |loc| {
        open(loc)
            .map(|g| Arc::new(g) as Arc<dyn StoreBackend>)
            .map_err(Into::into)
    });
}

/// `I store_gcs enabled`: importing anything links the backend.
#[no_mangle]
pub extern "C" fn store_gcs_enabled() -> i64 {
    1
}
