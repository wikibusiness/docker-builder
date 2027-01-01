use crate::registry::{CHUNK, Reg, Upload};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub struct Layer {
    pub(crate) slot: Option<usize>,
    pub path: PathBuf,
    pub digest: String,
    pub diff_id: String,
    pub size: u64,
    pub upload: Option<Upload>,
}

#[derive(Clone, Default)]
pub(crate) struct Target {
    pub upload: Option<(Reg, String, bool)>,
    pub growing: Option<std::sync::Weak<crate::exec::GrowingLayer>>,
}

struct Hashing {
    inner: BufWriter<File>,
    target: Target,
    prefix: bool,
    tmp: PathBuf,
    upload: Option<Upload>,
    h: Sha256,
    n: u64,
}

impl Drop for Hashing {
    fn drop(&mut self) {
        if let Some(g) = &self.target.growing && let Some(link) = g.upgrade() {
            link.unpublish();
        }
    }
}

impl Write for Hashing {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let _writer = match &self.target.growing {
            Some(g) => Some(g.upgrade().ok_or_else(|| io::Error::other("layer cancelled"))?),
            None => None,
        };
        let n = self.inner.write(b)?;
        let before = self.n;
        self.n += n as u64;
        let mut prefix = None;
        if self.prefix && before < PREFIX_BYTES && self.n >= PREFIX_BYTES {
            let at = (PREFIX_BYTES - before) as usize;
            self.h.update(&b[..at]);
            prefix = Some(format!("sha256:{}", hex::encode(self.h.clone().finalize())));
            self.h.update(&b[at..n]);
        } else {
            self.h.update(&b[..n]);
        }
        let chunk = before / CHUNK != self.n / CHUNK;
        if let Some((reg, repo, stream)) = self.target.upload.take_if(|(_, _, stream)| (*stream || chunk) && (!self.prefix || prefix.is_some())) {
            self.inner.flush()?;
            self.upload = File::open(&self.tmp).ok().and_then(|f| Upload::start(reg, repo, f, self.n, stream, prefix));
        } else if let Some(upload) = &self.upload && (upload.stream || chunk) {
            self.inner.flush()?;
            upload.progress(self.n, false);
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub struct Source<'a> {
    pub key: Option<&'a str>,
    pub src: &'a Path,
    pub dest: &'a str,
    pub uid: u64,
    pub gid: u64,
    pub epoch: u64,
    /// File-name globs left out of the layer.
    pub exclude: &'a [String],
}

impl Source<'_> {
    fn excluded(&self, name: &std::ffi::OsStr) -> bool {
        self.exclude.iter().any(|g| crate::exec::fnmatch(g.as_bytes(), name.as_encoded_bytes()))
    }
}

/// The zstd stream of a layer, and optionally the same tar uncompressed (see `plain_of`).
pub(crate) struct Tee {
    enc: zstd::Encoder<'static, Hashing>,
    plain: Option<BufWriter<File>>,
}

impl Write for Tee {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.enc.write(b)?;
        if let Some(p) = &mut self.plain {
            p.write_all(&b[..n])?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.enc.flush()
    }
}

/// Hands `inner` 1 MB writes (the tar writer makes 8 KB ones) and hashes them on another thread, so the
/// uncompressed digest (the diff id) costs no time next to compression.
pub(crate) struct ParHash<W: Write> {
    inner: W,
    buf: Vec<u8>,
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    hasher: std::thread::JoinHandle<Sha256>,
    flush_first: bool,
}

impl<W: Write> ParHash<W> {
    fn new(inner: W) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let hasher = std::thread::spawn(move || {
            let mut h = Sha256::new();
            for c in rx {
                h.update(&c);
            }
            h
        });
        ParHash { inner, buf: Vec::with_capacity(1 << 20), tx, hasher, flush_first: false }
    }

    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.inner.write_all(&self.buf)?;
        let c = std::mem::replace(&mut self.buf, Vec::with_capacity(1 << 20));
        self.tx.send(c).map_err(|_| io::Error::other("hash thread gone"))
    }

    /// The digest of everything written, and `inner`.
    fn finish(mut self) -> Result<(String, W)> {
        self.send()?;
        drop(self.tx);
        let h = self.hasher.join().map_err(|_| anyhow::anyhow!("hash thread panicked"))?;
        Ok((hex::encode(h.finalize()), self.inner))
    }
}

impl<W: Write> Write for ParHash<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        if self.flush_first && self.buf.len() >= 4096 {
            self.send()?;
            self.inner.flush()?;
            self.flush_first = false;
        } else if self.buf.len() >= 1 << 20 {
            self.send()?;
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) type LayerTar = tar::Builder<ParHash<Tee>>;

