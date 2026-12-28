//! Pinned repository objects. Only verified bytes become visible at the requested name.
use std::fs::File;
use std::io;
use std::path::Path;

use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{Result, WrightError};
use crate::util::download::Downloader;

fn invalid(message: impl Into<String>) -> WrightError {
    WrightError::ValidationError(message.into())
}

fn safe_path(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.+~".contains(&b))
    })
}

fn https_url(base: &str, relative: &str) -> Result<String> {
    let uri = base
        .parse::<http::Uri>()
        .map_err(|_| invalid("invalid binary repository URL"))?;
    let prefix = uri.path().trim_matches('/');
    if !base.starts_with("https://")
        || uri.host().is_none_or(str::is_empty)
        || base.contains(['@', '?', '#', '%', '\\'])
        || (!prefix.is_empty() && !safe_path(prefix))
    {
        return Err(invalid(
            "expected an HTTPS repository base or absolute directory",
        ));
    }
    Ok(format!("{}/{relative}", base.trim_end_matches('/')))
}

fn local_object(base: &str, relative: &str) -> io::Result<File> {
    // Resolve against a directory descriptor. A concurrent symlink swap
    // cannot redirect an already checked name outside this repository.
    let root = openat2(
        CWD,
        base,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    let fd = openat2(
        root,
        relative,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular repository file",
        ));
    }
    Ok(file)
}

async fn verify(
    mut file: tokio::fs::File,
    mut sink: impl AsyncWrite + Unpin,
    relative: &str,
    expected: &str,
    limit: u64,
) -> Result<()> {
    let too_large = || {
        invalid(format!(
            "repository object {relative} exceeds {limit} bytes"
        ))
    };
    if file.metadata().await?.len() > limit {
        return Err(too_large());
    }
    let mut remaining = limit;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        if crate::cancellation::is_cancelled() {
            return Err(WrightError::Cancelled);
        }
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        remaining = remaining.checked_sub(n as u64).ok_or_else(too_large)?;
        hash.update(&buffer[..n]);
        sink.write_all(&buffer[..n]).await?;
    }
    sink.flush().await?;
    if format!("{:x}", hash.finalize()) != expected {
        return Err(invalid(format!(
            "SHA-256 mismatch for repository object {relative}"
        )));
    }
    Ok(())
}

/// Fetch into an existing, private staging directory without replacing a prior object.
pub(super) async fn fetch(
    network: &crate::config::NetworkConfig,
    base: &str,
    relative: &str,
    sha256: &str,
    limit: u64,
    destination: &Path,
) -> Result<()> {
    if !safe_path(relative) {
        return Err(invalid("unsafe binary repository object name"));
    }
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid("expected a lowercase SHA-256 digest"));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("missing repository object name"))?;
    let (out, staged) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
    if Path::new(base).is_absolute() {
        let file = local_object(base, relative).map_err(|e| {
            WrightError::context(format!("cannot open repository object {relative}"), e)
        })?;
        verify(
            file.into(),
            tokio::fs::File::from_std(out),
            relative,
            sha256,
            limit,
        )
        .await?;
    } else {
        drop(out);
        let url = https_url(base, relative)?;
        // The existing downloader streams with a netune body cap and retries
        // interrupted responses. Hash the completed attempt before publishing.
        Downloader::for_repository(network, &url, limit)?
            .download_file(&url, &staged, "binary repository")
            .await?;
        let file = tokio::fs::File::open(&staged).await?;
        verify(file, tokio::io::sink(), relative, sha256, limit).await?;
    }
    staged.persist_noclobber(destination).map_err(|e| e.error)?;
    Ok(())
}

