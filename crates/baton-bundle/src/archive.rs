use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use ruzstd::decoding::StreamingDecoder;

// Collects the members of a bundle in a temporary tar file, compressed into place once complete
pub(crate) struct Writer {
    tar: tar::Builder<File>,
}

impl Writer {
    pub(crate) fn new() -> Result<Writer> {
        Ok(Writer {
            tar: tar::Builder::new(tempfile::tempfile()?),
        })
    }

    pub(crate) fn add(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        self.tar.append_data(&mut header, name, bytes)?;
        Ok(())
    }

    pub(crate) fn add_file(&mut self, name: &str, path: &Path) -> Result<()> {
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        self.tar.append_file(name, &mut file)?;
        Ok(())
    }

    // Like every write of baton, a bundle never replaces an existing file
    pub(crate) fn finish(self, output: &Path) -> Result<()> {
        use std::io::{Seek, SeekFrom};

        use ruzstd::encoding::{CompressionLevel, compress};

        let mut tar = self.tar.into_inner()?;
        tar.seek(SeekFrom::Start(0))?;
        let file =
            File::create_new(output).with_context(|| format!("creating {}", output.display()))?;
        compress(tar, file, CompressionLevel::Fastest);
        Ok(())
    }
}

// Hands every member of the bundle at `path` to `visit`, in the order they were added
pub(crate) fn read(
    path: &Path,
    mut visit: impl FnMut(&str, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let decoder =
        StreamingDecoder::new(file).with_context(|| format!("decompressing {}", path.display()))?;
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        visit(&name, &mut entry).with_context(|| format!("reading {name}"))?;
    }
    Ok(())
}
