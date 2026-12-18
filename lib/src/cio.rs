//! Container file system operations.

use std::{
    io::{Read, SeekFrom, Write},
    path::{Path, PathBuf},
    pin::Pin,
};

use async_tempfile::TempFile;
use bytes::{Bytes, BytesMut};
use color_eyre::{
    eyre::{bail, Context, OptionExt},
    Result, Section, SectionExt,
};
use futures_lite::{Stream, StreamExt};
use os_str_bytes::OsStrBytesExt;
use serde::de::DeserializeOwned;
use tap::Pipe;
use tar::{Archive, Builder, Entry};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
    sync::mpsc,
};
use tokio_util::io::{ReaderStream, StreamReader};
use tracing::{debug, warn, Span};

use crate::{
    transform::{self, Chunk},
    Digest, FilterMatch, Filters, Layer, LayerMediaType, LayerMediaTypeFlag,
};

/// Unwrap a value, logging an error and performing the provided action if it fails.
macro_rules! unwrap_warn {
    ($expr:expr, $action:expr) => {
        unwrap_warn!($expr, $action,)
    };
    ($expr:expr, $action:expr, $($msg:tt)*) => {
        match $expr {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(error = ?e, $($msg)*);
                $action;
            }
        }
    };
}

/// Read a tar archive from a stream.
///
/// The `tar` crate is synchronous, so `work` runs on a blocking thread and the stream is read here
/// and sent to it in chunks. If this future is dropped, the next read in `work` returns an error,
/// so a stalled download doesn't keep the thread.
#[expect(
    clippy::disallowed_methods,
    reason = "the archive is read on a blocking thread"
)]
async fn read_tar<T: Send + 'static>(
    mut stream: impl Stream<Item = Chunk> + Unpin,
    work: impl FnOnce(Archive<ChunkReader>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, chunks) = mpsc::channel(16);
    let send_chunks = async move {
        while let Some(chunk) = stream.next().await {
            // After an error, the next chunk may not follow on from the last good one.
            // Stop here, so that every later read in `work` fails.
            let failed = chunk.is_err();
            if tx.send(Message::Chunk(chunk)).await.is_err() || failed {
                return;
            }
        }
        // This only fails if `work` finished without reading the whole stream.
        let _ = tx.send(Message::End).await;
    };

    let archive = Archive::new(ChunkReader {
        chunks,
        current: Bytes::new(),
        ended: false,
    });
    let mut work = std::pin::pin!(run_blocking(move || work(archive)));
    tokio::select! {
        result = &mut work => result,
        _ = send_chunks => work.await,
    }
}

/// Read a tar archive from a file on disk.
#[expect(
    clippy::disallowed_methods,
    reason = "the archive is read on a blocking thread"
)]
pub async fn read_tar_file<T: Send + 'static>(
    path: &Path,
    work: impl FnOnce(Archive<std::fs::File>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let path = path.to_owned();
    run_blocking(move || {
        let file = std::fs::File::open(path).context("open tarball")?;
        work(Archive::new(file))
    })
    .await
}

/// Run `work` on a blocking thread, inside the current span.
async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let span = Span::current();
    tokio::task::spawn_blocking(move || span.in_scope(work))
        .await
        .context("join blocking task")?
}

/// Write a tar archive to a file on disk.
///
/// The `tar` crate is synchronous, so every write runs on a blocking thread.
/// Call `finish` to complete the archive. If a `TarWriter` is dropped first, the file is left
/// without its end-of-archive marker, and nothing is written on the async thread.
pub struct TarWriter(Option<Builder<TarFile>>);

impl TarWriter {
    /// Create the file at `path`, replacing any file already there.
    #[expect(
        clippy::disallowed_methods,
        reason = "the builder is only written to on a blocking thread"
    )]
    pub async fn create(path: &Path) -> Result<Self> {
        let path = path.to_owned();
        run_blocking(move || {
            let file = std::fs::File::create(path).context("create tarball")?;
            let builder = Builder::new(TarFile {
                file,
                discard: false,
            });
            Ok(Self(Some(builder)))
        })
        .await
    }

    /// Add the file at `path` to the archive as `name`.
    ///
    /// If this fails or is cancelled, the archive may end partway through an entry,
    /// so every later call to this writer fails too.
    pub async fn append(&mut self, path: &Path, name: impl AsRef<Path>) -> Result<()> {
        let mut builder = self
            .0
            .take()
            .ok_or_eyre("an earlier write failed or was cancelled")?;
        let (path, name) = (path.to_owned(), name.as_ref().to_owned());
        let mut builder = run_blocking(move || {
            let appended = builder.append_path_with_name(path, name);
            // If the caller stops waiting, the builder is dropped wherever the task's handle is
            // dropped, which may be an async thread. Discard first, so that drop writes nothing.
            // After a failed append, this also leaves out the end-of-archive marker.
            builder.get_mut().discard = true;
            appended.context("append to tarball")?;
            Ok(builder)
        })
        .await?;
        builder.get_mut().discard = false;
        self.0 = Some(builder);
        Ok(())
    }

    /// Write the end-of-archive marker and flush the file to disk.
    pub async fn finish(mut self) -> Result<()> {
        let builder = self
            .0
            .take()
            .ok_or_eyre("an earlier write failed or was cancelled")?;
        run_blocking(move || {
            let tar = builder.into_inner().context("finish tarball")?;
            tar.file.sync_all().context("sync tarball")
        })
        .await
    }
}

impl Drop for TarWriter {
    fn drop(&mut self) {
        // Dropping a `tar::Builder` writes the end-of-archive marker.
        // Discard it, so the drop doesn't write on the async thread.
        if let Some(builder) = self.0.as_mut() {
            builder.get_mut().discard = true;
        }
    }
}

