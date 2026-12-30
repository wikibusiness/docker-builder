use anyhow::{Context, Result, bail};
use base64::Engine;
use bytes::Bytes;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, watch};

pub const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

#[derive(Clone, Debug)]
pub struct Ref {
    pub host: String,
    pub repo: String,
    pub reference: String,
}

impl Ref {
    /// Parses `host/repo[:tag][@digest]`; a ref without a registry host is a Docker Hub image.
    pub fn parse(s: &str) -> Result<Ref> {
        let (host, rest) = match s.split_once('/') {
            Some((h, r)) if h.contains(['.', ':']) || h == "localhost" => (h.to_string(), r.to_string()),
            Some(_) => ("docker.io".into(), s.to_string()),
            None => ("docker.io".into(), format!("library/{s}")),
        };
        let host = if host == "docker.io" { "registry-1.docker.io".to_string() } else { host };
        let (name, reference) = match rest.split_once('@') {
            Some((n, d)) => (n.to_string(), d.to_string()),
            None => match rest.rsplit_once(':').filter(|(_, t)| !t.contains('/')) {
                Some((n, t)) => (n.to_string(), t.to_string()),
                None => (rest.clone(), "latest".to_string()),
            },
        };
        let repo = match name.rsplit_once(':').filter(|(_, t)| !t.contains('/')) {
            Some((r, _)) if rest.contains('@') => r.to_string(),
            _ => name,
        };
        anyhow::ensure!(!repo.is_empty() && !reference.is_empty(), "bad image reference {s}");
        Ok(Ref { host, repo, reference })
    }
}

#[derive(Clone)]
pub struct Reg {
    pub host: String,
    base: String,
    c: Client,
    creds: Option<(String, String)>,
    tokens: Arc<Mutex<HashMap<String, String>>>,
}

pub(crate) fn creds_for(host: &str) -> Option<(String, String)> {
    if let (Ok(u), Ok(p)) = (std::env::var("IMGBUILD_USER"), std::env::var("IMGBUILD_PASS")) {
        return Some((u, p));
    }
    let home = std::env::var("DOCKER_CONFIG").unwrap_or_else(|_| format!("{}/.docker", std::env::var("HOME").unwrap_or_default()));
    let cfg: serde_json::Value = serde_json::from_slice(&std::fs::read(format!("{home}/config.json")).ok()?).ok()?;
    let key = if host == "registry-1.docker.io" { "https://index.docker.io/v1/" } else { host };
    let auth = cfg["auths"][key]["auth"].as_str()?;
    let dec = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(auth).ok()?).ok()?;
    let (u, p) = dec.split_once(':')?;
    Some((u.into(), p.into()))
}

/// Where content fetched by digest is kept between runs (`IMGBUILD_CACHE_DIR`); it never changes.
fn disk(digest: &str) -> Option<std::path::PathBuf> {
    let hex = digest.strip_prefix("sha256:").filter(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()))?;
    Some(Path::new(&std::env::var_os("IMGBUILD_CACHE_DIR")?).join(hex))
}

fn disk_get(digest: &str) -> Option<Bytes> {
    std::fs::read(disk(digest)?).ok().map(Bytes::from)
}

/// A manifest or config the local docker daemon already has (see `exec::local_content`), kept on disk too.
async fn local_get(digest: &str) -> Option<Bytes> {
    disk(digest)?;
    let d = digest.to_string();
    let b = tokio::task::spawn_blocking(move || crate::exec::local_content(&d)).await.ok()??;
    (crate::sha(&b) == digest).then(|| {
        disk_put(digest, &b);
        b
    })
}

fn disk_put(digest: &str, body: &Bytes) {
    let Some(p) = disk(digest) else { return };
    if crate::sha(body) != digest {
        return;
    }
    let tmp = p.with_extension(format!("part{}", crate::exec::uniq()));
    let _ = std::fs::create_dir_all(p.parent().unwrap()).and_then(|_| std::fs::write(&tmp, body)).and_then(|_| std::fs::rename(&tmp, &p));
}

/// A registry path for the profile: without `/v2/`, digests and upload ids cut to 12 characters.
fn short_path(p: &str) -> String {
    p.trim_start_matches("/v2/").split('/').map(|c| {
        let c = c.strip_prefix("sha256:").unwrap_or(c);
        if c.len() > 30 { &c[..12] } else { c }
    }).collect::<Vec<_>>().join("/")
}

