//! Finds the image inside a local container archive.
//!
//! Two layouts are supported:
//! - OCI image layout: `index.json` points to manifests, which are stored as blobs named by digest.
//! - Docker archive: `manifest.json` lists the path of the image config and of each layer.
//!   `crane pull` writes this layout with compressed layers; `docker save` writes uncompressed layers.
//!
//! `docker save` in Docker 25 and later writes both layouts; the OCI layout is preferred.

use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Component, Path, PathBuf},
};

use color_eyre::{
    eyre::{ensure, eyre, Context, OptionExt, Result},
    Section, SectionExt,
};
use serde::{de::DeserializeOwned, Deserialize};
use sha2::{Digest as _, Sha256};
use tar::Archive;
use tracing::{debug, warn};

use crate::{
    cio::file_digest, ext::PriorityFind, registry::platform_priority, tar_io::read_tar_file,
    Digest, Layer, LayerMediaType, LayerMediaTypeFlag, Platform,
};

/// JSON files larger than this are not considered when searching for image metadata.
const MAX_JSON_SIZE: u64 = 16 * 1024 * 1024;

/// Bounds how far links and nested indexes are followed, so that a cycle can't loop forever.
const MAX_DEPTH: usize = 16;

/// Bounds how many index entries are read in all, so that a crafted archive can't use up
/// memory or time. Real archives list a few dozen.
const MAX_INDEX_ENTRIES: usize = 10_000;

/// The image selected from an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// The digest that identifies the image.
    pub digest: Digest,

    /// The layers of the image, base layer first.
    pub layers: Vec<Layer>,

    /// Where each layer is stored in the archive.
    pub location: LayerLocation,
}

/// How to find the content of a layer in the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerLocation {
    /// The file is named for the hex digest of the layer.
    Digest,

    /// The manifest lists the path for each layer; keys are layer digests in hex.
    Listed(HashMap<String, PathBuf>),
}

/// Select the image to use from the archive at the provided path.
#[tracing::instrument]
pub async fn find_image(tarball: &Path, platform: Option<&Platform>) -> Result<Image> {
    let contents = Contents::read(tarball).await.context("read archive")?;

    let index = contents.oci_index()?;
    if let Some(index) = &index {
        if let Some(layers) = contents.oci_layers(index, platform)? {
            let digest = match index.manifests.first() {
                Some(manifest) => manifest.digest.clone(),
                None => file_digest(tarball).await?,
            };
            return Ok(Image {
                digest,
                layers,
                location: LayerLocation::Digest,
            });
        }
    }

    if let Some(manifest) = contents.docker_manifest() {
        return contents.docker_image(&manifest);
    }
    ensure!(
        index.is_none(),
        "archive does not contain all the layers of any image its index lists"
    );

    // The archive has no index, but may still contain an image manifest:
    // for example `skopeo copy` to a `dir:` destination writes one without an index.
    let layers = contents
        .manifests()
        .next()
        .ok_or_eyre("no manifest found")?
        .layers;
    Ok(Image {
        digest: file_digest(tarball).await?,
        layers,
        location: LayerLocation::Digest,
    })
}

/// Normalize a path inside an archive, so that `./index.json` and `index.json` are equal.
/// Returns `None` if the path points outside the archive.
pub fn normalize(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir if !normalized.pop() => return None,
            _ => {}
        }
    }
    Some(normalized)
}

/// An OCI image index.
#[derive(Debug, Deserialize)]
struct OciIndex {
    manifests: Vec<OciDescriptor>,
}

/// An entry in an OCI image index, which points to a manifest or to another index.
#[derive(Debug, Deserialize)]
struct OciDescriptor {
    digest: Digest,
    platform: Option<OciPlatform>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
struct OciPlatform {
    os: String,
    architecture: String,
    variant: Option<String>,
}

impl std::fmt::Display for OciPlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        match &self.variant {
            Some(variant) => write!(f, "/{variant}"),
            None => Ok(()),
        }
    }
}

impl OciPlatform {
    /// Docker marks manifests that aren't images, such as build attestations, with this platform.
    fn is_unknown(&self) -> bool {
        self.os == "unknown"
    }
}

/// An OCI image manifest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct OciManifest {
    layers: Vec<Layer>,
}

/// An image listed by an index.
#[derive(Debug)]
struct OciImage {
    platform: Option<OciPlatform>,

    /// `None` if the archive doesn't contain the whole image.
    /// Docker can save an index that lists every platform along with the content of only one.
    manifest: Option<OciManifest>,
}

/// An entry in the `manifest.json` of a Docker archive.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerManifestEntry {
    config: PathBuf,
    layers: Vec<PathBuf>,
}

