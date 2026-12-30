use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use tempfile::{Builder, TempDir};

const BUFFER_LEN: usize = 64 * 1024;

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    base16ct::lower::encode_string(&Sha256::digest(bytes))
}

pub(crate) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reader wrapper that hashes every raw byte consumed from `inner`.
pub(crate) struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R> HashingReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    pub(crate) fn finish(self) -> String {
        base16ct::lower::encode_string(&self.hasher.finalize())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.hasher.update(&buf[..count]);
        Ok(count)
    }
}

/// Creates a temporary directory restricted to the current user (`0700` on Unix).
pub(crate) fn private_tempdir() -> Result<TempDir> {
    private_builder()
        .tempdir()
        .context("creating temporary directory")
}

/// Creates a prefixed temporary directory inside `parent` restricted to the current user (`0700` on Unix).
pub(crate) fn private_tempdir_in(parent: &Path, prefix: &str) -> Result<TempDir> {
    private_builder()
        .prefix(prefix)
        .tempdir_in(parent)
        .with_context(|| format!("creating temporary directory in {}", parent.display()))
}

#[cfg(unix)]
fn private_builder() -> Builder<'static, 'static> {
    let mut builder = Builder::new();
    builder.permissions(fs::Permissions::from_mode(0o700));
    builder
}

#[cfg(not(unix))]
fn private_builder() -> Builder<'static, 'static> {
    Builder::new()
}

/// Reads `reader` up to `limit` bytes, bailing if the stream exceeds `limit`.
pub(crate) fn read_bounded(reader: &mut dyn Read, limit: u64, label: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        bail!("`{label}` exceeds maximum allowed size ({limit} bytes)");
    }
    Ok(bytes)
}

pub(crate) fn create_private_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))
}

/// Streams `reader` into a new `0600` file at `dest` and removes `dest` if the SHA-256 differs from `expected_hex`.
pub(crate) fn write_verified_stream(
    reader: &mut dyn Read,
    dest: &Path,
    expected_hex: &str,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        create_private_dir_all(parent)?;
    }
    let mut file = create_private_file(dest)?;
    let result = stream_and_verify(reader, &mut file, expected_hex).and_then(|()| {
        file.flush()?;
        Ok(())
    });
    if result.is_err() {
        drop(file);
        drop(fs::remove_file(dest));
    }
    result
}

/// Drains `reader` and verifies its SHA-256 equals `expected_hex` without writing to disk.
pub(crate) fn verify_stream(reader: &mut dyn Read, expected_hex: &str) -> Result<()> {
    stream_and_verify(reader, &mut io::sink(), expected_hex)
}

fn stream_and_verify(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    expected_hex: &str,
) -> Result<()> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; BUFFER_LEN];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let chunk = &buffer[..count];
        hasher.update(chunk);
        writer.write_all(chunk)?;
    }
    let actual = base16ct::lower::encode_string(&hasher.finalize());
    if actual != expected_hex {
        bail!("content does not match {expected_hex}");
    }
    Ok(())
}

pub(crate) fn create_private_dir_all(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting permissions on {}", path.display()))?;
    Ok(())
}

/// Joins a forward-slash relative path from a bundle onto `base`, rejecting traversal or OS-specific separators.
pub(crate) fn safe_join(base: &Path, relative: &str) -> Result<PathBuf> {
    if relative.is_empty() {
        return Ok(base.to_path_buf());
    }
    if relative.starts_with('/') || relative.contains('\\') || relative.contains('\0') {
        bail!("`{relative}` leaves its directory");
    }
    let mut joined = base.to_path_buf();
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            bail!("`{relative}` leaves its directory");
        }
        let mut components = Path::new(segment).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(part)), None) => joined.push(part),
            _ => bail!("`{relative}` leaves its directory"),
        }
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::Path;

    use super::{is_sha256_hex, safe_join, sha256_hex, write_verified_stream};

    #[test]
    fn validates_lowercase_sha256_digests() {
        let valid = sha256_hex(b"unihistory");
        assert!(is_sha256_hex(&valid), "expected valid digest");
        for invalid in [
            "",
            "abc",
            &valid.to_ascii_uppercase(),
            &"g".repeat(64),
            &format!("{valid}0"),
            "../aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(!is_sha256_hex(invalid), "expected {invalid:?} to fail");
        }
    }

    #[test]
    fn streams_verified_files_and_deletes_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        let data = vec![b'x'; 200_000];
        let digest = sha256_hex(&data);
        let good = dir.path().join("nested").join(&digest);
        write_verified_stream(&mut Cursor::new(&data), &good, &digest).unwrap();
        assert_eq!(fs::read(&good).unwrap(), data);

        let bad = dir.path().join("bad");
        let err = write_verified_stream(&mut Cursor::new(b"tampered"), &bad, &digest).unwrap_err();
        assert!(
            err.to_string().contains("content does not match"),
            "unexpected error: {err}"
        );
        assert!(!bad.exists(), "mismatched file must be deleted");
    }

    #[test]
    fn safe_join_rejects_traversal_and_accepts_normal_paths() {
        let base = Path::new("/tmp/root");
        assert_eq!(safe_join(base, "").unwrap(), base);
        assert_eq!(safe_join(base, "a/b/c.md").unwrap(), base.join("a/b/c.md"));

        for invalid in [
            "/",
            "/etc/passwd",
            ".",
            "..",
            "../escape",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            r"a\b",
            r"..\escape",
            "a\0b",
        ] {
            assert!(
                safe_join(base, invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
        #[cfg(windows)]
        assert!(
            safe_join(base, "C:/evil").is_err(),
            "expected drive prefix to be rejected on Windows"
        );
    }
}