pub(crate) const CHUNK: u64 = 64 << 20;

const RETRY_MS: [u64; 4] = [500, 1000, 2000, 4000];

#[derive(Debug)]
struct Refused(StatusCode, String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Refused {}

async fn accepted(r: Response, what: String) -> Result<Response> {
    let st = r.status();
    if st.is_success() {
        return Ok(r);
    }
    Err(Refused(st, format!("{what}: {st} {}", r.text().await.unwrap_or_default())).into())
}

fn transient(e: &anyhow::Error) -> bool {
    let busy = |s: StatusCode| s.is_server_error() || matches!(s.as_u16(), 408 | 429);
    if let Some(Refused(s, _)) = e.downcast_ref() {
        return busy(*s);
    }
    e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.status().map_or(!e.is_builder(), busy))
}

/// Repeats a whole push operation, so `f` must start over: an upload whose response was lost may already be closed.
async fn retry<T, F: Future<Output = Result<T>>>(what: &str, f: impl Fn() -> F) -> Result<T> {
    for ms in RETRY_MS {
        match f().await {
            Err(e) if transient(&e) => eprintln!("{what} failed: {e:#}; retrying in {ms} ms"),
            r => return r,
        }
        tokio::time::sleep(std::time::Duration::from_millis(if cfg!(test) { 1 } else { ms })).await;
    }
    f().await
}

const MAX_UPLOADS: u32 = 2;
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_UPLOADS as usize);

pub(crate) struct Upload {
    progress: watch::Sender<(u64, bool)>,
    commit: oneshot::Sender<String>,
    bind: Option<oneshot::Sender<(String, u64)>>,
    pub stream: bool,
    task: tokio::task::JoinHandle<Result<()>>,
    pub started: u128,
}

impl Upload {
    pub fn start(reg: Reg, repo: String, file: std::fs::File, size: u64, stream: bool, prefix: Option<String>) -> Option<Self> {
        let slot = SLOTS.try_acquire().ok()?;
        let (progress, mut rx) = watch::channel((size, false));
        let (commit, digest) = oneshot::channel::<String>();
        let late = prefix.is_some();
        let (bind, mut binding) = oneshot::channel::<(String, u64)>();
        let seal = late.then(|| progress.clone());
        let started = crate::exec::unix_ms();
        let task = tokio::spawn(async move {
            let _slot = slot;
            if let Some(key) = prefix {
                let lookup = reg.send(&repo, || reg.c.head(format!("{}/_stream/prefix/{repo}/{key}", reg.base)));
                let absent = matches!(tokio::time::timeout(std::time::Duration::from_secs(1), lookup).await,
                    Ok(Ok(response)) if response.status() == StatusCode::OK
                        && response.headers().get("ocean-prefix").is_some_and(|v| v == "absent"));
                if !absent || !matches!(binding.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    if digest.await.is_ok() { bail!("use completed layer"); }
                    return Ok(());
                }
            }
            let file = std::sync::Arc::new(file);
            let mut loc = reg.start_upload(&repo).await?;
            let result = async {
                if let Some(seal) = seal {
                    let id = reqwest::Url::parse(&loc)?.path().rsplit('/').next().unwrap().to_string();
                    let url = format!("{}/_stream/bind/{repo}/{id}", reg.base);
                    let send = async {
                        let Ok((digest, size)) = binding.await else { drop(seal); return };
                        let bind = async {
                            for _ in 0..15 {
                                let r = reg.send(&repo, || reg.c.put(&url).json(&(&digest, size))).await?;
                                if r.status() != StatusCode::NOT_FOUND {
                                    return accepted(r, "bind".into()).await.map(drop);
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                            }
                            bail!("missing pending upload")
                        };
                        let result = tokio::time::timeout(std::time::Duration::from_secs(2), bind).await;
                        if !matches!(result, Ok(Ok(()))) { eprintln!("live binding unavailable for {digest}"); }
                        seal.send_replace((size, true));
                        drop(seal);
                    };
                    let (result, _) = tokio::join!(reg.patch_file(&repo, &mut loc, &file, 0, FileEnd::Growing(rx, true)), send);
                    result?;
                } else if stream {
                    reg.patch_file(&repo, &mut loc, &file, 0, FileEnd::Growing(rx, false)).await?;
                } else {
                    let mut off = 0;
                    loop {
                        rx.has_changed()?;
                        let (size, done) = *rx.wait_for(|(n, done)| *n >= off + CHUNK || *done).await?;
                        let end = if done { size } else { size - (size - off) % CHUNK };
                        if off < end { reg.patch_file(&repo, &mut loc, &file, off, FileEnd::Fixed(end)).await?; }
                        if done { break; }
                        off = end;
                    }
                }
                reg.finish_upload(&repo, &digest.await?, loc.clone(), Bytes::new()).await
            }.await;
            if result.is_err() {
                let cancel = reg.send(&repo, || reg.c.delete(&loc));
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), cancel).await;
            }
            result
        });
        Some(Self { progress, commit, bind: late.then_some(bind), task, started, stream })
    }

    pub async fn drain() {
        // A cache hit drops the sender; give the worker time to DELETE the incomplete upload before exit.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), SLOTS.acquire_many(MAX_UPLOADS)).await;
    }

    pub fn progress(&self, size: u64, done: bool) {
        self.progress.send_replace((size, done));
    }

    pub fn seal(&mut self, digest: String, size: u64) {
        if let Some(bind) = self.bind.take() {
            self.progress(size, false);
            let _ = bind.send((digest, size));
        } else {
            self.progress(size, true);
        }
    }

    pub async fn finish(self, digest: &str, size: u64) -> Result<()> {
        if !self.stream { self.progress(size, true); }
        let _ = self.commit.send(digest.to_string());
        self.task.await?
    }
}

