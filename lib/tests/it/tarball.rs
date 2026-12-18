use std::path::Path;

use async_tempfile::TempFile;
use circe_lib::{
    docker::Tarball, Digest, Layer, LayerMediaType, LayerMediaTypeFlag, Platform, Source,
};
use color_eyre::{eyre::OptionExt, Result};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Builds archives in memory, one entry at a time.
struct TestArchive(Builder<Vec<u8>>);

impl TestArchive {
    #[expect(clippy::disallowed_methods, reason = "writes to memory in a test")]
    fn new() -> Self {
        Self(Builder::new(Vec::new()))
    }

    fn file(mut self, path: &str, content: &[u8]) -> Result<Self> {
        let mut header = Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        self.0.append_data(&mut header, path, content)?;
        Ok(self)
    }

    fn json(self, path: &str, content: &Value) -> Result<Self> {
        self.file(path, content.to_string().as_bytes())
    }

    fn symlink(mut self, path: &str, target: &str) -> Result<Self> {
        let mut header = Header::new_gnu();
        header.set_size(0);
        header.set_entry_type(EntryType::Symlink);
        header.set_link_name(target)?;
        self.0.append_data(&mut header, path, std::io::empty())?;
        Ok(self)
    }

    /// Add an OCI blob.
    fn blob(self, content: &[u8]) -> Result<Self> {
        let path = format!("./blobs/sha256/{}", sha256(content).as_hex());
        self.file(&path, content)
    }

    async fn write(self) -> Result<TempFile> {
        let content = self.0.into_inner()?;
        let mut file = TempFile::new().await?;
        file.write_all(&content).await?;
        file.sync_all().await?;
        Ok(file)
    }
}

fn sha256(content: &[u8]) -> Digest {
    Digest::from_hash(Sha256::digest(content).to_vec())
}

async fn gzip(content: &[u8]) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    async_compression::tokio::bufread::GzipEncoder::new(content)
        .read_to_end(&mut output)
        .await?;
    Ok(output)
}

async fn open(path: &Path, platform: Option<Platform>) -> Result<Tarball> {
    Tarball::builder()
        .name("test")
        .path(path)
        .maybe_platform(platform)
        .build()
        .await
}

async fn layer_content(tarball: &Tarball, layer: &Layer) -> Result<String> {
    let mut file = tarball
        .layer_plain_tarball(layer)
        .await?
        .ok_or_eyre("layer was skipped")?
        .open_ro()
        .await?;
    let mut content = String::new();
    file.read_to_string(&mut content).await?;
    Ok(content)
}

async fn layer_contents(tarball: &Tarball) -> Result<Vec<String>> {
    let mut contents = Vec::new();
    for layer in tarball.layers().await? {
        contents.push(layer_content(tarball, &layer).await?);
    }
    Ok(contents)
}

fn docker_config(layers: &[&[u8]]) -> Value {
    let diff_ids = layers.iter().map(|l| sha256(l)).collect::<Vec<_>>();
    json!({ "architecture": "arm64", "os": "linux", "rootfs": { "type": "layers", "diff_ids": diff_ids } })
}

/// `crane pull` names the config for its digest, including the algorithm,
/// compresses the layers, and writes a layer that is used twice only once.
#[tokio::test]
async fn crane_pull() -> Result<()> {
    let (base, app) = (gzip(b"base").await?, gzip(b"app").await?);
    let path = |content: &[u8]| format!("{}.tar.gz", sha256(content).as_hex());
    let config = docker_config(&[b"base", b"app", b"base"]);
    let digest = sha256(config.to_string().as_bytes());
    let archive = TestArchive::new()
        .json(&digest.to_string(), &config)?
        .file(&path(&base), &base)?
        .file(&path(&app), &app)?
        .json(
            "manifest.json",
            &json!([{
                "Config": digest.to_string(),
                "RepoTags": ["alpine:3.20"],
                "Layers": [path(&base), path(&app), path(&base)],
            }]),
        )?
        .write()
        .await?;

    let tarball = open(archive.file_path(), None).await?;
    assert_eq!(tarball.digest().await?, digest);
    assert_eq!(layer_contents(&tarball).await?, ["base", "app", "base"]);
    assert!(!tarball.is_uncompressed_docker_archive());

    let layers = tarball.layers().await?;
    assert_eq!(layers[1].digest, sha256(b"app"));
    assert_eq!(
        layers[1].media_type,
        LayerMediaType::Oci(vec![LayerMediaTypeFlag::Gzip])
    );
    Ok(())
}