/// The parts of a Docker image config needed to identify layers.
#[derive(Debug, Deserialize)]
struct DockerConfig {
    rootfs: DockerRootFs,
}

#[derive(Debug, Deserialize)]
struct DockerRootFs {
    diff_ids: Vec<Digest>,
}

/// What is known about the files in an archive after reading through it once.
#[derive(Debug, Default)]
struct Contents {
    /// In archive order.
    entries: Vec<(PathBuf, Entry)>,
}

#[derive(Debug)]
enum Entry {
    File(File),
    /// A symbolic or hard link, with the normalized path of its target.
    Link(PathBuf),
}

#[derive(Debug)]
struct File {
    size: u64,
    media_type: LayerMediaType,
    /// The content of the file, if it looks like JSON.
    json: Option<Vec<u8>>,
}

impl File {
    fn parse<T: DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_slice(self.json.as_ref()?).ok()
    }
}

impl Contents {
    async fn read(tarball: &Path) -> Result<Self> {
        read_tar_file(tarball, Self::from_archive).await
    }

    fn from_archive(mut archive: Archive<impl Read>) -> Result<Self> {
        let mut entries = Vec::new();
        for entry in archive.entries().context("read entries")? {
            let mut entry = entry.context("read tarball entry")?;
            let path = entry.path().context("read entry path")?.to_path_buf();
            let Some(path) = normalize(&path) else {
                warn!(?path, "skip: path is outside of the archive");
                continue;
            };

            let kind = entry.header().entry_type();
            if kind.is_symlink() || kind.is_hard_link() {
                let target = entry
                    .link_name()
                    .context("read link target")?
                    .ok_or_eyre("no link target")?;
                // Symbolic links are relative to their directory, hard links to the archive root.
                let target = match path.parent() {
                    Some(parent) if kind.is_symlink() => parent.join(target),
                    _ => target.to_path_buf(),
                };
                if let Some(target) = normalize(&target) {
                    entries.push((path, Entry::Link(target)));
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }

            let size = entry.size();
            let mut content = Vec::new();
            entry
                .by_ref()
                .take(4)
                .read_to_end(&mut content)
                .context("read start of entry")?;
            let media_type = sniff_compression(&content);
            let is_json = content
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_none_or(|b| matches!(b, b'{' | b'['));
            let json = if is_json && size <= MAX_JSON_SIZE {
                entry.read_to_end(&mut content).context("read entry")?;
                Some(content)
            } else {
                None
            };

            debug!(?path, %media_type, "found file in archive");
            let file = File {
                size,
                media_type,
                json,
            };
            entries.push((path, Entry::File(file)));
        }

        Ok(Self { entries })
    }

    /// Find the file at the path, following links. Returns the path of the actual file.
    fn file(&self, path: &Path) -> Option<(&Path, &File)> {
        let mut path = normalize(path)?;
        for _ in 0..MAX_DEPTH {
            match self.entries.iter().find(|(p, _)| *p == path)? {
                (path, Entry::File(file)) => return Some((path, file)),
                (_, Entry::Link(target)) => path = target.clone(),
            }
        }
        None
    }

    fn files(&self) -> impl Iterator<Item = (&Path, &File)> {
        self.entries.iter().filter_map(|(path, entry)| match entry {
            Entry::File(file) => Some((path.as_path(), file)),
            Entry::Link(_) => None,
        })
    }

    /// Find the blob with the given digest.
    fn blob(&self, digest: &Digest) -> Option<&File> {
        let name = digest.as_hex();
        self.files()
            .find(|(path, _)| path.ends_with(&name))
            .map(|(_, file)| file)
    }

    /// All OCI image manifests in the archive, whether or not an index points to them.
    fn manifests(&self) -> impl Iterator<Item = OciManifest> + '_ {
        self.files().filter_map(|(_, file)| file.parse())
    }

    /// The outermost OCI index. It isn't always at the root of the archive,
    /// since users create these archives by running `tar` on a directory.
    ///
    /// Returns an error if the index can't be read, so that `--platform` is never ignored.
    fn oci_index(&self) -> Result<Option<OciIndex>> {
        let Some((path, file)) = self
            .files()
            .filter(|(path, _)| path.ends_with("index.json"))
            .min_by_key(|(path, _)| path.components().count())
        else {
            return Ok(None);
        };
        file.parse()
            .map(Some)
            .ok_or_else(|| eyre!("read OCI index: {path:?}"))
    }

