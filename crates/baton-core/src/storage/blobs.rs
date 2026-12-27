use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::{hash, storage};

/// Images and other binary attachments, stored once under the SHA-256 of their bytes.
#[derive(Debug)]
pub struct Blobs {
    dir: PathBuf,
}

impl Blobs {
    /// Blobs kept in `dir`, which is created on the first write.
    #[must_use]
    pub const fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Stores `bytes` unless an identical blob exists, and returns their SHA-256.
    ///
    /// # Errors
    ///
    /// Returns an error if an existing blob entry is not a valid regular file matching the digest,
    /// or if creating the blob directory or writing the blob fails.
    pub fn put(&self, bytes: &[u8]) -> Result<String> {
        let sha = hash::sha256_hex(bytes);
        let path = self.dir.join(&sha);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                verify_file(&path, &sha, &metadata)?;
                return Ok(sha);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("reading blob {}", path.display()));
            }
        }
        fs::create_dir_all(&self.dir)?;
        storage::write_atomic(&path, bytes)?;
        Ok(sha)
    }

    /// Reads the blob stored under `sha`.
    ///
    /// # Errors
    ///
    /// Returns an error if `sha` is not a lowercase SHA-256 hex digest, the entry is not a regular
    /// file, its contents do not match `sha`, or reading the blob file fails.
    pub fn get(&self, sha: &str) -> Result<Vec<u8>> {
        if !is_digest(sha) {
            bail!("invalid blob id {sha:?}");
        }
        let path = self.dir.join(sha);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("reading blob {}", path.display()))?;
        verify_file(&path, sha, &metadata)
    }
}

fn is_digest(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn verify_file(path: &Path, sha: &str, metadata: &fs::Metadata) -> Result<Vec<u8>> {
    if !metadata.file_type().is_file() {
        bail!("blob {} is not a regular file", path.display());
    }
    let bytes = fs::read(path).with_context(|| format!("reading blob {}", path.display()))?;
    if hash::sha256_hex(&bytes) != sha {
        bail!("blob {} content does not match {sha}", path.display());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_reads_valid_digests_and_rejects_non_digest_ids() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Blobs::new(dir.path().join("blobs"));
        let sha = blobs.put(b"pixels").unwrap();
        assert_eq!(blobs.get(&sha).unwrap(), b"pixels");

        for invalid in [
            "../secret",
            "/etc/passwd",
            "",
            "abc",
            &sha.to_ascii_uppercase(),
            &"g".repeat(64),
        ] {
            let error = blobs.get(invalid).unwrap_err().to_string();
            assert!(
                error.contains("invalid blob id"),
                "expected invalid blob id error for {invalid:?}, got: {error}"
            );
        }
    }

    #[test]
    fn get_and_put_reject_tampered_blob_files() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Blobs::new(dir.path().join("blobs"));
        let sha = blobs.put(b"pixels").unwrap();
        fs::write(dir.path().join("blobs").join(&sha), b"tampered").unwrap();

        assert!(
            blobs
                .get(&sha)
                .unwrap_err()
                .to_string()
                .contains("content does not match")
        );
        assert!(
            blobs
                .put(b"pixels")
                .unwrap_err()
                .to_string()
                .contains("content does not match")
        );
    }

    #[cfg(unix)]
    #[test]
    fn get_and_put_reject_symlinked_blobs() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        fs::write(&secret, b"pixels").unwrap();
        let blobs_dir = dir.path().join("blobs");
        fs::create_dir_all(&blobs_dir).unwrap();
        let sha = hash::sha256_hex(b"pixels");
        symlink(&secret, blobs_dir.join(&sha)).unwrap();

        let blobs = Blobs::new(blobs_dir);
        assert!(
            blobs
                .get(&sha)
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
        assert!(
            blobs
                .put(b"pixels")
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
    }
}
