//! Downloads: a file on a session's host written to this machine
//! ([`Transport::read_file`]), and the names downloads take.
//!
//! A download is written to a hidden file next to its destination and
//! renamed when it is complete, so a failed or cut download leaves nothing
//! behind under the destination's name.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use futures::AsyncReadExt as _;

use crate::transport::{LogStream, ProcessFailed, SessionRef, Transport};

/// The babysit that `babysit cat` came with.
pub const CAT_VERSION: &str = "0.26.0";

/// Downloads the file at `path` on `session`'s host (a relative path
/// starts at the session's working directory) to `dest`, replacing a file
/// there. Returns the number of bytes written.
pub async fn fetch(
    transport: &impl Transport,
    session: &SessionRef,
    path: &str,
    dest: &Path,
) -> Result<u64> {
    let stream = transport.read_file(session, path)?;
    write_stream(stream, dest)
        .await
        .map_err(|e| explain(e, &session.host))
}

/// Writes `bytes` to `dest`, replacing a file there, as a download is.
pub fn write_bytes(bytes: &[u8], dest: &Path) -> Result<()> {
    let part = part_path(dest);
    let written = std::fs::File::create(&part)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&part, dest));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&part);
        return Err(anyhow!(e).context(format!("writing {}", dest.display())));
    }
    Ok(())
}

/// Writes what `stream` reads to `dest` once the stream ends cleanly.
pub async fn write_stream(mut stream: LogStream, dest: &Path) -> Result<u64> {
    let part = part_path(dest);
    let result = async {
        let mut file =
            std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = stream.reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .with_context(|| format!("writing {}", part.display()))?;
            total += n as u64;
        }
        // The end of the reader is also what a lost connection looks like.
        stream.guard.finish().await?;
        file.sync_all()?;
        std::fs::rename(&part, dest).with_context(|| format!("writing {}", dest.display()))?;
        anyhow::Ok(total)
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// The hidden file a download into `dest` is written to first.
fn part_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dest.with_file_name(format!(".{name}.babysit-download"))
}

/// `e` in words for the user: what the host's babysit said, or that it is
/// too old to send files.
fn explain(e: anyhow::Error, host: &str) -> anyhow::Error {
    match e.downcast_ref::<ProcessFailed>() {
        Some(p) if p.is_usage_error() => anyhow!(
            "the babysit on {host} cannot send files: it needs babysit {CAT_VERSION} or later"
        ),
        Some(p) if !p.stderr.trim().is_empty() => {
            let msg = p.stderr.trim();
            anyhow!("{}", msg.strip_prefix("Error: ").unwrap_or(msg))
        }
        _ => e,
    }
}

/// The name of the file at `path` (its last component), or `download`.
pub fn file_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty() && *n != "~" && *n != "." && *n != "..")
        .unwrap_or("download")
        .to_owned()
}

/// Creates an empty file in `dir` named `name` or, when that exists, as
/// [`unique_path`] numbers it, and returns its path: a download's place,
/// taken before it is written so two downloads never pick the same one.
pub fn reserve(dir: &Path, name: &str) -> Result<PathBuf> {
    loop {
        let path = unique_path(dir, name);
        match std::fs::File::create_new(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow!(e).context(format!("creating {}", path.display()))),
        }
    }
}

/// A path in `dir` for a file named `name` that does not exist yet:
/// `name`, else `name 2`, `name 3`, ... before its extension, as the Finder
/// names copies.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    };
    (2..)
        .map(|n| {
            dir.join(match ext {
                Some(ext) => format!("{stem} {n}.{ext}"),
                None => format!("{stem} {n}"),
            })
        })
        .find(|p| !p.exists())
        .expect("an unused name")
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;

    use super::*;
    use crate::transport::StreamGuard;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-app-download-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Fails(ProcessFailed);

    impl StreamGuard for Fails {
        fn finish(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
            let e = self.0.clone();
            Box::pin(async move { Err(e.into()) })
        }
    }

    fn stream(bytes: &[u8], guard: Box<dyn StreamGuard>) -> LogStream {
        LogStream {
            reader: Box::pin(futures::io::Cursor::new(bytes.to_vec())),
            guard,
        }
    }

    #[test]
    fn a_complete_stream_is_written_under_its_name() {
        let dir = temp_dir("ok");
        let dest = dir.join("a.bin");
        let bytes: Vec<u8> = (0..=255).cycle().take(200_000).collect();
        let n =
            futures::executor::block_on(write_stream(stream(&bytes, Box::new(())), &dest)).unwrap();
        assert_eq!(n, 200_000);
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);
        // Nothing else is left in the directory.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_stream_leaves_nothing_and_says_why() {
        let dir = temp_dir("fail");
        let dest = dir.join("a.txt");
        let failed = |stderr: &str, code| {
            Box::new(Fails(ProcessFailed {
                command: "babysit cat".into(),
                code: Some(code),
                stderr: stderr.into(),
            }))
        };
        let e = futures::executor::block_on(write_stream(
            stream(b"partial", failed("Error: /x is a directory\n", 1)),
            &dest,
        ))
        .unwrap_err();
        assert!(!dest.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert_eq!(explain(e, "ts://t4").to_string(), "/x is a directory");
        // An older babysit rejects the command line.
        let e = futures::executor::block_on(write_stream(
            stream(
                b"",
                failed("error: unrecognized subcommand 'cat'\n\nUsage: babysit", 2),
            ),
            &dest,
        ))
        .unwrap_err();
        assert_eq!(
            explain(e, "ts://t4").to_string(),
            "the babysit on ts://t4 cannot send files: it needs babysit 0.26.0 or later"
        );
    }

    #[test]
    fn bytes_are_written_whole() {
        let dir = temp_dir("bytes");
        let dest = dir.join("i.png");
        write_bytes(b"png", &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"png");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn names_come_from_the_last_component() {
        assert_eq!(file_name("/a/b/c.txt"), "c.txt");
        assert_eq!(file_name("c.txt"), "c.txt");
        assert_eq!(file_name("src/dir/"), "dir");
        assert_eq!(file_name("~"), "download");
        assert_eq!(file_name(".."), "download");
        assert_eq!(file_name(""), "download");
    }

    #[test]
    fn unique_paths_number_copies_before_the_extension() {
        let dir = temp_dir("unique");
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a.txt"));
        std::fs::write(dir.join("a.txt"), "").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a 2.txt"));
        std::fs::write(dir.join("a 2.txt"), "").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a 3.txt"));
        std::fs::write(dir.join("Makefile"), "").unwrap();
        assert_eq!(unique_path(&dir, "Makefile"), dir.join("Makefile 2"));
        std::fs::write(dir.join(".env"), "").unwrap();
        assert_eq!(unique_path(&dir, ".env"), dir.join(".env 2"));
        // Reserved places are taken at once.
        assert_eq!(reserve(&dir, "b.txt").unwrap(), dir.join("b.txt"));
        assert_eq!(reserve(&dir, "b.txt").unwrap(), dir.join("b 2.txt"));
        assert!(dir.join("b 2.txt").exists());
    }
}
