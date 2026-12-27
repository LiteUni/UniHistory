use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::str;

use anyhow::{Context, Result, bail};
use tempfile::TempPath;

use crate::digest::HashingReader;

const COMPRESSION_LEVEL: i32 = 1;
const MAX_ARCHIVE_MEMBERS: usize = 1_000_000;
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Streams bundle members into a sibling temporary file compressed with zstd and publishes atomically without overwriting.
pub(crate) struct Writer {
    tar: tar::Builder<zstd::stream::Encoder<'static, File>>,
    temp_path: TempPath,
}

impl Writer {
    pub(crate) fn new(output: &Path) -> Result<Self> {
        let parent = match output.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let temp = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("creating temporary bundle in {}", parent.display()))?;
        let (file, temp_path) = temp.into_parts();
        let encoder = zstd::stream::Encoder::new(file, COMPRESSION_LEVEL)
            .context("initializing bundle compressor")?;
        Ok(Self {
            tar: tar::Builder::new(encoder),
            temp_path,
        })
    }

    pub(crate) fn add(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let size = u64::try_from(bytes.len()).context("bundle member exceeds u64")?;
        let mut hdr = make_header(size);
        self.tar
            .append_data(&mut hdr, name, bytes)
            .with_context(|| format!("writing {name}"))
    }

    pub(crate) fn add_file(&mut self, name: &str, path: &Path) -> Result<()> {
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let size = file
            .metadata()
            .with_context(|| format!("reading metadata for {}", path.display()))?
            .len();
        let mut hdr = make_header(size);
        self.tar
            .append_data(&mut hdr, name, &mut file)
            .with_context(|| format!("writing {name}"))
    }

    pub(crate) fn finish(self, output: &Path) -> Result<()> {
        let encoder = self.tar.into_inner().context("finishing bundle archive")?;
        let mut file = encoder.finish().context("finishing bundle compression")?;
        file.flush().context("flushing bundle archive")?;
        drop(file);
        fs::hard_link(&self.temp_path, output)
            .with_context(|| format!("creating {}", output.display()))
    }
}

struct LimitedReader<'a, R> {
    inner: &'a mut R,
    remaining: &'a mut u64,
}

impl<R: Read> Read for LimitedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        let len = u64::try_from(count).unwrap_or(u64::MAX);
        if len > *self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bundle exceeds maximum allowed decompressed size",
            ));
        }
        *self.remaining -= len;
        Ok(count)
    }
}

/// Streams every regular-file member of the bundle at `path` to `visit`, returning the file SHA-256 when `compute_hash` is true.
pub(crate) fn read(
    path: &Path,
    compute_hash: bool,
    mut visit: impl FnMut(&str, &mut dyn Read) -> Result<()>,
) -> Result<String> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hashing = compute_hash.then(|| HashingReader::new(&file));
    let raw: &mut dyn Read = match hashing.as_mut() {
        Some(reader) => reader,
        None => &mut (&file),
    };
    let mut decoder = zstd::stream::Decoder::new(raw)
        .with_context(|| format!("decompressing {}", path.display()))?;
    let mut remaining = MAX_ARCHIVE_BYTES;
    let limited = LimitedReader {
        inner: &mut decoder,
        remaining: &mut remaining,
    };
    let mut archive = tar::Archive::new(limited);
    for (count, entry) in archive.entries()?.enumerate() {
        if count >= MAX_ARCHIVE_MEMBERS {
            bail!("bundle exceeds maximum allowed member count ({MAX_ARCHIVE_MEMBERS})");
        }
        let mut entry = entry?;
        let name_bytes = entry.path_bytes();
        let name = str::from_utf8(&name_bytes)
            .context("bundle member path is not valid UTF-8")?
            .to_owned();
        if !entry.header().entry_type().is_file() {
            bail!("bundle member `{name}` is not a regular file");
        }
        visit(&name, &mut entry).with_context(|| format!("reading {name}"))?;
    }
    drop(decoder);
    Ok(match hashing {
        Some(mut reader) => {
            io::copy(&mut reader, &mut io::sink())?;
            reader.finish()
        }
        None => String::new(),
    })
}

fn make_header(size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_cksum();
    header
}