/// The file a `TarWriter` writes to.
/// Once `discard` is set, writes succeed without writing anything.
struct TarFile {
    file: std::fs::File,
    discard: bool,
}

impl Write for TarFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.discard {
            return Ok(buf.len());
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.discard {
            return Ok(());
        }
        self.file.flush()
    }
}

enum Message {
    Chunk(Chunk),
    End,
}

/// Reads chunks sent from async code. Only use this on a blocking thread.
struct ChunkReader {
    chunks: mpsc::Receiver<Message>,
    current: Bytes,
    ended: bool,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.current.is_empty() && !self.ended {
            match self.chunks.blocking_recv() {
                Some(Message::Chunk(chunk)) => self.current = chunk?,
                Some(Message::End) => self.ended = true,
                None => return Err(std::io::Error::other("the stream stopped early")),
            }
        }

        let len = buf.len().min(self.current.len());
        buf[..len].copy_from_slice(&self.current.split_to(len));
        Ok(len)
    }
}

/// Hash the specified file on disk.
pub async fn file_digest(path: &Path) -> Result<Digest> {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    let mut file = tokio::fs::File::open(path).await.context("open file")?;
    let mut buffer = BytesMut::with_capacity(1024);
    while let Ok(n) = file.read_buf(&mut buffer).await {
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        buffer.clear();
    }

    let hash = hasher.finalize().to_vec();
    Ok(Digest::from_hash(hash))
}

/// Transform an OCI image layer (based on its media type) into its underlying tarball.
/// Foreign layers return `None`.
#[tracing::instrument(skip(stream))]
pub fn peel_layer(
    layer: &Layer,
    stream: impl Stream<Item = Chunk> + Unpin + 'static,
) -> Option<Pin<Box<dyn Stream<Item = Chunk>>>> {
    // Applying the layer requires interpreting the layer's media type.
    match &layer.media_type {
        // Standard OCI layers.
        LayerMediaType::Oci(flags) => {
            // Foreign layers are skipped, as they would if you ran `docker pull`.
            // This causes an extra iteration over the flags for layers that aren't foreign,
            // but the flag count is small and this saves us the complexity of setting up layer transforms
            // and then discarding them if this flag is encountered.
            if flags.contains(&LayerMediaTypeFlag::Foreign) {
                warn!("skip: foreign layer");
                return None;
            }

            Some(match flags.as_slice() {
                // No flags; this means the layer is uncompressed.
                [] => Box::pin(stream),

                // The layer is compressed with zstd.
                [LayerMediaTypeFlag::Zstd] => Box::pin(transform::zstd(stream)),

                // The layer is compressed with gzip.
                [LayerMediaTypeFlag::Gzip] => Box::pin(transform::gzip(stream)),

                // The layer has a more complicated set of flags.
                // For this, we fall back to the generic sequence operator.
                _ => Box::pin(transform::sequence(stream, flags)),
            })
        }
    }
}

/// Sink the stream into a temporary file.
#[tracing::instrument(skip(stream))]
pub async fn collect_tmp<E: std::error::Error + Send + Sync + 'static>(
    mut stream: impl Stream<Item = Result<Bytes, E>> + Unpin,
) -> Result<TempFile> {
    let file = TempFile::new().await.context("create temp file")?;
    let mut writer = BufWriter::new(file);

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("read chunk")?;
        writer.write_all(&chunk).await.context("write chunk")?;
    }
    writer.flush().await.context("flush writer")?;

    let file = writer.into_inner();
    file.sync_all().await.context("sync file")?;
    Ok(file)
}

/// Buffer the contents of a byte stream.
/// Limited to 100MB of memory.
#[tracing::instrument(skip(stream))]
pub async fn collect_buf(stream: impl Stream<Item = Chunk> + Unpin) -> Result<Bytes> {
    let mut read = StreamReader::new(stream.take(100 * 1024 * 1024));
    let mut buf = Vec::new();
    read.read_to_end(&mut buf).await.context("read file")?;
    Ok(Bytes::from(buf))
}

/// Collect the contents of a byte stream and parse them as JSON.
/// Limited to 100MB of buffered memory; the parsed JSON object can be larger.
#[tracing::instrument(skip(stream))]
pub async fn collect_json<T: DeserializeOwned>(
    stream: impl Stream<Item = Chunk> + Unpin,
) -> Result<T> {
    let content = collect_buf(stream).await?;
    serde_json::from_slice(&content)
        .context("parse json")
        .with_section(|| display_maybe_json(&content).header("Content"))
}

fn display_maybe_json(content: &[u8]) -> String {
    if content.iter().take(8000).any(|&b| b == b'\0') {
        String::from("<binary>")
    } else if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&content) {
        json.to_string()
    } else {
        String::from_utf8_lossy(content).to_string()
    }
}

/// Read a the buffered contents of a specific file out of a tarball.
/// Returns the parsed contents and path of the first file for which the closure evaluates to `true`.
/// If no file is found, this function returns `None`.
#[tracing::instrument(skip(closure))]
pub async fn extract_json<T: DeserializeOwned>(
    tarball: &Path,
    closure: impl Fn(&Path) -> bool + Send + 'static,
) -> Result<Option<T>> {
    match extract_file(tarball, closure).await? {
        Some(stream) => collect_json(stream).await.map(Some),
        None => Ok(None),
    }
}

/// Read a the buffered contents of a specific file out of a tarball.
/// Returns the contents of the first file for which the closure evaluates to `true`.
/// If no file is found, this function returns `None`.
#[tracing::instrument(skip(closure))]
pub async fn extract_file_buf(
    tarball: &Path,
    closure: impl Fn(&Path) -> bool + Send + 'static,
) -> Result<Option<Bytes>> {
    match extract_file(tarball, closure).await? {
        Some(stream) => collect_buf(stream).await.map(Some),
        None => Ok(None),
    }
}