    /// Choose an image from the index and return its layers.
    /// Returns `None` if the archive doesn't contain any of the images in the index.
    fn oci_layers(
        &self,
        index: &OciIndex,
        platform: Option<&Platform>,
    ) -> Result<Option<Vec<Layer>>> {
        let mut budget = MAX_INDEX_ENTRIES;
        let images = self.oci_images(index, None, &mut HashSet::new(), &mut budget, MAX_DEPTH)?;
        let multiple = images.len() > 1;
        let mut available = images
            .into_iter()
            .filter_map(|image| Some((image.platform, image.manifest?)))
            .collect::<Vec<_>>();
        if available.is_empty() {
            return Ok(None);
        }

        let platforms = available
            .iter()
            .map(|(platform, _)| match platform {
                Some(p) => p.to_string(),
                None => String::from("unspecified"),
            })
            .collect::<Vec<_>>()
            .join(", ");

        // As with registries, the requested platform is ignored if there's only one image.
        let selected = match platform {
            Some(target) if multiple => {
                // Prefer an exact match, then one that doesn't list a variant, then one with no platform.
                let rank = |platform: &Option<OciPlatform>| match platform {
                    None => Some(2),
                    Some(p) if p.os != target.os || p.architecture != target.architecture => None,
                    Some(p) if target.variant.is_none() || p.variant == target.variant => Some(0),
                    Some(p) if p.variant.is_none() => Some(1),
                    Some(_) => None,
                };
                let position = available
                    .iter()
                    .enumerate()
                    .filter_map(|(position, (platform, _))| Some((rank(platform)?, position)))
                    .min()
                    .map(|(_, position)| position)
                    .ok_or_else(|| eyre!("archive does not contain an image for platform {target}"))
                    .with_section(|| platforms.header("Available platforms:"))?;
                available.swap_remove(position)
            }
            _ => {
                let count = available.len();
                let selected = available
                    .into_iter()
                    .priority_find(|(platform, _)| {
                        platform_priority(
                            platform
                                .as_ref()
                                .map(|p| (p.os.as_str(), p.architecture.as_str())),
                        )
                    })
                    .ok_or_eyre("no image found in index")?;
                if count > 1 {
                    warn!(selected = ?selected.0, available = %platforms, "archive contains multiple images, using one");
                }
                selected
            }
        };

        Ok(Some(selected.1.layers))
    }

    /// List the images in an index.
    ///
    /// Indexes can be nested. For example the outer `index.json` might look like this:
    /// ```not_rust
    /// {
    ///   "schemaVersion": 2,
    ///   "mediaType": "application/vnd.oci.image.index.v1+json",
    ///   "manifests": [
    ///     {
    ///       "mediaType": "application/vnd.oci.image.index.v1+json",
    ///       "digest": "sha256:1af7aa8d7fe18420f10b46a78c23c5c9cb01817d30a03a12c33e8a26555f7b4f",
    ///       "size": 856
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// This then points (via `digest`) to another index like this:
    /// ```not_rust
    /// {
    ///   "schemaVersion": 2,
    ///   "mediaType": "application/vnd.oci.image.index.v1+json",
    ///   "manifests": [
    ///     {
    ///       "mediaType": "application/vnd.oci.image.manifest.v1+json",
    ///       "digest": "sha256:2dbf67cffe2b7bce89eeee6a34ad3d800e9b3bba16a4fdd7c349d6c5d12ccebf",
    ///       "size": 1795,
    ///       "platform": { "architecture": "arm64", "os": "linux" }
    ///     },
    ///     {
    ///       "mediaType": "application/vnd.oci.image.manifest.v1+json",
    ///       "digest": "sha256:26dcd7e5b09fd079c9906769060fbced838177b295f6019e1fd9f6eba56e6960",
    ///       "size": 566,
    ///       "annotations": { "vnd.docker.reference.type": "attestation-manifest" },
    ///       "platform": { "architecture": "unknown", "os": "unknown" }
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// Only the digests in the inner index point to image manifests.
    ///
    /// Each nested index is read once for each platform, so that an index listed many times
    /// can't make this run for a long time. `depth` stops a long chain of indexes.
    fn oci_images(
        &self,
        index: &OciIndex,
        parent: Option<&OciPlatform>,
        visited: &mut HashSet<(String, Option<OciPlatform>)>,
        budget: &mut usize,
        depth: usize,
    ) -> Result<Vec<OciImage>> {
        let mut images = Vec::new();
        if depth == 0 {
            return Ok(images);
        }
        for descriptor in &index.manifests {
            *budget = budget.checked_sub(1).ok_or_else(|| {
                eyre!("archive index lists more than {MAX_INDEX_ENTRIES} entries")
            })?;
            let platform = descriptor.platform.as_ref().or(parent);
            if platform.is_some_and(OciPlatform::is_unknown) {
                continue;
            }

            let key = (descriptor.digest.as_hex(), platform.cloned());
            if visited.contains(&key) {
                continue;
            }
            let blob = self.blob(&descriptor.digest);
            if let Some(nested) = blob.and_then(File::parse::<OciIndex>) {
                visited.insert(key);
                images.extend(self.oci_images(&nested, platform, visited, budget, depth - 1)?);
                continue;
            }

            let manifest = blob
                .and_then(File::parse::<OciManifest>)
                .filter(|m| m.layers.iter().all(|l| self.blob(&l.digest).is_some()));
            images.push(OciImage {
                platform: platform.cloned(),
                manifest,
            });
        }
        Ok(images)
    }

