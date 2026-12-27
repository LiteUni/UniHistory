use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{hash, storage};

const STREAM_BUFFER_LEN: usize = 64 * 1024;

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

    /// Stores the contents of `source` under `sha` without reading the whole file into memory.
    ///
    /// # Errors
    ///
    /// Returns an error if `sha` is not a lowercase SHA-256 hex digest, an existing blob entry is
    /// not a regular file matching `sha`, `source` does not hash to `sha`, or file I/O fails.
    pub fn put_file(&self, source: &Path, sha: &str) -> Result<()> {
        if !is_digest(sha) {
            bail!("invalid blob id {sha:?}");
        }
        let path = self.dir.join(sha);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                verify_file_stream(&path, sha, &metadata)?;
                return Ok(());
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("reading blob {}", path.display()));
            }
        }
        fs::create_dir_all(&self.dir)?;
        let temporary = path.with_file_name(format!(".{sha}-{}.tmp", Uuid::new_v4()));
        let copy_result = (|| -> Result<()> {
            let mut input =
                File::open(source).with_context(|| format!("opening blob {}", source.display()))?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .with_context(|| format!("creating {}", temporary.display()))?;
            let actual = stream_and_hash(&mut input, &mut output)?;
            if actual != sha {
                bail!("blob {} content does not match {sha}", source.display());
            }
            output.flush()?;
            Ok(())
        })();
        if let Err(error) = copy_result {
            drop(fs::remove_file(&temporary));
            return Err(error);
        }
        let linked = fs::hard_link(&temporary, &path);
        let removed = fs::remove_file(&temporary);
        match linked {
            Ok(()) => {
                if let Err(error) = removed {
                    return Err(error).with_context(|| format!("removing {}", temporary.display()));
                }
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(&path)
                    .with_context(|| format!("reading blob {}", path.display()))?;
                verify_file_stream(&path, sha, &metadata)
            }
            Err(error) => Err(error).with_context(|| format!("publishing {}", path.display())),
        }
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

fn verify_file_stream(path: &Path, sha: &str, metadata: &fs::Metadata) -> Result<()> {
    if !metadata.file_type().is_file() {
        bail!("blob {} is not a regular file", path.display());
    }
    let mut file = File::open(path).with_context(|| format!("reading blob {}", path.display()))?;
    let actual = stream_and_hash(&mut file, &mut io::sink())?;
    if actual != sha {
        bail!("blob {} content does not match {sha}", path.display());
    }
    Ok(())
}

fn stream_and_hash(reader: &mut dyn Read, writer: &mut dyn Write) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; STREAM_BUFFER_LEN];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let chunk = &buffer[..count];
        hasher.update(chunk);
        writer.write_all(chunk)?;
    }
    Ok(base16ct::lower::encode_string(&hasher.finalize()))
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

    #[test]
    fn put_file_streams_verifies_and_skips_matching_existing_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.bin");
        let data = vec![b'z'; 200_000];
        fs::write(&source, &data).unwrap();
        let sha = hash::sha256_hex(&data);
        let blobs = Blobs::new(dir.path().join("blobs"));
        blobs.put_file(&source, &sha).unwrap();
        assert_eq!(blobs.get(&sha).unwrap(), data);
        blobs.put_file(&source, &sha).unwrap();

        let wrong_sha = hash::sha256_hex(b"other");
        assert!(
            blobs
                .put_file(&source, &wrong_sha)
                .unwrap_err()
                .to_string()
                .contains("content does not match")
        );
        assert!(!dir.path().join("blobs").join(&wrong_sha).exists());
    }
}