impl Reg {
    pub fn new(host: &str) -> Reg {
        let local = host.starts_with("localhost") || host.starts_with("127.0.0.1");
        Reg {
            host: host.into(),
            base: format!("{}://{host}", if local { "http" } else { "https" }),
            c: Client::builder().pool_max_idle_per_host(32).build().unwrap(),
            creds: creds_for(host),
            tokens: Default::default(),
        }
    }

    async fn send(&self, repo: &str, mk: impl Fn() -> RequestBuilder) -> Result<Response> {
        if crate::prof::on() {
            let mut sp = crate::prof::span("http", || {
                let req = mk().build().ok();
                let path = req.as_ref().map(|r| r.url().path().to_string()).unwrap_or_default();
                format!("{} {}", req.as_ref().map(|r| r.method().as_str()).unwrap_or("?"), short_path(&path))
            });
            let r = self.send_inner(repo, &mk).await;
            crate::prof::note(&mut sp, r.as_ref().map(|r| r.status().as_str().to_string()).unwrap_or_else(|_| "error".into()).as_str());
            return r;
        }
        if std::env::var_os("IMGBUILD_TRACE").is_none() {
            return self.send_inner(repo, &mk).await;
        }
        let t = std::time::Instant::now();
        let r = self.send_inner(repo, &mk).await;
        let req = mk().build().ok();
        eprintln!("  trace {:>5}ms {} {}", t.elapsed().as_millis(), req.as_ref().map(|r| r.method().as_str()).unwrap_or("?"),
            req.as_ref().map(|r| r.url().path().to_string()).unwrap_or_default().chars().take(110).collect::<String>());
        r
    }

    async fn send_inner(&self, repo: &str, mk: &impl Fn() -> RequestBuilder) -> Result<Response> {
        let auth = |rb: RequestBuilder| {
            if let Some(t) = self.tokens.lock().unwrap().get(repo) {
                rb.bearer_auth(t)
            } else if let Some((u, p)) = &self.creds {
                rb.basic_auth(u, Some(p))
            } else {
                rb
            }
        };
        let r = auth(mk()).send().await?;
        if r.status() != StatusCode::UNAUTHORIZED {
            return Ok(r);
        }
        let ch = r.headers().get("www-authenticate").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let Some(rest) = ch.strip_prefix("Bearer ") else { return Ok(r) };
        let params = challenge_params(rest);
        let get = |k: &str| params.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
        let realm = get("realm").context("no realm")?;
        let mut q = vec![];
        if let Some(s) = get("service") { q.push(("service", s)); }
        // ghcr.io names a placeholder scope (repository:user/image:pull) whatever repo was asked for.
        match get("scope") {
            Some(s) if s.contains(&format!("repository:{repo}:")) => q.push(("scope", s)),
            _ => q.push(("scope", format!("repository:{repo}:pull"))),
        }
        let mut rb = self.c.get(&realm).query(&q);
        if let Some((u, p)) = &self.creds { rb = rb.basic_auth(u, Some(p)); }
        let mut resp = rb.send().await?;
        if resp.status().is_client_error() && self.creds.is_some() {
            // IMGBUILD_USER is meant for our registry; public registries reject it, but serve anonymous tokens.
            resp = self.c.get(&realm).query(&q).send().await?;
        }
        let tok: serde_json::Value = resp.error_for_status()?.json().await?;
        let t = tok["token"].as_str().or(tok["access_token"].as_str()).context("no token")?.to_string();
        self.tokens.lock().unwrap().insert(repo.into(), t.clone());
        Ok(mk().bearer_auth(t).send().await?)
    }