/// A layer's uncompressed tar, kept next to it when a later step reads the layer (a builder stage's RUN, read
/// by `COPY --from`): extract and the next incremental run then skip decompressing it.
pub(crate) fn plain_of(layer: &Path) -> PathBuf {
    layer.with_extension("tar")
}

/// A zstd layer being written to a temporary file in `out_dir`; `finish_layer` names it by its digest.
pub(crate) fn start_layer(out_dir: &Path) -> Result<(PathBuf, LayerTar)> {
    start_layer_as(out_dir, false, Target::default())
}

const PREFIX_BYTES: u64 = 64 << 10;

pub(crate) fn start_layer_as(out_dir: &Path, plain: bool, mut target: Target) -> Result<(PathBuf, LayerTar)> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fs::create_dir_all(out_dir)?;
    let tmp = out_dir.join(format!(".tmp-{}-{}", crate::exec::uniq(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let prefix = target.upload.is_some() && std::env::var("IMGBUILD_PIPELINE_UPLOAD").as_deref() == Ok("prefix");
    let owner = target.growing.as_ref().and_then(std::sync::Weak::upgrade);
    let prepared = owner.as_ref().filter(|g| g.slot.is_some()).and_then(|g| g.prepared(&tmp));
    let flush_first = prepared.is_some();
    let raw = if let Some(writer) = prepared { writer } else {
        let file = File::create_new(&tmp)?;
        target.growing = target.growing.filter(|_| owner.is_some_and(|g| g.slot.is_none() && g.publish(&tmp).is_some()));
        file
    };
    let capacity = if target.growing.is_some() { 0 } else { 1 << 20 };
    let file = Hashing { tmp: tmp.clone(), target, prefix, upload: None, inner: BufWriter::with_capacity(capacity, raw), h: Sha256::new(), n: 0 };
    let mut enc = zstd::Encoder::new(file, 3)?;
    enc.multithread(std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(4))?;
    let plain = match plain && std::env::var("IMGBUILD_NO_PLAIN").map_or(true, |v| v.is_empty() || v == "0") {
        true => Some(BufWriter::with_capacity(1 << 20, File::create(plain_of(&tmp))?)),
        false => None,
    };
    let mut writer = ParHash::new(Tee { enc, plain });
    writer.flush_first = flush_first;
    Ok((tmp, tar::Builder::new(writer)))
}

pub(crate) fn finish_layer(b: LayerTar, tmp: PathBuf, out_dir: &Path) -> Result<Layer> {
    let (diff_id, Tee { mut enc, plain }) = b.into_inner()?.finish()?;
    // Layers that fit in the encoder have no compression left to overlap.
    enc.get_mut().target.upload.take_if(|(_, _, stream)| *stream);
    let mut file = enc.finish()?;
    file.flush()?;
    let digest = hex::encode(file.h.clone().finalize());
    let size = file.n;
    let slot = file.target.growing.as_ref().and_then(|g| g.upgrade()?.slot);
    if file.target.growing.is_some() && std::env::var_os("IMGBUILD_LAYER_TIMING").is_some() {
        if let Some(slot) = slot {
            let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
            eprintln!("layer-sealed-ns sha256:{digest} {ns} {slot}");
        } else {
            eprintln!("layer-sealed sha256:{digest} {}", crate::exec::unix_ms());
        }
    }
    if let Some(g) = file.target.growing.as_ref().and_then(std::sync::Weak::upgrade) { g.sealed(); }
    let mut upload = file.upload.take();
    drop(file);
    if let Some(u) = &mut upload && u.stream { u.seal(format!("sha256:{digest}"), size); }
    let path = out_dir.join(&digest);
    if let Some(mut p) = plain {
        p.flush()?;
        drop(p);
        // ponytail: a big layer (crawler's 2.7 GB browser) is not kept twice on disk; reading it decompresses
        // instead (~1.5 GB/s).
        if fs::metadata(plain_of(&tmp))?.len() > 512 << 20 {
            fs::remove_file(plain_of(&tmp))?;
        } else {
            fs::rename(plain_of(&tmp), plain_of(&path))?;
        }
    }
    fs::rename(&tmp, &path)?;
    Ok(Layer { slot, path, digest: format!("sha256:{digest}"), diff_id: format!("sha256:{diff_id}"), size, upload })
}

pub fn build(s: &Source, out_dir: &Path) -> Result<Layer> {
    let (tmp, mut b) = start_layer(out_dir)?;
    b.mode(tar::HeaderMode::Deterministic);

    let dest = s.dest.trim_matches('/');
    let comps: Vec<&str> = dest.split('/').collect();
    let meta = fs::symlink_metadata(s.src).with_context(|| format!("stat {}", s.src.display()))?;
    for i in 1..comps.len() {
        dir_entry(&mut b, &comps[..i].join("/"), 0, 0, 0o755, s.epoch)?;
    }
    if meta.is_dir() {
        dir_entry(&mut b, dest, s.uid, s.gid, 0o755, s.epoch)?;
        walk(s.src, dest, s, &mut |p, name, m| {
            if m.is_dir() { dir_entry(&mut b, name, s.uid, s.gid, 0o755, s.epoch) }
            else { file_entry(&mut b, p, name, m, s) }
        })?;
    } else {
        file_entry(&mut b, s.src, dest, &meta, s)?;
    }
    finish_layer(b, tmp, out_dir)
}

fn header(kind: tar::EntryType, uid: u64, gid: u64, mode: u32, epoch: u64, size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_uid(uid);
    h.set_gid(gid);
    h.set_mode(mode);
    h.set_mtime(epoch);
    h.set_size(size);
    h
}

fn dir_entry<W: Write>(b: &mut tar::Builder<W>, path: &str, uid: u64, gid: u64, mode: u32, epoch: u64) -> Result<()> {
    let mut h = header(tar::EntryType::Directory, uid, gid, mode, epoch, 0);
    b.append_data(&mut h, format!("{path}/"), io::empty())?;
    Ok(())
}

fn file_entry<W: Write>(b: &mut tar::Builder<W>, src: &Path, dest: &str, m: &fs::Metadata, s: &Source) -> Result<()> {
    if m.file_type().is_symlink() {
        let mut h = header(tar::EntryType::Symlink, s.uid, s.gid, 0o777, s.epoch, 0);
        b.append_link(&mut h, dest, fs::read_link(src)?)?;
    } else if m.is_file() {
        let mode = if m.permissions().mode() & 0o111 != 0 { 0o755 } else { 0o644 };
        let mut h = header(tar::EntryType::Regular, s.uid, s.gid, mode, s.epoch, m.len());
        b.append_data(&mut h, dest, File::open(src).with_context(|| src.display().to_string())?)?;
    }
    Ok(())
}

fn walk(dir: &Path, dest: &str, s: &Source, visit: &mut impl FnMut(&Path, &str, &fs::Metadata) -> Result<()>) -> Result<()> {
    let mut names: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    names.sort_by_key(|e| e.file_name());
    for e in names.into_iter().filter(|e| !s.excluded(&e.file_name())) {
        let p = e.path();
        let d = format!("{dest}/{}", e.file_name().to_string_lossy());
        let m = fs::symlink_metadata(&p)?;
        visit(&p, &d, &m)?;
        if m.is_dir() { walk(&p, &d, s, visit)?; }
    }
    Ok(())
}

pub fn file_digest(p: &Path) -> Result<[u8; 32]> {
    let m = fs::symlink_metadata(p)?;
    let mut h = Sha256::new();
    if m.file_type().is_symlink() {
        h.update(b"l");
        h.update(fs::read_link(p)?.as_os_str().as_encoded_bytes());
    } else {
        h.update(if m.permissions().mode() & 0o111 != 0 { b"x" } else { b"f" });
        let mut f = File::open(p)?;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = io::Read::read(&mut f, &mut buf)?;
            if n == 0 { break; }
            h.update(&buf[..n]);
        }
    }
    Ok(h.finalize().into())
}

/// Cache key for a layer: a hash of everything that affects the layer bytes.
/// An explicit `key` (e.g. a lockfile hash) skips reading the tree.
pub fn cache_key(s: &Source) -> Result<String> {
    let mut h = Sha256::new();
    h.update(format!("imgbuild-v1|{}|{}|{}|{}|{}|{:?}|", s.src.display(), s.dest, s.uid, s.gid, s.epoch, s.exclude));
    if let Some(k) = s.key {
        h.update(format!("key:{k}"));
        return Ok(hex::encode(h.finalize()));
    }
    let mut files = vec![];
    if fs::symlink_metadata(s.src)?.is_dir() {
        walk(s.src, "", s, &mut |p, name, m| {
            if !m.is_dir() { files.push((p.to_owned(), name.to_owned())); }
            Ok(())
        })?;
    } else {
        files.push((s.src.to_path_buf(), String::new()));
    }
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut sums = vec![[0u8; 32]; files.len()];
    let chunk = files.len().div_ceil(n).max(1);
    std::thread::scope(|sc| -> Result<()> {
        let hs: Vec<_> = files.chunks(chunk).zip(sums.chunks_mut(chunk)).map(|(f, o)| {
            sc.spawn(move || -> Result<()> {
                for (i, (p, _)) in f.iter().enumerate() { o[i] = file_digest(p)?; }
                Ok(())
            })
        }).collect();
        for h in hs { h.join().map_err(|_| anyhow::anyhow!("hash thread panicked"))??; }
        Ok(())
    })?;
    for ((_, rel), sum) in files.iter().zip(&sums) {
        h.update(rel.as_bytes());
        h.update(sum);
    }
    Ok(hex::encode(h.finalize()))
}

/// Build the layer, or reuse a previous build of identical content.
pub fn build_cached(s: &Source, work: &Path) -> Result<(Layer, bool)> {
    let idx = work.join("keys");
    fs::create_dir_all(&idx)?;
    let key = cache_key(s)?;
    let entry = idx.join(&key);
    if let Ok(v) = fs::read_to_string(&entry) {
        let p: Vec<&str> = v.trim().split(' ').collect();
        if let [digest, diff_id, size] = p[..] {
            let path = work.join(digest.trim_start_matches("sha256:"));
            if path.exists() {
                return Ok((Layer { slot: None, path, digest: digest.into(), diff_id: diff_id.into(), size: size.parse()?, upload: None }, true));
            }
        }
    }
    let l = build(s, work)?;
    fs::write(&entry, format!("{} {} {}", l.digest, l.diff_id, l.size))?;
    Ok((l, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src<'a>(p: &'a Path) -> Source<'a> {
        Source { key: None, src: p, dest: "usr/app", uid: 1000, gid: 1000, epoch: 0, exclude: &[] }
    }

    #[test]
    fn growing_layer_streams_before_unlock_and_unlinks_on_cancel() -> Result<()> {
        use std::io::Read;
        use std::sync::Arc;
        let root = std::env::temp_dir().join(format!("imgbuild-growing-{}", crate::exec::uniq()));
        let dir = root.join("direct");
        let (repo, tag) = ("team/app", "test-ocean-warm-amd64-2");
        let path = dir.join(format!("{}-growing-{}", hex::encode(Sha256::digest(repo)), hex::encode(Sha256::digest(tag))));
        let owner = Arc::new(crate::exec::GrowingLayer::new(&dir, repo, tag));
        let target = Target { upload: None, growing: Some(Arc::downgrade(&owner)) };
        let (tmp, mut tar) = start_layer_as(&root, false, target.clone())?;
        let mut reader = File::open(&path)?;
        assert_eq!(reader.metadata()?.len(), 0);
        assert!(matches!(reader.try_lock_shared(), Err(fs::TryLockError::WouldBlock)));
        dir_entry(&mut tar, "first", 0, 0, 0o755, 0)?;
        tar.get_mut().send()?;
        tar.get_mut().inner.flush()?;
        let mut bytes = vec![];
        assert!(reader.read_to_end(&mut bytes)? > 0);
        assert!(matches!(reader.try_lock_shared(), Err(fs::TryLockError::WouldBlock)));
        dir_entry(&mut tar, "second", 0, 0, 0o755, 0)?;
        let layer = finish_layer(tar, tmp, &root)?;
        assert!(!path.exists());
        reader.try_lock_shared()?;
        assert!(reader.read_to_end(&mut bytes)? > 0);
        assert_eq!(bytes, fs::read(layer.path)?);
        let (_, writer) = start_layer_as(&root, false, target)?;
        let cancelled = File::open(&path)?;
        drop(owner);
        assert!(!path.exists());
        cancelled.try_lock_shared()?;
        drop(writer);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn layers_are_reproducible_and_content_addressed() {
        let root = std::env::temp_dir().join(format!("imgbuild-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("in/sub")).unwrap();
        fs::write(root.join("in/a.txt"), "hello").unwrap();
        fs::write(root.join("in/sub/b.txt"), "world").unwrap();
        let first = build(&src(&root.join("in")), &root.join("out1")).unwrap();
        // Rewriting a file changes its mtime but not the layer.
        fs::write(root.join("in/a.txt"), "hello").unwrap();
        let second = build(&src(&root.join("in")), &root.join("out2")).unwrap();
        assert_eq!(first.digest, second.digest);
        let k1 = cache_key(&src(&root.join("in"))).unwrap();
        fs::write(root.join("in/a.txt"), "changed").unwrap();
        assert_ne!(k1, cache_key(&src(&root.join("in"))).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }
}