/// `docker save` before Docker 25 doesn't compress layers,
/// and writes a layer that is used twice as a symbolic link.
#[tokio::test]
async fn docker_save_legacy() -> Result<()> {
    let archive = TestArchive::new()
        .json("config.json", &docker_config(&[b"base", b"app", b"base"]))?
        .file("1/layer.tar", b"base")?
        .file("2/layer.tar", b"app")?
        .symlink("3/layer.tar", "../1/layer.tar")?
        .json(
            "manifest.json",
            &json!([{
                "Config": "config.json",
                "RepoTags": ["alpine:3.20"],
                "Layers": ["1/layer.tar", "2/layer.tar", "3/layer.tar"],
            }]),
        )?
        .write()
        .await?;

    let tarball = open(archive.file_path(), None).await?;
    assert_eq!(layer_contents(&tarball).await?, ["base", "app", "base"]);
    assert!(tarball.is_uncompressed_docker_archive());
    Ok(())
}

#[tokio::test]
async fn docker_archive_missing_layer() -> Result<()> {
    let archive = TestArchive::new()
        .json("config.json", &docker_config(&[b"base"]))?
        .json(
            "manifest.json",
            &json!([{ "Config": "config.json", "RepoTags": [], "Layers": ["base.tar.gz"] }]),
        )?
        .write()
        .await?;

    let error = open(archive.file_path(), None).await.expect_err("open");
    let error = format!("{error:#}");
    assert!(error.contains("layer not found in archive"), "{error}");
    Ok(())
}

fn oci_manifest(layer: &[u8]) -> Value {
    json!({
        "schemaVersion": 2,
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": sha256(layer),
            "size": layer.len(),
        }],
    })
}

/// An OCI layout whose `index.json` points to a second index, as written by `crane pull --format oci`.
/// Each platform has one layer, which contains the name of the platform.
/// The manifests are stored in the given order; platforms in `missing` are listed but not stored.
async fn multi_platform(platforms: &[&str], missing: &[&str]) -> Result<TempFile> {
    let descriptor = |platform: &&str| {
        let manifest = oci_manifest(platform.as_bytes()).to_string();
        let digest = sha256(manifest.as_bytes());
        if *platform == "unspecified" {
            return json!({ "digest": digest });
        }
        let platform = platform.parse::<Platform>().expect("parse platform");
        json!({
            "digest": digest,
            "platform": {
                "os": platform.os,
                "architecture": platform.architecture,
                "variant": platform.variant,
            },
        })
    };
    let manifests = platforms.iter().chain(missing).map(descriptor);
    let index = json!({ "manifests": manifests.collect::<Vec<_>>() }).to_string();

    let mut archive = TestArchive::new();
    for platform in platforms {
        let manifest = oci_manifest(platform.as_bytes()).to_string();
        archive = archive
            .blob(manifest.as_bytes())?
            .blob(platform.as_bytes())?;
    }
    archive
        .blob(index.as_bytes())?
        .json(
            "./index.json",
            &json!({ "manifests": [{ "digest": sha256(index.as_bytes()) }] }),
        )?
        .write()
        .await
}

#[tokio::test]
async fn multi_platform_requested() -> Result<()> {
    let archive = multi_platform(&["linux/arm", "linux/amd64", "linux/arm64"], &[]).await?;
    for platform in ["linux/arm", "linux/amd64", "linux/arm64"] {
        let tarball = open(archive.file_path(), Some(platform.parse()?)).await?;
        assert_eq!(layer_contents(&tarball).await?, [platform]);
    }

    let error = open(archive.file_path(), Some("linux/s390x".parse()?))
        .await
        .expect_err("open");
    let error = format!("{error:#}");
    assert!(error.contains("linux/s390x"), "{error}");
    Ok(())
}

#[tokio::test]
async fn multi_platform_default() -> Result<()> {
    let current = match std::env::consts::ARCH {
        "aarch64" => "linux/arm64",
        _ => "linux/amd64",
    };
    let archive = multi_platform(&["linux/arm", "linux/amd64", "linux/arm64"], &[]).await?;
    let tarball = open(archive.file_path(), None).await?;
    assert_eq!(layer_contents(&tarball).await?, [current]);
    Ok(())
}

#[tokio::test]
async fn multi_platform_prefers_exact_match() -> Result<()> {
    let archive = multi_platform(&["unspecified", "linux/arm/v6", "linux/arm/v7"], &[]).await?;
    for platform in ["linux/arm/v6", "linux/arm/v7"] {
        let tarball = open(archive.file_path(), Some(platform.parse()?)).await?;
        assert_eq!(layer_contents(&tarball).await?, [platform]);
    }

    let tarball = open(archive.file_path(), Some(Platform::linux_amd64())).await?;
    assert_eq!(layer_contents(&tarball).await?, ["unspecified"]);
    Ok(())
}