    pub async fn platform(&self, repo: &str, platform: &str, (body, ct, mut digest): (Bytes, String, String)) -> Result<(serde_json::Value, serde_json::Value, String)> {
        let mut m: serde_json::Value = serde_json::from_slice(&body)?;
        if ct.contains("index") || ct.contains("manifest.list") || m["manifests"].is_array() {
            let (os, arch) = platform.split_once('/').context("platform os/arch")?;
            digest = m["manifests"].as_array().context("manifests")?.iter()
                .find(|e| e["platform"]["os"] == os && e["platform"]["architecture"] == arch)
                .with_context(|| format!("{repo} has no {platform} image"))?["digest"].as_str().context("digest")?.to_string();
            m = serde_json::from_slice(&self.manifest(repo, &digest).await?.0)?;
        }
        let cfg = self.get_blob(repo, m["config"]["digest"].as_str().context("config digest")?).await?;
        Ok((m, serde_json::from_slice(&cfg)?, digest))
    }

    pub async fn manifest(&self, repo: &str, reference: &str) -> Result<(Bytes, String, String)> {
        let ct_of = |body: &Bytes| serde_json::from_slice::<serde_json::Value>(body).ok().and_then(|v| v["mediaType"].as_str().map(String::from)).unwrap_or_default();
        if let Some(body) = disk_get(reference) {
            return Ok((body.clone(), ct_of(&body), reference.to_string()));
        }
        if let Some(body) = local_get(reference).await {
            return Ok((body.clone(), ct_of(&body), reference.to_string()));
        }
        let tag = disk(&crate::sha(format!("tag {}/{repo}:{reference}", self.base).as_bytes()))
            .filter(|_| !reference.starts_with("sha256:"));
        if let Some(t) = &tag {
            // ponytail: like `docker build` without --pull, a tag resolves to what this machine last saw; unlike
            // docker, only for IMGBUILD_TAG_TTL seconds (default an hour), so moving tags still update.
            let ttl = std::env::var("IMGBUILD_TAG_TTL").ok().and_then(|v| v.parse().ok()).unwrap_or(3600);
            let fresh = std::fs::metadata(t).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).is_some_and(|a| a.as_secs() < ttl);
            if let Some(d) = fresh.then(|| std::fs::read_to_string(t).ok()).flatten()
                && let Some(body) = disk_get(&d) {
                    return Ok((body.clone(), ct_of(&body), d));
                }
        }
        let url = format!("{}/v2/{repo}/manifests/{reference}", self.base);
        let r = self.send(repo, || self.c.get(&url).header("Accept", ACCEPT)).await?;
        if !r.status().is_success() {
            bail!("GET manifest {repo}:{reference}: {}", r.status());
        }
        let ct = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let body = r.bytes().await?;
        let digest = crate::sha(&body);
        if digest == reference || tag.is_some() {
            disk_put(&digest, &body);
        }
        if let Some(t) = tag {
            let tmp = t.with_extension(format!("part{}", crate::exec::uniq()));
            let _ = std::fs::write(&tmp, &digest).and_then(|_| std::fs::rename(&tmp, &t));
        }
        Ok((body, ct, digest))
    }

    /// The manifest, or None when the registry has no such reference.
    pub async fn manifest_opt(&self, repo: &str, reference: &str) -> Result<Option<Bytes>> {
        let url = format!("{}/v2/{repo}/manifests/{reference}", self.base);
        let r = self.send(repo, || self.c.get(&url).header("Accept", ACCEPT)).await?;
        match r.status() {
            s if s.is_success() => Ok(Some(r.bytes().await?)),
            reqwest::StatusCode::NOT_FOUND => Ok(None),
            s => bail!("GET manifest {repo}:{reference}: {s}"),
        }
    }

    pub async fn manifest_exists(&self, repo: &str, reference: &str) -> Result<bool> {
        let url = format!("{}/v2/{repo}/manifests/{reference}", self.base);
        let r = self.send(repo, || self.c.head(&url).header("Accept", ACCEPT)).await?;
        Ok(r.status().is_success())
    }

    pub async fn put_manifest(&self, repo: &str, reference: &str, media_type: &str, body: Bytes) -> Result<()> {
        let url = format!("{}/v2/{repo}/manifests/{reference}", self.base);
        retry("manifest push", || async {
            let r = self.send(repo, || self.c.put(&url).header("Content-Type", media_type).body(body.clone())).await?;
            accepted(r, format!("PUT manifest {repo}:{reference}")).await.map(drop)
        }).await
    }

    pub async fn blob_exists(&self, repo: &str, digest: &str) -> Result<bool> {
        let url = format!("{}/v2/{repo}/blobs/{digest}", self.base);
        retry("blob check", || async { Ok(self.send(repo, || self.c.head(&url)).await?.status().is_success()) }).await
    }

    pub async fn get_blob(&self, repo: &str, digest: &str) -> Result<Bytes> {
        if let Some(b) = disk_get(digest) {
            return Ok(b);
        }
        if let Some(b) = local_get(digest).await {
            return Ok(b);
        }
        let url = format!("{}/v2/{repo}/blobs/{digest}", self.base);
        let r = self.send(repo, || self.c.get(&url)).await?;
        if !r.status().is_success() {
            bail!("GET blob {digest}: {}", r.status());
        }
        let b = r.bytes().await?;
        disk_put(digest, &b);
        Ok(b)
    }

    /// Streams a blob into `path`, checking its digest.
    pub async fn get_blob_file(&self, repo: &str, digest: &str, path: &Path) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let (d, p) = (digest.to_string(), path.to_path_buf());
        if !self.base.starts_with("http://") && tokio::task::spawn_blocking(move || crate::exec::local_content_file(&d, &p)).await.unwrap_or(false) {
            return Ok(());
        }
        let url = format!("{}/v2/{repo}/blobs/{digest}", self.base);
        let mut r = self.send(repo, || self.c.get(&url)).await?;
        if !r.status().is_success() {
            bail!("GET blob {repo}@{digest}: {}", r.status());
        }
        let tmp = path.with_extension(format!("part{}", crate::exec::uniq()));
        let mut f = tokio::io::BufWriter::new(tokio::fs::File::create(&tmp).await?);
        let mut h = sha2::Sha256::new();
        while let Some(c) = r.chunk().await? {
            h.update(&c);
            f.write_all(&c).await?;
        }
        f.flush().await?;
        let got = format!("sha256:{}", hex::encode(h.finalize()));
        anyhow::ensure!(got == digest, "blob {digest} downloaded as {got}");
        tokio::fs::rename(&tmp, path).await?;
        Ok(())
    }

    /// Uploads a file as a blob in one streamed request. The registry stores the end of each request before
    /// it answers, so splitting a layer adds a pause per piece.
    pub async fn put_blob_file(&self, repo: &str, digest: &str, path: &Path) -> Result<()> {
        let size = tokio::fs::metadata(path).await?.len();
        if size <= CHUNK {
            return self.put_blob(repo, digest, Bytes::from(tokio::fs::read(path).await?)).await;
        }
        retry("blob push", || async {
            let mut loc = self.start_upload(repo).await?;
            let f = std::sync::Arc::new(std::fs::File::open(path)?);
            self.patch_file(repo, &mut loc, &f, 0, FileEnd::Fixed(size)).await?;
            self.finish_upload(repo, digest, loc, Bytes::new()).await
        }).await
    }

    /// Uploads a file in one request that names its digest up front, so the registry can serve it while it arrives.
    pub async fn stream_blob_file(&self, repo: &str, digest: &str, path: &Path) -> Result<()> {
        let size = tokio::fs::metadata(path).await?.len();
        retry("blob push", || async {
            let loc = self.start_upload(repo).await?;
            let f = std::sync::Arc::new(std::fs::File::open(path)?);
            self.put_upload(repo, digest, &loc, size, || file_body(f.clone(), 0, FileEnd::Fixed(size))).await
        }).await
    }

    async fn patch_file(&self, repo: &str, loc: &mut String, f: &Arc<std::fs::File>, start: u64, end: FileEnd) -> Result<()> {
        let r = self.send(repo, || {
            let mut req = self.c.patch(loc.as_str()).header("Content-Type", "application/octet-stream");
            if let FileEnd::Fixed(n) = end {
                req = req.header("Content-Length", n - start).header("Content-Range", format!("{start}-{}", n - 1));
            }
            if matches!(end, FileEnd::Growing(_, true)) { req = req.header("ocean-bind", "1"); }
            req.body(file_body(f.clone(), start, end.clone()))
        }).await?;
        let r = accepted(r, format!("PATCH blob {repo}")).await?;
        *loc = self.abs(r.headers().get("location").and_then(|v| v.to_str().ok()).context("no location")?);
        Ok(())
    }

    fn abs(&self, loc: &str) -> String {
        if loc.starts_with('/') { format!("{}{loc}", self.base) } else { loc.to_string() }
    }

    pub async fn mount(&self, repo: &str, digest: &str, from: &str) -> Result<bool> {
        let url = format!("{}/v2/{repo}/blobs/uploads/", self.base);
        let r = self.send(repo, || self.c.post(&url).query(&[("mount", digest), ("from", from)]).header("Content-Length", "0")).await?;
        Ok(r.status() == StatusCode::CREATED)
    }

    pub async fn put_blob(&self, repo: &str, digest: &str, body: Bytes) -> Result<()> {
        retry("blob push", || async {
            self.finish_upload(repo, digest, self.start_upload(repo).await?, body.clone()).await
        }).await
    }

    async fn start_upload(&self, repo: &str) -> Result<String> {
        let url = format!("{}/v2/{repo}/blobs/uploads/", self.base);
        let r = self.send(repo, || self.c.post(&url).header("Content-Length", "0")).await?;
        let r = accepted(r, format!("POST upload {repo}")).await?;
        Ok(self.abs(r.headers().get("location").and_then(|v| v.to_str().ok()).context("no location")?))
    }

    async fn finish_upload(&self, repo: &str, digest: &str, loc: String, body: Bytes) -> Result<()> {
        self.put_upload(repo, digest, &loc, body.len() as u64, || body.clone().into()).await
    }

    async fn put_upload(&self, repo: &str, digest: &str, loc: &str, size: u64, body: impl Fn() -> reqwest::Body) -> Result<()> {
        let sep = if loc.contains('?') { '&' } else { '?' };
        let put = format!("{loc}{sep}digest={digest}");
        let r = self.send(repo, || self.c.put(&put).header("Content-Type", "application/octet-stream")
            .header("Content-Length", size).body(body())).await?;
        accepted(r, format!("PUT blob {digest}")).await.map(drop)
    }
}

