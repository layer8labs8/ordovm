//! Minimal OCI / Docker Registry v2 image puller in pure Rust.
//!
//! Resolves `repository:tag` (multi-platform indexes included), downloads the config and
//! layer blobs with streaming SHA-256 verification against their content digests, and
//! stores them content-addressed under `<dest>/blobs/sha256/<hex>`. Registry credentials
//! are never forwarded to the blob CDN: redirects are followed manually without them.

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::ImageError;
use crate::http::{HttpRequest, fetch};

const DOCKER_HUB_REGISTRY: &str = "registry-1.docker.io";
const DOCKER_HUB_AUTH: &str = "https://auth.docker.io/token?service=registry.docker.io";

const MT_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const MT_DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const MT_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const MT_DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// `registry/repository:tag` split into its parts (Docker Hub defaults applied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub registry: String,
    pub repository: String,
    pub reference: String,
}

impl ImageRef {
    /// Parse `name[:tag|@digest]`, e.g. `redroid/redroid:12.0.0_64only-latest`.
    pub fn parse(s: &str) -> Result<Self, ImageError> {
        let (name, reference) = if let Some((n, d)) = s.split_once('@') {
            (n, d.to_string())
        } else {
            match s.rsplit_once(':') {
                // A ':' inside the registry host (port) is not a tag separator.
                Some((n, t)) if !t.contains('/') => (n, t.to_string()),
                _ => (s, "latest".to_string()),
            }
        };
        if name.is_empty() {
            return Err(ImageError::Http(format!("invalid image reference `{s}`")));
        }
        let mut parts = name.splitn(2, '/');
        let first = parts.next().unwrap_or_default();
        let rest = parts.next();
        let (registry, repository) = match rest {
            Some(r) if first.contains('.') || first.contains(':') || first == "localhost" => {
                (first.to_string(), r.to_string())
            }
            Some(_) => (DOCKER_HUB_REGISTRY.to_string(), name.to_string()),
            None => (DOCKER_HUB_REGISTRY.to_string(), format!("library/{name}")),
        };
        Ok(Self {
            registry,
            repository,
            reference,
        })
    }
}

/// One content-addressed blob from a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    pub media_type: String,
    pub digest: String,
    pub size: u64,
}