/// Docker can save an index that lists every platform along with the content of only one.
#[tokio::test]
async fn multi_platform_incomplete() -> Result<()> {
    let archive = multi_platform(&["linux/s390x"], &["linux/amd64", "linux/arm64"]).await?;
    let tarball = open(archive.file_path(), None).await?;
    assert_eq!(layer_contents(&tarball).await?, ["linux/s390x"]);

    let requested = open(archive.file_path(), Some(Platform::linux_amd64())).await;
    assert!(requested.is_err(), "amd64 is not in the archive");
    Ok(())
}

/// A manifest that the index doesn't list is not used in place of the images it does list.
#[tokio::test]
async fn index_without_stored_image_is_an_error() -> Result<()> {
    let listed = oci_manifest(b"listed").to_string();
    let unlisted = oci_manifest(b"unlisted").to_string();
    let archive = TestArchive::new()
        .blob(unlisted.as_bytes())?
        .blob(b"unlisted")?
        .json(
            "index.json",
            &json!({ "manifests": [{ "digest": sha256(listed.as_bytes()) }] }),
        )?
        .write()
        .await?;

    let error = open(archive.file_path(), None).await.expect_err("open");
    let error = format!("{error:#}");
    assert!(error.contains("its index lists"), "{error}");
    Ok(())
}

/// An index that can't be read is an error, instead of a reason to use any manifest.
#[tokio::test]
async fn unreadable_index_is_an_error() -> Result<()> {
    let manifest = oci_manifest(b"layer").to_string();
    let archive = TestArchive::new()
        .blob(manifest.as_bytes())?
        .blob(b"layer")?
        .file("index.json", b"{ not json")?
        .write()
        .await?;

    let error = open(archive.file_path(), None).await.expect_err("open");
    let error = format!("{error:#}");
    assert!(error.contains("read OCI index"), "{error}");
    Ok(())
}

/// Each level lists the next index many times. Reading every path would take 32^8 steps.
#[tokio::test]
async fn repeated_nested_index_is_read_once() -> Result<()> {
    let manifest = oci_manifest(b"layer").to_string();
    let mut archive = TestArchive::new()
        .blob(manifest.as_bytes())?
        .blob(b"layer")?;
    let mut digest = sha256(manifest.as_bytes());
    for _ in 0..8 {
        let index = json!({ "manifests": vec![json!({ "digest": digest }); 32] }).to_string();
        archive = archive.blob(index.as_bytes())?;
        digest = sha256(index.as_bytes());
    }
    let archive = archive
        .json(
            "index.json",
            &json!({ "manifests": [{ "digest": digest }] }),
        )?
        .write()
        .await?;

    let tarball = open(archive.file_path(), None).await?;
    assert_eq!(layer_contents(&tarball).await?, ["layer"]);
    Ok(())
}

/// A chain of indexes longer than circe follows is an error, not a stack overflow.
#[tokio::test]
async fn long_index_chain_is_an_error() -> Result<()> {
    let mut archive = TestArchive::new();
    let mut digest = sha256(b"missing");
    for _ in 0..10_000 {
        let index = json!({ "manifests": [{ "digest": digest }] }).to_string();
        archive = archive.blob(index.as_bytes())?;
        digest = sha256(index.as_bytes());
    }
    let archive = archive
        .json(
            "index.json",
            &json!({ "manifests": [{ "digest": digest }] }),
        )?
        .write()
        .await?;

    let error = open(archive.file_path(), None).await.expect_err("open");
    let error = format!("{error:#}");
    assert!(error.contains("its index lists"), "{error}");
    Ok(())
}

/// One index listed under many platforms, each of which reads all its entries, is an error
/// once the total passes circe's limit.
#[tokio::test]
async fn too_many_index_entries_is_an_error() -> Result<()> {
    let child = json!({ "manifests": vec![json!({ "digest": sha256(b"missing") }); 1_000] });
    let child = child.to_string();
    let descriptors = (0..20)
        .map(|n| {
            json!({
                "digest": sha256(child.as_bytes()),
                "platform": { "os": "linux", "architecture": "arm", "variant": format!("v{n}") },
            })
        })
        .collect::<Vec<_>>();
    let archive = TestArchive::new()
        .blob(child.as_bytes())?
        .json("index.json", &json!({ "manifests": descriptors }))?
        .write()
        .await?;

    let error = open(archive.file_path(), None).await.expect_err("open");
    let error = format!("{error:#}");
    assert!(error.contains("more than 10000 entries"), "{error}");
    Ok(())
}

/// JSON may start with whitespace.
#[tokio::test]
async fn manifest_with_leading_whitespace() -> Result<()> {
    let manifest = format!("    {}", oci_manifest(b"layer"));
    let archive = TestArchive::new()
        .file("manifest", manifest.as_bytes())?
        .blob(b"layer")?
        .write()
        .await?;

    let tarball = open(archive.file_path(), None).await?;
    assert_eq!(layer_contents(&tarball).await?, ["layer"]);
    Ok(())
}