/// Read a the contents of a specific file out of a tarball.
/// Returns the contents of the first file for which the closure evaluates to `true`.
/// If no file is found, this function returns `None`.
#[tracing::instrument(skip(closure))]
pub async fn extract_file(
    tarball: &Path,
    closure: impl Fn(&Path) -> bool + Send + 'static,
) -> Result<Option<impl Stream<Item = Chunk>>> {
    let found = read_tar_file(tarball, move |mut archive| {
        let mut found = None;
        for entry in archive.entries().context("read entries")? {
            let entry = entry.context("read entry")?;
            let path = entry.path().context("read entry path")?;
            if !closure(&path) {
                continue;
            }

            // The content of a sparse file isn't stored as one block, so it can't be read by offset.
            if entry.header().entry_type().is_gnu_sparse() {
                bail!("sparse files are not supported: {path:?}");
            }

            debug!(?path, "extracting file");
            found = Some((entry.raw_file_position(), entry.size()));
            break;
        }
        Ok(found.map(|(offset, size)| (archive.into_inner(), offset, size)))
    })
    .await?;
    let Some((file, offset, size)) = found else {
        return Ok(None);
    };

    // The file is stored uncompressed at a known offset, so it can be streamed with async reads
    // instead of keeping a blocking thread until the caller has read all of it.
    let mut file = tokio::fs::File::from_std(file);
    let len = file.metadata().await.context("read tarball size")?.len();
    if offset.checked_add(size).is_none_or(|end| end > len) {
        bail!("tarball is truncated: {}", tarball.display());
    }
    file.seek(SeekFrom::Start(offset))
        .await
        .context("seek to file in tarball")?;

    Ok(Some(ReaderStream::new(file.take(size))))
}

/// Apply a layer diff tarball to a location on disk.
#[tracing::instrument(skip(stream))]
pub async fn apply_tarball(
    path_filters: &Filters,
    stream: impl Stream<Item = Chunk> + Unpin,
    output: &Path,
) -> Result<()> {
    let (path_filters, output) = (path_filters.clone(), output.to_owned());
    read_tar(stream, move |archive| {
        apply_archive(&path_filters, archive, &output)
    })
    .await
}

fn apply_archive(
    path_filters: &Filters,
    mut archive: Archive<impl Read>,
    output: &Path,
) -> Result<()> {
    // `tar` ignores the umask, so without this a file that is writable by everyone in the image
    // would also be writable by every user on this machine.
    archive.set_mask(0o022);

    // Future improvement: the OCI spec guarantees that paths will not repeat within the same layer,
    // so we could concurrently read files and apply them to disk.
    // The overall archive is streaming so we'd need to buffer the entries,
    // but assuming disk is the bottleneck this might speed up the process significantly.
    // We could also of course write the tar to disk and then extract it concurrently
    // without buffering- maybe we could read the tar entries while streaming to disk,
    // and then divide them among workers that apply them to disk concurrently?
    for entry in archive.entries().context("read entries from tar")? {
        let mut entry = entry.context("read entry")?;
        let path = unwrap_warn!(entry.path(), continue, "read entry path");

        // Paths inside the container are relative to the root of the container;
        // we need to convert them to be relative to the output directory.
        let path = output.join(path);

        if !path_filters.matches(&path) {
            debug!(?path, "skip: path filter");
            continue;
        }

        // Whiteout files delete the file from the filesystem.
        if let Some(path) = is_whiteout(&path) {
            unwrap_warn!(std::fs::remove_file(&path), continue, "whiteout: {path:?}");
            debug!(?path, "whiteout");
            continue;
        }

        // The tar library mostly handles symlinks properly, but still allows them to link to absolute paths.
        // This doesn't technically break anything from a security standpoint, but might for analysis.
        // Intercept its handling of absolute symlinks to handle this case.
        if entry.header().entry_type().is_symlink() {
            let handled = unwrap_warn!(
                safe_symlink(&entry, output),
                continue,
                "create symlink {path:?}"
            );

            // But if the function didn't handle it, fall back to the default behavior.
            if handled {
                continue;
            }
        }

        // Future improvement: symlinks are unpacked with the same destination as written in the actual container;
        // this means e.g. they can link to files outside of the output directory
        // (the example case I found was in `usr/bin`, linking to `/bin/`).
        // I don't _think_ this matters for now given how we're using this today, but it's technically incorrect.
        // To fix this we need to re-implement the logic in `unpack_in` to rewrite symlink destinations.

        // Otherwise, apply the file as normal.
        // Both _new_ and _changed_ files are handled the same way:
        // the layer contains the entire file content, so we just overwrite the file.
        if !unwrap_warn!(
            unpack_entry(&mut entry, output),
            continue,
            "unpack {path:?}"
        ) {
            warn!(?path, "skip: tried to write outside of output directory");
            continue;
        }

        debug!(?path, "apply");
    }

    Ok(())
}