#[derive(Clone)]
enum FileEnd {
    Fixed(u64),
    Growing(watch::Receiver<(u64, bool)>, bool),
}

fn file_body(f: Arc<std::fs::File>, start: u64, limit: FileEnd) -> reqwest::Body {
    use std::os::unix::fs::FileExt;
    reqwest::Body::wrap_stream(futures::stream::try_unfold((start, limit), move |(off, mut limit)| {
        let f = f.clone();
        async move {
            let end = match &mut limit {
                FileEnd::Fixed(n) => *n,
                FileEnd::Growing(rx, _) if rx.has_changed().is_err() => off,
                FileEnd::Growing(rx, _) => rx.wait_for(|(n, done)| *n > off || *done).await.map_or(off, |p| p.0),
            };
            if off == end {
                return Ok::<_, std::io::Error>(None);
            }
            let buf = tokio::task::spawn_blocking(move || {
                let mut buf = vec![0; (end - off).min(1 << 20) as usize];
                f.read_exact_at(&mut buf, off).map(|()| buf)
            }).await??;
            let next = off + buf.len() as u64;
            Ok(Some((Bytes::from(buf), (next, limit))))
        }
    }))
}

use sha2::Digest;

/// The parameters of a `WWW-Authenticate: Bearer` challenge. A quoted value may hold commas:
/// Harbor asks for `scope="repository:example/image:pull,push"`.
fn challenge_params(s: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut it = s.chars().peekable();
    loop {
        while it.next_if(|c| *c == ',' || c.is_whitespace()).is_some() {}
        let key: String = std::iter::from_fn(|| it.next_if(|c| *c != '=' && *c != ',')).collect();
        if key.is_empty() {
            break;
        }
        let mut val = String::new();
        if it.next_if_eq(&'=').is_some() {
            if it.next_if_eq(&'"').is_some() {
                while let Some(c) = it.next() {
                    match c {
                        '\\' => val.extend(it.next()),
                        '"' => break,
                        c => val.push(c),
                    }
                }
            } else {
                val = std::iter::from_fn(|| it.next_if(|c| *c != ',')).collect();
            }
        }
        out.push((key.trim().to_string(), val));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Bytes, CHUNK, Reg, challenge_params};
    use std::io::{BufRead, BufReader, Read, Write};

    #[tokio::test]
    async fn prefix_requires_an_explicit_miss_before_sending_layer_bytes() {
        for script in [&[200u16][..], &[404], &[503]] {
            let (reg, seen) = registry(script);
            let f = std::fs::File::open("Cargo.toml").unwrap();
            let upload = super::Upload::start(reg, "a/b".into(), f, 1, true, Some(crate::sha(b"prefix"))).unwrap();
            assert!(upload.finish(&crate::sha(b"x"), 1).await.is_err());
            assert_eq!(seen.join().unwrap(), ["HEAD"]);
        }
    }

    /// Answers each request with the next status (0 drops the connection) and returns the methods it saw.
    fn registry(script: &'static [u16]) -> (Reg, std::thread::JoinHandle<Vec<String>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let reg = Reg::new(&l.local_addr().unwrap().to_string());
        let seen = std::thread::spawn(move || script.iter().map(|status| {
            let (mut c, _) = l.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let (mut method, mut len) = (String::new(), 0);
            for line in r.by_ref().lines().map(Result::unwrap).take_while(|l| !l.is_empty()) {
                if method.is_empty() { method = line.split(' ').next().unwrap().into(); }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length: ") { len = n.parse().unwrap(); }
            }
            std::io::copy(&mut r.take(len), &mut std::io::sink()).unwrap();
            if *status > 0 {
                write!(c, "HTTP/1.1 {status} x\r\nlocation: /up\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").unwrap();
            }
            method
        }).collect());
        (reg, seen)
    }

    #[tokio::test]
    async fn manifest_push_retries_only_transient_errors_and_gives_up() {
        let put = async |script| {
            let (reg, seen) = registry(script);
            let ok = reg.put_manifest("a/b", "t", "m", Bytes::from("{}")).await.is_ok();
            (ok, seen.join().unwrap().len())
        };
        assert_eq!(put(&[503, 0, 429, 201]).await, (true, 4));
        assert_eq!(put(&[502; 5]).await, (false, 5));
        for refused in [&[400], &[409], &[412], &[413]] {
            assert_eq!(put(refused).await, (false, 1));
        }
    }

    #[tokio::test]
    async fn blob_push_starts_a_new_upload_after_a_failure() {
        let (reg, seen) = registry(&[202, 502, 503, 202, 0, 202, 201]);
        reg.put_blob("a/b", "sha256:x", Bytes::from("data")).await.unwrap();
        assert_eq!(seen.join().unwrap(), ["POST", "PUT", "POST", "POST", "PUT", "POST", "PUT"]);

        let path = std::env::temp_dir().join(format!("imgbuild-retry-{}", std::process::id()));
        std::fs::File::create(&path).unwrap().set_len(CHUNK + 1).unwrap();
        let (reg, seen) = registry(&[202, 503, 202, 202, 201]);
        let pushed = reg.put_blob_file("a/b", "sha256:x", &path).await;
        std::fs::remove_file(&path).unwrap();
        pushed.unwrap();
        assert_eq!(seen.join().unwrap(), ["POST", "PATCH", "POST", "PATCH", "PUT"]);
    }

    fn get(p: &[(String, String)], k: &str) -> String {
        p.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default()
    }

    #[test]
    fn bearer_challenge_keeps_commas_inside_quotes() {
        let p = challenge_params(r#"realm="https://h.example/service/token",service="harbor-registry",scope="repository:example/image:pull,push""#);
        assert_eq!(get(&p, "realm"), "https://h.example/service/token");
        assert_eq!(get(&p, "service"), "harbor-registry");
        assert_eq!(get(&p, "scope"), "repository:example/image:pull,push");
        let p = challenge_params(r#"realm="https://ghcr.io/token",service="ghcr.io",scope="repository:user/image:pull""#);
        assert_eq!(get(&p, "scope"), "repository:user/image:pull");
        assert_eq!(challenge_params("").len(), 0);
        assert_eq!(get(&challenge_params(r#"a=b, c="d\"e""#), "c"), "d\"e");
    }
}