    /// The manifest of a Docker archive, if this is one.
    fn docker_manifest(&self) -> Option<Vec<DockerManifestEntry>> {
        let (_, file) = self.file(Path::new("manifest.json"))?;
        file.parse()
    }

    fn docker_image(&self, manifest: &[DockerManifestEntry]) -> Result<Image> {
        let entry = manifest.first().ok_or_eyre("docker manifest is empty")?;
        if manifest.len() > 1 {
            warn!(
                ?manifest,
                "multiple images found in archive, using first one"
            );
        }

        let (_, config) = self
            .file(&entry.config)
            .ok_or_else(|| eyre!("image config not found in archive: {:?}", entry.config))?;
        let config = config
            .json
            .as_ref()
            .ok_or_else(|| eyre!("image config is not JSON: {:?}", entry.config))?;

        // The ID of a Docker image is the digest of its config.
        let digest = Digest::from_hash(Sha256::digest(config).to_vec());
        let DockerConfig { rootfs } =
            serde_json::from_slice(config).context("parse image config")?;
        ensure!(
            rootfs.diff_ids.len() == entry.layers.len(),
            "image config lists {} layers, but docker manifest lists {}",
            rootfs.diff_ids.len(),
            entry.layers.len(),
        );

        let mut layers = Vec::new();
        let mut paths = HashMap::new();
        for (digest, path) in rootfs.diff_ids.into_iter().zip(&entry.layers) {
            let (path, file) = self
                .file(path)
                .ok_or_else(|| eyre!("layer not found in archive: {path:?}"))?;
            paths.insert(digest.as_hex(), path.to_path_buf());
            layers.push(Layer {
                digest,
                size: file.size.try_into().context("convert layer size")?,
                media_type: file.media_type.clone(),
            });
        }

        Ok(Image {
            digest,
            layers,
            location: LayerLocation::Listed(paths),
        })
    }
}

/// Docker archives don't record how layers are compressed, so check the magic number.
fn sniff_compression(content: &[u8]) -> LayerMediaType {
    if content.starts_with(&[0x1f, 0x8b]) {
        LayerMediaType::Oci(vec![LayerMediaTypeFlag::Gzip])
    } else if content.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        LayerMediaType::Oci(vec![LayerMediaTypeFlag::Zstd])
    } else {
        LayerMediaType::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn parse_oci_manifest_nginx() {
        let content = include_str!("./testdata/nginx_manifest.json");
        let manifest = serde_json::from_str::<OciManifest>(content).expect("parse manifest");

        let layer = |hex: &str, size| Layer {
            digest: Digest::from_sha256(hex).expect("parse digest"),
            size,
            media_type: LayerMediaType::default(),
        };
        let expected = vec![
            layer(
                "5f1ee22ffb5e68686db3dcb6584eb1c73b5570615b0f14fabb070b96117e351d",
                77844480,
            ),
            layer(
                "c68632c455ae0c46d1380033bae6d30014853fa3f600f4e14efc440be1bc9580",
                118268416,
            ),
            layer(
                "cabea05c000e49f0814b2611cbc66c2787f609d8a27fc7b9e97b5dab5d8502da",
                3584,
            ),
            layer(
                "791f0a07985c2814a899cb0458802be06ba124a364f7e5a9413a1f08fdbf5b5c",
                4608,
            ),
            layer(
                "f6d5815f290ee912fd4a768d97b46af39523dff584d786f5c0f7e9bdb7fad537",
                2560,
            ),
            layer(
                "7d22e2347c1217a89bd3c79ca9adb4652c1e9b61427fffc0ab92227aacd19a38",
                5120,
            ),
            layer(
                "55e9644f21c38d7707b4a432aacc7817c5414b68ac7a750e704c2f7100ebc15c",
                7168,
            ),
        ];
        assert_eq!(expected, manifest.layers);
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(normalize(Path::new("./a/b")), Some(PathBuf::from("a/b")));
        assert_eq!(normalize(Path::new("a/../b")), Some(PathBuf::from("b")));
        assert_eq!(normalize(Path::new("../a")), None);
    }
}