/// Unpack a single entry into the output directory.
/// Returns false if the entry was skipped because its path is outside of the output directory.
///
/// Unlike [`Entry::unpack_in`], this makes sure that the owner can read and write what was unpacked.
/// Layers may contain read-only directories, and only root could create the files inside them.
#[tracing::instrument(skip(entry))]
fn unpack_entry(entry: &mut Entry<'_, impl Read>, output: &Path) -> std::io::Result<bool> {
    let kind = entry.header().entry_type();

    // `tar` sets the modification time after the permissions,
    // which fails for a directory that the owner can't read.
    if kind.is_dir() && entry.header().mode().is_ok_and(|mode| mode & 0o400 == 0) {
        entry.set_preserve_mtime(false);
    }

    #[cfg(unix)]
    let destination = unpack_destination(output, &entry.path()?);
    #[cfg(unix)]
    let existing = destination.as_deref().and_then(file_id);

    // `tar` would create missing parent directories with the permissions the umask allows,
    // so other users in the group could add files to them while the entry is unpacked.
    #[cfg(unix)]
    if let Some(path) = &destination {
        create_parents(output, path)?;
    }

    let unpacked = entry.unpack_in(output);

    #[cfg(unix)]
    if let Some(path) = destination {
        // If unpacking failed partway, `tar` may have created the file without setting its mode.
        // Only change what this unpack created, and only inside `output`:
        // `tar` may have failed before it checked the path.
        // An entry such as `./` unpacks to `output` itself, and `tar` leaves it alone.
        let restrict = path != output
            && match &unpacked {
                Ok(unpacked) => *unpacked,
                Err(_) => is_inside(output, &path) && file_id(&path) != existing,
            };

        // A hard link is another name for a file that was already unpacked, and that file may also
        // have names outside `output`, so its permissions are left alone.
        if restrict && !kind.is_hard_link() {
            // Check what `tar` created instead of the entry type, because they can differ:
            // `tar` creates a regular file for device files, FIFOs and unknown types,
            // and a directory for an old-style entry whose path ends in `/`.
            // Some entries, such as PAX global headers, create nothing.
            let owner = match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => Some(0o700),
                Ok(metadata) if metadata.is_file() => Some(0o600),
                _ => None,
            };

            // `tar` doesn't set permissions when the mode in the header can't be parsed,
            // so this also removes write access for other users, as the archive's mask does.
            if let Some(owner) = owner {
                let restricted = restrict_permissions(&path, owner);
                if unpacked.is_ok() {
                    restricted?;
                }
            }
        }
    }

    unpacked
}

/// Remove write access for group and other users from `path`, and add the `owner` bits.
#[cfg(unix)]
fn restrict_permissions(path: &Path, owner: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = std::fs::symlink_metadata(path)?.permissions();
    let mode = (permissions.mode() | owner) & !0o022;
    if permissions.mode() != mode {
        permissions.set_mode(mode);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

/// Where [`Entry::unpack_in`] unpacks an entry, or `None` if it skips the entry
/// because its path contains `..`.
#[cfg(unix)]
fn unpack_destination(output: &Path, entry_path: &Path) -> Option<PathBuf> {
    let mut path = output.to_path_buf();
    for part in entry_path.components() {
        match part {
            std::path::Component::Normal(part) => path.push(part),
            std::path::Component::ParentDir => return None,
            _ => {}
        }
    }
    Some(path)
}

/// Create the parent directories of `path` inside `output` that don't exist yet,
/// without write access for group and other users.
///
/// Like [`Entry::unpack_in`], this only creates a directory inside `output`.
/// If one isn't, this stops, and `unpack_in` reports the error.
#[cfg(unix)]
fn create_parents(output: &Path, path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let missing = path
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != output && std::fs::symlink_metadata(dir).is_err())
        .collect::<Vec<_>>();
    for dir in missing.into_iter().rev() {
        if !is_inside(output, dir) {
            return Ok(());
        }
        match std::fs::DirBuilder::new().mode(0o755).create(dir) {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err),
            _ => {}
        }
    }
    Ok(())
}

/// The device and inode of the file at `path`, without following a symlink there.
#[cfg(unix)]
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Whether the directory that holds `path` is inside `output`, after following symlinks.
#[cfg(unix)]
fn is_inside(output: &Path, path: &Path) -> bool {
    let parent = path.parent().and_then(|parent| parent.canonicalize().ok());
    let output = output.canonicalize().ok();
    parent
        .zip(output)
        .is_some_and(|(parent, output)| parent.starts_with(output))
}

/// Enumerate files in a tarball.
#[tracing::instrument(skip(stream))]
pub async fn enumerate_tarball(stream: impl Stream<Item = Chunk> + Unpin) -> Result<Vec<String>> {
    read_tar(stream, |mut archive| {
        let mut files = Vec::new();
        for entry in archive.entries().context("read entries from tar")? {
            let entry = entry.context("read entry")?;
            let path = unwrap_warn!(entry.path(), continue, "read entry path");
            debug!(?path, "enumerate");
            files.push(path.to_string_lossy().to_string());
        }
        Ok(files)
    })
    .await
}

/// Special handling for symlinks that link to an absolute path.
/// It effectively forces the destination into a path relative to the output directory.
///
/// Returns true if the symlink was handled;
/// false if the symlink should fall back to standard handling from `tar`.
#[tracing::instrument(skip(entry))]
fn safe_symlink(entry: &Entry<'_, impl Read>, dir: &Path) -> Result<bool> {
    let header = entry.header();
    let kind = header.entry_type();
    if !kind.is_symlink() {
        return Ok(false);
    }

    let link = entry.path().context("read symlink source")?;
    let target = header
        .link_name()
        .context("read symlink target")?
        .ok_or_eyre("no symlink target")?;

    // If the target is relative, we should let `tar` handle it;
    // this function only needs to intercept absolute symlinks.
    if !target.is_absolute() {
        return Ok(false);
    }

    let safe_link = dir.join(&link);
    let safe_target = dir.join(strip_root(&target));

    let rel_target = compute_symlink_target(&safe_link, &safe_target)
        .with_context(|| format!("compute relative path from {safe_link:?} to {safe_target:?}"))?;
    debug!(
        ?link,
        ?target,
        ?safe_link,
        ?safe_target,
        ?rel_target,
        "create symlink"
    );

    if let Some(parent) = safe_link.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        // Other users can't write to the directories this creates, whatever the umask allows.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o755);
        builder.create(parent).context("create parent directory")?;
    }

    symlink(&rel_target, &safe_link)
        .map(|_| true)
        .with_context(|| {
            format!("create symlink from {safe_link:?} to {safe_target:?} as {rel_target:?}")
        })
}