/// Fetch a bounded metadata object (HTTPS without redirects, or local `openat2` beneath `base`).
/// Returns `Ok(None)` strictly when missing (404 / ENOENT) and `allow_missing` is true.
pub(super) async fn fetch_optional_bytes(
    network: &crate::config::NetworkConfig,
    base: &str,
    relative: &str,
    limit: u64,
    allow_missing: bool,
) -> Result<Option<Vec<u8>>> {
    if !safe_path(relative) {
        return Err(invalid("unsafe binary repository object name"));
    }
    if Path::new(base).is_absolute() {
        match local_object(base, relative) {
            Ok(file) => {
                let mut file = tokio::fs::File::from_std(file);
                if file.metadata().await?.len() > limit {
                    return Err(invalid(format!(
                        "repository object {relative} exceeds {limit} bytes"
                    )));
                }
                let mut out = Vec::new();
                let mut buf = [0u8; 32 * 1024];
                loop {
                    let n = file.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    if (out.len() as u64).saturating_add(n as u64) > limit {
                        return Err(invalid(format!(
                            "repository object {relative} exceeds {limit} bytes"
                        )));
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Ok(Some(out))
            }
            Err(e) if allow_missing && e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(WrightError::context(
                format!("cannot open repository object {relative}"),
                e,
            )),
        }
    } else {
        let url = https_url(base, relative)?;
        Downloader::for_repository(network, &url, limit)?
            .fetch_optional_bytes(&url, limit, allow_missing)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::checksum::sha256_bytes;
    use http::StatusCode;
    use netune::mock::{Matcher, Mock, MockResponse};
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn object_paths_and_origins_have_no_ambiguous_components() {
        for input in [
            "",
            "../index",
            "./index",
            "a//b",
            "/index",
            "foo/..",
            "foo/",
            "foo?bar",
            "foo%2findex",
            "dir\\child",
            "name#fragment",
            "file://host",
        ] {
            assert!(!safe_path(input), "{input}");
        }
        for base in [
            "http://mirror.test",
            "file:///mirror",
            "relative",
            "https://mirror.test?x",
            "https://user@mirror.test",
            "https://mirror.test/../folder",
            "https://mirror.test/#f",
        ] {
            assert!(https_url(base, "index").is_err(), "{base}");
        }
        assert_eq!(
            https_url(
                "https://mirror.test:8443/releases/",
                "parts/demo.wright.tar.zst"
            )
            .unwrap(),
            "https://mirror.test:8443/releases/parts/demo.wright.tar.zst"
        );
    }

    #[tokio::test]
    async fn verified_copy_is_bounded_atomic_and_never_clobbers() {
        let repo = tempfile::tempdir().unwrap();
        let base = repo.path().to_str().unwrap();
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("part");
        let data = vec![0x5a; 128 * 1024 + 3];
        let size = data.len() as u64;
        let sha = sha256_bytes(&data);
        fs::write(repo.path().join("part"), &data).unwrap();
        for (expected, limit) in [("0".repeat(64), size), (sha.clone(), size - 1)] {
            assert!(
                fetch(&Default::default(), base, "part", &expected, limit, &dest)
                    .await
                    .is_err()
            );
            assert_eq!(out.path().read_dir().unwrap().count(), 0);
        }
        fetch(&Default::default(), base, "part", &sha, size, &dest)
            .await
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
        fs::write(&dest, "keep").unwrap();
        assert!(
            fetch(&Default::default(), base, "part", &sha, size, &dest)
                .await
                .is_err()
        );
        assert_eq!(fs::read(&dest).unwrap(), b"keep");
        assert_eq!(out.path().read_dir().unwrap().count(), 1);
    }

    #[tokio::test]
    async fn rejects_symlink_escape_and_non_regular_files() {
        let repo = tempfile::tempdir().unwrap();
        let base = repo.path().to_str().unwrap();
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("dest");
        fs::write(out.path().join("file"), "data").unwrap();
        symlink(out.path(), repo.path().join("link")).unwrap();
        symlink(out.path().join("file"), repo.path().join("leaf")).unwrap();
        fs::create_dir(repo.path().join("dir")).unwrap();
        for path in ["link/file", "leaf", "dir"] {
            assert!(
                fetch(
                    &Default::default(),
                    base,
                    path,
                    &sha256_bytes(b"data"),
                    4,
                    &dest
                )
                .await
                .is_err()
            );
        }
        assert_eq!(out.path().read_dir().unwrap().count(), 1);
    }

    #[tokio::test]
    async fn https_rejects_redirect_and_bounds_chunked_body() {
        let mock = Mock::new();
        mock.on(Matcher::get("/redirect"))
            .reply(MockResponse::redirect(
                StatusCode::FOUND,
                "http://other.test/object",
            ));
        mock.on(Matcher::get("/object"))
            .reply(MockResponse::ok("abcd"));
        mock.on(Matcher::get("/large"))
            .reply(MockResponse::new(StatusCode::OK).chunks(["abc", "de"]));
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("result");
        let downloader = Downloader::for_repository(&Default::default(), "https://mirror.test", 4)
            .unwrap()
            .with_mock_transport(mock.clone());
        for name in ["redirect", "large"] {
            let url = format!("https://mirror.test/{name}");
            assert!(downloader.download_file(&url, &dest, "test").await.is_err());
            assert_eq!(tmp.path().read_dir().unwrap().count(), 0);
        }
        assert_eq!(mock.calls().len(), 2);
        downloader
            .download_file("https://mirror.test/object", &dest, "test")
            .await
            .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"abcd");
    }
}