impl Descriptor {
    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            media_type: v["mediaType"].as_str().unwrap_or_default().to_string(),
            digest: v["digest"].as_str()?.to_string(),
            size: v["size"].as_u64()?,
        })
    }

    /// Hex part of a `sha256:<hex>` digest.
    pub fn sha256_hex(&self) -> Option<&str> {
        self.digest
            .strip_prefix("sha256:")
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

/// A pulled image: config + ordered layers, stored under `dir/blobs/sha256`.
#[derive(Debug, Clone)]
pub struct PulledImage {
    pub reference: ImageRef,
    pub manifest_digest: String,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
    pub dir: PathBuf,
}

impl PulledImage {
    pub fn blob_path(&self, d: &Descriptor) -> PathBuf {
        blob_path(&self.dir, d)
    }

    /// Load an image previously pulled into `dir`, verifying that every blob is present
    /// with the expected size.
    pub fn open(dir: &Path) -> Result<Self, ImageError> {
        let image = Self::open_config(dir)?;
        image.layers.iter().try_for_each(|layer| image.check(layer))?;
        Ok(image)
    }

    /// Like [`Self::open`], but the layers may be missing: [`Self::entrypoint`] works.
    pub fn open_config(dir: &Path) -> Result<Self, ImageError> {
        let raw = fs::read(dir.join("manifest.json"))?;
        let manifest: Value = serde_json::from_slice(&raw)?;
        let (config, layers) = parse_manifest(&manifest)?;
        let image = Self {
            reference: ImageRef {
                registry: String::new(),
                repository: String::new(),
                reference: String::new(),
            },
            manifest_digest: format!("sha256:{}", hex(&Sha256::digest(&raw))),
            config,
            layers,
            dir: dir.to_path_buf(),
        };
        image.check(&image.config)?;
        Ok(image)
    }

    fn check(&self, d: &Descriptor) -> Result<(), ImageError> {
        let len = fs::metadata(self.blob_path(d)).map(|m| m.len()).unwrap_or(0);
        if len == d.size {
            return Ok(());
        }
        Err(ImageError::Archive(format!("blob {} missing or incomplete in {}", d.digest, self.dir.display())))
    }

    /// Delete the layers, which are most of the image, once they are not needed any more.
    pub fn delete_layers(&self) -> Result<(), ImageError> {
        self.layers.iter().try_for_each(|layer| fs::remove_file(self.blob_path(layer)))?;
        Ok(())
    }

    /// Container entrypoint (`config.Entrypoint` + `config.Cmd`) from the image config.
    pub fn entrypoint(&self) -> Result<Vec<String>, ImageError> {
        let cfg: Value = serde_json::from_slice(&fs::read(self.blob_path(&self.config))?)?;
        let strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let mut argv = strings(&cfg["config"]["Entrypoint"]);
        argv.extend(strings(&cfg["config"]["Cmd"]));
        Ok(argv)
    }
}

fn blob_path(dir: &Path, d: &Descriptor) -> PathBuf {
    dir.join("blobs")
        .join("sha256")
        .join(d.sha256_hex().unwrap_or("invalid"))
}

/// Pick the manifest for `os/arch` from an OCI index or Docker manifest list.
pub fn select_platform(index: &Value, os: &str, arch: &str) -> Option<Descriptor> {
    index["manifests"].as_array()?.iter().find_map(|m| {
        let p = &m["platform"];
        (p["os"].as_str() == Some(os) && p["architecture"].as_str() == Some(arch))
            .then(|| Descriptor::from_json(m))
            .flatten()
    })
}

/// Extract config and layer descriptors from an image manifest.
pub fn parse_manifest(manifest: &Value) -> Result<(Descriptor, Vec<Descriptor>), ImageError> {
    let config = Descriptor::from_json(&manifest["config"])
        .ok_or_else(|| ImageError::Archive("manifest has no config descriptor".into()))?;
    let layers = manifest["layers"]
        .as_array()
        .ok_or_else(|| ImageError::Archive("manifest has no layers".into()))?
        .iter()
        .map(|l| {
            Descriptor::from_json(l)
                .ok_or_else(|| ImageError::Archive(format!("invalid layer descriptor {l}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    for d in std::iter::once(&config).chain(&layers) {
        if d.sha256_hex().is_none() {
            return Err(ImageError::Archive(format!("unsupported digest {}", d.digest)));
        }
    }
    Ok((config, layers))
}

/// Writer that hashes everything written through it.
struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

/// Tells how much was written through it.
struct CountingWriter<'a> {
    inner: &'a mut dyn Write,
    written: u64,
    tell: &'a mut dyn FnMut(u64),
}

impl Write for CountingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        (self.tell)(self.written);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of a file, streamed.
fn file_sha256(path: &Path) -> io::Result<String> {
    let f = File::open(path)?;
    let mut sink = HashingWriter {
        inner: io::sink(),
        hasher: Sha256::new(),
        written: 0,
    };
    io::copy(&mut io::BufReader::with_capacity(1 << 20, f), &mut sink)?;
    Ok(hex(&sink.hasher.finalize()))
}

/// Registry client for one repository.
pub struct OciPuller<'a> {
    image: ImageRef,
    log: &'a mut dyn FnMut(&str),
    /// Bytes of the image that are here, and of the whole image.
    progress: RefCell<Box<dyn FnMut(u64, u64) + 'a>>,
    done: u64,
    total: u64,
}

impl<'a> OciPuller<'a> {
    pub fn new(image: ImageRef, log: &'a mut dyn FnMut(&str)) -> Self {
        Self { image, log, progress: RefCell::new(Box::new(|_, _| {})), done: 0, total: 0 }
    }

    /// Call `progress` with the bytes that are here and those of the whole image.
    pub fn with_progress(mut self, progress: impl FnMut(u64, u64) + 'a) -> Self {
        self.progress = RefCell::new(Box::new(progress));
        self
    }

    fn base(&self) -> String {
        // As in Docker, a registry on this computer needs no certificate.
        let local = ["localhost:", "127.0.0.1:"].iter().any(|l| self.image.registry.starts_with(l));
        let scheme = if local { "http" } else { "https" };
        format!("{scheme}://{}/v2/{}", self.image.registry, self.image.repository)
    }

    /// Anonymous pull token (Docker Hub). Other registries are accessed without one.
    fn token(&self) -> Result<Option<String>, ImageError> {
        if self.image.registry != DOCKER_HUB_REGISTRY {
            return Ok(None);
        }
        let url = format!(
            "{DOCKER_HUB_AUTH}&scope=repository:{}:pull",
            self.image.repository
        );
        let body = crate::http::download_bytes(&url)?;
        let v: Value = serde_json::from_slice(&body)?;
        let token = v["token"]
            .as_str()
            .or_else(|| v["access_token"].as_str())
            .ok_or_else(|| ImageError::Http("registry token response has no token".into()))?;
        Ok(Some(token.to_string()))
    }

    fn authed<'u>(&self, url: &'u str, token: &Option<String>) -> HttpRequest<'u> {
        let mut req = HttpRequest::get(url);
        if let Some(t) = token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        req
    }

    fn get_json(&self, url: &str, accept: &str, token: &Option<String>) -> Result<(Value, String), ImageError> {
        let mut body = Vec::new();
        let resp = fetch(&self.authed(url, token).header("Accept", accept), &mut body)?;
        if !resp.is_success() {
            return Err(ImageError::Http(format!(
                "HTTP {} for {url}: {}",
                resp.status,
                resp.error_body.trim()
            )));
        }
        let digest = format!("sha256:{}", hex(&Sha256::digest(&body)));
        Ok((serde_json::from_slice(&body)?, digest))
    }

    /// Resolve the manifest for `os/arch` and return `(manifest, manifest digest)`.
    fn resolve_manifest(&self, os: &str, arch: &str) -> Result<(Value, String), ImageError> {
        let token = self.token()?;
        let url = format!("{}/manifests/{}", self.base(), self.image.reference);
        let accept = [MT_OCI_INDEX, MT_DOCKER_LIST, MT_OCI_MANIFEST, MT_DOCKER_MANIFEST].join(", ");
        let (top, top_digest) = self.get_json(&url, &accept, &token)?;
        let is_index = top["manifests"].is_array();
        if !is_index {
            return Ok((top, top_digest));
        }
        let chosen = select_platform(&top, os, arch).ok_or_else(|| {
            ImageError::Archive(format!("image has no {os}/{arch} manifest"))
        })?;
        let url = format!("{}/manifests/{}", self.base(), chosen.digest);
        let (manifest, digest) = self.get_json(&url, &[MT_OCI_MANIFEST, MT_DOCKER_MANIFEST].join(", "), &token)?;
        if digest != chosen.digest {
            return Err(ImageError::Archive(format!(
                "manifest digest mismatch: index says {}, got {digest}",
                chosen.digest
            )));
        }
        Ok((manifest, digest))
    }

    /// Download one blob to its content-addressed path, verifying size and SHA-256.
    fn fetch_blob(&mut self, dir: &Path, d: &Descriptor) -> Result<(), ImageError> {
        let path = blob_path(dir, d);
        let want = d.sha256_hex().unwrap_or_default().to_string();
        if path.exists() && fs::metadata(&path)?.len() == d.size && file_sha256(&path)? == want {
            (self.log)(&format!("  {} cached ({:.1} MiB)", &d.digest[..19], d.size as f64 / 1048576.0));
            return Ok(());
        }
        fs::create_dir_all(path.parent().unwrap())?;
        let partial = path.with_extension("partial");

        let mut last_err = None;
        for attempt in 1..=4u32 {
            if attempt > 1 {
                let wait = Duration::from_secs(2u64.pow(attempt));
                (self.log)(&format!("  retrying {} in {} s", &d.digest[..19], wait.as_secs()));
                std::thread::sleep(wait);
            }
            match self.try_fetch_blob(d, &partial) {
                Ok(()) => {
                    fs::rename(&partial, &path)?;
                    (self.log)(&format!(
                        "  {} ok ({:.1} MiB, SHA-256 verified)",
                        &d.digest[..19],
                        d.size as f64 / 1048576.0
                    ));
                    return Ok(());
                }
                Err(e) => {
                    let _ = fs::remove_file(&partial);
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap())
    }

    fn try_fetch_blob(&self, d: &Descriptor, partial: &Path) -> Result<(), ImageError> {
        let token = self.token()?;
        let url = format!("{}/blobs/{}", self.base(), d.digest);
        let file = File::create(partial)?;
        let mut sink = HashingWriter {
            inner: io::BufWriter::with_capacity(1 << 20, file),
            hasher: Sha256::new(),
            written: 0,
        };
        let mut tell = |written| (self.progress.borrow_mut())(self.done + written, self.total);
        let mut counted = CountingWriter { inner: &mut sink, written: 0, tell: &mut tell };
        let mut resp = fetch(&self.authed(&url, &token).no_redirects(), &mut counted)?;
        // Blob storage usually redirects to a signed CDN URL; follow it without credentials.
        let mut hops = 0;
        while resp.is_redirect() && hops < 5 {
            let location = resp.location.clone().unwrap_or_default();
            resp = fetch(&HttpRequest::get(&location), &mut counted)?;
            hops += 1;
        }
        if !resp.is_success() {
            return Err(ImageError::Http(format!(
                "HTTP {} for blob {}: {}",
                resp.status,
                d.digest,
                resp.error_body.trim()
            )));
        }
        sink.flush()?;
        if sink.written != d.size {
            return Err(ImageError::Archive(format!(
                "blob {} size mismatch: expected {}, got {}",
                d.digest, d.size, sink.written
            )));
        }
        let got = hex(&sink.hasher.finalize_reset());
        if Some(got.as_str()) != d.sha256_hex() {
            return Err(ImageError::Archive(format!(
                "blob {} digest mismatch: got sha256:{got}",
                d.digest
            )));
        }
        Ok(())
    }

    /// Pull the `os/arch` image into `dir`.
    pub fn pull(&mut self, dir: &Path, os: &str, arch: &str) -> Result<PulledImage, ImageError> {
        (self.log)(&format!(
            "Resolving {}/{}:{} ({os}/{arch})",
            self.image.registry, self.image.repository, self.image.reference
        ));
        let (manifest, manifest_digest) = self.resolve_manifest(os, arch)?;
        let (config, layers) = parse_manifest(&manifest)?;
        let total: u64 = layers.iter().map(|l| l.size).sum();
        (self.log)(&format!(
            "Manifest {} : {} layers, {:.1} MiB",
            &manifest_digest[..19],
            layers.len(),
            total as f64 / 1048576.0
        ));
        fs::create_dir_all(dir)?;
        fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
        (self.done, self.total) = (0, config.size + total);
        for blob in std::iter::once(&config).chain(&layers) {
            self.fetch_blob(dir, blob)?;
            self.done += blob.size;
            (self.progress.borrow_mut())(self.done, self.total);
        }
        Ok(PulledImage {
            reference: self.image.clone(),
            manifest_digest,
            config,
            layers,
            dir: dir.to_path_buf(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_hub_and_custom_registry_references() {
        let r = ImageRef::parse("redroid/redroid:12.0.0_64only-latest").unwrap();
        assert_eq!(r.registry, "registry-1.docker.io");
        assert_eq!(r.repository, "redroid/redroid");
        assert_eq!(r.reference, "12.0.0_64only-latest");

        let r = ImageRef::parse("alpine").unwrap();
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.reference, "latest");

        let r = ImageRef::parse("ghcr.io/org/img@sha256:abc").unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "org/img");
        assert_eq!(r.reference, "sha256:abc");

        let r = ImageRef::parse("localhost:5000/app").unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.reference, "latest");
    }

    #[test]
    fn selects_amd64_from_index_and_parses_manifest() {
        let h = |c: char| c.to_string().repeat(64);
        let index: Value = serde_json::from_str(&format!(
            r#"{{"manifests":[
                {{"digest":"sha256:{}","size":10,"platform":{{"os":"linux","architecture":"arm64"}}}},
                {{"digest":"sha256:{}","size":11,"platform":{{"os":"linux","architecture":"amd64"}}}}
            ]}}"#,
            h('a'),
            h('b')
        ))
        .unwrap();
        let d = select_platform(&index, "linux", "amd64").unwrap();
        assert_eq!(d.digest, format!("sha256:{}", h('b')));
        assert!(select_platform(&index, "linux", "riscv64").is_none());

        let manifest: Value = serde_json::from_str(&format!(
            r#"{{"config":{{"mediaType":"c","digest":"sha256:{}","size":5}},
                 "layers":[{{"mediaType":"l","digest":"sha256:{}","size":7}}]}}"#,
            h('c'),
            h('d')
        ))
        .unwrap();
        let (cfg, layers) = parse_manifest(&manifest).unwrap();
        assert_eq!(cfg.size, 5);
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].sha256_hex(), Some(h('d').as_str()));
    }

    /// Answers like a registry that keeps its blobs at another address.
    fn registry(files: Vec<(String, Vec<u8>)>, requests: usize) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let lines = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok);
                let request: Vec<String> = lines.take_while(|l| !l.is_empty()).collect();
                let path = request[0].split(' ').nth(1).unwrap();
                let head = match path.strip_prefix("/v2/os/android/blobs/") {
                    Some(blob) => format!("307 Moved\r\nLocation: http://127.0.0.1:{port}/cdn/{blob}\r\nContent-Length: 0"),
                    None => {
                        let body = files.iter().find(|(p, _)| p == path).map(|(_, b)| b.len());
                        body.map_or("404 Not Found\r\nContent-Length: 0".into(), |n| format!("200 OK\r\nContent-Length: {n}"))
                    }
                };
                write!(stream, "HTTP/1.1 {head}\r\nConnection: close\r\n\r\n").unwrap();
                if let Some((_, body)) = files.iter().find(|(p, _)| p == path) {
                    stream.write_all(body).unwrap();
                }
            }
        });
        (port, server)
    }

    /// Reads a few KB from the server of Fedora.
    #[test]
    #[ignore = "needs the internet"]
    fn fedora_is_there() {
        let mut log = |_: &str| {};
        let image = ImageRef::parse("registry.fedoraproject.org/fedora:45").unwrap();
        let (manifest, _) = OciPuller::new(image, &mut log).resolve_manifest("linux", "amd64").unwrap();
        assert_eq!(parse_manifest(&manifest).unwrap().1.len(), 1);
    }

    #[test]
    #[cfg(windows)]
    fn pulls_an_image_and_tells_how_far_it_is() {
        let digest = |bytes: &[u8]| format!("sha256:{}", hex(&Sha256::digest(bytes)));
        let (config, layer) = (b"{}".to_vec(), vec![7u8; 900_000]);
        let manifest = serde_json::json!({
            "config": {"digest": digest(&config), "size": config.len()},
            "layers": [{"digest": digest(&layer), "size": layer.len()}],
        });
        let files = vec![
            ("/v2/os/android/manifests/12".to_string(), manifest.to_string().into_bytes()),
            (format!("/cdn/{}", digest(&config)), config),
            (format!("/cdn/{}", digest(&layer)), layer),
        ];
        // The manifest, and for both blobs the way to them and the blob.
        let (port, server) = registry(files, 5);
        let dir = std::env::temp_dir().join(format!("ordovm-pull-{}", std::process::id()));
        let image = ImageRef::parse(&format!("127.0.0.1:{port}/os/android:12")).unwrap();
        let (mut told, mut log) = (Vec::new(), |_: &str| {});
        OciPuller::new(image, &mut log).with_progress(|done, total| told.push((done, total))).pull(&dir, "linux", "amd64").unwrap();
        server.join().unwrap();
        assert!(PulledImage::open(&dir).is_ok());
        assert!(told.len() > 3 && told.is_sorted(), "{told:?}");
        assert_eq!(told.last(), Some(&(900_002, 900_002)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_image_can_go_on_without_its_layers() {
        let dir = std::env::temp_dir().join(format!("ordovm-oci-{}", std::process::id()));
        fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
        let blob = |bytes: &[u8]| {
            let digest = hex(&Sha256::digest(bytes));
            fs::write(dir.join("blobs/sha256").join(&digest), bytes).unwrap();
            serde_json::json!({"digest": format!("sha256:{digest}"), "size": bytes.len()})
        };
        let config = blob(br#"{"config":{"Entrypoint":["/init","qemu=1"]}}"#);
        let manifest = serde_json::json!({"config": config, "layers": [blob(b"a layer")]});
        fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();

        PulledImage::open(&dir).unwrap().delete_layers().unwrap();
        assert!(PulledImage::open(&dir).is_err());
        assert_eq!(PulledImage::open_config(&dir).unwrap().entrypoint().unwrap(), ["/init", "qemu=1"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_manifests_with_unsupported_digests() {
        let manifest: Value = serde_json::from_str(
            r#"{"config":{"digest":"md5:00","size":1},"layers":[]}"#,
        )
        .unwrap();
        assert!(parse_manifest(&manifest).is_err());
    }
}