/// Compute the relative path from a source to a destination.
#[tracing::instrument]
pub fn compute_symlink_target(src: &Path, dst: &Path) -> Result<PathBuf> {
    let common_prefix = src
        .components()
        .zip(dst.components())
        .by_ref()
        .take_while(|(src, dst)| src == dst)
        .map(|(src, _)| src)
        .collect::<PathBuf>();

    let src_rel = src
        .strip_prefix(&common_prefix)
        .context("strip common prefix from src")?;
    let dst_rel = dst
        .strip_prefix(&common_prefix)
        .context("strip common prefix from dst")?;

    // `bridge` is the path from the source to the common prefix.
    let bridge = src_rel
        .components()
        .skip(1)
        .map(|_| "..")
        .collect::<PathBuf>();
    let rel = bridge.join(dst_rel);

    // `.` indicates that the source and destination are the same file.
    if rel.to_string_lossy().is_empty() {
        Ok(PathBuf::from("."))
    } else {
        Ok(rel)
    }
}

/// Strips any root and prefix from a path, if they exist.
pub fn strip_root(path: impl AsRef<Path>) -> PathBuf {
    path.as_ref()
        .components()
        .filter(|c| {
            !matches!(
                c,
                std::path::Component::Prefix(_) | std::path::Component::RootDir
            )
        })
        .pipe(PathBuf::from_iter)
}

#[cfg(windows)]
fn symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(src, dst)
}

#[cfg(any(unix, target_os = "redox"))]
fn symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

