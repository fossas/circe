//! Read and write tar archives on blocking threads.
//!
//! The `tar` crate is synchronous, so its reads and writes would block an async worker thread.
//! Outside tests, this is the only module that creates a `tar::Archive` or `tar::Builder`,
//! and Clippy rejects them anywhere else.

use std::{
    io::{Read, Write},
    path::Path,
};

use bytes::Bytes;
use color_eyre::{
    eyre::{Context, OptionExt},
    Result,
};
use futures_lite::{Stream, StreamExt};
use tar::{Archive, Builder};
use tokio::sync::mpsc;
use tracing::Span;

use crate::transform::Chunk;

/// Read a tar archive from a stream.
///
/// The `tar` crate is synchronous, so `work` runs on a blocking thread and the stream is read here
/// and sent to it in chunks. If this future is dropped, the next read in `work` returns an error,
/// so a stalled download doesn't keep the thread.
#[expect(
    clippy::disallowed_methods,
    reason = "the archive is read on a blocking thread"
)]
pub(crate) async fn read_tar<T: Send + 'static>(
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
pub(crate) struct ChunkReader {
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use pretty_assertions::assert_eq;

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

    /// This runs on a single-threaded runtime, so the other task can only run
    /// if reading the archive doesn't block the thread.
    #[tokio::test]
    async fn reading_tar_leaves_runtime_free() -> Result<()> {
        let (release, released) = std::sync::mpsc::channel();
        let other = tokio::spawn(async move { release.send(()).expect("release reader") });

        // Two empty blocks make an empty archive.
        let empty = futures_lite::stream::iter([Ok(Bytes::from(vec![0; 1024]))]);
        read_tar(empty, move |_| {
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