/// Returns the path to the file that would be deleted by a whiteout file, if the path is a whiteout file.
/// If the path is not a whiteout file, returns `None`.
fn is_whiteout(path: &Path) -> Option<PathBuf> {
    const WHITEOUT_PREFIX: &str = ".wh.";

    // If the file doesn't have a name, it's not a whiteout file.
    // Similarly if it doesn't have the prefix, it's also not a whiteout file.
    let name = path.file_name()?.strip_prefix(WHITEOUT_PREFIX)?;
    Some(match path.parent() {
        Some(parent) => PathBuf::from(parent).join(name),
        None => PathBuf::from(name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use simple_test_case::test_case;
    use tar::{EntryType, Header};

    #[test]
    fn test_is_whiteout() {
        assert_eq!(None, is_whiteout(Path::new("foo")));
        assert_eq!(
            Some(PathBuf::from("foo")),
            is_whiteout(Path::new(".wh.foo")),
        );
    }

    #[test_case(Path::new("/a/b/c"), Path::new("/a/b/d/e/f"), PathBuf::from("d/e/f"); "one_level")]
    #[test_case(Path::new("/usr/local/bin/ls"), Path::new("/bin/ls"), PathBuf::from("../../../bin/ls"); "usr_local_bin_to_bin")]
    #[test_case(Path::new("/usr/local/bin/ls"), Path::new("/usr/bin/ls"), PathBuf::from("../../bin/ls"); "usr_local_bin_to_usr_bin")]
    #[test_case(Path::new("/usr/local/bin/ls"), Path::new("/usr/local/bin/ls"), PathBuf::from("."); "same_file")]
    #[test_case(Path::new("/usr/local/bin/eza"), Path::new("/usr/local/bin/ls"), PathBuf::from("ls"); "same_dir")]
    #[tokio::test]
    async fn compute_symlink_target(src: &Path, dst: &Path, expected: PathBuf) -> Result<()> {
        let relative = compute_symlink_target(src, dst)?;
        pretty_assertions::assert_eq!(expected, relative);
        Ok(())
    }

    enum Node {
        Dir(u32),
        File(u32, &'static str),
        Symlink(&'static str),
    }

    #[expect(clippy::disallowed_methods, reason = "writes to memory in a test")]
    fn layer(nodes: &[(&str, Node)]) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        for (path, node) in nodes {
            let mut header = Header::new_gnu();
            let content = match node {
                Node::Dir(mode) => {
                    header.set_entry_type(EntryType::Directory);
                    header.set_mode(*mode);
                    ""
                }
                Node::File(mode, content) => {
                    header.set_entry_type(EntryType::Regular);
                    header.set_mode(*mode);
                    content
                }
                Node::Symlink(target) => {
                    header.set_entry_type(EntryType::Symlink);
                    header.set_mode(0o777);
                    header.set_link_name(target).expect("set link name");
                    ""
                }
            };
            header.set_size(content.len() as u64);
            header.set_cksum();
            builder
                .append_data(&mut header, path, content.as_bytes())
                .expect("append entry");
        }
        builder.into_inner().expect("finish layer")
    }

    fn chunks(content: &[u8]) -> impl Stream<Item = Chunk> + Unpin {
        futures_lite::stream::iter([Ok(Bytes::copy_from_slice(content))])
    }

    async fn apply(content: &[u8], output: &Path) -> Result<()> {
        apply_tarball(&Filters::parse_glob(["**"])?, chunks(content), output).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn later_layer_replaces_file_with_symlink() -> Result<()> {
        let output = async_tempfile::TempDir::new().await?;
        let lower = layer(&[
            ("bin/sh", Node::File(0o755, "old")),
            ("bin/link", Node::Symlink("old-target")),
            ("bin/new", Node::File(0o755, "new")),
        ]);
        let upper = layer(&[
            ("bin/sh", Node::Symlink("new")),
            ("bin/link", Node::Symlink("new")),
        ]);

        apply(&lower, output.dir_path()).await?;
        apply(&upper, output.dir_path()).await?;

        for link in ["bin/sh", "bin/link"] {
            let target = tokio::fs::read_link(output.dir_path().join(link)).await?;
            assert_eq!(target, Path::new("new"), "{link} points to new target");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unpacked_files_are_only_writable_by_owner() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let output = async_tempfile::TempDir::new().await?;
        let content = layer(&[
            ("tmp", Node::Dir(0o777)),
            ("tmp/script", Node::File(0o777, "content")),
        ]);

        apply(&content, output.dir_path()).await?;

        for path in ["tmp", "tmp/script"] {
            let metadata = tokio::fs::metadata(output.dir_path().join(path)).await?;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o755, "{path}");
        }
        Ok(())
    }

    /// Sets the umask until dropped.
    /// The umask applies to the whole process, so tests that use this rely on nextest
    /// running each test in its own process.
    #[cfg(unix)]
    struct Umask(rustix::fs::Mode);

    #[cfg(unix)]
    impl Umask {
        fn set(mask: rustix::fs::RawMode) -> Self {
            let mask = rustix::fs::Mode::from_raw_mode(mask);
            Self(rustix::process::umask(mask))
        }
    }

    #[cfg(unix)]
    impl Drop for Umask {
        fn drop(&mut self) {
            rustix::process::umask(self.0);
        }
    }

    /// A layer doesn't have to list the directories its files are in.
    #[cfg(unix)]
    #[tokio::test]
    async fn unlisted_parent_directories_are_only_writable_by_owner() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let _umask = Umask::set(0o002);

        let output = async_tempfile::TempDir::new().await?;
        let content = layer(&[
            ("nested/deeper/file", Node::File(0o644, "content")),
            ("links/bin", Node::Symlink("/usr/bin")),
        ]);

        apply(&content, output.dir_path()).await?;

        for path in ["nested", "nested/deeper", "links"] {
            let metadata = tokio::fs::symlink_metadata(output.dir_path().join(path)).await?;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o755, "{path}");
        }
        Ok(())
    }

    /// Another user in the group must not be able to add files to a new directory
    /// while the rest of the layer downloads.
    #[cfg(unix)]
    #[tokio::test]
    async fn unlisted_parent_directories_are_protected_during_unpack() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let _umask = Umask::set(0o002);
        let output = async_tempfile::TempDir::new().await?;
        let content = layer(&[("nested/deeper/file", Node::File(0o644, "content"))]);

        let (tx, rx) = tokio::sync::mpsc::channel::<Chunk>(4);
        let stream = futures_lite::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|chunk| (chunk, rx))
        });
        let dir = output.dir_path().to_owned();
        let apply = tokio::spawn(async move {
            let filters = Filters::parse_glob(["**"])?;
            apply_tarball(&filters, Box::pin(stream), &dir).await
        });

        // Send the header and part of the content, then wait for the file to appear.
        tx.send(Ok(Bytes::copy_from_slice(&content[..512 + 3])))
            .await?;
        let file = output.dir_path().join("nested/deeper/file");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !file.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(file.exists(), "file created");

        for path in ["nested", "nested/deeper"] {
            let metadata = tokio::fs::symlink_metadata(output.dir_path().join(path)).await?;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o755, "{path}");
        }

        tx.send(Ok(Bytes::copy_from_slice(&content[512 + 3..])))
            .await?;
        drop(tx);
        apply.await.context("join apply")?
    }

    /// `tar` rejects a directory entry where a file already exists, without changing the file.
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_unpack_leaves_existing_file_alone() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let output = async_tempfile::TempDir::new().await?;
        let existing = output.dir_path().join("shared");
        tokio::fs::write(&existing, "content").await?;
        tokio::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o664)).await?;

        apply(&layer(&[("shared", Node::Dir(0o755))]), output.dir_path()).await?;

        let metadata = tokio::fs::symlink_metadata(&existing).await?;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o664);
        Ok(())
    }

    /// `tar` creates a file before copying its content, and sets its mode only after that.
    #[cfg(unix)]
    #[tokio::test]
    async fn file_cut_off_partway_is_only_writable_by_owner() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let _umask = Umask::set(0);
        let output = async_tempfile::TempDir::new().await?;
        let content = layer(&[("a", Node::File(0o400, "content"))]);

        // Cut the archive inside the content of the file.
        let _ = apply(&content[..512 + 3], output.dir_path())
            .await
            .expect_err("apply truncated layer");

        let metadata = tokio::fs::metadata(output.dir_path().join("a")).await?;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o644);
        Ok(())
    }

    /// Layers built with `tar -c .` start with a `./` entry, which unpacks to the output directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn current_directory_entry_leaves_output_alone() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let output = async_tempfile::TempDir::new().await?;
        let permissions = std::fs::Permissions::from_mode(0o775);
        tokio::fs::set_permissions(output.dir_path(), permissions).await?;

        apply(&layer(&[("./", Node::Dir(0o755))]), output.dir_path()).await?;

        let metadata = tokio::fs::metadata(output.dir_path()).await?;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o775);
        Ok(())
    }

    /// A PAX global header is returned as an entry, but `tar` creates nothing for it.
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "writes to memory in a test")]
    async fn pax_global_header_unpacks_without_error() -> Result<()> {
        let mut builder = Builder::new(Vec::new());
        let mut header = Header::new_ustar();
        header.set_entry_type(EntryType::XGlobalHeader);
        header.set_size(0);
        builder.append_data(&mut header, "pax_global_header", std::io::empty())?;
        let content = builder.into_inner()?;

        let output = async_tempfile::TempDir::new().await?;
        let dir = output.dir_path().to_owned();
        read_tar(chunks(&content), move |mut archive| {
            for entry in archive.entries()? {
                unpack_entry(&mut entry?, &dir).context("unpack entry")?;
            }
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn unpacks_files_inside_read_only_directories() -> Result<()> {
        let output = async_tempfile::TempDir::new().await?;
        let content = layer(&[
            ("store", Node::Dir(0o555)),
            ("store/pkg", Node::Dir(0o000)),
            ("store/pkg/file", Node::File(0o000, "content")),
        ]);

        apply(&content, output.dir_path()).await?;

        let file = output.dir_path().join("store/pkg/file");
        assert_eq!(tokio::fs::read_to_string(file).await?, "content");
        Ok(())
    }

    /// `tar` unpacks contiguous files as regular files, and ignores modes that it can't parse.
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "writes to memory in a test")]
    async fn unpacks_unusual_entries() -> Result<()> {
        let mut builder = Builder::new(Vec::new());

        let mut dir = Header::new_gnu();
        dir.set_entry_type(EntryType::Directory);
        dir.set_size(0);
        dir.as_old_mut().mode = *b"invalid\0";
        builder.append_data(&mut dir, "dir", std::io::empty())?;

        let mut file = Header::new_gnu();
        file.set_entry_type(EntryType::Continuous);
        file.set_size(7);
        file.set_mode(0o000);
        builder.append_data(&mut file, "contiguous", b"content".as_slice())?;

        let output = async_tempfile::TempDir::new().await?;
        apply(&builder.into_inner()?, output.dir_path()).await?;

        assert!(output.dir_path().join("dir").is_dir());
        let file = output.dir_path().join("contiguous");
        assert_eq!(tokio::fs::read_to_string(file).await?, "content");
        Ok(())
    }

    /// `tar` creates regular files for device files and unknown types, and a directory for an
    /// old-style entry whose path ends in `/`. The owner can read and write all of them.
    #[cfg(unix)]
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "writes to memory in a test")]
    async fn owner_can_use_entries_unpacked_as_another_type() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let mut builder = Builder::new(Vec::new());
        for (path, kind) in [
            ("device", EntryType::Char),
            ("unknown", EntryType::new(b'Z')),
        ] {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(7);
            header.set_mode(0o000);
            builder.append_data(&mut header, path, b"content".as_slice())?;
        }

        // `set_path` removes the trailing `/`, so this writes the name directly.
        let mut dir = Header::new_old();
        dir.as_old_mut().name[..4].copy_from_slice(b"old/");
        dir.set_entry_type(EntryType::Regular);
        dir.set_size(0);
        dir.set_mode(0o000);
        dir.set_cksum();
        builder.append(&dir, std::io::empty())?;

        let mut file = Header::new_gnu();
        file.set_size(7);
        file.set_mode(0o644);
        builder.append_data(&mut file, "old/file", b"content".as_slice())?;

        let output = async_tempfile::TempDir::new().await?;
        apply(&builder.into_inner()?, output.dir_path()).await?;

        for path in ["device", "unknown", "old/file"] {
            let path = output.dir_path().join(path);
            assert_eq!(
                tokio::fs::read_to_string(&path).await?,
                "content",
                "{path:?}"
            );
        }
        let mode = tokio::fs::metadata(output.dir_path().join("old"))
            .await?
            .permissions()
            .mode();
        assert_eq!(mode & 0o700, 0o700, "owner can use old/");
        Ok(())
    }

    /// A hard link added by a layer doesn't change the permissions of the file it links to.
    #[cfg(unix)]
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "writes to memory in a test")]
    async fn hard_link_keeps_target_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let outside = async_tempfile::TempDir::new().await?;
        let target = outside.dir_path().join("target");
        tokio::fs::write(&target, "content").await?;
        tokio::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).await?;

        let output = async_tempfile::TempDir::new().await?;
        tokio::fs::hard_link(&target, output.dir_path().join("existing")).await?;

        let mut builder = Builder::new(Vec::new());
        let mut link = Header::new_gnu();
        link.set_entry_type(EntryType::Link);
        link.set_size(0);
        builder.append_link(&mut link, "copy", "existing")?;
        apply(&builder.into_inner()?, output.dir_path()).await?;

        let mode = tokio::fs::metadata(&target).await?.permissions().mode();
        assert_eq!(mode & 0o777, 0o444, "target unchanged");
        Ok(())
    }

    #[tokio::test]
    async fn truncated_layer_is_an_error() {
        let output = async_tempfile::TempDir::new().await.expect("tempdir");
        let content = layer(&[("a", Node::File(0o644, "a")), ("b", Node::File(0o644, "b"))]);

        // Each small file takes a 512 byte header and a 512 byte data block,
        // so this cuts the archive inside the header of the second file.
        let truncated = &content[..1024 + 100];
        let _ = apply(truncated, output.dir_path())
            .await
            .expect_err("apply truncated layer");
        let _ = enumerate_tarball(chunks(truncated))
            .await
            .expect_err("enumerate truncated layer");
    }

    #[tokio::test]
    async fn extracts_one_file_from_tarball() -> Result<()> {
        let dir = async_tempfile::TempDir::new().await?;
        let tarball = dir.dir_path().join("image.tar");
        let content = layer(&[
            ("a", Node::File(0o644, "first")),
            ("b", Node::File(0o644, "second")),
        ]);
        tokio::fs::write(&tarball, &content).await?;

        let found = extract_file_buf(&tarball, |path| path == Path::new("b")).await?;
        assert_eq!(found.as_deref(), Some(b"second".as_slice()));
        let missing = extract_file_buf(&tarball, |path| path == Path::new("c")).await?;
        assert_eq!(missing, None);

        // Cut the archive inside the content of the second file.
        tokio::fs::write(&tarball, &content[..1024 + 512 + 3]).await?;
        let _ = extract_file_buf(&tarball, |path| path == Path::new("b"))
            .await
            .expect_err("extract from truncated tarball");
        Ok(())
    }

    #[tokio::test]
    async fn tar_writer_writes_files_under_new_names() -> Result<()> {
        let dir = async_tempfile::TempDir::new().await?;
        let (first, second) = (dir.dir_path().join("first"), dir.dir_path().join("second"));
        tokio::fs::write(&first, "one").await?;
        tokio::fs::write(&second, "two").await?;
        let tarball = dir.dir_path().join("out.tar");

        let mut writer = TarWriter::create(&tarball).await?;
        writer.append(&first, "a.txt").await?;
        writer.append(&second, "nested/b.txt").await?;
        writer.finish().await?;

        let entries = read_tar_file(&tarball, |mut archive| {
            let mut entries = Vec::new();
            for entry in archive.entries()? {
                let mut entry = entry?;
                let path = entry.path()?.into_owned();
                let mut content = String::new();
                entry.read_to_string(&mut content)?;
                entries.push((path, content));
            }
            Ok(entries)
        })
        .await?;
        assert_eq!(
            entries,
            vec![
                (PathBuf::from("a.txt"), String::from("one")),
                (PathBuf::from("nested/b.txt"), String::from("two")),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn dropping_tar_writer_leaves_out_the_end_marker() -> Result<()> {
        let dir = async_tempfile::TempDir::new().await?;
        let source = dir.dir_path().join("source");
        tokio::fs::write(&source, "content").await?;
        let tarball = dir.dir_path().join("out.tar");

        let mut writer = TarWriter::create(&tarball).await?;
        writer.append(&source, "source").await?;
        drop(writer);

        // One header block and one block of content, without the two empty blocks that end an archive.
        let written = tokio::fs::metadata(&tarball).await?.len();
        assert_eq!(written, 1024);
        Ok(())
    }

    #[tokio::test]
    async fn tar_writer_fails_after_a_failed_append() -> Result<()> {
        let dir = async_tempfile::TempDir::new().await?;
        let source = dir.dir_path().join("source");
        tokio::fs::write(&source, "content").await?;

        let mut writer = TarWriter::create(&dir.dir_path().join("out.tar")).await?;
        let missing = dir.dir_path().join("missing");
        let _ = writer
            .append(&missing, "missing")
            .await
            .expect_err("append a missing file");
        let _ = writer
            .append(&source, "source")
            .await
            .expect_err("append after a failed append");
        let _ = writer
            .finish()
            .await
            .expect_err("finish after a failed append");
        Ok(())
    }

    /// If the caller stops waiting after the blocking task finished, the builder is dropped here,
    /// on the async thread, so it must not write anything.
    #[tokio::test]
    async fn cancelled_append_writes_nothing_when_dropped() -> Result<()> {
        let dir = async_tempfile::TempDir::new().await?;
        let source = dir.dir_path().join("source");
        tokio::fs::write(&source, "content").await?;
        let tarball = dir.dir_path().join("out.tar");

        let mut writer = TarWriter::create(&tarball).await?;
        let mut append = Box::pin(writer.append(&source, "source"));
        assert!(futures_lite::future::poll_once(&mut append).await.is_none());

        // Wait for the blocking task to finish without polling the append again.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::metadata(&tarball)?.len() < 1024 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));

        drop(append);
        assert_eq!(std::fs::metadata(&tarball)?.len(), 1024);
        Ok(())
    }

    /// `apply_archive` logs a failed entry and goes on to the next one,
    /// so reading must not go on after the stream returns an error.
    #[tokio::test]
    async fn stream_error_fails_the_layer() -> Result<()> {
        let output = async_tempfile::TempDir::new().await?;
        let content = layer(&[("a", Node::File(0o644, "a")), ("b", Node::File(0o644, "b"))]);

        // Lose the content of `a` and all of `b` with the error. The bytes after it are the
        // empty blocks that end an archive, so reading on would report success without `b`.
        let stream = futures_lite::stream::iter([
            Ok(Bytes::copy_from_slice(&content[..512])),
            Err(std::io::Error::other("connection reset")),
            Ok(Bytes::copy_from_slice(&content[2048..])),
        ]);
        let _ = apply_tarball(&Filters::parse_glob(["**"])?, stream, output.dir_path())
            .await
            .expect_err("apply layer after a stream error");
        Ok(())
    }

    /// This runs on a single-threaded runtime, so the other task can only run
    /// if reading the archive doesn't block the thread.
    #[tokio::test]
    async fn reading_tar_leaves_runtime_free() -> Result<()> {
        let (release, released) = std::sync::mpsc::channel();
        let other = tokio::spawn(async move { release.send(()).expect("release reader") });

        read_tar(chunks(&layer(&[])), move |_| {
            released
                .recv_timeout(std::time::Duration::from_secs(10))
                .context("wait for other task")
        })
        .await?;
        other.await.context("join other task")
    }

    #[tokio::test]
    async fn dropping_the_read_stops_the_blocking_thread() {
        let (started, wait_started) = tokio::sync::oneshot::channel();
        let (finished, wait_finished) = tokio::sync::oneshot::channel();
        let stalled = futures_lite::stream::pending::<Chunk>();
        let read = read_tar(stalled, move |mut archive| {
            started.send(()).expect("report start");
            let failed = archive
                .entries()?
                .next()
                .is_some_and(|entry| entry.is_err());
            finished.send(failed).expect("report finish");
            Ok(())
        });

        tokio::select! {
            _ = read => panic!("stalled read finished"),
            started = wait_started => started.expect("work started"),
        }
        let failed = tokio::time::timeout(std::time::Duration::from_secs(10), wait_finished)
            .await
            .expect("blocking thread stopped")
            .expect("work finished");
        assert!(failed, "read returned an error");
    }
}
