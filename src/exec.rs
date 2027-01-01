//! Builds a Dockerfile for several platforms at once, without BuildKit.
//!
//! Every instruction gets a content key (its parent's key, the instruction, and the content it reads),
//! computed before anything is built. The state after each RUN and `COPY --from` is kept in the node's cache
//! (IMGBUILD_CACHE_DIR; without one, in a cache repository as an image tagged `c-<key>`), so a build resumes
//! at the last cached expensive step and
//! usually only re-creates the context COPY layers, natively, for every platform. Only a RUN whose key is
//! new runs, in a container of the stage's platform (`docker run`, emulated when that is not this
//! machine's CPU); stages marked `FROM --platform=$BUILDPLATFORM` always run natively.

use crate::dockerfile::{self, Instr, Stage};
use crate::{MANIFEST, oci_manifest, sha};
use crate::layer::{LayerTar, Target, file_digest, finish_layer, plain_of, start_layer, start_layer_as};
use crate::registry::{Reg, Ref};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use futures::future::{BoxFuture, FutureExt, try_join_all};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use crate::docker_cache;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::OnceCell;

pub struct Opts {
    pub dockerfile: PathBuf,
    pub context: PathBuf,
    pub target: Option<String>,
    pub platforms: Vec<String>,
    pub dests: Vec<String>,
    /// `host/repo` keeping the cached states; default `<dest repo>-cache`
    pub cache: Option<String>,
    pub build_args: Vec<String>,
    pub work: PathBuf,
    pub epoch: u64,
    /// Every platform of the image when this run builds only some of them (see `build`)
    pub all_platforms: Vec<String>,
    /// Image paths (e.g. `/build`) written to a host directory before the image is pushed.
    pub export: Vec<(String, PathBuf)>,
}

/// Part of every cache key: bump it when imgbuild changes the bytes it writes for the same inputs.
const FORMAT: &str = "imgbuild-5";

/// A name part no other imgbuild shares: runner pods on one node share its cache directories, and each pod's
/// PIDs start at 1, so a PID alone collides.
pub fn uniq() -> &'static str {
    static U: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    U.get_or_init(|| {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let host = fs::read_to_string("/etc/hostname").unwrap_or_default();
        format!("{}-{}", std::process::id(), &h(&[host.trim(), &t.to_string()])[..12])
    })
}

fn h(parts: &[&str]) -> String {
    let mut d = Sha256::new();
    for p in parts {
        d.update(p.as_bytes());
        d.update([0]);
    }
    hex::encode(d.finalize())
}

fn scoped_key(scope: Option<&str>, key: String) -> String {
    match scope {
        Some(scope) => h(&["cache-scope", scope, &key]),
        None => key,
    }
}

fn cache_volume(scope: Option<&str>, id: &str) -> String {
    match scope {
        Some(scope) => format!("imgbuild-cache-scoped-{}", h(&[scope, id])),
        None => format!("imgbuild-cache-{}", &h(&[id])[..16]),
    }
}

fn arch_of(platform: &str) -> &str {
    platform.split('/').nth(1).unwrap_or("amd64")
}

pub(crate) fn oci_layer_type(t: &str) -> String {
    match t {
        "application/vnd.docker.image.rootfs.diff.tar.gzip" => "application/vnd.oci.image.layer.v1.tar+gzip",
        "application/vnd.docker.image.rootfs.diff.tar.zstd" => "application/vnd.oci.image.layer.v1.tar+zstd",
        "application/vnd.docker.image.rootfs.diff.tar" => "application/vnd.oci.image.layer.v1.tar",
        t => t,
    }
    .to_string()
}

/// `$X`, `${X}`, `${X:-default}` and `${X:+alt}`, as Dockerfile instructions expand them.
pub fn expand(s: &str, vars: &BTreeMap<String, String>) -> String {
    let c: Vec<char> = s.chars().collect();
    let (mut out, mut i) = (String::new(), 0);
    while i < c.len() {
        let next = c.get(i + 1).copied();
        match (c[i], next) {
            ('\\', Some('$')) => {
                out.push('$');
                i += 2;
            }
            ('$', Some('{')) => {
                let Some(end) = c[i + 2..].iter().position(|&x| x == '}').map(|e| i + 2 + e) else {
                    out.push('$');
                    i += 1;
                    continue;
                };
                let inner: String = c[i + 2..end].iter().collect();
                let (name, op) = match inner.find(':') {
                    Some(p) => (inner[..p].to_string(), Some(inner[p..].to_string())),
                    None => (inner.clone(), None),
                };
                let set = vars.get(&name).filter(|v| !v.is_empty());
                out.push_str(&match op.as_deref() {
                    Some(o) if o.starts_with(":-") => set.cloned().unwrap_or_else(|| expand(&o[2..], vars)),
                    Some(o) if o.starts_with(":+") => set.map(|_| expand(&o[2..], vars)).unwrap_or_default(),
                    _ => vars.get(&name).cloned().unwrap_or_default(),
                });
                i = end + 1;
            }
            ('$', Some(n)) if n.is_ascii_alphabetic() || n == '_' => {
                let mut j = i + 1;
                while j < c.len() && (c[j].is_ascii_alphanumeric() || c[j] == '_') {
                    j += 1;
                }
                let name: String = c[i + 1..j].iter().collect();
                out.push_str(vars.get(&name).map(String::as_str).unwrap_or(""));
                i = j;
            }
            (x, _) => {
                out.push(x);
                i += 1;
            }
        }
    }
    out
}

/// Go's filepath.Match for one path component.
pub fn fnmatch(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => fnmatch(&p[1..], s) || (!s.is_empty() && fnmatch(p, &s[1..])),
        (Some(b'?'), Some(_)) => fnmatch(&p[1..], &s[1..]),
        (Some(b'['), Some(&c)) => {
            let Some(end) = p.iter().skip(2).position(|&x| x == b']').map(|e| e + 2) else { return false };
            let (neg, set) = match p[1] {
                b'!' | b'^' => (true, &p[2..end]),
                _ => (false, &p[1..end]),
            };
            let (mut hit, mut k) = (false, 0);
            while k < set.len() {
                if k + 2 < set.len() && set[k + 1] == b'-' {
                    hit |= set[k] <= c && c <= set[k + 2];
                    k += 3;
                } else {
                    hit |= set[k] == c;
                    k += 1;
                }
            }
            hit != neg && fnmatch(&p[end + 1..], &s[1..])
        }
        (Some(b'\\'), Some(&c)) if p.len() > 1 => p[1] == c && fnmatch(&p[2..], &s[1..]),
        (Some(&a), Some(&b)) => a == b && fnmatch(&p[1..], &s[1..]),
        _ => false,
    }
}

fn is_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// .dockerignore: the last matching pattern decides, and a pattern that matches a directory covers its contents.
#[derive(Default)]
struct Ignore(Vec<(bool, Vec<String>)>);

impl Ignore {
    fn parse(text: &str) -> Ignore {
        Ignore(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| {
                    let (neg, l) = l.strip_prefix('!').map(|r| (true, r.trim())).unwrap_or((false, l));
                    (neg, l.split('/').filter(|c| !c.is_empty() && *c != ".").map(String::from).collect::<Vec<_>>())
                })
                .filter(|(_, c)| !c.is_empty())
                .collect(),
        )
    }

    fn excluded(&self, rel: &str) -> bool {
        if self.0.is_empty() { return false; }
        let comps: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
        let mut ex = false;
        for (neg, pat) in &self.0 {
            if (1..=comps.len()).any(|n| match_comps(pat, &comps[..n])) {
                ex = !neg;
            }
        }
        ex
    }

    fn has_exceptions(&self) -> bool {
        self.0.iter().any(|(neg, _)| *neg)
    }
}

fn match_comps(p: &[String], s: &[&str]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some(x) if x == "**" => (0..=s.len()).any(|i| match_comps(&p[1..], &s[i..])),
        Some(x) => !s.is_empty() && fnmatch(x.as_bytes(), s[0].as_bytes()) && match_comps(&p[1..], &s[1..]),
    }
}

#[derive(Clone, Copy)]
enum Tree<'a> {
    Context(&'a Path, &'a Ignore),
    Image(&'a Files),
}

impl<'a> Tree<'a> {
    fn resolve(self, p: &str, follow_last: bool) -> Result<String> {
        let mut out = String::new();
        let mut todo: Vec<_> = p.split('/').filter(|c| !c.is_empty()).map(String::from).rev().collect();
        let mut hops = 0;
        while let Some(c) = todo.pop() {
            match c.as_str() {
                "." => continue,
                ".." => {
                    out.truncate(out.rfind('/').unwrap_or(0));
                    continue;
                }
                _ => {}
            }
            let parent = out.len();
            if parent > 0 { out.push('/'); }
            out.push_str(&c);
            if todo.is_empty() && !follow_last { break; }
            let target = match self {
                Self::Image(f) => match f.at.get(&out) {
                    Some((Kind::Link(t), _)) => t.clone(),
                    _ => continue,
                },
                Self::Context(root, _) => {
                    let path = root.join(&out);
                    if !path.is_symlink() { continue; }
                    fs::read_link(path)?
                }
            };
            hops += 1;
            ensure!(hops < 64, "too many symlinks resolving {p}");
            out.truncate(if target.is_absolute() { 0 } else { parent });
            todo.extend(target.to_string_lossy().split('/').filter(|c| !c.is_empty()).map(String::from).rev());
        }
        Ok(out)
    }

    fn names(self, dir: &str) -> Result<Vec<String>> {
        match self {
            Self::Image(f) => Ok(f.kids.get(dir).into_iter().flatten().cloned().collect()),
            Self::Context(root, _) => {
                let mut names = list_dir(&root.join(dir))?;
                names.sort();
                Ok(names)
            }
        }
    }

    fn glob(self, pattern: &str) -> Result<Vec<String>> {
        let mut paths = vec![String::new()];
        let mut parts = pattern.split('/').filter(|c| !c.is_empty() && *c != ".").peekable();
        while let Some(part) = parts.next() {
            let mut next = vec![];
            for dir in paths {
                let mut add = |name: &str| -> Result<()> {
                    let p = self.resolve(&format!("{dir}/{name}"), parts.peek().is_some())?;
                    if match self {
                        Self::Image(f) => f.at.contains_key(&p),
                        Self::Context(root, _) => fs::symlink_metadata(root.join(&p)).is_ok(),
                    } {
                        next.push(p);
                    }
                    Ok(())
                };
                if is_glob(part) {
                    for name in self.names(&dir).unwrap_or_default() {
                        if fnmatch(part.as_bytes(), name.as_bytes()) { add(&name)?; }
                    }
                } else {
                    add(part)?;
                }
            }
            paths = next;
        }
        Ok(paths)
    }

    fn stat(self, rel: &str) -> Result<Option<(Kind, Meta)>> {
        let path = match self {
            Self::Image(_) if rel.is_empty() => return Ok(Some((Kind::Dir, Meta::default()))),
            Self::Image(f) => return f.at.get(rel).cloned().map(Some).with_context(|| format!("{rel} not found")),
            Self::Context(root, _) => root.join(rel),
        };
        let m = fs::symlink_metadata(&path)?;
        let kind = if m.is_symlink() { Kind::Link(fs::read_link(path)?) }
            else if m.is_dir() { Kind::Dir }
            else if m.is_file() { Kind::File(path) }
            else { return Ok(None) };
        let mtime = std::os::unix::fs::MetadataExt::mtime(&m).max(0) as u64;
        Ok(Some((kind, Meta { mode: m.permissions().mode() & 0o7777, mtime, ..Default::default() })))
    }

    fn ignore(self) -> &'a Ignore {
        match self {
            Self::Context(_, ignore) => ignore,
            Self::Image(f) => &f.ignore,
        }
    }

    fn walk(self, rel: &str, dest: &str, out: &mut Vec<Entry>) -> Result<()> {
        for name in self.names(rel)? {
            let src = child(rel, &name);
            let excluded = self.ignore().excluded(&src);
            if excluded && !self.ignore().has_exceptions() {
                continue;
            }
            let Some((kind, meta)) = self.stat(&src)? else { continue };
            let path = child(dest, &name);
            if matches!(kind, Kind::Dir) {
                if !excluded { out.push(Entry { path: path.clone(), kind, meta }); }
                self.walk(&src, &path, out)?;
            } else if !excluded {
                out.push(Entry { path, kind, meta });
            }
        }
        Ok(())
    }

    fn copy_entries(self, sources: &[String], dest: &str, chown: Option<(u64, u64)>, chmod: Option<u32>) -> Result<Vec<Entry>> {
        let into_dir = dest.ends_with('/') || sources.len() > 1 || sources.iter().any(|s| is_glob(s));
        let dest = dest.trim_matches('/');
        let mut out = vec![];
        for src in sources {
            let matches = self.glob(dockerfile::clean_src(src))?;
            ensure!(!matches.is_empty(), "COPY source {src} not found");
            for rel in matches {
                if self.ignore().excluded(&rel) { continue; }
                let Some((mut kind, mut meta)) = self.stat(&rel)? else { continue };
                let source = if matches!(kind, Kind::Link(_)) {
                    let target = self.resolve(&rel, true)?;
                    (kind, meta) = self.stat(&target)?.with_context(|| format!("COPY source {rel}"))?;
                    if let Kind::Slice(p, ..) = &mut kind { *p = Arc::new(p.as_ref().clone()); }
                    target
                } else { rel.clone() };
                if matches!(kind, Kind::Dir) {
                    self.walk(&source, dest, &mut out)?;
                } else {
                    let path = if into_dir { child(dest, rel.rsplit('/').next().unwrap()) } else { dest.to_string() };
                    out.push(Entry { path, meta, kind });
                }
            }
        }
        for e in &mut out {
            if let Some(owner) = chown { (e.meta.uid, e.meta.gid) = owner; }
            if let Some(mode) = chmod { e.meta.mode = mode; }
        }
        Ok(out)
    }
}

fn child(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

#[derive(Clone, Copy, Default)]
struct Meta {
    uid: u64,
    gid: u64,
    mode: u32,
    mtime: u64,
}

#[derive(Clone)]
enum Kind {
    Dir,
    File(PathBuf),
    Data(Bytes),
    Link(PathBuf),
    Slice(Arc<PathBuf>, u64, u64),
}

#[derive(Default)]
struct Files {
    ignore: Ignore,
    at: HashMap<String, (Kind, Meta)>,
    kids: HashMap<String, std::collections::BTreeSet<String>>,
}

impl Files {
    fn context_tar(mut input: impl Read) -> Result<Self> {
        let mut files = Self::default();
        for entry in tar::Archive::new(&mut input).entries()? {
            let mut entry = entry?;
            if entry.header().entry_type().is_pax_global_extensions() { continue; }
            let path = entry.path()?;
            ensure!(path.is_relative() && path.to_str().is_some() && path.components().count() <= 256
                && !path.components().any(|c| c == std::path::Component::ParentDir), "invalid context path: {}", path.display());
            let rel = norm_path(&path);
            if rel.is_empty() { continue; }
            let ty = entry.header().entry_type();
            ensure!(!files.at.contains_key(&rel) || ty.is_dir() && matches!(files.at[&rel].0, Kind::Dir), "duplicate context entry: {rel}");
            let mode = match ty {
                tar::EntryType::Symlink if cfg!(target_os = "macos") => 0o755,
                tar::EntryType::Symlink => 0o777,
                _ => entry.header().mode()? & 0o755,
            };
            let kind = match ty {
                tar::EntryType::Directory => Kind::Dir,
                tar::EntryType::Symlink => Kind::Link(entry.link_name()?.context("missing symlink target")?.into_owned()),
                tar::EntryType::Regular => {
                    let mut buf = Vec::with_capacity(entry.size().min(1 << 20) as usize);
                    entry.read_to_end(&mut buf)?;
                    ensure!(buf.len() as u64 == entry.size(), "truncated context file: {rel}");
                    Kind::Data(buf.into())
                }
                _ => bail!("unsupported context entry: {rel}"),
            };
            files.put(rel, kind, Meta { mode, ..Meta::default() });
        }
        io::copy(&mut input, &mut io::sink())?;
        Ok(files)
    }
    fn put(&mut self, rel: String, kind: Kind, meta: Meta) {
        if matches!(kind, Kind::Dir) && let Some((Kind::Dir, m)) = self.at.get_mut(&rel) {
            *m = meta;
            return;
        }
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
        if !dir.is_empty() && !matches!(self.at.get(dir), Some((Kind::Dir, _))) {
            self.put(dir.to_string(), Kind::Dir, Meta { mode: 0o755, ..Default::default() });
        }
        self.clear_children(&rel);
        self.kids.entry(dir.to_string()).or_default().insert(name.to_string());
        self.at.insert(rel, (kind, meta));
    }

    fn clear_children(&mut self, dir: &str) {
        if let Some(names) = self.kids.remove(dir) {
            for name in names {
                let path = child(dir, &name);
                self.at.remove(&path);
                self.clear_children(&path);
            }
        }
    }

    fn remove(&mut self, dir: &str, name: &str) {
        let path = child(dir, name);
        if self.at.remove(&path).is_some() {
            self.clear_children(&path);
            if let Some(names) = self.kids.get_mut(dir) { names.remove(name); }
        }
    }

    fn read(&self, rel: &str) -> Option<Vec<u8>> {
        let (kind, _) = self.at.get(&Tree::Image(self).resolve(rel, true).ok()?)?;
        if let Kind::Data(data) = kind { return Some(data.to_vec()); }
        let Kind::Slice(p, off, len) = kind else { return None };
        let mut v = vec![0; *len as usize];
        std::os::unix::fs::FileExt::read_exact_at(&File::open(p.as_ref()).ok()?, &mut v, *off).ok()?;
        Some(v)
    }
}

#[derive(Clone)]
struct Entry {
    path: String,
    kind: Kind,
    meta: Meta,
}

/// The tar entries of a layer file, from its plain sibling when it has one.
fn read_layer(path: &Path) -> Result<Box<dyn Read>> {
    match File::open(plain_of(path)) {
        Ok(f) => Ok(Box::new(io::BufReader::with_capacity(1 << 20, f))),
        Err(_) => open_layer(path),
    }
}

/// Copies a tar entry to `b` under the name `rel`.
fn append_entry<W: Write, R: Read>(b: &mut tar::Builder<W>, e: &mut tar::Entry<R>, rel: &str) -> Result<()> {
    let mut hd = e.header().clone();
    match hd.entry_type() {
        tar::EntryType::Symlink | tar::EntryType::Link => {
            let t = e.link_name()?.context("link without target")?.into_owned();
            b.append_link(&mut hd, rel, t)?;
        }
        _ => b.append_data(&mut hd, rel, e)?,
    }
    Ok(())
}

fn norm_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out: Vec<&str> = vec![];
    for c in s.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out.join("/")
}

fn is_under(p: &str, root: &str) -> bool {
    p == root || p.strip_prefix(root).is_some_and(|r| r.starts_with('/'))
}

/// `old` with `delta` (a layer of what changed since) applied: one layer, as if the step had made it all at
/// once. None when an entry of `old` is a hard link to a file `delta` replaces.
fn merge_layer(old: &Path, delta: &Path, out_dir: &Path, target: Target) -> Result<Option<(crate::layer::Layer, Dirs)>> {
    let (mut paths, mut hidden) = (HashSet::new(), HashSet::new());
    for e in tar::Archive::new(open_layer(delta)?).entries()? {
        let p = norm_path(&e?.path()?);
        let (dir, base) = p.rsplit_once('/').unwrap_or(("", &p));
        match base.strip_prefix(".wh.") {
            Some(".wh..opq") => { hidden.insert(dir.to_string()); }
            Some(name) => {
                let target = child(dir, name);
                hidden.insert(target.clone());
                paths.insert(target);
            }
            None => { paths.insert(p); }
        }
    }
    let shadowed = |p: &str| paths.contains(p) || hidden.contains("") || p.match_indices('/').any(|(i, _)| hidden.contains(&p[..i]));
    let (tmp, mut b) = start_layer_as(out_dir, false, target)?;
    let mut dirs = BTreeMap::new();
    for (f, is_old) in [(old, true), (delta, false)] {
        for e in tar::Archive::new(read_layer(f)?).entries()? {
            let mut e = e?;
            let p = norm_path(&e.path()?);
            if is_old && shadowed(&p) {
                continue;
            }
            let hd = e.header();
            if is_old && hd.entry_type() == tar::EntryType::Link && shadowed(&norm_path(&e.link_name()?.context("hard link without target")?)) {
                let _ = fs::remove_file(&tmp);
                return Ok(None);
            }
            if hd.entry_type() == tar::EntryType::Directory {
                dirs.insert(p.clone(), Meta { uid: hd.uid()?, gid: hd.gid()?, mode: hd.mode()?, mtime: hd.mtime()? });
            }
            let rel = e.path()?.to_string_lossy().into_owned();
            append_entry(&mut b, &mut e, &rel)?;
        }
    }
    Ok(Some((finish_layer(b, tmp, out_dir)?, Arc::new(dirs))))
}

/// Every file of a context COPY gets this mtime (2100-01-01) instead of the clamped epoch. BuildKit runs a COPY
/// after whatever is below it, so its files are newer than the base image's build artifacts and mtime-checked
/// tools rebuild them; at the epoch they look older, and cargo reused the base's placeholder build script
/// (`error: couldn't find file .../out/_connectrpc.rs`). A constant keeps the layer reproducible.
const CONTEXT_MTIME: u64 = 4_102_444_800;

fn for_context(entries: &mut [Entry]) {
    entries.iter_mut().for_each(|e| e.meta.mtime = CONTEXT_MTIME);
}

/// Puts a layer's entries in path order (a directory sorts before its contents) and clamps modification times
/// later than `epoch` to it, like BuildKit's rewrite-timestamp. The same files then give the same layer digest
/// however the source was read (a RUN's upper dir lists files in creation order, which varies between runs) and
/// whenever they were written, so an unchanged layer is already in the registry instead of being pushed again.
fn canonical(entries: &mut [Entry], epoch: u64) {
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    for e in entries {
        e.meta.mtime = e.meta.mtime.min(epoch);
    }
}

fn missing_parents(entries: &[Entry], dest: &str) -> Vec<String> {
    let mut have: HashSet<_> = entries.iter().map(|e| e.path.as_str()).collect();
    let mut missing = vec![];
    let parents = entries.iter().filter_map(|e| e.path.rsplit_once('/').map(|(dir, _)| dir));
    for mut path in parents.chain([dest]) {
        while !path.is_empty() && have.insert(path) {
            missing.push(path.to_string());
            let Some((parent, _)) = path.rsplit_once('/') else { break };
            path = parent;
        }
    }
    missing
}

/// The Python package a path belongs to (`site-packages/<name>...`, version and suffixes dropped, so a package's
/// directory, its `-1.2.3.dist-info` and its `.libs` agree), or None outside site-packages.
fn pkg_key(path: &str) -> Option<String> {
    let i = path.find("site-packages/")?;
    if i > 0 && !path[..i].ends_with('/') {
        return None;
    }
    let comp = path[i + 14..].split('/').next().filter(|c| !c.is_empty())?;
    let name = comp.split('.').next().unwrap_or(comp);
    let cut = name.char_indices().find(|&(j, c)| c == '-' && name[j + 1..].starts_with(|d: char| d.is_ascii_digit())).map_or(name.len(), |(j, _)| j);
    Some(name[..cut].to_lowercase().replace('-', "_"))
}

/// Compiled files hash apart from their package's other files: a few `.pyc` differ between identical installs
/// (set constants marshal in hash-seed order), and that would otherwise re-push the package's whole bucket.
/// Splits one big COPY layer into up to `n + 1` layers by Python package, so that changing one dependency
/// changes (and re-pushes) only its bucket's layer instead of the whole environment. Each layer carries the
/// directories above its own files, which are the same in every build; without them Docker would create
/// them 0755 root. Not a Python environment (no site-packages path), or `n < 2`: one layer.
fn split_by_package(all: Vec<Entry>, n: usize) -> Vec<Vec<Entry>> {
    if n < 2 || !all.iter().any(|e| pkg_key(&e.path).is_some()) {
        return vec![all];
    }
    let dirs: HashMap<String, Entry> = all.iter().filter(|e| matches!(e.kind, Kind::Dir)).map(|e| (e.path.clone(), e.clone())).collect();
    let mut buckets: BTreeMap<usize, Vec<Entry>> = BTreeMap::new();
    for e in all {
        let b = match pkg_key(&e.path) {
            Some(k) => usize::from_str_radix(&h(&[&k, if e.path.ends_with(".pyc") { "pyc" } else { "" }])[..8], 16).unwrap_or(0) % n,
            None if matches!(e.kind, Kind::Dir) => continue,
            None => n,
        };
        buckets.entry(b).or_default().push(e);
    }
    for b in buckets.values_mut() {
        for parent in missing_parents(b, "") {
            if let Some(dir) = dirs.get(&parent) { b.push(dir.clone()); }
        }
    }
    buckets.into_values().collect()
}

/// A timestamp-checked `.pyc` records its source's mtime (header bytes 8..12), which for a fresh install is the
/// install time: the same environment would give a new layer digest every build (`uv sync --compile-bytecode`).
/// Sets it to the mtime the layer gives the files, which is also what makes Python accept the file.
fn stamp_pyc(buf: &mut [u8], mtime: u64) {
    if buf.len() >= 16 && u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) & 1 == 0 {
        buf[8..12].copy_from_slice(&(mtime as u32).to_le_bytes());
    }
}

fn write_tree_to_disk(entries: &[Entry], root: &Path) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::symlink;
    for e in entries {
        let p = root.join(&e.path);
        match &e.kind {
            Kind::Dir => {
                fs::create_dir_all(&p)?;
            }
            Kind::Data(data) => fs::write(&p, data)?,
            Kind::File(src) => {
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(src, &p)?;
            }
            Kind::Slice(arc, off, len) => {
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut f = File::open(arc.as_ref())?;
                f.seek(SeekFrom::Start(*off))?;
                let mut out = BufWriter::with_capacity(1 << 20, File::create(&p)?);
                io::copy(&mut f.take(*len), &mut out)?;
                out.flush()?;
            }
            Kind::Link(target) => {
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent)?;
                }
                if p.exists() {
                    fs::remove_file(&p).or_else(|_| fs::remove_dir(&p)).ok();
                }
                symlink(target, &p)?;
            }
        }
        if !matches!(e.kind, Kind::Dir) {
            fs::set_permissions(&p, fs::Permissions::from_mode(e.meta.mode & 0o7777))?;
        }
    }
    Ok(())
}

async fn export_tree(b: &Arc<B>, state: &State, prefix: &str, dest: &Path) -> Result<()> {
    let p = prefix.trim_start_matches('/').to_string();
    ensure!(!p.is_empty(), "export prefix must not be empty");
    let rf = b.materialize(state, std::slice::from_ref(&p)).await?;
    let _ = fs::remove_dir_all(dest);
    fs::create_dir_all(dest)?;
    let entries = Tree::Image(&rf).copy_entries(&[format!("/{p}")], "/", None, None)?;
    write_tree_to_disk(&entries, dest)?;
    Ok(())
}

/// A deterministic zstd layer of `entries`, in order.
fn write_layer(entries: &[Entry], out_dir: &Path, target: Target) -> Result<crate::layer::Layer> {
    let (tmp, mut b) = start_layer_as(out_dir, false, target)?;
    let mut open: HashMap<Arc<PathBuf>, Arc<File>> = HashMap::new();
    // Extract gives a hard link its target's slice (the same Arc): the same slice again is a hard link, as
    // BuildKit keeps it. A COPY source followed through a symlink gets an Arc of its own.
    let mut linked: HashMap<(usize, u64), &str> = HashMap::new();
    for e in entries {
        let mut hd = tar::Header::new_gnu();
        hd.set_uid(e.meta.uid);
        hd.set_gid(e.meta.gid);
        hd.set_mode(e.meta.mode & 0o7777);
        hd.set_mtime(e.meta.mtime);
        match &e.kind {
            Kind::Dir => {
                hd.set_entry_type(tar::EntryType::Directory);
                hd.set_size(0);
                b.append_data(&mut hd, format!("{}/", e.path), io::empty())?;
            }
            Kind::Data(data) => {
                hd.set_entry_type(tar::EntryType::Regular);
                hd.set_size(data.len() as u64);
                b.append_data(&mut hd, &e.path, data.as_ref())?;
            }
            Kind::File(src) => {
                let f = File::open(src).with_context(|| src.display().to_string())?;
                hd.set_entry_type(tar::EntryType::Regular);
                hd.set_size(f.metadata()?.len());
                b.append_data(&mut hd, &e.path, f)?;
            }
            Kind::Link(target) => {
                hd.set_entry_type(tar::EntryType::Symlink);
                hd.set_size(0);
                b.append_link(&mut hd, &e.path, target)?;
            }
            Kind::Slice(p, off, _) if linked.contains_key(&(Arc::as_ptr(p) as usize, *off)) => {
                hd.set_entry_type(tar::EntryType::Link);
                hd.set_size(0);
                b.append_link(&mut hd, &e.path, linked[&(Arc::as_ptr(p) as usize, *off)])?;
            }
            Kind::Slice(p, off, len) => {
                linked.insert((Arc::as_ptr(p) as usize, *off), &e.path);
                let f = match open.get(p) {
                    Some(f) => f.clone(),
                    None => {
                        let f = Arc::new(File::open(p.as_ref())?);
                        open.insert(p.clone(), f.clone());
                        f
                    }
                };
                hd.set_entry_type(tar::EntryType::Regular);
                hd.set_size(*len);
                // One read a file: io::copy would take 8 KB at a time, a syscall each (0.3 s for a 450 MB venv).
                let mut buf = vec![0u8; *len as usize];
                std::os::unix::fs::FileExt::read_exact_at(f.as_ref(), &mut buf, *off)?;
                if e.path.ends_with(".pyc") {
                    stamp_pyc(&mut buf, e.meta.mtime);
                }
                b.append_data(&mut hd, &e.path, buf.as_slice())?;
            }
        }
    }
    finish_layer(b, tmp, out_dir)
}

/// The container that reads other containers' overlay upper directories for `layer_from_upper`.
const UPPER_HELPER: &str = "imgbuild-upper";

/// Whether `UPPER_HELPER` runs on this daemon (and how it hands over tars), starting it if not: privileged with the daemon's PID namespace,
/// it reaches the daemon's snapshots through /proc/1/root. The image needs GNU tar (for xattrs).
fn upper_helper(docker: &dyn Fn() -> Command, daemon: Option<&str>) -> Option<Xfer> {
    static UP: std::sync::Mutex<BTreeMap<String, Option<Xfer>>> = std::sync::Mutex::new(BTreeMap::new());
    if std::env::var("IMGBUILD_UPPER").is_ok_and(|v| v == "0") {
        return None;
    }
    let mut up = UP.lock().unwrap();
    if let Some(x) = up.get(daemon.unwrap_or("")) {
        return x.clone();
    }
    let quiet = |c: &mut Command| c.stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    // One fixed directory, mounted at /xfer: it is the same directory here only where the daemon shares
    // this machine's files (Docker Desktop shares the temp dirs).
    let d = std::env::temp_dir().join("imgbuild-xfer");
    let shared = fs::create_dir_all(&d).ok().and_then(|_| d.canonicalize().ok());
    let mount = shared.as_ref().map(|d| format!("{}:/xfer", d.display()));
    // What the last probe found, for 10 minutes (each probe is a docker round trip, ~0.1 s on Docker Desktop);
    // `layer_from_upper` forgets it when the helper fails.
    let memo = helper_memo(daemon);
    let known = memo.as_ref().filter(|m| fs::metadata(m).ok().and_then(|x| x.modified().ok()?.elapsed().ok()).is_some_and(|a| a.as_secs() < 600))
        .and_then(|m| fs::read_to_string(m).ok());
    if let Some(k) = known {
        crate::prof::start_sampler(docker, UPPER_HELPER);
        let x = Some(Xfer(shared.clone().filter(|d| k == d.to_string_lossy())));
        up.insert(daemon.unwrap_or("").to_string(), x.clone());
        return x;
    }
    let probe = format!(".probe-{}", uniq());
    let check = match mount {
        Some(_) => format!("test -d /xfer && {{ touch /xfer/{probe} || true; }}"),
        None => "test -d /".into(),
    };
    let ok = quiet(docker().args(["exec", UPPER_HELPER, "sh", "-c", &check])) || {
        let image = std::env::var("IMGBUILD_HELPER_IMAGE").unwrap_or_else(|_| "debian:bookworm-slim".into());
        quiet(docker().args(["rm", "-f", UPPER_HELPER]));
        let mut run = docker();
        run.args(["run", "-d", "--name", UPPER_HELPER, "--privileged", "--pid=host", "--restart", "unless-stopped", "--entrypoint", "sleep"]);
        if let Some(m) = &mount {
            run.args(["--volume", m]);
        }
        quiet(run.args([&image, "infinity"])) && quiet(docker().args(["exec", UPPER_HELPER, "tar", "--xattrs", "--version"]))
    };
    if ok {
        crate::prof::start_sampler(docker, UPPER_HELPER);
    }
    let x = ok.then(|| {
        let seen = shared.filter(|d| (d.join(&probe).exists() || quiet(docker().args(["exec", UPPER_HELPER, "touch", &format!("/xfer/{probe}")]))) && fs::remove_file(d.join(&probe)).is_ok());
        Xfer(seen)
    });
    if let (Some(m), Some(x)) = (&memo, &x) {
        let _ = fs::create_dir_all(m.parent().unwrap()).and_then(|_| put_file(m, x.0.as_ref().map_or(String::new(), |d| d.to_string_lossy().into_owned()).as_bytes()));
    }
    up.insert(daemon.unwrap_or("").to_string(), x.clone());
    x
}

fn helper_memo(daemon: Option<&str>) -> Option<PathBuf> {
    node_cache("helper").map(|d| d.join(&h(&[daemon.unwrap_or("")])[..16]))
}

/// Small blob `digest` (a manifest or config of an image the daemon pulled) from the daemon's containerd
/// content store through `UPPER_HELPER`, avoiding a registry round trip for each manifest.
pub fn local_content(digest: &str) -> Option<Bytes> {
    let hex = digest.strip_prefix("sha256:").filter(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()))?;
    let docker = || Command::new("docker");
    upper_helper(&docker, None)?;
    let paths = ["desktop-containerd/daemon", "docker/containerd/daemon", "containerd"]
        .map(|r| format!("/proc/1/root/var/lib/{r}/io.containerd.content.v1.content/blobs/sha256/{hex}"));
    let script = format!("for f in {}; do [ -f $f ] && [ $(stat -c %s $f) -lt 1048576 ] && exec cat $f; done; exit 3", paths.join(" "));
    let o = docker().args(["exec", UPPER_HELPER, "sh", "-c", &script]).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| Bytes::from(o.stdout))
}

/// Blob `digest` (a layer of an image the daemon pulled) from the daemon's containerd content store into
/// `path`, checked against its digest: the same as a registry download, without the network.
pub fn local_content_file(digest: &str, path: &Path) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:").filter(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit())) else { return false };
    let docker = || Command::new("docker");
    let Some(Xfer(Some(dir))) = upper_helper(&docker, None) else { return false };
    let name = format!(".blob-{}-{hex}", uniq());
    let paths = ["desktop-containerd/daemon", "docker/containerd/daemon", "containerd"]
        .map(|r| format!("/proc/1/root/var/lib/{r}/io.containerd.content.v1.content/blobs/sha256/{hex}"));
    let script = format!("for f in {}; do [ -f $f ] && exec cp $f /xfer/{name}; done; exit 3", paths.join(" "));
    let ok = docker().args(["exec", UPPER_HELPER, "sh", "-c", &script]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    let f = dir.join(&name);
    let good = ok && (|| -> Result<bool> {
        let (mut h, mut r, mut buf) = (Sha256::new(), File::open(&f)?, vec![0u8; 1 << 20]);
        loop {
            match r.read(&mut buf)? {
                0 => break,
                n => h.update(&buf[..n]),
            }
        }
        Ok(hex::encode(h.finalize()) == hex && (fs::rename(&f, path).is_ok() || {
            let tmp = path.with_extension(format!("tmp-{}", uniq()));
            let ok = fs::copy(&f, &tmp).and_then(|_| fs::rename(&tmp, path)).is_ok();
            let _ = fs::remove_file(&tmp);
            ok
        }))
    })().unwrap_or(false);
    let _ = fs::remove_file(&f);
    good
}

/// How `layer_from_upper` gets the helper's tar: as a file in this directory, which the helper sees as
/// /xfer (Docker Desktop's file sharing moves ~680 MB/s in 1 MB writes, its exec stream ~140 MB/s), or else streamed.
#[derive(Clone)]
struct Xfer(Option<PathBuf>);

fn copy_in(mut docker: Command, name: &str, layers: &[PathBuf], marker: bool) -> Result<()> {
    let mut cp = docker.args(["cp", "--archive", "-", &format!("{name}:/")]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    let mut b = tar::Builder::new(BufWriter::with_capacity(1 << 20, cp.stdin.take().unwrap()));
    for f in layers {
        for e in tar::Archive::new(open_layer(f)?).entries()? {
            let mut e = e?;
            let rel = e.path()?.to_string_lossy().into_owned();
            append_entry(&mut b, &mut e, &rel)?;
        }
    }
    if marker {
        let mut hd = tar::Header::new_gnu();
        hd.set_mode(0o600);
        hd.set_size(0);
        b.append_data(&mut hd, format!(".{name}"), io::empty())?;
    }
    b.into_inner()?.flush()?;
    let o = cp.wait_with_output()?;
    ensure!(o.status.success(), "docker cp into {name}: {}", String::from_utf8_lossy(&o.stderr).trim());
    Ok(())
}

/// What a RUN changed in container `name` (stopped; it has the empty file /`marker`), as a layer: its
/// overlay upper directory, read by `UPPER_HELPER` at disk speed, with overlay's whiteouts and opaque
/// directories turned into OCI ones. Mounts' contents are not in it; directories made only to hold a mount
/// target are dropped, as BuildKit does. None when the upper directory is not found or holds something
/// this does not convert (overlay metacopy or redirect, device files); the caller then reads the container.
fn layer_from_upper(docker: &dyn Fn() -> Command, xfer: &Xfer, marker: &str, (out_dir, target): (&Path, Target), mounts: &[String], plain: bool, epoch: u64) -> Result<Option<(crate::layer::Layer, Dirs)>> {
    let roots = [
        "/proc/1/root/var/lib/desktop-containerd/daemon/io.containerd.snapshotter.v1.overlayfs/snapshots/*/fs",
        "/proc/1/root/var/lib/docker/containerd/daemon/io.containerd.snapshotter.v1.overlayfs/snapshots/*/fs",
        "/proc/1/root/var/lib/docker/overlay2/*/diff",
    ];
    let globs: Vec<String> = roots.iter().map(|r| format!("{r}/{marker}")).collect();
    let out = if xfer.0.is_some() { format!("/xfer/{marker}.tar") } else { "-".into() };
    let script = format!(
        "for f in {}; do [ -e \"$f\" ] && {{ rm -f \"$f\" || exit 1; exec tar -b 2048 --xattrs {} {} -C \"${{f%/{marker}}}\" -cf {out} .; }}; done; exit 3",
        globs.join(" "),
        // A pushed layer lists files in name order with mtimes clamped to the epoch (see `canonical`), so the same
        // files give the same digest; an intermediate layer is not pushed.
        if plain { String::new() } else { format!("--pax-option=delete=atime,delete=ctime --sort=name --mtime=@{epoch} --clamp-mtime") },
        // Not overlay's other xattrs: binary values (origin) are more than the tar crate's pax parser takes.
        ["opaque", "metacopy", "redirect"].iter().flat_map(|a| [format!("--xattrs-include=trusted.overlay.{a}"), format!("--xattrs-include=user.overlay.{a}")])
            .chain(["--xattrs-include=security.capability".to_string()]).collect::<Vec<_>>().join(" "));
    let mut child = docker().args(["exec", UPPER_HELPER, "sh", "-c", &script]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let input: Box<dyn Read> = match &xfer.0 {
        Some(d) => {
            let f = d.join(format!("{marker}.tar"));
            let t = Instant::now();
            let st = child.wait()?;
            if std::env::var_os("IMGBUILD_TRACE").is_some() {
                eprintln!("  trace upper dir: tar to the shared dir {:.2}s", t.elapsed().as_secs_f64());
            }
            let r = fs::File::open(&f);
            // Unlinked now: the open file is still read to its end, and nothing is left behind.
            let _ = fs::remove_file(&f);
            match r {
                Ok(r) if st.success() => Box::new(r),
                _ => {
                    // Exit 3: no such upper dir. Anything else may be the helper gone: probe it next time.
                    if st.code() != Some(3) {
                        let _ = fs::remove_dir_all(node_cache("helper").unwrap_or_default());
                    }
                    return Ok(None);
                }
            }
        }
        None => Box::new(child.stdout.take().unwrap()),
    };
    let (tmp, mut b) = start_layer_as(out_dir, plain, target)?;
    let mut dirs = BTreeMap::new();
    let mut written = std::collections::HashSet::new();
    type Pending = (String, Meta, Vec<(String, Vec<u8>)>, bool);
    fn put_dir(b: &mut LayerTar, rel: &str, m: Meta, xattrs: &[(String, Vec<u8>)], opaque: bool) -> Result<()> {
        if !xattrs.is_empty() {
            b.append_pax_extensions(xattrs.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
        }
        let mut hd = tar::Header::new_gnu();
        hd.set_uid(m.uid);
        hd.set_gid(m.gid);
        hd.set_mode(m.mode);
        hd.set_mtime(m.mtime);
        hd.set_entry_type(tar::EntryType::Directory);
        hd.set_size(0);
        b.append_data(&mut hd, format!("{rel}/"), io::empty())?;
        if opaque {
            let mut hd = tar::Header::new_gnu();
            hd.set_mode(0o644);
            hd.set_size(0);
            b.append_data(&mut hd, format!("{rel}/.wh..wh..opq"), io::empty())?;
        }
        Ok(())
    }
    let ok = (|| -> Result<bool> {
        let mut pending: Vec<Pending> = vec![];
        let mut ar = tar::Archive::new(io::BufReader::with_capacity(1 << 20, input));
        for e in ar.entries()? {
            let mut e = e?;
            let rel = norm_path(&e.path()?);
            if rel.is_empty() || mounts.iter().any(|m| is_under(&rel, m)) {
                continue;
            }
            let (mut xattrs, mut opaque) = (vec![], false);
            for x in e.pax_extensions()?.into_iter().flatten() {
                let x = x?;
                let (k, v) = (x.key()?.to_string(), x.value_bytes().to_vec());
                let Some(a) = k.strip_prefix("SCHILY.xattr.") else { continue };
                match a.split_once("overlay.") {
                    Some((ns, "opaque")) if ns == "trusted." || ns == "user." => opaque = v == b"y",
                    Some((_, "metacopy" | "redirect")) => return Ok(false),
                    Some(_) => {}
                    None => xattrs.push((k, v)),
                }
            }
            let src = e.header();
            let (kind, m) = (src.entry_type(), Meta { uid: src.uid()?, gid: src.gid()?, mode: src.mode()? & 0o7777, mtime: src.mtime()? });
            if kind == tar::EntryType::Directory && mounts.iter().any(|t| t.starts_with(&format!("{rel}/"))) {
                pending.push((rel, m, xattrs, opaque));
                continue;
            }
            // A directory that holds a mount target goes in only once something else is in it.
            let (now, later): (Vec<Pending>, Vec<Pending>) = pending.into_iter().partition(|(p, ..)| rel.starts_with(&format!("{p}/")));
            pending = later;
            for (p, pm, px, po) in now {
                put_dir(&mut b, &p, pm, &px, po)?;
                dirs.insert(p, pm);
            }
            let mut hd = tar::Header::new_gnu();
            hd.set_uid(m.uid);
            hd.set_gid(m.gid);
            hd.set_mode(m.mode);
            hd.set_mtime(m.mtime);
            match kind {
                tar::EntryType::Directory => {
                    put_dir(&mut b, &rel, m, &xattrs, opaque)?;
                    dirs.insert(rel.clone(), m);
                }
                tar::EntryType::Char if src.device_major()? == Some(0) && src.device_minor()? == Some(0) => {
                    let wh = match rel.rsplit_once('/') {
                        Some((d, base)) => format!("{d}/.wh.{base}"),
                        None => format!(".wh.{rel}"),
                    };
                    let mut hd = tar::Header::new_gnu();
                    hd.set_mode(0o644);
                    hd.set_size(0);
                    b.append_data(&mut hd, wh, io::empty())?;
                }
                tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse => {
                    if !xattrs.is_empty() {
                        b.append_pax_extensions(xattrs.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
                    }
                    hd.set_entry_type(tar::EntryType::Regular);
                    hd.set_size(e.size());
                    b.append_data(&mut hd, &rel, &mut e)?;
                }
                tar::EntryType::Symlink => {
                    let t = e.link_name()?.context("symlink without target")?.into_owned();
                    hd.set_entry_type(kind);
                    hd.set_size(0);
                    b.append_link(&mut hd, &rel, t)?;
                }
                tar::EntryType::Link => {
                    let t = norm_path(&e.link_name()?.context("hard link without target")?);
                    if !written.contains(&t) {
                        return Ok(false);
                    }
                    hd.set_entry_type(kind);
                    hd.set_size(0);
                    b.append_link(&mut hd, &rel, t)?;
                }
                _ => return Ok(false),
            }
            written.insert(rel);
        }
        // tar pads its output to whole records (1 MB here) after the end marker: unread, the helper dies of SIGPIPE.
        io::copy(&mut ar.into_inner(), &mut io::sink())?;
        Ok(true)
    })();
    let st = child.wait()?;
    if !matches!(ok, Ok(true)) || !st.success() {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_file(plain_of(&tmp));
        if std::env::var_os("IMGBUILD_TRACE").is_some() {
            eprintln!("  trace upper dir not used ({st}, {:?})", ok.as_ref().map_err(|e| e.to_string()));
        }
        return Ok(None);
    }
    Ok(Some((finish_layer(b, tmp, out_dir)?, Arc::new(dirs))))
}

/// What `layer_from_container` keeps of a `docker cp` of a path.
enum Take {
    /// the whole tree
    Whole,
    /// the path's own entry
    Own,
    /// these paths in it, and everything under the second list's paths
    Pick(std::collections::HashSet<String>, Vec<String>),
}

/// What a RUN changed in container `name`, as a layer: the paths `docker diff` lists, read with `docker cp`
/// (an added path's whole tree, or a changed path's own entry) instead of a `docker export` of the whole
/// filesystem, which goes at ~60 MB/s through Docker Desktop. `mounts`: RUN mount targets, whose contents
/// are not the image's. `own_dirs`: read a changed directory's own entry (its mode, owner, mtime), which
/// makes dockerd send its whole tree; without, the layer has no entry for it. A directory that only holds
/// a mount target never gets one. None when the layer cannot be made this way (a hard link to a file the
/// RUN did not touch, a device file): the caller commits instead.
fn layer_from_container(docker: &dyn Fn() -> Command, name: &str, (out_dir, target): (&Path, Target), mounts: &[String], own_dirs: bool, plain: bool) -> Result<Option<(crate::layer::Layer, Dirs)>> {
    let (mut kinds, mut gone) = (BTreeMap::new(), vec![]);
    for l in sh(docker().args(["diff", name]))?.lines() {
        let Some((kind, p)) = l.split_once(' ') else { continue };
        let p = p.trim_matches('/').to_string();
        // `.{name}` is the marker `layer_from_upper` looks for.
        if !p.is_empty() && p != format!(".{name}") {
            if kind == "D" { gone.push(p) } else { kinds.insert(p, kind == "A"); }
        }
    }
    let trace = std::env::var_os("IMGBUILD_TRACE").is_some();
    let t0 = Instant::now();
    gone.sort();
    for p in &gone {
        let d = format!("{p}/");
        if kinds.keys().any(|k| k.starts_with(&d)) {
            kinds.entry(p.clone()).or_insert(false);
        }
    }
    let under = is_under;
    let mut whole: std::collections::HashSet<String> = Default::default();
    let (mut reads, mut dir_reads) = (vec![], vec![]);
    for (p, added) in &kinds {
        let mut anc = p.as_str();
        let covered = loop {
            match anc.rsplit_once('/') {
                Some((a, _)) if whole.contains(a) => break true,
                Some((a, _)) => anc = a,
                None => break false,
            }
        };
        if covered || mounts.iter().any(|m| p != m && under(p, m)) {
            continue;
        }
        let holds_mount = mounts.iter().any(|m| under(m, p));
        // A directory made only to hold a mount target goes, as BuildKit removes it.
        let mount_only = |k: &String| mounts.iter().any(|m| under(k, m) || under(m, k));
        if *added && holds_mount && kinds.range(p.clone()..).take_while(|(k, _)| under(k, p)).all(|(k, _)| mount_only(k)) {
            continue;
        }
        let all = *added && !holds_mount;
        if all {
            whole.insert(p.clone());
            reads.push((p.clone(), Take::Whole));
            continue;
        }
        let pd = format!("{p}/");
        let is_dir = kinds.range(pd.clone()..).next().is_some_and(|(k, _)| k.starts_with(&pd)) || gone.iter().any(|g| g.starts_with(&pd));
        if !is_dir {
            reads.push((p.clone(), Take::Own));
        } else if own_dirs && !holds_mount {
            dir_reads.push((p.clone(), Take::Own));
        }
    }
    // Many single paths under one directory (a RUN that wrote hundreds of .pyc files into the existing
    // __pycache__ directories of /usr/lib/python3.x) are one copy of it that keeps just those: each copy is a
    // docker round trip. ponytail: the directory is the path's first three components, or its parent if
    // shallower; that copy reads the whole tree, which is fine for a language's library directory.
    let leafy = |p: &str| {
        let pd = format!("{p}/");
        !kinds.range(pd.clone()..).next().is_some_and(|(k, _)| k.starts_with(&pd))
    };
    // Changed directories last and deepest first: a copy that stops after a directory's own entry still
    // holds the container until dockerd has sent the rest of the tree.
    dir_reads.reverse();
    reads.extend(dir_reads);
    let mut by_parent: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, (p, t)) in reads.iter().enumerate() {
        if let Some((parent, _)) = p.rsplit_once('/').filter(|_| matches!(t, Take::Own) || leafy(p)) {
            let top = parent.split('/').take(3).collect::<Vec<_>>().join("/");
            by_parent.entry(top).or_default().push(i);
        }
    }
    let mut picked = std::collections::HashSet::new();
    let mut picks = vec![];
    for (parent, idx) in by_parent {
        if idx.len() >= 8 && !mounts.iter().any(|m| under(m, &parent)) {
            let set = idx.iter().map(|&i| reads[i].0.clone()).collect();
            picked.extend(idx);
            picks.push((parent, Take::Pick(set, vec![])));
        }
    }
    let mut reads: Vec<(String, Take)> = reads.into_iter().enumerate().filter(|(i, _)| !picked.contains(i)).map(|(_, r)| r).collect();
    // Before the own-entry reads, which leave the container busy.
    let first_own = reads.iter().position(|(_, t)| matches!(t, Take::Own) ).unwrap_or(reads.len());
    reads.splice(first_own..first_own, picks);
    // A changed top-level directory's own entry streams its whole tree anyway (dockerd sends all of it even
    // when the reader stops early), so everything wanted from under it comes from that one read.
    if own_dirs {
        let tops: std::collections::HashSet<String> = reads.iter().filter(|(p, t)| matches!(t, Take::Own) && !p.contains('/')).map(|(p, _)| p.clone()).collect();
        let top_of = |p: &str| p.split('/').next().unwrap_or("").to_string();
        let mut groups: BTreeMap<String, (std::collections::HashSet<String>, Vec<String>)> = BTreeMap::new();
        reads.retain(|(p, t)| {
            let top = top_of(p);
            if !tops.contains(&top) {
                return true;
            }
            let g = groups.entry(top).or_default();
            match t {
                Take::Whole => g.1.push(p.clone()),
                Take::Own => {
                    g.0.insert(p.clone());
                }
                Take::Pick(set, whole) => {
                    g.0.extend(set.iter().cloned());
                    g.1.extend(whole.iter().cloned());
                }
            }
            false
        });
        reads.extend(groups.into_iter().map(|(top, (set, whole))| (top, Take::Pick(set, whole))));
    }
    let (tmp, mut b) = start_layer_as(out_dir, plain, target)?;
    // Whiteouts first: our own extract applies a layer's entries in order. A deleted path that has entries
    // again was replaced as a whole (overlay reports an opaque directory as deleted), so it hides the lower
    // directory's contents instead.
    for p in &gone {
        let under_p = format!("{p}/");
        let wh = if kinds.contains_key(p) || kinds.keys().any(|k| k.starts_with(&under_p)) {
            format!("{p}/.wh..wh..opq")
        } else {
            match p.rsplit_once('/') {
                Some((dir, base)) => format!("{dir}/.wh.{base}"),
                None => format!(".wh.{p}"),
            }
        };
        let mut hd = tar::Header::new_gnu();
        hd.set_mode(0o644);
        hd.set_size(0);
        b.append_data(&mut hd, wh, io::empty())?;
    }
    // One copy at a time, in path order (a directory before what is in it): dockerd holds the container's
    // lock for the whole of a copy, so a second one waits for the first to be read to its end.
    let norm = norm_path;
    let mut dirs = BTreeMap::new();
    let mut written = std::collections::HashSet::new();
    let ok = (|| -> Result<bool> {
        for (p, take) in &reads {
            let mut child = docker().args(["cp", &format!("{name}:/{p}"), "-"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
            // `docker cp` names entries from the copied path's base name.
            if trace {
                eprintln!("  trace {:>6}ms cp {p} ({}), {} paths changed", t0.elapsed().as_millis(), match take { Take::Whole => "whole".into(), Take::Own => "own".into(), Take::Pick(s, w) => format!("{} paths and {} trees of it", s.len(), w.len()) }, kinds.len());
            }
            let parent = p.rsplit_once('/').map(|(a, _)| format!("{a}/")).unwrap_or_default();
            let mut ar = tar::Archive::new(io::BufReader::with_capacity(1 << 20, child.stdout.take().unwrap()));
            for e in ar.entries()? {
                let mut e = e?;
                let rel = format!("{parent}{}", norm(&e.path()?));
                if mounts.iter().any(|m| rel != *m && under(&rel, m)) || matches!(take, Take::Pick(s, w) if !s.contains(&rel) && !w.iter().any(|w| rel == *w || under(&rel, w))) {
                    continue;
                }
                let src = e.header();
                let (kind, m) = (src.entry_type(), Meta { uid: src.uid()?, gid: src.gid()?, mode: src.mode()?, mtime: src.mtime()? });
                let mut hd = tar::Header::new_gnu();
                hd.set_uid(m.uid);
                hd.set_gid(m.gid);
                hd.set_mode(m.mode);
                hd.set_mtime(m.mtime);
                let xattrs: Vec<(String, Vec<u8>)> = e.pax_extensions()?.into_iter().flatten().flatten()
                    .filter_map(|x| Some((x.key().ok()?.to_string(), x.value_bytes().to_vec())))
                    .filter(|(k, _)| k.starts_with("SCHILY.xattr."))
                    .collect();
                if !xattrs.is_empty() {
                    b.append_pax_extensions(xattrs.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
                }
                match kind {
                    tar::EntryType::Directory => {
                        hd.set_entry_type(kind);
                        hd.set_size(0);
                        b.append_data(&mut hd, format!("{rel}/"), io::empty())?;
                        dirs.insert(rel.clone(), m);
                    }
                    tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse => {
                        hd.set_entry_type(tar::EntryType::Regular);
                        hd.set_size(e.size());
                        b.append_data(&mut hd, &rel, &mut e)?;
                    }
                    tar::EntryType::Symlink => {
                        let t = e.link_name()?.context("symlink without target")?.into_owned();
                        hd.set_entry_type(kind);
                        hd.set_size(0);
                        b.append_link(&mut hd, &rel, t)?;
                    }
                    tar::EntryType::Link => {
                        let t = format!("{parent}{}", norm(&e.link_name()?.context("hard link without target")?));
                        if !written.contains(&t) {
                            return Ok(false);
                        }
                        hd.set_entry_type(kind);
                        hd.set_size(0);
                        b.append_link(&mut hd, &rel, t)?;
                    }
                    _ => return Ok(false),
                }
                written.insert(rel);
                if matches!(take, Take::Own) {
                    break;
                }
            }
            drop(ar);
            let own = matches!(take, Take::Own);
            if own {
                let _ = child.kill();
            }
            let st = child.wait()?;
            ensure!(st.success() || own, "docker cp {name}:/{p} failed");
        }
        Ok(true)
    })();
    if !matches!(ok, Ok(true)) {
        let _ = fs::remove_file(&tmp);
        return ok.map(|_| None);
    }
    if trace {
        eprintln!("  trace {:>6}ms copies read", t0.elapsed().as_millis());
    }
    Ok(Some((finish_layer(b, tmp, out_dir)?, Arc::new(dirs))))
}

fn open_layer(path: &Path) -> Result<Box<dyn Read>> {
    let mut f = io::BufReader::with_capacity(1 << 20, File::open(path)?);
    Ok(match f.fill_buf()? {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::GzDecoder::new(f)),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Box::new(zstd::Decoder::with_buffer(f)?),
        _ => Box::new(f),
    })
}

fn wanted(rel: &str, prefixes: &[String]) -> bool {
    prefixes.is_empty() || prefixes.iter().any(|p| p.is_empty() || is_under(rel, p) || is_under(p, rel))
}

/// The entries of `layer` an extract for `prefixes` uses, as an uncompressed tar at `out`. Whiteouts and
/// symlinks always: a later path may resolve through them.
fn layer_subset(layer: &Path, prefixes: &[String], out: &Path) -> Result<()> {
    let mut targets = HashSet::new();
    loop {
        let tmp = out.with_extension(format!("tmp{}", uniq()));
        let mut b = tar::Builder::new(BufWriter::with_capacity(1 << 20, File::create(&tmp)?));
        let before = targets.len();
        for e in tar::Archive::new(open_layer(layer)?).entries()? {
            let mut e = e?;
            let raw = e.path()?.to_string_lossy().to_string();
            let rel = raw.split('/').filter(|c| !c.is_empty() && *c != ".").collect::<Vec<_>>().join("/");
            let wh = rel.rsplit('/').next().is_some_and(|n| n.starts_with(".wh."));
            if wh || e.header().entry_type().is_symlink() || wanted(&rel, prefixes) || targets.contains(&rel) {
                if e.header().entry_type() == tar::EntryType::Link {
                    let t = norm_path(&e.link_name()?.context("hard link without target")?);
                    if !wanted(&t, prefixes) { targets.insert(t); }
                }
                append_entry(&mut b, &mut e, &raw)?;
            }
        }
        b.into_inner()?.flush()?;
        // A kept hard link whose target is outside the prefixes (cargo links target/release/x to deps/x-<hash>)
        // needs the target too: one more pass with it kept.
        if targets.len() == before {
            fs::rename(&tmp, out)?;
            return Ok(());
        }
    }
}

/// How one `COPY --from` maps its single directory source `src` to `dest` (both normalized), for `copy_delta`.
struct CopyMap {
    src: String,
    dest: String,
    chown: Option<(u64, u64)>,
    chmod: Option<u32>,
    /// `dest` did not exist before the COPY, so all under it is the copy's and whiteouts there are safe.
    fresh: bool,
}

type RunLayer = (Option<Blob>, [f64; 3]);

fn run_layer(docker: &dyn Fn() -> Command, upper: Option<&Xfer>, name: &str, output: (&Path, Target), targets: &[String], own_dirs: bool, epoch: Option<u64>) -> Result<Option<(crate::layer::Layer, Dirs)>> {
    if let Some(x) = upper
        && let Some(l) = layer_from_upper(docker, x, &format!(".{name}"), output.clone(), targets, epoch.is_none(), epoch.unwrap_or_default())? {
        return Ok(Some(l));
    }
    layer_from_container(docker, name, output, targets, own_dirs, epoch.is_none())
}

enum Delta {
    /// The layer may change the copy in a way `copy_delta` does not follow.
    Unsafe,
    Untouched,
    Layer(crate::layer::Layer, Dirs),
}

/// What a source stage layer does to a `COPY --from` of `prefixes`, and with `map`, the same change as a
/// layer on top of the earlier copy.
fn copy_delta(layer: &Path, prefixes: &[String], map: Option<&CopyMap>, out_dir: &Path) -> Result<Delta> {
    let join = |a: &str, b: &str| if a.is_empty() { b.to_string() } else if b.is_empty() { a.to_string() } else { format!("{a}/{b}") };
    let mut out: Option<(PathBuf, LayerTar)> = None;
    let mut dirs = BTreeMap::new();
    for e in tar::Archive::new(read_layer(layer)?).entries()? {
        let mut e = e?;
        let r = norm_path(&e.path()?);
        let (dir, name) = r.rsplit_once('/').unwrap_or(("", r.as_str()));
        let wh = name.strip_prefix(".wh.");
        let opaque = wh == Some(".wh..opq");
        let target = match wh {
            Some(_) if opaque => dir.to_string(),
            Some(x) => join(dir, x),
            None => r.clone(),
        };
        let ty = e.header().entry_type();
        // A directory entry above a source keeps what is under it; anything else there moves the source.
        if prefixes.iter().any(|p| is_under(p, &target) && (p != &target || opaque)) {
            if wh.is_none() && ty.is_dir() {
                continue;
            }
            return Ok(Delta::Unsafe);
        }
        if !prefixes.iter().any(|p| is_under(&target, p)) {
            continue;
        }
        let Some(m) = map else { return Ok(Delta::Unsafe) };
        // The source directory's own entry: the destination keeps what it was given when first copied.
        if target == m.src && ty.is_dir() && wh.is_none() {
            continue;
        }
        if (target == m.src && !ty.is_dir()) || (wh.is_some() && !m.fresh) {
            return Ok(Delta::Unsafe);
        }
        let to = |t: &str| join(&m.dest, t[m.src.len()..].trim_start_matches('/'));
        let path = match wh {
            Some(_) => join(&to(dir), name),
            None => to(&r),
        };
        let (_, b) = match &mut out {
            Some(o) => o,
            None => out.insert(start_layer(out_dir)?),
        };
        let mut hd = tar::Header::new_gnu();
        hd.set_size(0);
        if wh.is_some() {
            hd.set_entry_type(tar::EntryType::Regular);
            hd.set_mode(0o644); hd.set_uid(0); hd.set_gid(0); hd.set_mtime(0);
            b.append_data(&mut hd, &path, io::empty())?;
            continue;
        }
        let src_hd = e.header().clone();
        let (uid, gid) = m.chown.unwrap_or((src_hd.uid()?, src_hd.gid()?));
        let meta = Meta { uid, gid, mode: m.chmod.unwrap_or(src_hd.mode()? & 0o7777), mtime: src_hd.mtime()? };
        hd.set_uid(meta.uid);
        hd.set_gid(meta.gid);
        hd.set_mode(meta.mode);
        hd.set_mtime(meta.mtime);
        match (wh, ty) {
            (None, tar::EntryType::Directory) => {
                hd.set_entry_type(tar::EntryType::Directory);
                b.append_data(&mut hd, format!("{path}/"), io::empty())?;
                dirs.insert(path, meta);
            }
            (None, tar::EntryType::Regular | tar::EntryType::Continuous) => {
                hd.set_entry_type(tar::EntryType::Regular);
                hd.set_size(e.size());
                b.append_data(&mut hd, &path, &mut e)?;
            }
            (None, tar::EntryType::Symlink) => {
                hd.set_entry_type(tar::EntryType::Symlink);
                let t = e.link_name()?.context("symlink without target")?.into_owned();
                b.append_link(&mut hd, &path, t)?;
            }
            (None, tar::EntryType::Link) => {
                let t = norm_path(&e.link_name()?.context("hard link without target")?);
                if !is_under(&t, &m.src) {
                    return Ok(Delta::Unsafe);
                }
                hd.set_entry_type(tar::EntryType::Link);
                b.append_link(&mut hd, &path, to(&t))?;
            }
            _ => return Ok(Delta::Unsafe),
        }
    }
    Ok(match out {
        Some((tmp, b)) => Delta::Layer(finish_layer(b, tmp, out_dir)?, Arc::new(dirs)),
        None => Delta::Untouched,
    })
}

/// What a COPY result entry is, as BuildKit's COPY cache checksum sees it: type, mode, owner, size, link
/// target and content, not mtime.
type Sig = (u8, u32, u64, u64, u64, Option<PathBuf>, Vec<u8>);

fn sig<R: Read>(e: &mut tar::Entry<R>) -> Result<Sig> {
    let hd = e.header().clone();
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 1 << 16]);
    loop {
        match e.read(&mut buf)? {
            0 => break,
            n => h.update(&buf[..n]),
        }
    }
    Ok((hd.entry_type().as_byte(), hd.mode()? & 0o7777, hd.uid()?, hd.gid()?, hd.size()?, hd.link_name()?.map(|l| l.into_owned()), h.finalize().to_vec()))
}

/// Whether every entry of `delta` is in the copy made of the `old` layers as it is (`Sig`). `uv sync` with
/// nothing to install still rewrites an empty `.venv/.lock`, which otherwise makes every step after a
/// `COPY --from` of the venv run again, where `docker build` finds them cached.
fn redundant(delta: &Path, old: &[PathBuf]) -> Result<bool> {
    let mut want = BTreeMap::new();
    for e in tar::Archive::new(open_layer(delta)?).entries()? {
        let mut e = e?;
        let p = norm_path(&e.path()?);
        if p.rsplit('/').next().is_some_and(|n| n.starts_with(".wh.")) || want.len() >= 10_000 {
            return Ok(false);
        }
        want.insert(p, sig(&mut e)?);
    }
    for l in old.iter().rev() {
        for e in tar::Archive::new(open_layer(l)?).entries()? {
            let mut e = e?;
            let p = norm_path(&e.path()?);
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p.as_str()));
            if let Some(n) = name.strip_prefix(".wh.") {
                let opaque = n == ".wh..opq";
                let target = if opaque { dir.to_string() } else { child(dir, n) };
                if !opaque && want.contains_key(&target) { return Ok(false); }
                let prefix = if target.is_empty() { target } else { format!("{target}/") };
                if want.range(prefix.clone()..).next().is_some_and(|(k, _)| k.starts_with(&prefix)) {
                    return Ok(false);
                }
            } else if let Some(w) = want.remove(&p) {
                if sig(&mut e)? != w { return Ok(false); }
                if want.is_empty() { return Ok(true); }
            }
        }
    }
    Ok(want.is_empty())
}

struct Tr(Instant, u128, usize);
impl Drop for Tr {
    fn drop(&mut self) {
        if std::env::var_os("IMGBUILD_TRACE").is_some() {
            eprintln!("  trace layer {}: subset {}ms, total {}ms", self.2, self.1, self.0.elapsed().as_millis());
        }
    }
}

/// A layer tar kept from an earlier build that is cut short. It was removed, so the next try makes it again.
#[derive(Debug)]
struct ShortTar(String);

impl std::fmt::Display for ShortTar {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ShortTar {}

/// The error for `src` ending early. A tar kept from an earlier build is removed so the next try makes it
/// again; one this extract made fails the build.
fn ended_early(src: &Path, reused: bool, e: anyhow::Error) -> anyhow::Error {
    let e = e.context(format!("{} is cut short", src.display()));
    match reused && fs::remove_file(src).is_ok() {
        true => ShortTar(format!("{e:#}")).into(),
        false => e,
    }
}

fn extract(dir: &Path, layers: &[PathBuf], prefixes: &[String]) -> Result<Files> {
    // Not endless: each ShortTar removed one existing file, and a tar made by this extract never is one.
    loop {
        match extract_once(dir, layers, prefixes) {
            Err(e) if e.is::<ShortTar>() => eprintln!("warning: {e}, making it again"),
            r => return r,
        }
    }
}

/// Keeps `t` as the node cache's `c` without rewriting a `c` that other builds on the node may be reading.
fn keep(t: &Path, c: &Path) -> io::Result<()> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fs::create_dir_all(c.parent().unwrap_or(Path::new("")))?;
    match fs::hard_link(t, c) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            let tmp = c.with_file_name(format!(".tmp-{}-{}", uniq(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            fs::copy(t, &tmp).and_then(|_| fs::rename(&tmp, c)).inspect_err(|_| {
                let _ = fs::remove_file(&tmp);
            })
        }
        _ => Ok(()),
    }
}

fn extract_once(dir: &Path, layers: &[PathBuf], prefixes: &[String]) -> Result<Files> {
    let tars = dir.with_extension("tars");
    let _ = fs::remove_dir_all(&tars);
    fs::create_dir_all(&tars)?;
    let mut files = Files::default();
    // A layer's subset for some prefixes is kept (a few libraries out of a base image, nothing out of a
    // node_modules layer): the next extract skips decompressing the whole layer.
    let subsets = node_cache("subsets").filter(|_| !prefixes.is_empty() && !prefixes.iter().any(String::is_empty));
    for (i, layer) in layers.iter().enumerate() {
        let t_layer = Instant::now();
        let cached = subsets.as_ref().map(|d| d.join(h(&["links", &layer.file_name().unwrap_or_default().to_string_lossy(), &prefixes.join("\0")])));
        let (src, reused) = match &cached {
            _ if plain_of(layer).exists() => (plain_of(layer), true),
            Some(c) if c.exists() => {
                touch(c);
                (c.clone(), true)
            }
            _ => {
                let t = tars.join(i.to_string());
                layer_subset(layer, prefixes, &t)?;
                if let Some(c) = &cached {
                    let _ = keep(&t, c);
                }
                (t, false)
            }
        };
        let src = Arc::new(src);
        let t_sub = t_layer.elapsed().as_millis();
        let _tr = Tr(t_layer, t_sub, i);
        let f = File::open(src.as_ref())?;
        let len = f.metadata()?.len();
        let small = len <= 32 << 20;
        let mut ar = tar::Archive::new(io::BufReader::with_capacity(if small { 1 << 20 } else { 512 }, f));
        let mut skipped = HashMap::new();
        let entries = if small { ar.entries()? } else { ar.entries_with_seek()? };
        let mut end = 0;
        for e in entries {
            let e = e.map_err(|e| ended_early(&src, reused, e.into()))?;
            end = end.max(e.raw_file_position() + e.size().next_multiple_of(512));
            let path = e.path()?;
            let raw = path.to_string_lossy();
            if raw.split('/').any(|c| c == "..") { continue; }
            let rel = norm_path(&path);
            if rel.is_empty() { continue; }
            let (parent, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
            let hd = e.header();
            let slice = || Kind::Slice(src.clone(), e.raw_file_position(), e.size());
            if !name.starts_with(".wh.") && !hd.entry_type().is_symlink() && !wanted(&rel, prefixes) {
                if matches!(hd.entry_type(), tar::EntryType::Regular | tar::EntryType::Continuous) {
                    skipped.insert(rel, slice());
                }
                continue;
            }
            let dir = Tree::Image(&files).resolve(parent, true)?;
            if name == ".wh..wh..opq" {
                files.clear_children(&dir);
                continue;
            }
            if let Some(n) = name.strip_prefix(".wh.") {
                files.remove(&dir, n);
                continue;
            }
            let meta = Meta { uid: hd.uid()?, gid: hd.gid()?, mode: hd.mode()?, mtime: hd.mtime()? };
            let kind = match hd.entry_type() {
                tar::EntryType::Directory => Kind::Dir,
                tar::EntryType::Regular | tar::EntryType::Continuous => slice(),
                tar::EntryType::Symlink => Kind::Link(e.link_name()?.context("symlink without target")?.into_owned()),
                tar::EntryType::Link => {
                    let target = e.link_name()?.context("hardlink without target")?;
                    let resolved = Tree::Image(&files).resolve(&target.to_string_lossy(), false)?;
                    match files.at.get(&resolved).map(|(k, _)| k).or_else(|| skipped.get(&norm_path(&target))) {
                        Some(k @ (Kind::Slice(..) | Kind::Link(_))) => k.clone(),
                        _ => continue,
                    }
                }
                _ => continue,
            };
            files.put(child(&dir, name), kind, meta);
        }
        // A whole tar has a zero block after its last entry: without one, the listing stopped where the file did.
        if len < end + 512 {
            return Err(ended_early(&src, reused, anyhow::anyhow!("{len} bytes, its entries end at {end}")));
        }
    }
    Ok(files)
}

type StatKey = (u64, u64, i128, i128, u32);

fn stat_key(m: &fs::Metadata) -> StatKey {
    use std::os::unix::fs::MetadataExt;
    (m.len(), m.ino(), m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128, m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128, m.mode())
}

/// Context file digests and directory listings by absolute path, checked against size, inode, mtime,
/// ctime and mode: a hot build stats the context instead of reading it, as git and BuildKit do. Kept
/// across builds in the node cache. A directory's mtime changes when an entry is added, removed or renamed.
#[derive(Default)]
struct Ctx {
    sums: HashMap<PathBuf, (StatKey, [u8; 32])>,
    dirs: HashMap<PathBuf, (StatKey, Vec<String>)>,
    dirty: bool,
}

static CTX: std::sync::LazyLock<Mutex<Ctx>> = std::sync::LazyLock::new(|| {
    let mut c = Ctx::default();
    for l in node_cache("context-stat").and_then(|f| fs::read_to_string(f).ok()).unwrap_or_default().lines() {
        let f: Vec<&str> = l.splitn(8, ' ').collect();
        let [t, v, a, b, cc, e, g, p] = f[..] else { continue };
        let (Ok(a), Ok(b), Ok(cc), Ok(e), Ok(g)) = (a.parse(), b.parse(), cc.parse(), e.parse(), g.parse()) else { continue };
        let k = (a, b, cc, e, g);
        match t {
            "f" => {
                if let Some(d) = hex::decode(v).ok().and_then(|d| <[u8; 32]>::try_from(d).ok()) {
                    c.sums.insert(PathBuf::from(p), (k, d));
                }
            }
            "d" => {
                c.dirs.insert(PathBuf::from(p), (k, v.split('/').filter(|n| !n.is_empty()).map(String::from).collect()));
            }
            _ => {}
        }
    }
    Mutex::new(c)
});

/// Only what last changed clearly in the past is remembered: something changed again within the clock's
/// resolution after being read could keep its stat ("racily clean", as git calls it). Linux ticks file
/// times at ~4 ms, and mtime can be set back, so the ctime decides too.
fn settled(m: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    now - m.ctime() >= 2 && now - m.mtime() >= 2
}

fn context_digest(p: &Path) -> Result<[u8; 32]> {
    let m = fs::symlink_metadata(p)?;
    if m.file_type().is_symlink() {
        return file_digest(p);
    }
    let p = std::path::absolute(p)?;
    let k = stat_key(&m);
    if let Some((k0, d)) = CTX.lock().unwrap().sums.get(&p)
        && *k0 == k {
            return Ok(*d);
        }
    let d = file_digest(&p)?;
    if settled(&m) {
        let mut g = CTX.lock().unwrap();
        g.sums.insert(p, (k, d));
        g.dirty = true;
    }
    Ok(d)
}

/// The names in context directory `d` (readdir costs ~75 µs a directory on macOS).
fn list_dir(d: &Path) -> Result<Vec<String>> {
    let m = fs::symlink_metadata(d)?;
    let d = std::path::absolute(d)?;
    let k = stat_key(&m);
    if let Some((k0, v)) = CTX.lock().unwrap().dirs.get(&d)
        && *k0 == k {
            return Ok(v.clone());
        }
    let v = fs::read_dir(&d)?.map(|e| e.map(|e| e.file_name().to_string_lossy().to_string())).collect::<io::Result<Vec<_>>>()?;
    if settled(&m) && !v.iter().any(|n| n.contains(['\n', ' '])) {
        let mut g = CTX.lock().unwrap();
        g.dirs.insert(d, (k, v.clone()));
        g.dirty = true;
    }
    Ok(v)
}

/// Writes `CTX` back when this run added to it.
fn save_ctx() {
    let Some(f) = node_cache("context-stat") else { return };
    let Some(ctx) = std::sync::LazyLock::get(&CTX) else { return };
    let mut g = ctx.lock().unwrap();
    if !g.dirty {
        return;
    }
    // ponytail: entries of deleted paths stay; the file is started over past 1M entries.
    if g.sums.len() + g.dirs.len() > 1_000_000 {
        g.sums.clear();
        g.dirs.clear();
    }
    let mut out = String::new();
    let line = |out: &mut String, t: &str, v: &str, (a, b, c, e, h): &StatKey, p: &Path| {
        if let Some(p) = p.to_str().filter(|p| !p.contains('\n')) {
            out.push_str(&format!("{t} {v} {a} {b} {c} {e} {h} {p}\n"));
        }
    };
    for (p, (k, d)) in &g.sums {
        line(&mut out, "f", &hex::encode(d), k, p);
    }
    for (p, (k, names)) in &g.dirs {
        line(&mut out, "d", &format!("/{}", names.join("/")), k, p);
    }
    let tmp = f.with_extension(format!("tmp{}", uniq()));
    if fs::create_dir_all(f.parent().unwrap()).and_then(|_| fs::write(&tmp, out)).and_then(|_| fs::rename(&tmp, &f)).is_err() {
        let _ = fs::remove_file(&tmp);
    }
    g.dirty = false;
}

/// Content key of context sources: names, modes and file contents, hashed in parallel.
fn context_key(tree: Tree<'_>, sources: &[String]) -> Result<String> {
    let files = tree.copy_entries(sources, "/k/", None, None)?;
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut sums = vec![[0u8; 32]; files.len()];
    let chunk = files.len().div_ceil(n).max(1);
    std::thread::scope(|sc| -> Result<()> {
        let hs: Vec<_> = files.chunks(chunk).zip(sums.chunks_mut(chunk)).map(|(f, o)| {
            sc.spawn(move || -> Result<()> {
                for (i, e) in f.iter().enumerate() {
                    o[i] = match &e.kind {
                        Kind::File(p) => context_digest(p)?,
                        Kind::Data(data) => Sha256::new_with_prefix(if e.meta.mode & 0o111 != 0 { b"x" } else { b"f" }).chain_update(data).finalize().into(),
                        Kind::Slice(..) => unreachable!("a build context has no image layers"),
                        Kind::Link(t) => Sha256::digest(t.to_string_lossy().as_bytes()).into(),
                        Kind::Dir => [0; 32],
                    };
                }
                Ok(())
            })
        }).collect();
        for h in hs {
            h.join().map_err(|_| anyhow::anyhow!("hash thread panicked"))??;
        }
        Ok(())
    })?;
    let mut d = Sha256::new();
    for (e, s) in files.iter().zip(&sums) {
        d.update(format!("{}\0{:o}\0{}\0{}\0", e.path, e.meta.mode, e.meta.uid, e.meta.gid));
        d.update(s);
    }
    Ok(hex::encode(d.finalize()))
}

#[derive(Clone)]
struct Blob {
    slot: Option<usize>,
    digest: String,
    diff_id: String,
    size: u64,
    media_type: String,
    host: String,
    repo: String,
    local: Option<PathBuf>,
    shared_copy: bool,
    upload: Option<Arc<Mutex<Option<crate::registry::Upload>>>>,
    /// directories in the layer, when known without reading it
    dirs: Option<Dirs>,
}

type Dirs = Arc<BTreeMap<String, Meta>>;

fn dirs_of(entries: &[Entry]) -> Dirs {
    Arc::new(entries.iter().filter(|e| matches!(e.kind, Kind::Dir)).map(|e| (e.path.clone(), e.meta)).collect())
}

fn dirs_json(d: &Dirs) -> String {
    serde_json::to_string(&d.iter().map(|(k, m)| (k.clone(), [m.uid, m.gid, m.mode as u64, m.mtime])).collect::<BTreeMap<_, _>>()).unwrap()
}

fn dirs_from(layer: &Value) -> Option<Dirs> {
    let m: BTreeMap<String, [u64; 4]> = serde_json::from_str(layer["annotations"]["imgbuild.dirs"].as_str()?).ok()?;
    Some(Arc::new(m.into_iter().map(|(k, [uid, gid, mode, mtime])| (k, Meta { uid, gid, mode: mode as u32, mtime })).collect()))
}

/// Directories of a layer file, read from its tar headers.
fn scan_dirs(path: &Path) -> Result<BTreeMap<String, Meta>> {
    let mut out = BTreeMap::new();
    for e in tar::Archive::new(open_layer(path)?).entries()? {
        let e = e?;
        let h = e.header();
        if h.entry_type().is_dir() {
            let p = e.path()?.to_string_lossy().split('/').filter(|c| !c.is_empty() && *c != ".").collect::<Vec<_>>().join("/");
            if !p.is_empty() {
                out.insert(p, Meta { uid: h.uid()?, gid: h.gid()?, mode: h.mode()?, mtime: h.mtime()? });
            }
        }
    }
    Ok(out)
}

#[derive(Clone)]
struct State {
    layers: Vec<Blob>,
    cfg: Value,
    key: String,
}

#[derive(PartialEq, Eq, Hash)]
enum Src {
    Context,
    Stage(usize),
    Image(String),
}

enum Op {
    Config,
    /// `chown`: user and group as written (numeric ids or names); an empty group means the uid
    Copy { src: Src, sources: Vec<String>, dest: String, chown: Option<(String, String)>, chmod: Option<u32> },
    Run { argv: Vec<String>, env: Vec<String>, mounts: Vec<(String, String)>, secrets: Vec<(String, String)>, network: Option<String> },
}

struct Step {
    /// key of the state after this step from the inputs alone (a `COPY --from` stands for its source's
    /// input key, not the copied content); published next to the content key so an unchanged build is
    /// found in one lookup
    ikey: String,
    text: String,
    /// content key of what a context COPY reads
    extra: String,
    cfg: Value,
    op: Op,
}

enum Base {
    Scratch,
    Image(State),
    Stage(usize),
}

struct Plan {
    name: String,
    platform: String,
    base: Base,
    /// config before the first step
    init_cfg: Value,
    steps: Vec<Step>,
    cfg: Value,
    ikey: String,
}

type Memo<T> = Mutex<HashMap<String, Arc<OnceCell<T>>>>;

async fn lock_run(dir: &Path, key: &str, label: &str) -> Result<File> {
    fs::create_dir_all(dir)?;
    // Waiters must lock the same inode. Older builders unlink their unprefixed markers.
    let file = File::options().write(true).create(true).truncate(false).open(dir.join(format!("run-{key}")))?;
    let mut waiting = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                if !waiting {
                    eprintln!("{label}: another build on this machine runs the same step, waiting for it");
                    waiting = true;
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn cell<T>(m: &Memo<T>, k: String) -> Arc<OnceCell<T>> {
    m.lock().unwrap().entry(k).or_default().clone()
}

struct B {
    o: Opts,
    globals: Vec<Instr>,
    stages: Vec<Stage>,
    context: Files,
    args: BTreeMap<String, String>,
    host: String,
    cache: Ref,
    cache_scope: Option<String>,
    readonly_volumes: Vec<String>,
    regs: Mutex<HashMap<String, Reg>>,
    plans: Memo<Arc<Plan>>,
    states: Memo<std::result::Result<State, String>>,
    images: Memo<State>,
    tops: Memo<(Bytes, String, String)>,
    published: Memo<String>,
    rootfs: Memo<Arc<Files>>,
    uploads: Memo<std::result::Result<(), String>>,
    coordinator: Option<crate::coalesce::Coordinator>,
    live: Option<crate::live::Live>,
    early_run: Option<Arc<tokio::sync::Semaphore>>,
    warm_platforms: Option<Mutex<HashMap<String, (usize, usize)>>>,
    armed: Mutex<BTreeMap<usize, GrowingLayer>>,
    previous: Arc<Mutex<Option<DirectLayer>>>,
    standalone_warmup_slots: Vec<usize>,
    dest: Ref,
    target: usize,
    dirs: Memo<Dirs>,
    blobs: Memo<PathBuf>,
    docker: OnceCell<()>,
    binfmt: Memo<()>,
    t0: Instant,
}

fn image_bytes(cfg: &Value, layers: &[Blob], key: Option<&str>, inline: bool) -> (Bytes, String, Bytes) {
    let layers = layers.iter().map(|l| {
        let mut d = json!({"mediaType": oci_layer_type(&l.media_type), "digest": l.digest, "size": l.size});
        if key.is_some() {
            d["annotations"] = json!({"imgbuild.diff_id": l.diff_id});
            if let Some(dirs) = &l.dirs { d["annotations"]["imgbuild.dirs"] = json!(dirs_json(dirs)); }
        } else if inline && let Some(slot) = l.slot {
            d["annotations"] = json!({"imgbuild.slot": slot.to_string()});
        }
        d
    }).collect();
    oci_manifest(cfg, layers, key, inline)
}

fn local_blob(l: crate::layer::Layer, dirs: Dirs) -> Blob {
    Blob { slot: l.slot, shared_copy: false, digest: l.digest, diff_id: l.diff_id, size: l.size, media_type: "application/vnd.oci.image.layer.v1.tar+zstd".into(), host: String::new(), repo: String::new(), local: Some(l.path), upload: l.upload.map(|u| Arc::new(Mutex::new(Some(u)))), dirs: Some(dirs) }
}

fn remote_layers(source: &Ref, manifest: &Value, ids: &[Value]) -> Result<Vec<Blob>> {
    let layers = manifest["layers"].as_array().context("layers")?;
    ensure!(layers.len() == ids.len(), "image layer count does not match diff_ids");
    layers.iter().zip(ids).map(|(l, id)| Ok(Blob {
        slot: None,
        digest: l["digest"].as_str().context("layer digest")?.into(),
        diff_id: id.as_str().context("layer diff_id")?.into(),
        size: l["size"].as_u64().unwrap_or(0),
        media_type: oci_layer_type(l["mediaType"].as_str().unwrap_or_default()),
        host: source.host.clone(), repo: source.repo.clone(), local: None, shared_copy: false, upload: None, dirs: dirs_from(l),
    })).collect()
}
/// The literal leading directories of a source path, before any glob.
fn prefix(s: &str) -> String {
    s.split('/').filter(|c| !c.is_empty() && *c != ".").take_while(|c| !is_glob(c)).collect::<Vec<_>>().join("/")
}

fn with_diff_ids(cfg: &Value, layers: &[Blob]) -> Value {
    let mut c = cfg.clone();
    c["rootfs"] = json!({"type": "layers", "diff_ids": layers.iter().map(|l| l.diff_id.clone()).collect::<Vec<_>>()});
    c
}

fn sh(cmd: &mut Command) -> Result<String> {
    let out = cmd.stderr(Stdio::inherit()).output().with_context(|| format!("{cmd:?}"))?;
    ensure!(out.status.success(), "{cmd:?} failed: {}", out.status);
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

impl B {
    fn context(&self) -> Tree<'_> {
        if self.o.context == Path::new("-") { Tree::Image(&self.context) }
        else { Tree::Context(&self.o.context, &self.context.ignore) }
    }
    fn log(&self, msg: impl AsRef<str>) {
        eprintln!("[{:>6.2}s] {}", self.t0.elapsed().as_secs_f64(), msg.as_ref());
    }

    fn reg(&self, host: &str) -> Reg {
        self.regs.lock().unwrap().entry(host.to_string()).or_insert_with(|| Reg::new(host)).clone()
    }

    // Without a node cache, record_bg publishes to the cache repo first; the destination mounts from it.
    fn upload_repo(&self) -> &Ref {
        if node_cache("steps").is_some() { &self.dest } else { &self.cache }
    }

    fn direct_dir(&self) -> Option<PathBuf> {
        if !self.live.as_ref()?.copy_layers && matches!(std::env::var("IMGBUILD_DIRECT_LAYERS").as_deref(), Ok("1" | "child" | "coordinated")) {
            node_cache("direct")
        } else { None }
    }

    fn direct_child(&self) -> bool {
        self.o.platforms.len() == 1 && self.direct_dir().is_some() && matches!(std::env::var("IMGBUILD_DIRECT_LAYERS").as_deref(), Ok("child" | "coordinated"))
    }

    fn warm_tag(&self, platform: &str, slot: usize) -> Option<String> {
        let tag = format!("{}-ocean-warm-{}-{slot}", self.dest.reference, arch_of(platform));
        (tag.len() <= 128).then_some(tag)
    }

    fn arm_next(&self, completed: usize) {
        let [platform] = self.o.platforms.as_slice() else { return };
        if self.warm_platforms.is_none() || std::env::var("IMGBUILD_DIRECT_LAYERS").as_deref() != Ok("coordinated") { return; }
        let Some(dir) = self.direct_dir() else { return };
        let mut armed = self.armed.lock().unwrap();
        armed.retain(|&slot, _| slot > completed);
        for slot in completed + 1..=(completed + 2).min(32) {
            if armed.contains_key(&slot) { continue; }
            let Some(tag) = self.warm_tag(platform, slot) else { break };
            let mut layer = GrowingLayer::new(&dir, &self.dest.repo, &tag);
            layer.previous = Some(self.previous.clone());
            if layer.arm(slot).is_some() { armed.insert(slot, layer); }
        }
    }

    fn growing_layer(&self) -> Option<Arc<GrowingLayer>> {
        let [platform] = self.o.platforms.as_slice() else { return None };
        let platforms = self.warm_platforms.as_ref()?;
        let dir = self.direct_dir()?;
        let slot = platforms.lock().unwrap().get(platform).map_or(1, |(slot, _)| slot + 1);
        if slot > 32 { return None; }
        if std::env::var("IMGBUILD_DIRECT_LAYERS").as_deref() == Ok("coordinated") {
            return self.armed.lock().unwrap().remove(&slot).map(Arc::new);
        }
        let tag = self.warm_tag(platform, slot)?;
        Some(Arc::new(GrowingLayer::new(&dir, &self.dest.repo, &tag)))
    }

    fn pipeline(&self, final_stage: bool) -> (Target, Option<Arc<GrowingLayer>>) {
        if !final_stage { return (Target::default(), None); }
        let growing = self.growing_layer();
        let target = Target { upload: self.upload_target(), growing: growing.as_ref().map(Arc::downgrade) };
        (target, growing)
    }

    fn upload_target(&self) -> Option<(Reg, String, bool)> {
        let stream = match std::env::var("IMGBUILD_PIPELINE_UPLOAD").as_deref() {
            Ok("stream" | "prefix") => true,
            Ok("1") if self.live.as_ref().is_none_or(|live| live.copy_layers) => false,
            _ => return None,
        };
        let r = self.upload_repo();
        Some((self.reg(&r.host), r.repo.clone(), stream))
    }

    fn platform_vars(&self, tp: &str) -> BTreeMap<String, String> {
        let (tos, tarch) = tp.split_once('/').unwrap_or(("linux", tp));
        let (bos, barch) = self.host.split_once('/').unwrap();
        [("TARGETPLATFORM", tp), ("TARGETOS", tos), ("TARGETARCH", tarch), ("TARGETVARIANT", ""),
         ("BUILDPLATFORM", self.host.as_str()), ("BUILDOS", bos), ("BUILDARCH", barch), ("BUILDVARIANT", "")]
            .into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn global_vars(&self, tp: &str) -> BTreeMap<String, String> {
        let mut v = self.platform_vars(tp);
        for ins in &self.globals {
            for w in dockerfile::words(&ins.rest) {
                let (k, d) = w.split_once('=').map(|(k, d)| (k.to_string(), Some(d.to_string()))).unwrap_or((w.clone(), None));
                let val = self.args.get(&k).cloned().or(d.map(|d| expand(&d, &v))).unwrap_or_default();
                v.insert(k, val);
            }
        }
        v
    }

    /// A registry image for one platform: its layers stay where they are until something needs them.
    async fn image(self: &Arc<Self>, r: &str, platform: &str) -> Result<State> {
        let c = cell(&self.images, format!("{r}|{platform}"));
        c.get_or_try_init(|| async {
            let rf = Ref::parse(r)?;
            let reg = self.reg(&rf.host);
            let top = cell(&self.tops, r.to_string());
            let _s = crate::prof::span("image", || format!("{r} {platform}"));
            let top = top.get_or_try_init(|| async {
                // An image another job is still building (e.g. the assets image of the other CPU's job): the
                // stages that do not need it go on meanwhile.
                let wait = std::env::var("IMGBUILD_WAIT_FOR_IMAGES").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                let t = Instant::now();
                if wait > 0 && !reg.manifest_exists(&rf.repo, &rf.reference).await? {
                    eprintln!("waiting up to {wait}s for {r}");
                    while !reg.manifest_exists(&rf.repo, &rf.reference).await? {
                        ensure!(t.elapsed().as_secs() < wait, "{r} did not appear within {wait}s");
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                    eprintln!("{r} appeared after {:.0}s", t.elapsed().as_secs_f64());
                }
                reg.manifest(&rf.repo, &rf.reference).await
            }).await?.clone();
            let (m, cfg, digest) = reg.platform(&rf.repo, platform, top).await?;
            let diff_ids = cfg["rootfs"]["diff_ids"].as_array().context("diff_ids")?;
            let layers = remote_layers(&rf, &m, diff_ids)?;
            Ok::<_, anyhow::Error>(State { layers, cfg, key: h(&[FORMAT, "image", &digest]) })
        }).await.cloned()
    }

    fn plan<'a>(self: &'a Arc<Self>, idx: usize, tp: &'a str) -> BoxFuture<'a, Result<Arc<Plan>>> {
        async move {
            let c = cell(&self.plans, format!("{idx}|{tp}"));
            c.get_or_try_init(|| self.make_plan(idx, tp)).await.cloned()
        }.boxed()
    }

    async fn make_plan(self: &Arc<Self>, idx: usize, tp: &str) -> Result<Arc<Plan>> {
        let st = &self.stages[idx];
        let name = st.name.clone().unwrap_or_else(|| format!("stage {idx}"));
        let gvars = self.global_vars(tp);
        let sp = st.platform.as_deref().map(|p| expand(p, &gvars)).unwrap_or_else(|| tp.to_string());
        let from = expand(&st.from, &gvars);
        let (base, mut cfg, mut ikey) = if from == "scratch" {
            let (os, arch) = sp.split_once('/').unwrap_or(("linux", &sp));
            (Base::Scratch, json!({"architecture": arch, "os": os, "config": {}, "rootfs": {"type": "layers", "diff_ids": []}, "history": []}), h(&[FORMAT, "scratch", &sp]))
        } else if let Some(j) = dockerfile::find_stage(&self.stages, &from).filter(|&j| j < idx) {
            let p = self.plan(j, tp).await?;
            (Base::Stage(j), p.cfg.clone(), p.ikey.clone())
        } else {
            let s = self.image(&from, &sp).await?;
            let (c, k) = (s.cfg.clone(), s.key.clone());
            (Base::Image(s), c, k)
        };
        if !matches!(base, Base::Stage(_)) {
            ikey = scoped_key(self.cache_scope.as_deref(), ikey);
        }
        if !cfg["config"].is_object() {
            cfg["config"] = json!({});
        }
        if !cfg["history"].is_array() {
            cfg["history"] = json!([]);
        }
        let init_cfg = cfg.clone();
        let created = crate::rfc3339(self.o.epoch);
        let pvars = self.platform_vars(tp);
        let mut args: BTreeMap<String, String> = BTreeMap::new();
        let mut shell = vec!["/bin/sh".to_string(), "-c".to_string()];
        let mut cmd_set = false;
        let mut steps = vec![];
        for ins in &st.instrs {
            let env: Vec<String> = cfg["config"]["Env"].as_array().map(|a| a.iter().filter_map(|e| e.as_str().map(String::from)).collect()).unwrap_or_default();
            let mut vars = args.clone();
            for e in &env {
                if let Some((k, v)) = e.split_once('=') {
                    vars.insert(k.into(), v.into());
                }
            }
            let x = |s: &str| expand(s, &vars);
            let o = &mut cfg["config"];
            let mut extra = String::new();
            let mut text = format!("{} {}", ins.cmd, ins.rest);
            let op = match ins.cmd.as_str() {
                "ARG" => {
                    let mut parts = vec![];
                    for w in dockerfile::words(&ins.rest) {
                        let (k, d) = w.split_once('=').map(|(k, d)| (k.to_string(), Some(d.to_string()))).unwrap_or((w.clone(), None));
                        let v = self.args.get(&k).cloned()
                            .or_else(|| pvars.get(&k).filter(|_| d.is_none()).cloned())
                            .or_else(|| d.is_none().then(|| gvars.get(&k).cloned()).flatten())
                            .or(d.map(|d| x(&d)))
                            .unwrap_or_default();
                        parts.push(format!("{k}={v}"));
                        args.insert(k, v);
                    }
                    text = format!("ARG {}", parts.join(" "));
                    Op::Config
                }
                "ENV" => {
                    let w = dockerfile::words(&ins.rest);
                    let pairs: Vec<(String, String)> = if w.iter().all(|p| p.contains('=')) {
                        w.iter().map(|p| { let (k, v) = p.split_once('=').unwrap(); (k.to_string(), x(v)) }).collect()
                    } else {
                        let (k, v) = ins.rest.split_once(char::is_whitespace).context("ENV needs a value")?;
                        vec![(k.to_string(), x(v.trim()))]
                    };
                    let mut env = env;
                    for (k, v) in &pairs {
                        env.retain(|e| e.split('=').next() != Some(k));
                        env.push(format!("{k}={v}"));
                    }
                    o["Env"] = json!(env);
                    text = format!("ENV {}", pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "));
                    Op::Config
                }
                "WORKDIR" => {
                    let w = dockerfile::join_abs(o["WorkingDir"].as_str().filter(|s| !s.is_empty()), &x(&ins.rest));
                    o["WorkingDir"] = json!(w);
                    text = format!("WORKDIR {w}");
                    Op::Config
                }
                "USER" => {
                    o["User"] = json!(x(&ins.rest));
                    Op::Config
                }
                "LABEL" => {
                    for w in dockerfile::words(&x(&ins.rest)) {
                        let (k, v) = w.split_once('=').with_context(|| format!("LABEL {w}"))?;
                        o["Labels"][k] = json!(v);
                    }
                    Op::Config
                }
                "EXPOSE" => {
                    for p in dockerfile::words(&x(&ins.rest)) {
                        let p = if p.contains('/') { p } else { format!("{p}/tcp") };
                        o["ExposedPorts"][p] = json!({});
                    }
                    Op::Config
                }
                "CMD" | "ENTRYPOINT" => {
                    let v = dockerfile::json_list(&ins.rest).unwrap_or_else(|| [shell.clone(), vec![ins.rest.clone()]].concat());
                    if ins.cmd == "CMD" {
                        o["Cmd"] = json!(v);
                        cmd_set = true;
                    } else {
                        o["Entrypoint"] = json!(v);
                        if !cmd_set {
                            o["Cmd"] = Value::Null;
                        }
                    }
                    Op::Config
                }
                "SHELL" => {
                    shell = dockerfile::json_list(&ins.rest).context("SHELL must be a JSON list")?;
                    o["Shell"] = json!(shell);
                    Op::Config
                }
                "STOPSIGNAL" => {
                    o["StopSignal"] = json!(x(&ins.rest));
                    Op::Config
                }
                "VOLUME" => {
                    for v in dockerfile::json_list(&ins.rest).unwrap_or_else(|| dockerfile::words(&x(&ins.rest))) {
                        o["Volumes"][v] = json!({});
                    }
                    Op::Config
                }
                "HEALTHCHECK" if ins.rest.trim().eq_ignore_ascii_case("NONE") => {
                    o["Healthcheck"] = json!({"Test": ["NONE"]});
                    Op::Config
                }
                "MAINTAINER" => Op::Config,
                "COPY" | "ADD" => {
                    let (flags, mut list) = match dockerfile::json_list(&ins.rest) {
                        Some(l) => (vec![], l),
                        None => dockerfile::copy_flags(&ins.rest),
                    };
                    list = list.iter().map(|a| x(a)).collect();
                    let (mut from, mut chown, mut chmod) = (None, None, None);
                    for (k, v) in flags {
                        match k.as_str() {
                            "from" => from = Some(x(&v)),
                            "chown" => {
                                let v = x(&v);
                                let numeric = |s: &str| s.parse::<u64>().is_ok();
                                let (u, g) = v.split_once(':').unwrap_or((&v, if numeric(&v) { &v } else { "" }));
                                chown = Some((u.to_string(), g.to_string()));
                            }
                            "chmod" => chmod = Some(u32::from_str_radix(&v, 8).with_context(|| format!("--chmod={v}"))?),
                            "link" => {}
                            _ => bail!("{} --{k} is not supported", ins.cmd),
                        }
                    }
                    ensure!(list.len() >= 2, "{} needs a source and a destination", ins.cmd);
                    let raw_dest = list.pop().unwrap();
                    // As BuildKit: `.`, `x/` and `x/.` name a directory; the path is cleaned (`/app/.` is `/app`).
                    let mut dest = format!("/{}", norm_path(Path::new(&dockerfile::join_abs(o["WorkingDir"].as_str().filter(|s| !s.is_empty()), &raw_dest))));
                    if (raw_dest == "." || raw_dest.ends_with('/') || raw_dest.ends_with("/.")) && !dest.ends_with('/') {
                        dest.push('/');
                    }
                    let src = match &from {
                        None => Src::Context,
                        Some(f) => match dockerfile::find_stage(&self.stages, f).filter(|&j| j < idx) {
                            Some(j) => Src::Stage(j),
                            None => Src::Image(f.clone()),
                        },
                    };
                    if ins.cmd == "ADD" {
                        for s in &list {
                            ensure!(!s.contains("://"), "ADD {s}: URLs are not supported");
                            let archive = [".tar", ".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar.zst"].iter().any(|e| s.ends_with(e));
                            ensure!(!(archive && matches!(src, Src::Context)), "ADD {s}: archive extraction is not supported");
                        }
                    }
                    if let Src::Context = src {
                        let t = Instant::now();
                        extra = tokio::task::block_in_place(|| context_key(self.context(), &list))?;
                        if std::env::var_os("IMGBUILD_TRACE").is_some() {
                            eprintln!("  trace context {list:?}: {:.1}ms", t.elapsed().as_secs_f64() * 1e3);
                        }
                    }
                    let flags = [from.as_ref().map(|f| format!("--from={f} ")), chown.as_ref().map(|(u, g)| if g.is_empty() { format!("--chown={u} ") } else { format!("--chown={u}:{g} ") }), chmod.map(|m| format!("--chmod={m:o} "))];
                    text = format!("{} {}{} {}", ins.cmd, flags.into_iter().flatten().collect::<String>(), list.join(" "), dest);
                    Op::Copy { src, sources: list, dest, chown, chmod }
                }
                "RUN" => {
                    let mut rest = ins.rest.trim_start();
                    let (mut mounts, mut secrets, mut network) = (vec![], vec![], None);
                    while let Some(r) = rest.strip_prefix("--") {
                        let (flag, tail) = r.split_once(char::is_whitespace).unwrap_or((r, ""));
                        rest = tail.trim_start();
                        match flag.split_once('=') {
                            Some(("mount", spec)) => {
                                let kv: BTreeMap<&str, &str> = spec.split(',').filter_map(|p| p.split_once('=')).collect();
                                if kv.get("type") == Some(&"secret") {
                                    // The value is in the environment as IMGBUILD_SECRET_<id>, and only in this RUN's container:
                                    // it is in no cache key, layer or image config.
                                    let (id, var) = (kv.get("id").context("secret mount needs an id")?, kv.get("env").with_context(|| format!("RUN --mount={spec}: only env= secrets are supported"))?);
                                    secrets.push((format!("IMGBUILD_SECRET_{id}"), var.to_string()));
                                    continue;
                                }
                                ensure!(kv.get("type") == Some(&"cache"), "RUN --mount={spec}: only type=cache and type=secret are supported");
                                let target = kv.get("target").or(kv.get("dst")).or(kv.get("destination")).context("cache mount needs a target")?;
                                let id = kv.get("id").copied().unwrap_or(target);
                                // One volume for every platform, as in BuildKit: what a cache holds that does not depend on
                                // the CPU (downloads, wheels built from source) is then made once, by the native run.
                                mounts.push((cache_volume(self.cache_scope.as_deref(), id), target.to_string()));
                            }
                            Some(("network", n)) => network = Some(n.to_string()),
                            _ => bail!("RUN --{flag} is not supported"),
                        }
                    }
                    ensure!(!rest.starts_with("<<"), "RUN heredocs are not supported");
                    let argv = dockerfile::json_list(rest).unwrap_or_else(|| [shell.clone(), vec![rest.to_string()]].concat());
                    let names: Vec<&str> = env.iter().filter_map(|e| e.split('=').next()).collect();
                    let env = args.iter().filter(|(k, _)| !names.contains(&k.as_str())).map(|(k, v)| format!("{k}={v}")).collect();
                    Op::Run { argv, env, mounts, secrets, network }
                }
                other => bail!("{other} is not supported (stage {name})"),
            };
            cfg["history"].as_array_mut().unwrap().push(json!({"created": created, "created_by": text, "comment": "imgbuild", "empty_layer": matches!(op, Op::Config)}));
            let input = match &op {
                Op::Copy { src: Src::Stage(j), .. } => self.plan(*j, tp).await?.ikey.clone(),
                Op::Copy { src: Src::Image(r), .. } => self.image(r, tp).await?.key,
                _ => extra.clone(),
            };
            ikey = h(&["input", &ikey, &sp, &text, &input]);
            steps.push(Step { ikey: ikey.clone(), text, extra, cfg: cfg.clone(), op });
        }
        Ok(Arc::new(Plan { name, platform: sp, base, init_cfg, steps, cfg, ikey }))
    }

    async fn cache_get(&self, key: &str) -> Result<Option<State>> {
        if let Some(st) = local_step(key) {
            return Ok(Some(st));
        }
        let reg = self.reg(&self.cache.host);
        let mut sp = crate::prof::span("cache-lookup", || key[..12].to_string());
        let Some(body) = reg.manifest_opt(&self.cache.repo, &format!("c-{key}")).await? else {
            crate::prof::note(&mut sp, "miss");
            return Ok(None);
        };
        crate::prof::note(&mut sp, "hit");
        let m: Value = serde_json::from_slice(&body)?;
        let ls = m["layers"].as_array().context("layers")?;
        // The caller replaces the config with the step's own; only the diff_ids matter, annotated on each layer.
        let (cfg, diff_ids) = match ls.iter().map(|l| l["annotations"]["imgbuild.diff_id"].as_str().map(|d| json!(d))).collect::<Option<Vec<_>>>() {
            Some(d) => (Value::Null, d),
            None => {
                let cfg: Value = serde_json::from_slice(&reg.get_blob(&self.cache.repo, m["config"]["digest"].as_str().context("config")?).await?)?;
                let d = cfg["rootfs"]["diff_ids"].as_array().context("diff_ids")?.clone();
                (cfg, d)
            }
        };
        let layers = remote_layers(&self.cache, &m, &diff_ids)?;
        let key = m["annotations"]["imgbuild.key"].as_str().unwrap_or(key).to_string();
        Ok(Some(State { layers, cfg, key }))
    }

    async fn layer_files(self: &Arc<Self>, layers: &[Blob]) -> Result<Vec<PathBuf>> {
        try_join_all(layers.iter().map(|b| self.blob_file(b))).await
    }

    async fn blob_file(self: &Arc<Self>, b: &Blob) -> Result<PathBuf> {
        if let Some(p) = &b.local {
            return Ok(p.clone());
        }
        let c = cell(&self.blobs, b.digest.clone());
        c.get_or_try_init(|| async {
            let dir = node_cache("blobs").unwrap_or_else(|| self.o.work.join("blobs"));
            tokio::fs::create_dir_all(&dir).await?;
            let p = dir.join(b.digest.trim_start_matches("sha256:"));
            if p.exists() {
                touch(&p);
            } else {
                let _s = crate::prof::span("blob-download", || format!("{} {:.1} MB", &b.digest[7..19], b.size as f64 / 1e6));
                self.reg(&b.host).get_blob_file(&b.repo, &b.digest, &p).await?;
            }
            Ok::<_, anyhow::Error>(p)
        }).await.cloned()
    }

    /// Puts the blob into host/repo once per run, however many images share it.
    async fn ensure_blob(self: &Arc<Self>, host: &str, repo: &str, b: &Blob) -> Result<()> {
        self.upload_once(host, repo, &b.digest, self.upload_blob(host, repo, b)).await
    }

    async fn upload_once(&self, host: &str, repo: &str, digest: &str, upload: impl Future<Output = Result<()>>) -> Result<()> {
        let c = cell(&self.uploads, format!("{host}/{repo}@{digest}"));
        c.get_or_init(|| async { upload.await.map_err(|e| format!("{e:#}")) }).await.clone().map_err(anyhow::Error::msg)
    }

    fn layer_timing(&self, op: &str, stage: Option<&str>, started: u128, layers: &[Blob], result: &str) {
        if std::env::var_os("IMGBUILD_LAYER_TIMING").is_none() || layers.is_empty() {
            return;
        }
        let finished = unix_ms();
        for b in layers {
            eprintln!("layer-timing {}", json!({
                "op": op, "stage": stage, "repo": self.dest.repo, "tag": self.dest.reference,
                "digest": b.digest, "bytes": b.size, "result": result,
                "start_unix_ms": started, "end_unix_ms": finished,
            }));
        }
    }

    async fn upload_blob(self: &Arc<Self>, host: &str, repo: &str, b: &Blob) -> Result<()> {
        let mut sp = crate::prof::span("push-blob", || format!("{repo} {} {:.1} MB", &b.digest[7..19], b.size as f64 / 1e6));
        let reg = self.reg(host);
        let dest = host == self.dest.host && repo == self.dest.repo;
        let started = unix_ms();
        let upload = b.upload.as_ref().and_then(|u| {
            let r = self.upload_repo();
            if host == r.host && repo == r.repo { u.lock().unwrap().take() } else { None }
        });
        if reg.blob_exists(repo, &b.digest).await? {
            if dest {
                self.layer_timing("reuse", None, started, std::slice::from_ref(b), "exists");
            }
            crate::prof::note(&mut sp, "exists");
            return Ok(());
        }
        let hint = node_cache("steps").map(|dir| dir.join(h(&["mount", host, self.cache_scope.as_deref().unwrap_or(""), &b.digest])));
        let source = hint.as_ref().and_then(|p| fs::read_to_string(p).ok()).filter(|s| s != repo);
        let mut from: Vec<_> = source.as_deref().into_iter().collect();
        if b.local.is_none() && b.host == host {
            from.push(b.repo.as_str());
        }
        // A layer built in this run is in the cache repository only if a RUN after it got published.
        let in_cache = b.local.is_none() || self.uploads.lock().unwrap()
            .get(&format!("{}/{}@{}", self.cache.host, self.cache.repo, b.digest)).is_some_and(|c| matches!(c.get(), Some(Ok(()))));
        if self.cache.host == host && self.cache.repo != repo && in_cache {
            from.push(self.cache.repo.as_str());
        }
        for f in from {
            let started = unix_ms();
            if reg.mount(repo, &b.digest, f).await.unwrap_or(false) {
                if dest {
                    self.layer_timing("reuse", None, started, std::slice::from_ref(b), "mounted");
                }
                crate::prof::note(&mut sp, "mounted");
                return Ok(());
            }
        }
        let mut owner = None;
        if dest && b.shared_copy && b.local.is_some() && upload.is_none() && (256 << 10..64 << 20).contains(&b.size)
            && let Some(coordinator) = &self.coordinator
        {
            match coordinator.claim(&b.digest).await {
                Some(crate::coalesce::Claim::Owner) => owner = Some(coordinator),
                Some(crate::coalesce::Claim::Mount(from)) => {
                    let mounted = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                        if from == repo { reg.blob_exists(repo, &b.digest).await } else { reg.mount(repo, &b.digest, &from).await }
                    }).await;
                    if matches!(mounted, Ok(Ok(true))) {
                        self.layer_timing("reuse", None, started, std::slice::from_ref(b), "coordinated");
                        crate::prof::note(&mut sp, "coordinated");
                        return Ok(());
                    }
                }
                None => {}
            }
        }
        let f = self.blob_file(b).await?;
        crate::prof::note(&mut sp, "uploaded");
        let copy = self.live.clone().filter(|live| live.copy_layers && host == self.dest.host && repo == self.dest.repo).map(|live| {
            let (repo, digest, f) = (repo.to_string(), b.digest.clone(), f.clone());
            tokio::spawn(async move {
                if let Err(e) = live.blob_file(&repo, &digest, &f).await {
                    eprintln!("live: {e:#}");
                }
            })
        });
        let log = self.early_run.is_some() && dest;
        if log {
            eprintln!("live upload: start {}", b.digest);
        }
        let started = upload.as_ref().map_or_else(unix_ms, |u| u.started);
        let direct = if dest {
            self.direct_dir().and_then(|dir| DirectLayer::link(&dir, repo, &b.digest, &f))
        } else { None };
        let from_file = || async {
            if dest && self.live.as_ref().is_some_and(|live| !live.copy_layers) {
                reg.stream_blob_file(repo, &b.digest, &f).await
            } else {
                reg.put_blob_file(repo, &b.digest, &f).await
            }
        };
        let pushed = match upload {
            Some(u) => match u.finish(&b.digest, b.size).await {
                Ok(()) => Ok(()),
                Err(e) => {
                    eprintln!("pipelined upload failed for {}: {e:#}; retrying from file", b.digest);
                    from_file().await
                }
            },
            None => from_file().await,
        };
        drop(direct);
        if dest {
            self.layer_timing("push", None, started, std::slice::from_ref(b), if pushed.is_ok() { "ok" } else { "error" });
        }
        if let Some(coordinator) = owner {
            coordinator.finish(&b.digest, pushed.is_ok()).await;
        }
        if pushed.is_ok() {
            if let Some(path) = hint { put_bg(path, repo.as_bytes().to_vec()); }
            if log { eprintln!("live upload: done {}", b.digest); }
        }
        if let Some(copy) = copy {
            // Pulls that started on the copy finish on it: let it end, the registry has the layer by now.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(120), copy).await;
        }
        pushed
    }

    fn warm_prefix(self: &Arc<Self>, platform: &str, base: &[Blob], next: &[Blob]) {
        let (Some(live), Some(platforms)) = (self.live.clone(), &self.warm_platforms) else { return };
        let count = base.len() + next.len();
        let (slot, previous) = {
            let mut platforms = platforms.lock().unwrap();
            let (slot, published) = platforms.entry(platform.to_string()).or_default();
            if count <= *published { return }
            *slot += 1;
            (*slot, std::mem::replace(published, count))
        };
        if self.direct_child() { self.arm_next(slot); return; }
        let me = self.clone();
        let Some(tag) = self.warm_tag(platform, slot) else { return };
        let skip = if self.standalone_warmup_slots.contains(&slot) { previous } else { 0 };
        let layers: Vec<_> = base.iter().chain(next).skip(skip).cloned().collect();
        let cfg = with_diff_ids(&json!({"os":"linux", "architecture":arch_of(platform), "config":{}}), &layers);
        tokio::spawn(async move {
            let repo = &me.dest.repo;
            let (cb, cd, manifest) = image_bytes(&cfg, &layers, None, false);
            let announce = async {
                live.blob_bytes(repo, &cd, cb).await?;
                live.manifest(repo, &tag, MANIFEST, manifest).await?;
                if std::env::var_os("IMGBUILD_LAYER_TIMING").is_some() {
                    eprintln!("layer-prefix {}", json!({
                        "repo": repo, "tag": tag, "unix_ms": unix_ms(),
                        "layers": layers.iter().map(|b| &b.digest).collect::<Vec<_>>(),
                    }));
                }
                Ok::<_, anyhow::Error>(())
            };
            let upload = async {
                let jobs: Vec<_> = layers.iter().map(|layer| me.ensure_blob(&me.dest.host, repo, layer).boxed()).collect();
                stream::iter(jobs).buffer_unordered(16).collect::<Vec<_>>().await;
            };
            tokio::join!(async {
                if !matches!(tokio::time::timeout(std::time::Duration::from_secs(2), announce).await, Ok(Ok(()))) {
                    eprintln!("live: could not announce {tag}");
                }
            }, upload);
        });
    }

    fn upload_early(self: &Arc<Self>, layers: &[Blob]) {
        let Some(slots) = &self.early_run else { return };
        for blob in layers.iter().filter(|blob| blob.local.is_some()) {
            let Ok(slot) = slots.clone().try_acquire_owned() else { break };
            let (me, blob) = (self.clone(), blob.clone());
            tokio::spawn(async move {
                let _slot = slot;
                let _ = me.ensure_blob(&me.dest.host, &me.dest.repo, &blob).await;
            });
        }
    }

    /// Pushes `cfg` and a manifest over `layers` into host/repo; returns the manifest bytes and digest.
    /// With `progress` (a step number), logs each phase as `docker push` does.
    #[allow(clippy::too_many_arguments)]
    async fn push_image(self: &Arc<Self>, host: &str, repo: &str, layers: &[Blob], cfg: &Value, tag: Option<&str>, key: Option<&str>, progress: Option<usize>) -> Result<(Bytes, String)> {
        let ensure = |all: bool| {
            let jobs: Vec<_> = layers.iter().filter(|b| all || b.local.is_some()).cloned().map(|b| {
                let (me, host, repo) = (self.clone(), host.to_string(), repo.to_string());
                async move { me.ensure_blob(&host, &repo, &b).await }.boxed()
            }).collect();
            stream::iter(jobs).buffer_unordered(16).try_collect::<Vec<_>>()
        };
        let reg = self.reg(host);
        let inline = key.is_none() && self.direct_child();
        let (cb, cd, mb) = image_bytes(cfg, layers, key, inline);
        let md = sha(&mb);
        // A previous PUT is only a hint: the registry validates the manifest again and may have collected blobs.
        let published = node_cache("steps").filter(|_| key.is_none())
            .map(|dir| dir.join(format!("published-{}", h(&[host, repo, &md]))));
        let repeat = published.as_ref().is_some_and(|p| p.is_file());
        let started = unix_ms();
        let announce = async {
            if key.is_none() && let Some(live) = &self.live {
                let config = live.blob_bytes(repo, &cd, cb.clone());
                let refs = tag.into_iter().chain([md.as_str()]);
                let manifests = try_join_all(refs.map(|r| live.manifest(repo, r, MANIFEST, mb.clone())));
                if inline && cb.len() <= crate::INLINE_CONFIG_LIMIT {
                    tokio::try_join!(config, manifests)?;
                } else {
                    config.await?;
                    manifests.await?;
                }
            }
            anyhow::Ok(())
        };
        let config = || self.upload_once(host, repo, &cd, async {
            if key.is_some() || !reg.blob_exists(repo, &cd).await? {
                reg.put_blob(repo, &cd, cb.clone()).await?;
            }
            Ok(())
        });
        let t = Instant::now();
        let sp = crate::prof::span("push-layers", || format!("{repo}:{}", tag.unwrap_or("")));
        let announce = async { if let Err(e) = announce.await { eprintln!("live: {e:#}"); } };
        if repeat {
            announce.await;
        } else {
            tokio::try_join!(config(), async { announce.await; ensure(key.is_none()).await })?;
        }
        drop(sp);
        if let Some(id) = progress {
            eprintln!("#{id} pushing layers {:.1}s done", t.elapsed().as_secs_f64());
        }
        let t = Instant::now();
        let _s = crate::prof::span("push-manifest", || format!("{repo}:{}", tag.unwrap_or(&md)));
        let put = || reg.put_manifest(repo, tag.unwrap_or(&md), MANIFEST, mb.clone());
        if put().await.is_err() {
            // Tags are immutable: a concurrent build with the same step key, or an earlier run's part of this
            // image, got there first. What the tag holds is what an index may point to, not what was built here.
            if let Some(t) = tag
                && let Some(old) = reg.manifest_opt(repo, t).await? {
                    let d = sha(&old);
                    return Ok((old, d));
                }
            tokio::try_join!(config(), ensure(true))?;
            put().await?;
        } else if repeat && self.warm_platforms.is_none() {
            for b in layers.iter().filter(|b| b.local.is_some()) {
                self.layer_timing("reuse", None, started, std::slice::from_ref(b), "exists");
            }
        }
        if let Some(p) = published && !repeat { put_bg(p, vec![]); }
        if let Some(id) = progress {
            eprintln!("#{id} pushing manifest for {host}/{repo}:{} {:.1}s done", tag.unwrap_or(&md), t.elapsed().as_secs_f64());
        }
        Ok((mb, md))
    }

    async fn record_bg(self: &Arc<Self>, s: &State, input: &str, lookup: Option<String>, lock: Option<File>) -> Result<()> {
        let keys: Vec<_> = std::iter::once(input.to_string()).chain(lookup).collect();
        if node_cache("steps").is_none() {
            try_join_all(keys.iter().map(|k| self.publish(s, k))).await?;
        } else {
            let s = s.clone();
            let task = tokio::task::spawn_blocking(move || {
                let _lock = lock;
                let _span = crate::prof::span("record", || keys[0][..12].to_string());
                save_local_step(&s, &keys)
            });
            RECORDING.lock().unwrap().push(task);
        }
        Ok(())
    }

    /// The state as `c-<lookup>` in the cache repository (pushed if missing).
    async fn publish(self: &Arc<Self>, s: &State, lookup: &str) -> Result<String> {
        let c = cell(&self.published, lookup.to_string());
        c.get_or_try_init(|| async {
            let tag = format!("c-{lookup}");
            let _s = crate::prof::span("publish", || tag[..14].to_string());
            if !self.reg(&self.cache.host).manifest_exists(&self.cache.repo, &tag).await? {
                // Every layer's directories go into the manifest, so a later COPY onto this state never reads layers.
                let mut layers = s.layers.clone();
                let dirs = stream::iter(0..layers.len()).map(|i| self.layer_dirs(&layers[i])).buffered(4).try_collect::<Vec<_>>().await?;
                for (b, d) in layers.iter_mut().zip(dirs) { b.dirs = Some(d); }
                self.push_image(&self.cache.host, &self.cache.repo, &layers, &s.cfg, Some(&tag), Some(&s.key), None).await?;
            }
            Ok::<_, anyhow::Error>(format!("{}/{}:{tag}", self.cache.host, self.cache.repo))
        }).await.cloned()
    }

    fn state<'a>(self: &'a Arc<Self>, idx: usize, tp: &'a str) -> BoxFuture<'a, Result<State>> {
        async move {
            // A failure is kept too: every stage waiting on this one fails with it instead of building it again.
            let c = cell(&self.states, format!("{idx}|{tp}"));
            c.get_or_init(|| async { self.build_stage(idx, tp).await.map_err(|e| format!("{e:#}")) }).await.clone().map_err(anyhow::Error::msg)
        }.boxed()
    }

    async fn source(self: &Arc<Self>, src: &Src, tp: &str) -> Result<State> {
        match src {
            Src::Stage(j) => self.state(*j, tp).await,
            Src::Image(r) => self.image(r, tp).await,
            Src::Context => unreachable!(),
        }
    }

    /// Walks the stage forward. Context COPYs are rebuilt (cheap); a RUN or `COPY --from` is looked up as
    /// `c-<parent key, instruction, input>` and only executed when that is new. A `COPY --from` result is keyed
    /// by its content, so the steps after it stay cached when the source stage changed but the copied files did not.
    async fn build_stage(self: &Arc<Self>, idx: usize, tp: &str) -> Result<State> {
        let pl = crate::prof::span("plan", || format!("stage {idx} {tp}"));
        let plan = self.plan(idx, tp).await?;
        drop(pl);
        let sp = plan.platform.as_str();
        let label = format!("{} {}", arch_of(tp), plan.name);
        let stream_platform = if self.warm_platforms.is_some() {
            let mut ancestor = self.target;
            loop {
                if idx == ancestor { break Some(tp) }
                match &self.plan(ancestor, tp).await?.base {
                    Base::Stage(parent) => ancestor = *parent,
                    _ => break None,
                }
            }
        } else { None };
        let final_stage = idx == self.target;
        // Resume after the last expensive step whose input key is cached; steps before it, and the stages they
        // read, are not looked at.
        let steps = &plan.steps;
        let expensive = (0..steps.len()).rev().filter(|&i| !matches!(steps[i].op, Op::Config | Op::Copy { src: Src::Context, .. }));
        let resume = stream::iter(expensive).map(|i| async move {
            anyhow::Ok(self.cache_get(&steps[i].ikey).await?.map(|st| (i, st)))
        }).buffered(16).try_filter_map(futures::future::ok).try_next().await?;
        let start = resume.as_ref().map_or(0, |(i, _)| i + 1);
        // Start the stages this one copies from now, so independent stages build in parallel.
        for s in &plan.steps[start..] {
            if let Op::Copy { src: Src::Stage(j), .. } = &s.op {
                let (me, tp, j) = (self.clone(), tp.to_string(), *j);
                tokio::spawn(async move { me.state(j, &tp).await.ok() });
            }
        }
        let mut state = match resume {
            Some((i, mut st)) => {
                st.cfg = with_diff_ids(&plan.steps[i].cfg, &st.layers);
                st
            }
            None => {
                let mut st = match &plan.base {
                    Base::Scratch => State { layers: vec![], cfg: Value::Null, key: h(&[FORMAT, "scratch", sp]) },
                    Base::Image(s) => s.clone(),
                    Base::Stage(j) => self.state(*j, tp).await?,
                };
                if !matches!(&plan.base, Base::Stage(_)) {
                    st.key = scoped_key(self.cache_scope.as_deref(), st.key);
                }
                st.cfg = with_diff_ids(&plan.init_cfg, &st.layers);
                st
            }
        };
        if let Some(tp) = stream_platform {
            self.warm_prefix(tp, &state.layers, &[]);
        }
        let mut wanted: HashMap<&Src, Vec<String>> = HashMap::new();
        for s in &plan.steps {
            if let Op::Copy { src: src @ (Src::Stage(_) | Src::Image(_)), sources, .. } = &s.op {
                wanted.entry(src).or_default().extend(sources.iter().map(|s| prefix(s)));
            }
        }
        let n = plan.steps.len();
        let last_layer = plan.steps.iter().rposition(|s| !matches!(s.op, Op::Config));
        let delivery = (final_stage, stream_platform, last_layer);
        for (i, s) in plan.steps.iter().enumerate().take(start) {
            if !matches!(s.op, Op::Config) {
                step_cached(&label, i, n, &s.text);
            }
        }
        // Context COPYs not built yet: a later cached step already holds their layers.
        let mut pending: Vec<(usize, &Step)> = vec![];
        for (i, s) in plan.steps.iter().enumerate().skip(start) {
            let from = match &s.op {
                Op::Config => {
                    state.key = h(&[&state.key, sp, &s.text]);
                    state.cfg = with_diff_ids(&s.cfg, &state.layers);
                    continue;
                }
                Op::Copy { src: Src::Context, .. } => {
                    pending.push((i, s));
                    state.key = h(&[&state.key, sp, &s.text, &s.extra]);
                    state.cfg = with_diff_ids(&s.cfg, &state.layers);
                    continue;
                }
                Op::Copy { src, .. } => Some(self.source(src, tp).await?),
                Op::Run { .. } => None,
            };
            let lookup = match &from {
                Some(src) => h(&[&state.key, sp, &s.text, &src.key]),
                None => h(&[&state.key, sp, &s.text]),
            };
            let mut hit = self.cache_get(&lookup).await?;
            let mut lock = None;
            if hit.is_none() && from.is_none() && let Some(dir) = node_cache("locks") {
                lock = Some(lock_run(&dir, &lookup, &label).await?);
                hit = self.cache_get(&lookup).await?;
            }
            let built = hit.is_none();
            if let Some(c) = hit {
                state = c;
                for (j, p) in pending.drain(..) { step_cached(&label, j, n, &p.text); }
                step_cached(&label, i, n, &s.text);
            } else {
                self.flush(&mut state, &mut pending, &label, n, delivery).await?;
                step_open(&label, i, n, &s.text);
                let started = unix_ms();
                let n0 = state.layers.len();
                match (&s.op, from) {
                    (Op::Run { argv, env, mounts, secrets, network }, None) => {
                        let blobs = self.run(&state, &plan, s, &lookup, argv, env, mounts, secrets, network.as_deref(), &label, final_stage).await?;
                        state.layers.extend(blobs);
                        state.key = lookup.clone();
                    }
                    (Op::Copy { src, sources, dest, chown, chmod }, Some(from)) => {
                        let seed_key = h(&["copy-seed", &state.key, sp, &s.text]);
                        let tc = Instant::now();
                        let source = async {
                            if matches!(src, Src::Image(_)) { self.materialize(&from, &wanted[src]).await.map(Some) }
                            else { Ok(None) }
                        };
                        let (chown, dest, fs) = tokio::try_join!(self.ids(&state, chown.as_ref()), self.copy_dest(&state, dest), source)?;
                        let inc = if fs.is_none() {
                            self.copy_incremental(&state, &from, &seed_key, sources, &dest, chown, *chmod).await?
                        } else { None };
                        if let Some((out, added)) = inc {
                            step_done(&label, &format!(" (incremental, {:.1} MB)", added as f64 / 1e6));
                            state.layers.extend(out);
                        } else {
                            let fs = match fs {
                                Some(fs) => fs,
                                None => self.materialize(&from, &wanted[src]).await?,
                            };
                            let bs = self.make_layer(&state, s, Tree::Image(&fs), (&dest, chown), tc, final_stage).await?;
                            step_done(&label, &format!(" ({:.1} MB)", bs.iter().map(|b| b.size).sum::<u64>() as f64 / 1e6));
                            state.layers.extend(bs);
                        }
                        // The layers' uncompressed digests are the content key: they cover every path, owner, mode and byte.
                        let ids: Vec<&str> = state.layers[n0..].iter().map(|b| b.diff_id.as_str()).collect();
                        let content = if ids.len() == 1 { ids[0].to_string() } else { h(&ids) };
                        if let Some(d) = node_cache("copyseeds") {
                            let v = json!({"step": lookup, "n": ids.len(), "src": from.layers.iter().map(|b| &b.digest).collect::<Vec<_>>()});
                            put_bg(d.join(&seed_key), v.to_string().into_bytes());
                        }
                        state.key = h(&[&state.key, sp, &s.text, &content]);
                    }
                    _ => unreachable!(),
                }
                if final_stage {
                    self.layer_timing("build", Some(&label), started, &state.layers[n0..], "ok");
                    if Some(i) != last_layer && (stream_platform.is_none() || self.direct_child()) { self.upload_early(&state.layers[n0..]); }
                }
            }
            state.cfg = with_diff_ids(&s.cfg, &state.layers);
            if let Some(tp) = stream_platform { self.warm_prefix(tp, &state.layers, &[]); }
            self.record_bg(&state, &s.ikey, built.then_some(lookup), lock).await?;
        }
        self.flush(&mut state, &mut pending, &label, n, delivery).await?;
        Ok(state)
    }

    /// Builds the pending context COPY layers onto `state`; its key already covers them.
    async fn flush(self: &Arc<Self>, state: &mut State, pending: &mut Vec<(usize, &Step)>, label: &str, n: usize, (final_stage, stream_platform, last_layer): (bool, Option<&str>, Option<usize>)) -> Result<()> {
        for (i, s) in pending.drain(..) {
            step_open(label, i, n, &s.text);
            let Op::Copy { sources, dest, chown, chmod, .. } = &s.op else { unreachable!() };
            let (chown, dest) = tokio::try_join!(self.ids(state, chown.as_ref()), self.copy_dest(state, dest))?;
            // The same files copied to the same place make the same layer, whatever is below: kept on this
            // machine by content, so an unchanged COPY after a changed step is not read and packed again.
            let comps: Vec<&str> = dest.split('/').filter(|c| !c.is_empty()).collect();
            let anc: Vec<String> = (1..=comps.len()).map(|n| comps[..n].join("/")).collect();
            let anc_meta: BTreeMap<String, [u64; 4]> = self.dir_meta(state, &anc).await?.into_iter().map(|(k, m)| (k, [m.uid, m.gid, m.mode as u64, m.mtime])).collect();
            let memo = format!("ctx-{}", h(&[FORMAT, "source mtimes", &s.text, &s.extra, &format!("{chown:?} {chmod:?} {} {CONTEXT_MTIME}", self.o.epoch), &serde_json::to_string(&anc_meta)?]));
            let started = unix_ms();
            let cached = local_step(&memo).and_then(|m| m.layers.into_iter().next());
            let hit = cached.is_some();
            let mut b = match cached {
                Some(b) => b,
                None => {
                    let b = self.make_layer(state, s, self.context(), (&dest, chown), Instant::now(), final_stage).await?.remove(0);
                    let st = State { layers: vec![b.clone()], cfg: Value::Null, key: memo.clone() };
                    self.record_bg(&st, &memo, None, None).await?;
                    b
                }
            };
            step_done(label, &format!(" ({:.1} MB)", b.size as f64 / 1e6));
            if final_stage {
                b.shared_copy = self.coordinator.as_ref().is_some_and(|c| c.matches(sources));
                self.layer_timing("build", Some(label), started, std::slice::from_ref(&b), if hit { "cached" } else { "ok" });
            }
            if let Some(platform) = stream_platform {
                self.warm_prefix(platform, &state.layers, std::slice::from_ref(&b));
            }
            if final_stage && !hit && (stream_platform.is_none() || self.direct_child()) {
                if self.early_run.is_none() {
                    let (me, bb) = (self.clone(), b.clone());
                    tokio::spawn(async move { me.ensure_blob(&me.dest.host, &me.dest.repo, &bb).await.ok() });
                } else if Some(i) != last_layer {
                    self.upload_early(std::slice::from_ref(&b));
                }
            }
            state.layers.push(b);
        }
        state.cfg = with_diff_ids(&state.cfg, &state.layers);
        Ok(())
    }

    /// `dest`, ending in `/` when it is a directory already: as BuildKit, a file copied onto one goes inside it.
    async fn copy_dest(self: &Arc<Self>, state: &State, dest: &str) -> Result<String> {
        let d = dest.trim_matches('/').to_string();
        Ok(if dest.ends_with('/') || d.is_empty() || self.dir_meta(state, std::slice::from_ref(&d)).await?.is_empty() { dest.to_string() } else { format!("{dest}/") })
    }

    /// The metadata of directories `paths` in `state`, those it has.
    async fn dir_meta(self: &Arc<Self>, state: &State, paths: &[String]) -> Result<HashMap<String, Meta>> {
        let mut found = HashMap::new();
        let mut layers = stream::iter((0..state.layers.len()).rev()).map(|i| self.layer_dirs(&state.layers[i])).buffered(4);
        while found.len() < paths.len() && let Some(dirs) = layers.try_next().await? {
            for p in paths {
                if !found.contains_key(p) && let Some(m) = dirs.get(p) {
                    found.insert(p.clone(), *m);
                }
            }
        }
        Ok(found)
    }

    /// A `COPY --from` as the earlier copy's layers (from its last build on this machine, `copy-seed`) plus
    /// what the source stage's new layers changed under the source, when only appended layers touch it (an
    /// incremental RUN's delta). The image then has a layer more instead of the copy redone. With the layers
    /// and the size of the new ones; None when that does not apply.
    #[allow(clippy::too_many_arguments)]
    async fn copy_incremental(self: &Arc<Self>, state: &State, from: &State, seed_key: &str, sources: &[String], dest: &str,
        chown: Option<(u64, u64)>, chmod: Option<u32>) -> Result<Option<(Vec<Blob>, u64)>> {
        let Some(seed) = node_cache("copyseeds").and_then(|d| timed("copyseed-read", || fs::read(d.join(seed_key)).ok())).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return Ok(None) };
        let (Some(step), Some(n), Some(old)) = (seed["step"].as_str(), seed["n"].as_u64(), seed["src"].as_array()) else { return Ok(None) };
        let old: Vec<String> = old.iter().filter_map(|v| v.as_str().map(String::from)).collect();
        let n = n as usize;
        let prefixes: Vec<String> = sources.iter().map(|s| prefix(s)).collect();
        // ponytail: at most 24 layers per copy, then it is redone (overlayfs stacks ~120 layers).
        if prefixes.iter().any(String::is_empty) || n == 0 || n >= 24 {
            return Ok(None);
        }
        let Some(prev) = local_step(step).filter(|p| p.layers.len() >= n) else { return Ok(None) };
        let old_out = prev.layers[prev.layers.len() - n..].to_vec();
        let new_set: std::collections::HashSet<&str> = from.layers.iter().map(|b| b.digest.as_str()).collect();
        let old_set: std::collections::HashSet<&str> = old.iter().map(String::as_str).collect();
        let blobs = node_cache("blobs").context("no node cache")?;
        let gone: Vec<PathBuf> = old.iter().filter(|d| !new_set.contains(d.as_str())).map(|d| blobs.join(d.trim_start_matches("sha256:"))).collect();
        let added: Vec<&Blob> = from.layers.iter().filter(|b| !old_set.contains(b.digest.as_str())).collect();
        let size: u64 = added.iter().map(|b| b.size).sum::<u64>() + gone.iter().map(|p| fs::metadata(p).map_or(u64::MAX / 4, |m| m.len())).sum::<u64>();
        if size > 256 << 20 {
            return Ok(None);
        }
        // Into a directory, a file source lands under its own name, which the mapping below does not do.
        if dest.ends_with('/') && self.dir_meta(from, std::slice::from_ref(&prefixes[0])).await?.is_empty() {
            return Ok(None);
        }
        let map = match (sources, is_glob(&sources[0])) {
            ([_], false) => {
                let dest = dest.trim_matches('/').to_string();
                let fresh = !dest.is_empty() && self.dir_meta(state, std::slice::from_ref(&dest)).await?.is_empty();
                Some(CopyMap { src: prefixes[0].clone(), dest, chown, chmod, fresh })
            }
            _ => None,
        };
        // Only appended layers may change the copy. Retained layers must keep their order.
        let retained = from.layers.iter().filter(|b| old_set.contains(b.digest.as_str())).map(|b| &b.digest);
        if retained.ne(old.iter().filter(|d| new_set.contains(d.as_str()))) { return Ok(None); }
        let tail = from.layers.iter().rev().take_while(|b| !old_set.contains(b.digest.as_str())).count();
        let added_files = try_join_all(added.into_iter().map(|b| self.blob_file(b))).await?;
        let work = scratch(&self.o.work).join("layers");
        let _s = crate::prof::span("copy-delta", || format!("{} new layers", added_files.len()));
        let new = tokio::task::spawn_blocking(move || -> Result<Option<Vec<_>>> {
            let (before, after) = added_files.split_at(added_files.len() - tail);
            for p in gone.iter().chain(before) {
                if !matches!(copy_delta(p, &prefixes, None, &work)?, Delta::Untouched) { return Ok(None); }
            }
            let mut out = vec![];
            for p in after {
                match copy_delta(p, &prefixes, map.as_ref(), &work)? {
                    Delta::Unsafe => return Ok(None),
                    Delta::Untouched => {}
                    Delta::Layer(l, dirs) => out.push((l, dirs)),
                }
            }
            Ok(Some(out))
        }).await??;
        let Some(new) = new else { return Ok(None) };
        if new.is_empty() { return Ok(Some((old_out, 0))); }
        let old_files = self.layer_files(&old_out).await?;
        let _s = crate::prof::span("copy-same", || format!("{} deltas against {} layers", new.len(), old_files.len()));
        let paths: Vec<_> = new.iter().map(|(l, _)| l.path.clone()).collect();
        let same = tokio::task::spawn_blocking(move || paths.iter().try_fold(true, |all, l| anyhow::Ok(all && redundant(l, &old_files)?))).await??;
        if same { return Ok(Some((old_out, 0))); }
        let size = new.iter().map(|(l, _)| l.size).sum();
        let added = new.into_iter().map(|(l, dirs)| local_blob(l, dirs));
        Ok(Some((old_out.into_iter().chain(added).collect(), size)))
    }

    /// A layer of `entries`, preceded by their parent directories as they are in `state`: a layer without
    /// them gets them created as 0755 root by Docker, which in overlayfs hides e.g. /tmp's 1777.
    /// Missing directories (the destination and its parents) are created as BuildKit does: `--chown` owner
    /// (else root), `--chmod` mode (else 0755); existing ones are kept as they are.
    async fn make_layer(self: &Arc<Self>, state: &State, step: &Step, tree: Tree<'_>, (dest, chown): (&str, Option<(u64, u64)>), tc: Instant, final_stage: bool) -> Result<Vec<Blob>> {
        let Op::Copy { src, sources, chmod, .. } = &step.op else { unreachable!() };
        let (ctx, chmod) = (matches!(src, Src::Context), *chmod);
        let (mut target, _growing) = self.pipeline(final_stage);
        let tm = tc.elapsed().as_secs_f64();
        let sp = crate::prof::span("copy-entries", || step.text.chars().take(60).collect());
        let entries = tokio::task::block_in_place(|| tree.copy_entries(sources, dest, chown, chmod))?;
        drop(sp);
        let te = tc.elapsed().as_secs_f64();
        // An empty source directory still creates its destination.
        let parents = missing_parents(&entries, &norm_path(Path::new(dest)));
        let found = self.dir_meta(state, &parents).await?;
        let epoch = self.o.epoch;
        // A missing working directory (or a parent of it) is what WORKDIR creates, owned by the user.
        // ponytail: BuildKit uses the USER as of the WORKDIR line; this takes the USER of the step.
        let o = &state.cfg["config"];
        let wd = o["WorkingDir"].as_str().unwrap_or("").trim_matches('/').to_string();
        let user = o["User"].as_str().filter(|u| !u.is_empty()).map(|u| u.split_once(':').map_or((u.to_string(), String::new()), |(a, b)| (a.to_string(), b.to_string())));
        let wd_owner = match user {
            Some(u) if parents.iter().any(|p| !found.contains_key(p) && is_under(&wd, p)) => self.ids(state, Some(&u)).await?,
            _ => None,
        };
        let mut all: Vec<Entry> = parents.iter().map(|p| Entry {
            path: p.clone(),
            kind: Kind::Dir,
            meta: found.get(p).copied().unwrap_or_else(|| {
                match wd_owner.filter(|_| is_under(&wd, p)) {
                    Some((uid, gid)) => Meta { uid, gid, mode: 0o755, mtime: epoch },
                    None => {
                        let (uid, gid) = chown.unwrap_or((0, 0));
                        Meta { uid, gid, mode: chmod.unwrap_or(0o755), mtime: epoch }
                    }
                }
            }),
        }).collect();
        all.extend(entries);
        let epoch = if ctx { CONTEXT_MTIME } else { epoch };
        if ctx {
            for_context(&mut all);
        }
        let work = scratch(&self.o.work).join("layers");
        let mut sp = crate::prof::span("layer-write", || format!("{} entries", all.len()));
        let groups = if !ctx && all.len() >= 1500 {
            split_by_package(all, std::env::var("IMGBUILD_SPLIT").ok().and_then(|v| v.parse().ok()).unwrap_or(0))
        } else { vec![all] };
        let shared = ctx && self.coordinator.as_ref().is_some_and(|c| c.matches(sources));
        target.upload = target.upload.filter(|(_, _, stream)| !*stream || !shared);
        let out: Vec<Blob> = tokio::task::spawn_blocking(move || groups.into_iter().map(|mut g| {
            canonical(&mut g, epoch);
            Ok(local_blob(write_layer(&g, &work, target.clone())?, dirs_of(&g)))
        }).collect::<Result<_>>()).await??;
        let size = out.iter().map(|b| b.size).sum::<u64>();
        crate::prof::note(&mut sp, &format!("{:.1} MB in {} layers", size as f64 / 1e6, out.len()));
        if !ctx && std::env::var_os("IMGBUILD_TRACE").is_some() {
            eprintln!("  trace COPY: materialize {tm:.2}s, entries {:.2}s, layer {:.2}s", te - tm, tc.elapsed().as_secs_f64() - te);
        }
        Ok(out)
    }

    /// Numeric ids for a `--chown`, names looked up in the image's /etc/passwd and /etc/group. The answer
    /// is kept on disk under the state key, so a context COPY rebuilt every run reads the layers only once.
    async fn ids(self: &Arc<Self>, state: &State, chown: Option<&(String, String)>) -> Result<Option<(u64, u64)>> {
        let Some((u, g)) = chown else { return Ok(None) };
        let num = |s: &str| if s == "root" { Some(0) } else { s.parse::<u64>().ok() };
        if let (Some(uid), Some(gid)) = (num(u), if g.is_empty() { num(u) } else { num(g) }) {
            return Ok(Some((uid, gid)));
        }
        let memo = std::env::var_os("IMGBUILD_CACHE_DIR").map(|d| PathBuf::from(d).join(format!("ids-{}", h(&[&state.key, u, g]))));
        if let Some(t) = memo.as_ref().and_then(|p| timed("ids-read", || fs::read_to_string(p).ok()))
            && let Some((a, b)) = t.split_once(' ').and_then(|(a, b)| Some((a.parse().ok()?, b.trim().parse().ok()?))) {
                return Ok(Some((a, b)));
            }
        let fs = self.materialize(state, &["etc/passwd".into(), "etc/group".into()]).await?;
        let find = |file: &str, name: &str, col: usize| -> Result<u64> {
            let t = fs.read(file).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            t.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f[0] == name && f.len() > col)
                .and_then(|f| f[col].parse().ok()).with_context(|| format!("--chown: {name} is not in /{file}"))
        };
        let uid = match num(u) { Some(n) => n, None => find("etc/passwd", u, 2)? };
        let gid = if g.is_empty() { uid } else { match num(g) { Some(n) => n, None => find("etc/group", g, 2)? } };
        if let Some(p) = memo {
            put_bg(p, format!("{uid} {gid}").into_bytes());
        }
        Ok(Some((uid, gid)))
    }

    async fn layer_dirs(self: &Arc<Self>, b: &Blob) -> Result<Dirs> {
        if let Some(d) = &b.dirs { return Ok(d.clone()); }
        let c = cell(&self.dirs, b.digest.clone());
        c.get_or_try_init(|| async {
            let memo = node_cache("dirs").map(|d| d.join(b.digest.trim_start_matches("sha256:")));
            if let Some(d) = memo.as_ref().and_then(|p| timed("dirs-read", || fs::read_to_string(p).ok())).and_then(|t| dirs_from(&json!({"annotations": {"imgbuild.dirs": t}}))) {
                return Ok(d);
            }
            let f = self.blob_file(b).await?;
            let _s = crate::prof::span("scan-dirs", || format!("{} {:.1} MB", &b.digest[7..19], b.size as f64 / 1e6));
            let d: Dirs = Arc::new(tokio::task::spawn_blocking(move || scan_dirs(&f)).await??);
            if let Some(p) = memo {
                put_bg(p, dirs_json(&d).into_bytes());
            }
            Ok::<_, anyhow::Error>(d)
        }).await.cloned()
    }

    async fn materialize(self: &Arc<Self>, from: &State, prefixes: &[String]) -> Result<Arc<Files>> {
        let mut prefixes = prefixes.to_vec();
        prefixes.sort();
        prefixes.dedup();
        if prefixes.iter().any(String::is_empty) {
            prefixes = vec![String::new()];
        }
        let id = h(&[&from.key, &prefixes.join("\0")]);
        let c = cell(&self.rootfs, id.clone());
        c.get_or_try_init(|| async {
            let files = self.layer_files(&from.layers).await?;
            let dir = scratch(&self.o.work).join("fs").join(&id[..16]);
            let t = Instant::now();
            let n = files.len();
            let _s = crate::prof::span("extract", || format!("{n} layers under {:?}", prefixes.iter().take(3).collect::<Vec<_>>()));
            let files = tokio::task::spawn_blocking(move || extract(&dir, &files, &prefixes)).await??;
            if std::env::var_os("IMGBUILD_TRACE").is_some() {
                eprintln!("  trace {:>6}ms extract {n} layers for {}", t.elapsed().as_millis(), &id[..12]);
            }
            Ok::<_, anyhow::Error>(Arc::new(files))
        }).await.cloned()
    }

    async fn docker_ready(&self) -> Result<()> {
        self.docker.get_or_try_init(|| async {
            if let (Ok(u), Ok(p)) = (std::env::var("IMGBUILD_USER"), std::env::var("IMGBUILD_PASS")) {
                let host = self.cache.host.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut c = Command::new("docker").args(["login", &host, "-u", &u, "--password-stdin"]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn()?;
                    c.stdin.take().unwrap().write_all(p.as_bytes())?;
                    ensure!(c.wait()?.success(), "docker login {host} failed");
                    Ok(())
                }).await??;
            }
            Ok::<_, anyhow::Error>(())
        }).await.map(|_| ())
    }

    async fn binfmt(&self, arch: &str) -> Result<()> {
        let c = cell(&self.binfmt, arch.to_string());
        let arch = arch.to_string();
        c.get_or_try_init(|| async move {
            tokio::task::spawn_blocking(move || {
                // ponytail: installed at most hourly per machine (registrations last until the kernel reboots);
                // after a reboot within the hour, RUNs fail with "exec format error" until the marker expires.
                let marker = node_cache(&format!("binfmt-{arch}"));
                let fresh = marker.as_ref().and_then(|m| fs::metadata(m).ok()?.modified().ok()?.elapsed().ok()).is_some_and(|a| a.as_secs() < 3600);
                if !fresh {
                    let ok = Command::new("docker").args(["run", "--privileged", "--rm", "tonistiigi/binfmt", "--install", &arch]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
                    if let (true, Some(m)) = (ok, marker) {
                        let _ = fs::create_dir_all(m.parent().unwrap()).and_then(|_| fs::write(m, b""));
                    }
                }
            }).await?;
            Ok::<_, anyhow::Error>(())
        }).await.map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    /// The layer is read straight from the container: a later RUN pulls the state from the cache repository,
    /// which for a 1.3 GB layer costs ~13 s against ~80 s for `docker commit` (it gzips on one core).
    async fn run(self: &Arc<Self>, state: &State, plan: &Plan, step: &Step, lookup: &str, argv: &[String], env: &[String], mounts: &[(String, String)], secrets: &[(String, String)],
        network: Option<&str>, label: &str, final_stage: bool) -> Result<Vec<Blob>> {
        let tl = Instant::now();
        let sp = crate::prof::span("run-login", String::new);
        self.docker_ready().await?;
        drop(sp);
        if std::env::var_os("IMGBUILD_TRACE").is_some() {
            eprintln!("  trace RUN: docker login {:.2}s", tl.elapsed().as_secs_f64());
        }
        let daemon = docker_for(arch_of(&plan.platform));
        if daemon.is_none() && arch_of(&plan.platform) != arch_of(&self.host) {
            self.binfmt(arch_of(&plan.platform)).await?;
        }
        // The runners share their node's docker daemon, and Harbor tags are immutable: both names are per run.
        let run_id = format!("{}-{}", uniq(), self.t0.elapsed().as_nanos() % 1_000_000);
        let tmp = format!("{}/{}:t-{}-{run_id}", self.cache.host, self.cache.repo, &lookup[..32]);
        let name = format!("imgbuild-{}-{run_id}", &lookup[..12]);
        let o = &state.cfg["config"];
        let mut opts: Vec<String> = vec!["--name".into(), name.clone(), "--platform".into(), plan.platform.clone(), "--pull".into(), "missing".into()];
        if let Some(u) = o["User"].as_str().filter(|u| !u.is_empty()) {
            opts.extend(["--user".into(), u.into()]);
        }
        if let Some(w) = o["WorkingDir"].as_str().filter(|w| !w.is_empty()) {
            opts.extend(["--workdir".into(), w.into()]);
        }
        if let Some(n) = network {
            opts.extend(["--network".into(), n.into()]);
        }
        for e in env {
            opts.extend(["--env".into(), e.clone()]);
        }
        if daemon.is_none() && arch_of(&plan.platform) == "arm64" && arch_of(&self.host) != "arm64" {
            // QEMU's default CPU (`max`) emulates pointer authentication and more, which CPU-bound code pays
            // 1.7-1.9x for (measured, QEMU 10.2). Neoverse N1 is what the arm64 nodes are.
            opts.extend(["--env".into(), "QEMU_CPU=neoverse-n1".into()]);
        }
        for (v, t) in mounts {
            // Docker fills an empty volume from the image at the mount point, even when it is mounted read-only.
            opts.extend(["--volume".into(), format!("{v}:{t}{}", if self.readonly_volumes.contains(v) { ":ro,nocopy" } else { "" })]);
        }
        // `--env NAME` takes the value from docker's own environment, so it is in no argument list or log.
        let secret_env: Vec<(String, String)> = secrets.iter().filter_map(|(src, var)| Some((var.clone(), std::env::var(src).ok().filter(|v| !v.is_empty())?))).collect();
        for (var, _) in &secret_env {
            opts.extend(["--env".into(), var.clone()]);
        }
        opts.extend(["--label".into(), docker_cache::RUN_LABEL.into()]);
        // A cgroup that outlives the RUN containers, so the caller can read the CPU they used (`<name>.slice` suits
        // both cgroup drivers).
        if let Some(parent) = std::env::var("IMGBUILD_CGROUP_PARENT").ok().filter(|p| !p.is_empty()) {
            opts.extend(["--cgroup-parent".into(), parent]);
        }
        opts.extend(["--entrypoint".into(), argv[0].clone()]);
        let targets: Vec<String> = mounts.iter().map(|(_, t)| t.trim_matches('/').to_string()).collect();
        let lineage = if secrets.is_empty() && node_cache("seeds").is_some() { self.lineage(state, plan, step, argv) } else { None };
        let finish = |layers: Vec<Blob>, depth: u64| {
            let Some(lin) = lineage.clone() else {
                remove_container(daemon.as_deref(), &name);
                return layers;
            };
            let (daemon, name, key) = (daemon.clone(), name.clone(), lookup.to_string());
            let image = format!("imgbuild-seed:{}-{run_id}", &lin[..16]);
            let pre = state.layers.len();
            if !final_stage && depth == 0 && std::env::var("IMGBUILD_LAZY_SEEDS").as_deref() == Ok("1") {
                save_seed(&lin, None, &key, pre, depth, daemon.as_deref());
                remove_container(daemon.as_deref(), &name);
                return layers;
            }
            // Docker commit can miss same-size rewrites within a second. Reuse the captured layers
            // except in the final stage, where published layers have clamped mtimes.
            let snapshot = (!final_stage).then(|| {
                let mut s = state.clone();
                s.layers.extend_from_slice(&layers);
                s.cfg = with_diff_ids(&step.cfg, &s.layers);
                s
            });
            let importing = snapshot.as_ref().map(|s| Importing::start(daemon.as_deref(), s));
            SEEDING.lock().unwrap().push(std::thread::spawn(move || {
                let daemon = daemon.as_deref();
                let loaded = snapshot.is_some_and(|s| {
                    let _span = crate::prof::span("seed-load", || image.clone());
                    matches!(import_state(&s, daemon, image.clone(), s.layers.len() - 1), Ok(Some(_)))
                });
                drop(importing);
                let commit = || {
                    let _span = crate::prof::span("seed-commit", || image.clone());
                    sh(docker_cache::command(daemon).args(["commit", "--change", &format!("LABEL {}", docker_cache::IMAGE_LABEL), &name, &image])).is_ok()
                };
                if loaded || (final_stage || depth == 0) && (commit() || commit()) {
                    save_seed(&lin, Some(&image), &key, pre, depth, daemon);
                }
                remove_container(daemon, &name);
            }));
            layers
        };
        if let Some(l) = &lineage {
            let record = || node_cache("seeds").and_then(|d| fs::read(d.join(l)).ok());
            // A seed replaced meanwhile (its image then removed) is tried again, as the new one.
            for _ in 0..2 {
                let before = record();
                match self.run_incremental(state, l, &name, &opts, argv, &targets, daemon.clone(), label, final_stage).await {
                    Ok(Some((b, depth))) => {
                        step_done(label, &format!(" (incremental, {:.1} MB)", b.last().map_or(0, |b| b.size) as f64 / 1e6));
                        return Ok(finish(b, depth));
                    }
                    Ok(None) if record() != before => continue,
                    Ok(None) => {}
                    Err(e) => self.log(format!("{label}: running the whole RUN instead of on the last result: {e:#}")),
                }
                break;
            }
        }
        let tl = Instant::now();
        let sp = crate::prof::span("run-load", || format!("{} layers", state.layers.len()));
        let loaded = {
            let (st, d) = (state.clone(), daemon.clone());
            tokio::task::spawn_blocking(move || load_state(&st, d.as_deref())).await?
        };
        drop(sp);
        if std::env::var_os("IMGBUILD_TRACE").is_some() {
            eprintln!("  trace RUN: load state {:.2}s", tl.elapsed().as_secs_f64());
        }
        let img = match loaded {
            Ok(Some(t)) => t,
            Ok(None) => self.publish(state, &state.key).await?,
            Err(e) => {
                self.log(format!("{label}: loading the state into docker failed, going through the registry: {e:#}"));
                self.publish(state, &state.key).await?
            }
        };
        let mut run = vec!["run".to_string()];
        run.extend(opts);
        run.push(img.clone());
        run.extend(argv[1..].iter().cloned());
        let (label_c, t0, tmp_ref) = (label.to_string(), Instant::now(), tmp.clone());
        let reload = (state.clone(), img.clone());
        let work = scratch(&self.o.work).join("layers");
        let (daemon, name) = (daemon.clone(), name.clone());
        let epoch = self.o.epoch;
        let (target, growing) = self.pipeline(final_stage);
        let out = tokio::task::spawn_blocking(move || -> Result<RunLayer> {
            let docker = || {
                let mut c = docker_cache::command(daemon.as_deref());
                c.envs(secret_env.iter().map(|(k, v)| (k, v)));
                c
            };
            let upper = upper_helper(&docker, daemon.as_deref());
            let status = if upper.is_some() {
                let mut create = run.clone();
                create[0] = "create".into();
                let sp = crate::prof::span("run-create", String::new);
                // A node-wide `docker image prune -a` (ram-docker) can delete the state between load and create.
                if let Err(e) = sh(docker().args(&create)) {
                    let _ = docker().args(["rm", "-f", &name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
                    let _ = docker().args(["rmi", &reload.1]).stdout(Stdio::null()).stderr(Stdio::null()).status();
                    if !matches!(load_state(&reload.0, daemon.as_deref()), Ok(Some(t)) if t == reload.1) {
                        return Err(e);
                    }
                    sh(docker().args(&create))?;
                }
                drop(sp);
                let sp = crate::prof::span("run-marker", String::new);
                if std::env::var_os("IMGBUILD_TRACE").is_some() {
                    eprintln!("  trace RUN: create (and pull) {:.2}s", t0.elapsed().as_secs_f64());
                }
                copy_in(docker(), &name, &[], true)?;
                drop(sp);
                let mut c = docker();
                c.args(["start", "--attach", &name]);
                let _s = crate::prof::span("run-exec", || label_c.clone());
                stream(c, &label_c)?
            } else {
                let mut c = docker();
                c.args(&run);
                stream(c, &label_c)?
            };
            if !status.success() {
                let _ = docker().args(["rm", "-f", &name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            }
            ensure!(status.success(), "RUN failed ({status})");
            let ran = t0.elapsed().as_secs_f64();
            {
                let _s = crate::prof::span("run-layer", || if upper.is_some() { "upper dir".into() } else { "container".into() });
                if let Some((l, dirs)) = run_layer(&docker, upper.as_ref(), &name, (&work, target), &targets, true, final_stage.then_some(epoch))? {
                    used_image(daemon.as_deref(), &img);
                    return Ok((Some(local_blob(l, dirs)), [ran, t0.elapsed().as_secs_f64() - ran, 0.0]));
                }
            }
            sh(docker().args(["commit", &name, &tmp]))?;
            let committed = t0.elapsed().as_secs_f64();
            let _ = docker().args(["rm", "-f", &name]).stdout(Stdio::null()).status();
            // Both images stay in the daemon: the next RUN starts from their layers instead of pulling GBs again.
            used_image(daemon.as_deref(), &img);
            used_image(daemon.as_deref(), &tmp);
            sh(docker().args(["push", "--quiet", &tmp]))?;
            Ok((None, [ran, committed - ran, t0.elapsed().as_secs_f64() - committed]))
        }).await?;
        let (exported, [ran, commit, push]) = out?;
        if let Some(l) = exported {
            step_done(label, &format!(" (run {ran:.1}s, layer {commit:.1}s, {:.1} MB)", l.size as f64 / 1e6));
            return Ok(finish(vec![l], 0));
        }
        if let Some(lin) = &lineage {
            save_seed(lin, Some(&tmp_ref), lookup, state.layers.len(), 0, docker_for(arch_of(&plan.platform)).as_deref());
        }
        step_done(label, &format!(" (run {ran:.1}s, commit {commit:.1}s, push {push:.1}s)"));
        let pushed = self.image(&tmp_ref, &plan.platform).await?;
        if pushed.layers.len() == state.layers.len() {
            // Nothing changed, so docker committed no layer; keep one per step, as `docker build` does.
            let work = scratch(&self.o.work).join("layers");
            let target = Target { growing: growing.as_ref().map(Arc::downgrade), ..Target::default() };
            let l = tokio::task::spawn_blocking(move || write_layer(&[], &work, target)).await??;
            return Ok(vec![local_blob(l, Default::default())]);
        }
        ensure!(pushed.layers.len() == state.layers.len() + 1, "committed image has {} layers, expected {}", pushed.layers.len(), state.layers.len() + 1);
        Ok(vec![pushed.layers.last().unwrap().clone()])
    }

    /// Which RUN this is across builds on this machine, for its seed (see `run_incremental`); None when the
    /// command is not one that may run on its own earlier result.
    fn lineage(&self, state: &State, plan: &Plan, step: &Step, argv: &[String]) -> Option<String> {
        incremental(argv).then(|| scoped_key(self.cache_scope.as_deref(), h(&["seed", &plan.platform, &docker_for(arch_of(&plan.platform)).unwrap_or_default(),
            &self.o.dockerfile.to_string_lossy(), &plan.name, &step.text, &state.cfg["config"].to_string()])))
    }

    /// Runs the step in a container of its last result on this machine (the seed) with this build's changed
    /// layers copied in, so the command finds its earlier work in place (`uv sync` then installs only what
    /// changed), and reads back only what it changed. The step's layers are then the seed's RUN layers plus
    /// that change; in the final stage, which gets pushed, they are merged into one. None when there is no
    /// usable seed.
    #[allow(clippy::too_many_arguments)]
    async fn run_incremental(self: &Arc<Self>, state: &State, lineage: &str, name: &str, opts: &[String],
        argv: &[String], targets: &[String], daemon: Option<String>, label: &str, final_stage: bool) -> Result<Option<(Vec<Blob>, u64)>> {
        let skip = |why: String| {
            crate::prof::record("incr-skip", || format!("{label}: {why}"), Instant::now());
            Ok(None)
        };
        let Some(seed) = node_cache("seeds").and_then(|d| fs::read(d.join(lineage)).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return skip(format!("no seed {}", &lineage[..12])) };
        let Some(depth) = seed["depth"].as_u64() else { return skip("seed record without depth".into()) };
        let Some(old) = seed["step"].as_str().and_then(local_step) else { return skip(format!("the seed's step {} is gone from the node cache", seed["step"].as_str().unwrap_or("?").chars().take(12).collect::<String>())) };
        let pre = seed["pre"].as_u64().map_or(old.layers.len().saturating_sub(1), |p| p as usize);
        if pre == 0 || pre >= old.layers.len() || (final_stage && old.layers.len() - pre != 1) {
            return skip(format!("seed layers {} pre {pre} final {final_stage}", old.layers.len()));
        }
        let (old_pre, old_run) = old.layers.split_at(pre);
        let k = old_pre.iter().zip(&state.layers).take_while(|(a, b)| a.digest == b.digest).count();
        let tail_bytes: u64 = state.layers[k..].iter().chain(&old_pre[k..]).map(|b| b.size).sum();
        // ponytail: a seed is used only when what changed under the RUN is small (the lock files, not a new
        // base image) and its layer chain is short; overlayfs stacks at most ~120 layers.
        if k == 0 || tail_bytes > 64 << 20 || depth >= 24 {
            if std::env::var_os("IMGBUILD_TRACE").is_some() {
                eprintln!("  trace incremental: seed not used (common layers {k}, changed {tail_bytes} bytes, depth {depth})");
            }
            return skip(format!("common layers {k}, changed {tail_bytes} bytes, depth {depth}"));
        }
        let (new_tail, old_tail, old_file) = tokio::try_join!(
            self.layer_files(&state.layers[k..]), self.layer_files(&old_pre[k..]), self.blob_file(&old_run[0])
        )?;
        let (label, name, work, targets) = (label.to_string(), name.to_string(), scratch(&self.o.work).join("layers"), targets.to_vec());
        // pnpm leaves packages no longer in the lock in node_modules/.pnpm for a week; a fresh install has none.
        let extra_env: Vec<String> = match argv.last().is_some_and(|c| c.contains("pnpm")) {
            true => ["npm_config_modules_cache_max_age=0", "pnpm_config_modules_cache_max_age=0"].iter().flat_map(|v| ["-e".to_string(), v.to_string()]).collect(),
            false => vec![],
        };
        let mut create = vec!["create".to_string()];
        create.extend(opts.iter().cloned());
        create.extend(extra_env.iter().cloned());
        create.extend(["--pull".into(), "never".into()]);
        let args = argv[1..].to_vec();
        let snapshot = (depth == 0 && seed.get("image") == Some(&Value::Null)).then(|| old.clone());
        let epoch = self.o.epoch;
        let (target, _growing) = self.pipeline(final_stage);
        let out = tokio::task::spawn_blocking(move || -> Result<Option<(crate::layer::Layer, Dirs)>> {
            let docker = || docker_cache::command(daemon.as_deref());
            // Every file the seed's changed layers had is in this build's, so the copy leaves nothing stale.
            let names = |files: &[PathBuf]| -> Result<std::collections::BTreeSet<String>> {
                let mut out = std::collections::BTreeSet::new();
                for f in files {
                    for e in tar::Archive::new(open_layer(f)?).entries()? {
                        out.insert(norm_path(&e?.path()?));
                    }
                }
                Ok(out)
            };
            let sp = crate::prof::span("incr-check", || format!("{} + {} layers", old_tail.len(), new_tail.len()));
            let (old_names, new_names) = (names(&old_tail)?, names(&new_tail)?);
            drop(sp);
            let trace = std::env::var_os("IMGBUILD_TRACE").is_some();
            if !old_names.is_subset(&new_names) || new_names.iter().any(|n| n.rsplit('/').next().is_some_and(|b| b.starts_with(".wh."))) {
                let why = format!("the seed had files this build's layers do not: {:?}", old_names.difference(&new_names).take(3).collect::<Vec<_>>());
                if trace {
                    eprintln!("  trace incremental: seed not used: {why}");
                }
                crate::prof::record("incr-skip", || format!("{label}: {why}"), Instant::now());
                return Ok(None);
            }
            let t0 = Instant::now();
            let upper = upper_helper(&docker, daemon.as_deref());
            let sp = crate::prof::span("incr-create", String::new);
            let image = if let Some(mut s) = snapshot {
                // A step key can produce different bytes on a rebuild. Only reuse the exact snapshot.
                s.key = h(&[&s.key, &s.cfg["rootfs"].to_string()]);
                let Some(tag) = load_state(&s, daemon.as_deref())? else { return Ok(None) };
                used_image(daemon.as_deref(), &tag);
                tag
            } else {
                seed["image"].as_str().context("missing seed image")?.to_owned()
            };
            let created = docker().args(&create).arg(&image).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status()?.success();
            drop(sp);
            if !created {
                if trace {
                    eprintln!("  trace incremental: seed not used: no image {image} yet");
                }
                crate::prof::record("incr-skip", || format!("{label}: no seed image {image} in docker"), Instant::now());
                return Ok(None);
            }
            let result = (|| -> Result<Option<(crate::layer::Layer, Dirs)>> {
                {
                    let _s = crate::prof::span("incr-copy-in", String::new);
                    copy_in(docker(), &name, &new_tail, upper.is_some())?;
                }
                let copied = t0.elapsed().as_secs_f64();
                let mut c = docker();
                c.args(["start", "--attach", &name]);
                let sp = crate::prof::span("incr-exec", || label.clone());
                let status = stream(c, &label)?;
                drop(sp);
                ensure!(status.success(), "RUN failed ({status})");
                let ran = t0.elapsed().as_secs_f64();
                let sp = crate::prof::span("incr-layer", String::new);
                let d = run_layer(&docker, upper.as_ref(), &name, (&work, Target::default()), &targets, false, final_stage.then_some(epoch))?;
                drop(sp);
                let Some((d, dirs)) = d else {
                    crate::prof::record("incr-skip", || format!("{label}: no layer read back"), Instant::now());
                    return Ok(None);
                };
                let read = t0.elapsed().as_secs_f64();
                if !final_stage {
                    if trace {
                        eprintln!("  trace incremental: create+cp {copied:.2}s, run {:.2}s, read {:.2}s", ran - copied, read - ran);
                    }
                    return Ok(Some((d, dirs)));
                }
                let _s = crate::prof::span("incr-merge", String::new);
                let merged = merge_layer(&old_file, &d.path, &work, target)?;
                if trace {
                    eprintln!("  trace incremental: create+cp {copied:.2}s, run {:.2}s, read {:.2}s, merge {:.2}s", ran - copied, read - ran, t0.elapsed().as_secs_f64() - read);
                }
                let _ = fs::remove_file(&d.path);
                Ok(merged)
            })();
            if !matches!(result, Ok(Some(_))) { remove_container(daemon.as_deref(), &name); }
            result
        }).await??;
        Ok(out.map(|(l, dirs)| {
            let new = local_blob(l, dirs);
            (if final_stage { vec![new] } else { old_run.iter().cloned().chain([new]).collect() }, depth + 1)
        }))
    }
}

pub async fn build(mut o: Opts) -> Result<String> {
    for platforms in [&mut o.platforms, &mut o.all_platforms] {
        let mut seen = HashSet::new();
        platforms.retain(|p| seen.insert(p.clone()));
    }
    // Absolute once: resolving a relative path calls getcwd, which costs ~100 µs on macOS, per context file.
    if o.context != Path::new("-") { o.context = std::path::absolute(&o.context)?; }
    let work = o.work.clone();
    let snap = crate::prof::snap(&node_cache("").unwrap_or_else(|| work.clone()));
    // Off the critical path: pruning removes GBs (files, docker images), which takes minutes on a busy disk.
    let prune = tokio::task::spawn_blocking(prune_node_cache);
    let r = build_in(o).await;
    drain_memos().await;
    crate::registry::Upload::drain().await;
    let r = match (r, drain_records().await) {
        (Ok(v), Ok(())) => Ok(v),
        (Err(e), _) | (_, Err(e)) => Err(e),
    };
    {
        let _s = crate::prof::span("finish", || "save context stat cache, remove scratch".into());
        tokio::task::spawn_blocking(save_ctx).await?;
    }
    {
        let _s = crate::prof::span("prune-wait", String::new);
        prune.await?;
    }
    {
        let t = Instant::now();
        let mut sp = crate::prof::span("seed-wait", String::new);
        let done = tokio::task::spawn_blocking(|| wait_seeds(std::time::Duration::from_secs(300))).await?;
        crate::prof::note(&mut sp, if done { "done" } else { "gave up after 300s" });
        if t.elapsed().as_secs_f64() > 1.0 {
            eprintln!("keeping the RUN results for the next build on this machine: {:.1}s{}", t.elapsed().as_secs_f64(), if done { "" } else { ", not finished" });
        }
    }
    remove_scratch(&scratch(&work));
    crate::prof::report(&snap);
    r
}

async fn build_in(o: Opts) -> Result<String> {
    let t0 = Instant::now();
    let archive = o.context == Path::new("-");
    let mut context = if archive {
        let _span = crate::prof::span("source-tar", String::new);
        tokio::task::spawn_blocking(|| Files::context_tar(io::BufReader::with_capacity(1 << 20, io::stdin().lock()))).await??
    } else { Files::default() };
    let read = |p: &Path| -> Result<String> {
        if archive {
            ensure!(p.is_relative(), "Dockerfile must be relative to the context archive");
            Ok(String::from_utf8(context.read(&p.to_string_lossy()).context("file not found in context archive")?)?)
        } else { Ok(fs::read_to_string(p)?) }
    };
    let text = read(&o.dockerfile).with_context(|| o.dockerfile.display().to_string())?;
    let fallback = if archive { PathBuf::from(".dockerignore") } else { o.context.join(".dockerignore") };
    let patterns = read(Path::new(&format!("{}.dockerignore", o.dockerfile.display()))).or_else(|_| read(&fallback)).unwrap_or_default();
    context.ignore = Ignore::parse(&patterns);
    let (globals, stages) = dockerfile::parse(&text)?;
    let target = dockerfile::target_index(&stages, o.target.as_deref())?;
    let dests: Vec<Ref> = o.dests.iter().map(|d| Ref::parse(d)).collect::<Result<_>>()?;
    let d0 = dests.first().context("--dest is required")?.clone();
    ensure!(dests.iter().all(|d| d.host == d0.host && d.repo == d0.repo), "all --dest must share a repository");
    let cache = match &o.cache {
        Some(c) => Ref::parse(&format!("{c}:x"))?,
        // One cache per registry project: images share base layers and steps.
        None => Ref { host: d0.host.clone(), repo: "internal-services/imgbuild-cache".into(), reference: String::new() },
    };
    let host = format!("linux/{}", match std::env::consts::ARCH { "aarch64" => "arm64", _ => "amd64" });
    let args = o.build_args.iter().map(|a| a.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).context("--build-arg K=V")).collect::<Result<_>>()?;
    let cache_scope = std::env::var_os("IMGBUILD_CACHE_SCOPE").map(|s| {
        let s = s.into_string().map_err(|_| anyhow::anyhow!("IMGBUILD_CACHE_SCOPE must be UTF-8"))?;
        ensure!(!s.trim().is_empty(), "IMGBUILD_CACHE_SCOPE must not be empty");
        Ok(s)
    }).transpose()?;
    let readonly_volumes = std::env::var("IMGBUILD_READONLY_CACHES").unwrap_or_default()
        .split_whitespace().map(|id| cache_volume(cache_scope.as_deref(), id)).collect();
    let standalone_warmup_slots = std::env::var("IMGBUILD_STANDALONE_WARMUP_SLOTS").ok()
        .filter(|s| !s.trim().is_empty()).map(|s| {
            s.split(',').map(|slot| slot.trim().parse::<std::num::NonZeroUsize>().map(|slot| slot.get()))
                .collect::<std::result::Result<Vec<_>, _>>()
        }).transpose().context("IMGBUILD_STANDALONE_WARMUP_SLOTS must be comma-separated positive slot numbers")?
        .unwrap_or_default();
    let b = Arc::new(B {
        cache_scope, readonly_volumes, standalone_warmup_slots,
        coordinator: crate::coalesce::Coordinator::from_env(),
        context,
        o, globals, stages, args, host, cache,
        regs: Default::default(), plans: Default::default(), states: Default::default(), images: Default::default(), tops: Default::default(),
        published: Default::default(), rootfs: Default::default(), uploads: Default::default(), live: crate::live::Live::from_env(&d0.host), dest: d0.clone(), target, dirs: Default::default(), blobs: Default::default(), docker: OnceCell::new(),
        early_run: (std::env::var("IMGBUILD_EARLY_RUN").as_deref() == Ok("1")).then(|| Arc::new(tokio::sync::Semaphore::new(2))),
        warm_platforms: (std::env::var("IMGBUILD_IMAGE_VOLUME").as_deref() == Ok("1") && std::env::var("IMGBUILD_EARLY_RUN").as_deref() == Ok("1")).then(Mutex::default),
        armed: Mutex::default(), previous: Default::default(), binfmt: Default::default(), t0,
    });
    b.arm_next(0);
    let platforms = b.o.platforms.clone();
    let wait = std::env::var("IMGBUILD_WAIT_FOR_IMAGES").is_ok_and(|v| v != "0");
    for p in &platforms {
        let g = b.global_vars(p);
        let mut todo = vec![target];
        let mut seen = HashSet::new();
        while let Some(i) = todo.pop() {
            if !seen.insert(i) { continue; }
            let st = &b.stages[i];
            let sp = st.platform.as_deref().map(|x| expand(x, &g)).unwrap_or_else(|| p.clone());
            let mut refs = vec![(expand(&st.from, &g), sp)];
            for ins in st.instrs.iter().filter(|i| i.cmd == "COPY" || i.cmd == "ADD") {
                if let Some((_, f)) = dockerfile::copy_flags(&ins.rest).0.into_iter().find(|(k, _)| k == "from") {
                    refs.push((expand(&f, &g), p.clone()));
                }
            }
            for (r, rp) in refs {
                if let Some(j) = dockerfile::find_stage(&b.stages, &r) {
                    todo.push(j);
                } else if r != "scratch" {
                    let b = b.clone();
                    tokio::spawn(async move { b.image(&r, &rp).await.ok() });
                }
            }
            if wait && i != target {
                let (b, p) = (b.clone(), p.clone());
                tokio::spawn(async move { b.state(i, &p).await.ok() });
            }
        }
    }
    let states = try_join_all(platforms.iter().map(|p| b.state(target, p))).await;
    b.armed.lock().unwrap().clear();
    b.previous.lock().unwrap().take();
    let states = states?;
    if !b.o.export.is_empty() {
        for (platform, state) in platforms.iter().zip(&states) {
            if arch_of(platform) != "amd64" {
                continue;
            }
            for (prefix, dest) in &b.o.export {
                let t = Instant::now();
                export_tree(&b, state, prefix, dest).await?;
                eprintln!("export {prefix} -> {} [{:.2}s]", dest.display(), t.elapsed().as_secs_f64());
            }
        }
    }
    let push_id = STEP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let push_t = Instant::now();
    let _export = crate::prof::span("export", || format!("#{push_id}"));
    eprintln!("#{push_id} exporting to image");
    // Built in parts (one run per platform, e.g. one CI job per CPU): each part is pushed as `<tag>-<arch>`,
    // and the run that finds every part present pushes the index. Two runs finishing at once both push it;
    // the bytes are the same, so the second PUT is a no-op (or refused as an existing immutable tag).
    // A part tag that already exists is kept, and the index lists what it holds (push_image).
    let partial = !b.o.all_platforms.is_empty();
    let part_tag = |p: &str| format!("{}-{}", d0.reference, arch_of(p));
    let mut built: HashMap<String, Bytes> = try_join_all(platforms.iter().zip(&states).map(|(p, s)| {
        let (b, d0, tag) = (b.clone(), d0.clone(), part_tag(p));
        async move {
            let mut cfg = s.cfg.clone();
            cfg["created"] = json!(crate::rfc3339(b.o.epoch));
            b.push_image(&d0.host, &d0.repo, &s.layers, &cfg, partial.then_some(tag.as_str()), None, Some(push_id)).await.map(|(mb, _)| (p.clone(), mb))
        }
    })).await?.into_iter().collect();
    let mut descs = vec![];
    for p in if partial { &b.o.all_platforms } else { &platforms } {
        let reg = b.reg(&d0.host);
        let tag = part_tag(p);
        let mb = match built.remove(p) {
            Some(mb) => Some(mb),
            // Each run pushes its part before looking for the others, so the last to push sees them all: the
            // registry must show a tag once its PUT returned (see tests/join_race.py).
            None => reg.manifest_opt(&d0.repo, &tag).await?,
        };
        let mb = match mb {
            Some(mb) => mb,
            None => {
                eprintln!("#{push_id} {p} not pushed yet: its run pushes the multi-platform tag");
                eprintln!("#{push_id} DONE {:.1}s", push_t.elapsed().as_secs_f64());
                return Ok(String::new());
            }
        };
        let (os, arch) = p.split_once('/').context("platform")?;
        descs.push(json!({"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": sha(&mb), "size": mb.len(), "platform": {"os": os, "architecture": arch}}));
    }
    // A Docker manifest list, as buildx pushes: Harbor answers a GET that accepts only Docker manifests (the
    // platform's should-build check) with 404 for an OCI index, which makes every image build again.
    let list_type = "application/vnd.docker.distribution.manifest.list.v2+json";
    let index = Bytes::from(serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": list_type, "manifests": descs}))?);
    let reg = b.reg(&d0.host);
    for d in &dests {
        let t = Instant::now();
        let _s = crate::prof::span("push-list", || d.reference.clone());
        match reg.put_manifest(&d.repo, &d.reference, list_type, index.clone()).await {
            Ok(_) => eprintln!("#{push_id} pushing manifest for {}/{}:{} {:.1}s done", d.host, d.repo, d.reference, t.elapsed().as_secs_f64()),
            Err(e) => {
                // Tags are immutable in Harbor: an existing one is refused.
                ensure!(reg.manifest_exists(&d.repo, &d.reference).await?, e);
                eprintln!("#{push_id} tag {} already exists, kept", d.reference);
            }
        }
    }
    eprintln!("#{push_id} DONE {:.1}s", push_t.elapsed().as_secs_f64());
    Ok(sha(&index))
}

/// Whether a RUN gives the same result when run again on its own earlier result, so `run_incremental` may.
/// ponytail: an allow-list of commands known to converge (`uv sync` and `pnpm install` make the venv or
/// node_modules match the lock, removing what it no longer lists); add others once checked. IMGBUILD_INCREMENTAL=0 turns it off.
fn incremental(argv: &[String]) -> bool {
    std::env::var("IMGBUILD_INCREMENTAL").map_or(true, |v| v != "0") && argv.last().is_some_and(|c| c.split(&[';', '&', '|'][..]).any(|part| {
        let w: Vec<&str> = part.split_whitespace().filter(|w| !w.contains('=')).collect();
        w.starts_with(&["uv", "sync"]) || w.starts_with(&["pnpm", "install"])
    }))
}

pub(crate) fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()
}

static STEP_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The step each stage label is running, for `docker build --progress=plain`-like output.
static STEPS: std::sync::Mutex<BTreeMap<String, (usize, Instant)>> = std::sync::Mutex::new(BTreeMap::new());

fn step_open(label: &str, i: usize, n: usize, text: &str) -> usize {
    let id = STEP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    STEPS.lock().unwrap().insert(label.to_string(), (id, Instant::now()));
    eprintln!("#{id} [{label} {}/{n}] {text}", i + 1);
    id
}

fn step_done(label: &str, note: &str) {
    if let Some((id, t)) = STEPS.lock().unwrap().remove(label) {
        eprintln!("#{id} DONE {:.1}s{note}", t.elapsed().as_secs_f64());
        crate::prof::record("step", || format!("#{id} [{label}]{note}"), t);
    }
}

fn step_cached(label: &str, i: usize, n: usize, text: &str) {
    let id = step_open(label, i, n, text);
    STEPS.lock().unwrap().remove(label);
    eprintln!("#{id} CACHED");
}

/// Runs `c`, printing its output under `label`.
fn stream(mut c: Command, label: &str) -> Result<std::process::ExitStatus> {
    let mut c = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let pipes: Vec<Box<dyn Read + Send>> = vec![Box::new(c.stdout.take().unwrap()), Box::new(c.stderr.take().unwrap())];
    let ts: Vec<_> = pipes.into_iter().map(|p| {
        let label = label.to_string();
        std::thread::spawn(move || {
            for line in io::BufReader::new(p).lines().map_while(|l| l.ok()) {
                match STEPS.lock().unwrap().get(&label) {
                    Some((id, t)) => eprintln!("#{id} {:.3} {line}", t.elapsed().as_secs_f64()),
                    None => eprintln!("  [{label}] {line}"),
                }
            }
        })
    }).collect();
    let status = c.wait()?;
    for t in ts {
        let _ = t.join();
    }
    Ok(status)
}

static SEEDING: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

static RECORDING: Mutex<Vec<tokio::task::JoinHandle<Result<()>>>> = Mutex::new(Vec::new());
static MEMOS: Mutex<Vec<tokio::task::JoinHandle<Result<()>>>> = Mutex::new(Vec::new());

async fn drain_memos() {
    let hs = std::mem::take(&mut *MEMOS.lock().unwrap());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        for h in hs {
            let _ = h.await;
        }
    }).await;
}

async fn drain_records() -> Result<()> {
    let hs = std::mem::take(&mut *RECORDING.lock().unwrap());
    let mut out = Ok(());
    for h in hs {
        if let Err(e) = h.await? {
            out = Err(e);
        }
    }
    out
}

/// Unlinking a few hundred MB on a busy disk takes seconds, so the directory is renamed (instant) and
/// deleted by a detached `rm`. The pod usually ends first and kills it, so the next job's `prune_node_cache`
/// removes every `del-` directory.
fn remove_scratch(dir: &Path) {
    use std::os::unix::process::CommandExt;
    let gone = dir.with_file_name(format!("del-{}", dir.file_name().unwrap_or_default().to_string_lossy()));
    if fs::rename(dir, &gone).is_ok() {
        let _ = Command::new("rm").arg("-rf").arg(&gone).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn();
    } else {
        let _ = fs::remove_dir_all(dir);
    }
}

fn remove_container(daemon: Option<&str>, name: &str) {
    use std::os::unix::process::CommandExt;
    let _ = docker_cache::command(daemon).args(["rm", "-f", name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn();
}
/// Waits up to `limit` for the seed snapshots; true when they all finished.
fn wait_seeds(limit: std::time::Duration) -> bool {
    let t = Instant::now();
    let mut v = std::mem::take(&mut *SEEDING.lock().unwrap());
    while t.elapsed() < limit {
        v.retain(|c| !c.is_finished());
        if v.is_empty() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

fn save_seed(lineage: &str, image: Option<&str>, step: &str, pre: usize, depth: u64, daemon: Option<&str>) {
    let Some(d) = node_cache("seeds") else { return };
    if let Some(image) = image { used_image(daemon, image); }
    let data = json!({"image": image, "step": step, "pre": pre, "depth": depth});
    if let Err(e) = fs::create_dir_all(&d).and_then(|_| put_file(&d.join(lineage), data.to_string().as_bytes())) {
        eprintln!("saving seed {lineage}: {e}");
    }
}

/// A directory under IMGBUILD_CACHE_DIR, which outlives the run (the runner's node-local cache).
fn node_cache(name: &str) -> Option<PathBuf> {
    std::env::var_os("IMGBUILD_CACHE_DIR").map(|d| PathBuf::from(d).join(name))
}

// The awaiting task owns the link: cancelling spawn_blocking's waiter does not stop the writer.
pub(crate) struct GrowingLayer {
    pub(crate) slot: Option<usize>,
    path: PathBuf,
    link: Mutex<Option<DirectLayer>>,
    previous: Option<Arc<Mutex<Option<DirectLayer>>>>,
}

impl GrowingLayer {
    pub(crate) fn new(dir: &Path, repo: &str, tag: &str) -> Self {
        let path = dir.join(format!("{}-growing-{}", &sha(repo.as_bytes())[7..], &sha(tag.as_bytes())[7..]));
        Self { slot: None, path, link: Mutex::new(None), previous: None }
    }

    pub(crate) fn arm(&mut self, slot: usize) -> Option<()> {
        fs::create_dir_all(self.path.parent()?).ok()?;
        let file = File::create_new(&self.path).ok()?;
        let link = DirectLayer { path: self.path.clone(), file };
        // create_new owns the slot. The sealed digest link needs a shared lock on this inode too.
        link.file.try_lock_shared().ok()?;
        *self.link.get_mut().unwrap() = Some(link);
        self.slot = Some(slot);
        Some(())
    }

    pub(crate) fn prepared(&self, tmp: &Path) -> Option<File> {
        let link = self.link.lock().unwrap();
        let link = link.as_ref()?;
        let writer = link.file.try_clone().ok()?;
        fs::hard_link(&link.path, tmp).ok()?;
        if !link.owns(tmp) {
            let _ = fs::remove_file(tmp);
            return None;
        }
        Some(writer)
    }

    pub(crate) fn publish(&self, source: &Path) -> Option<()> {
        fs::create_dir_all(self.path.parent()?).ok()?;
        let file = File::options().write(true).open(source).ok()?;
        file.try_lock().ok()?;
        fs::hard_link(source, &self.path).ok()?;
        *self.link.lock().unwrap() = Some(DirectLayer { path: self.path.clone(), file });
        Some(())
    }

    pub(crate) fn sealed(&self) {
        if let Some(previous) = &self.previous {
            *previous.lock().unwrap() = self.link.lock().unwrap().take();
        }
    }

    pub(crate) fn unpublish(&self) {
        self.link.lock().unwrap().take();
    }
}

struct DirectLayer {
    path: PathBuf,
    file: File,
}

impl DirectLayer {
    fn owns(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        matches!((self.file.metadata(), fs::symlink_metadata(path)), (Ok(own), Ok(current))
            if (own.dev(), own.ino()) == (current.dev(), current.ino()))
    }

    fn link(dir: &Path, repo: &str, digest: &str, source: &Path) -> Option<Self> {
        let digest = digest.strip_prefix("sha256:")?;
        if digest.len() != 64 || !digest.bytes().all(|c| c.is_ascii_hexdigit()) { return None; }
        let path = dir.join(format!("{}-{digest}", hex::encode(Sha256::digest(repo.as_bytes()))));
        fs::create_dir_all(dir).ok()?;
        // A hard link inherits the source mtime. Refresh it before a concurrent prune can see it.
        File::open(source).ok()?.set_modified(std::time::SystemTime::now()).ok()?;
        fs::hard_link(source, &path).ok()?;
        let Ok(file) = File::open(&path) else {
            let _ = fs::remove_file(path);
            return None;
        };
        let link = Self { path, file };
        link.file.try_lock_shared().ok()?;
        Some(link)
    }

    fn prune(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file()) { continue; }
            let path = entry.path();
            if let Ok(file) = File::open(&path) && file.try_lock().is_ok()
                && file.metadata().ok().and_then(|m| m.modified().ok()?.elapsed().ok()).is_some_and(|age| age.as_secs() > 3600)
            {
                drop(Self { path, file });
            }
        }
    }
}

impl Drop for DirectLayer {
    fn drop(&mut self) {
        if self.owns(&self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// This run's built layers and extracted filesystems: in the node cache's directory when there is one, as
/// `record` and the subset cache hard-link from them, and link() fails across mount points (a runner's work
/// dir and cache are two mounts of one disk), which made every layer be written twice.
fn scratch(work: &Path) -> PathBuf {
    node_cache("tmp").map_or_else(|| work.to_path_buf(), |d| d.join(uniq()))
}

/// A state kept by `record` in the node's cache: `steps/<key>` lists the layers, built ones are in `blobs/`.
fn save_local_step(s: &State, keys: &[String]) -> Result<()> {
    let (Some(steps), Some(blobs)) = (node_cache("steps"), node_cache("blobs")) else { return Ok(()) };
    fs::create_dir_all(&steps)?;
    fs::create_dir_all(&blobs)?;
    let mut layers = vec![];
    for b in &s.layers {
        let mut l = json!({"digest": b.digest, "diff_id": b.diff_id, "size": b.size, "media_type": b.media_type, "host": b.host, "repo": b.repo});
        if let Some(p) = &b.local {
            let dst = blobs.join(b.digest.trim_start_matches("sha256:"));
            if !dst.exists() {
                // Unique per call: both platforms of a build may keep the same layer at once.
                static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let t = blobs.join(format!(".tmp-{}-{}-{}", uniq(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed), &b.digest[7..19]));
                let link = |from: &Path, to: &Path| -> Result<()> {
                    if let Err(e) = fs::hard_link(from, to) {
                        if std::env::var_os("IMGBUILD_TRACE").is_some() {
                            eprintln!("  trace record: copying {} into the node cache ({e})", from.display());
                        }
                        fs::copy(from, to)?;
                    }
                    Ok(())
                };
                link(p, &t)?;
                if plain_of(p).exists() {
                    let tp = plain_of(&t);
                    link(&plain_of(p), &tp)?;
                    fs::rename(&tp, plain_of(&dst))?;
                }
                fs::rename(&t, &dst)?;
            }
            l["local"] = json!(true);
        }
        if let Some(d) = &b.dirs {
            l["dirs"] = json!(dirs_json(d));
        }
        layers.push(l);
    }
    let data = serde_json::to_vec(&json!({"key": s.key, "cfg": s.cfg, "layers": layers}))?;
    for key in keys { put_file(&steps.join(key), &data)?; }
    Ok(())
}

/// A state `save_local_step` kept, while every built layer of it is still in the node's cache.
fn local_step(key: &str) -> Option<State> {
    let t = Instant::now();
    let r = local_step_inner(key);
    if t.elapsed().as_millis() >= 50 {
        crate::prof::record("local-step", || format!("{} {}", &key[..key.len().min(12)], if r.is_some() { "hit" } else { "miss" }), t);
    }
    r
}

fn local_step_inner(key: &str) -> Option<State> {
    let p = node_cache("steps")?.join(key);
    let v: Value = serde_json::from_slice(&fs::read(&p).ok()?).ok()?;
    let blobs = node_cache("blobs")?;
    let mut layers = vec![];
    for l in v["layers"].as_array()? {
        let s = |k: &str| l[k].as_str().unwrap_or_default().to_string();
        let local = match l["local"].as_bool() {
            Some(true) => {
                let f = blobs.join(s("digest").trim_start_matches("sha256:"));
                if !f.exists() {
                    return None;
                }
                touch(&f);
                Some(f)
            }
            _ => None,
        };
        let dirs = l["dirs"].as_str().and_then(|d| dirs_from(&json!({"annotations": {"imgbuild.dirs": d}})));
        layers.push(Blob { slot: None, digest: s("digest"), diff_id: s("diff_id"), size: l["size"].as_u64()?, media_type: s("media_type"), host: s("host"), repo: s("repo"), local, shared_copy: false, upload: None, dirs });
    }
    touch(&p);
    Some(State { layers, cfg: v["cfg"].clone(), key: v["key"].as_str()?.to_string() })
}

fn touch(p: &Path) {
    let _ = fs::File::options().write(true).open(p).and_then(|f| f.set_modified(std::time::SystemTime::now()));
}

/// Writes a small shared cache file without truncating it in place: truncating a file whose pages are being
/// written back waits for that writeback (seconds on a saturated disk), and every job on the node rewrites the
/// same memo files. Same content: just refreshes the mtime. Other content: a new file renamed over it.
fn put_file(p: &Path, data: &[u8]) -> io::Result<()> {
    timed("put-file", || put_file_inner(p, data))
}

/// Records a "slow-fs" span when a shared-cache operation takes 100 ms or more (a job stalling behind
/// other jobs' journal commits), so the profile names it instead of showing a gap.
fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    if t.elapsed().as_millis() >= 100 {
        crate::prof::record("slow-fs", || what.to_string(), t);
    }
    r
}

/// `put_file` off the build's path: the small memo files are only for later builds, so `build` gives them
/// a second at exit and abandons the rest (a killed write leaves a `.tmp-` file, which prune removes).
fn put_bg(p: PathBuf, data: Vec<u8>) {
    let h = tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(d) = p.parent() {
                let _ = fs::create_dir_all(d);
            }
            put_file(&p, &data)
        }).await;
        Ok(())
    });
    MEMOS.lock().unwrap().push(h);
}

fn put_file_inner(p: &Path, data: &[u8]) -> io::Result<()> {
    if fs::read(p).is_ok_and(|old| old == data) {
        touch(p);
        return Ok(());
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = p.with_extension(format!("tmp-{}-{}", uniq(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    fs::write(&tmp, data)?;
    fs::rename(&tmp, p)
}

/// The docker daemon for RUN steps of this architecture: IMGBUILD_DOCKER_AMD64, IMGBUILD_DOCKER_ARM64
/// (a DOCKER_HOST value, e.g. tcp://arm64-docker:2375). Unset: the local daemon, under emulation
/// (binfmt) when the architecture is not the host's.
fn docker_for(arch: &str) -> Option<String> {
    std::env::var(format!("IMGBUILD_DOCKER_{}", arch.to_uppercase())).ok().filter(|h| !h.is_empty())
}

/// not here either; the registry has it.
/// One unpack of this state into the shared dockerd. A miss `docker load`s every parent layer, and
/// runners on one node all miss together, so N jobs write that layer N times.
fn lock_load(key: &str) -> Option<File> {
    let dir = node_cache("locks")?;
    fs::create_dir_all(&dir).ok()?;
    let name: String = key.chars().filter(|c| c.is_ascii_hexdigit()).take(40).collect();
    if name.is_empty() {
        return None;
    }
    let f = File::options().create(true).append(true).open(dir.join(name)).ok()?;
    // SAFETY: `f` owns this fd until it is dropped, which releases the lock.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
    (rc == 0).then_some(f)
}

/// Seed imports in progress, by daemon and layer chain. A RUN on top of one waits for it: Docker would otherwise
/// unpack the same layer twice at once.
static IMPORTS: Mutex<Vec<(String, Arc<std::sync::OnceLock<()>>)>> = Mutex::new(Vec::new());

struct Importing(Arc<std::sync::OnceLock<()>>);

impl Importing {
    fn key(daemon: Option<&str>, layers: &[Blob]) -> String {
        std::iter::once(daemon.unwrap_or("")).chain(layers.iter().map(|b| b.digest.as_str())).collect::<Vec<_>>().join("\n")
    }

    fn start(daemon: Option<&str>, s: &State) -> Self {
        let done = Arc::<std::sync::OnceLock<()>>::default();
        IMPORTS.lock().unwrap().push((Self::key(daemon, &s.layers), done.clone()));
        Importing(done)
    }

    fn wait(daemon: Option<&str>, s: &State) {
        let key = Self::key(daemon, &s.layers) + "\n";
        let below: Vec<_> = IMPORTS.lock().unwrap().iter()
            .filter(|(k, _)| key.starts_with(&format!("{k}\n"))).map(|(_, done)| done.clone()).collect();
        for done in below { done.wait(); }
    }
}

impl Drop for Importing {
    fn drop(&mut self) {
        IMPORTS.lock().unwrap().retain(|(_, done)| !Arc::ptr_eq(done, &self.0));
        let _ = self.0.set(());
    }
}

fn load_state(s: &State, daemon: Option<&str>) -> Result<Option<String>> {
    Importing::wait(daemon, s);
    let _lock = lock_load(&s.key);
    let tag = format!("imgbuild-state:{}", &s.key[..s.key.len().min(40)]);
    if docker_cache::command(daemon).args(["image", "inspect", "--format", "-", &tag]).stdout(Stdio::null()).stderr(Stdio::null()).status()?.success() {
        return Ok(Some(tag));
    }
    import_state(s, daemon, tag, s.layers.len())
}

// Docker accepts omitted layers it already has and names the first missing one in its error.
fn import_state(s: &State, daemon: Option<&str>, tag: String, mut from: usize) -> Result<Option<String>> {
    // Docker's prune age is the image's creation time. The build's reproducible timestamp is not its cache age.
    let mut cfg = s.cfg.clone();
    cfg["created"] = json!(crate::rfc3339(std::time::UNIX_EPOCH.elapsed()?.as_secs()));
    cfg["config"]["Labels"][docker_cache::LABEL_KEY] = json!("image");
    let blobs = node_cache("blobs");
    loop {
        let files: Vec<Option<PathBuf>> = s.layers.iter().enumerate().map(|(i, b)| (i >= from).then(|| b.local.clone()
            .or_else(|| blobs.as_ref().map(|d| d.join(b.digest.trim_start_matches("sha256:"))).filter(|p| p.is_file()))).flatten()).collect();
        match docker_load(daemon, &tag, &cfg, &s.layers, &files)? {
            None => {
                if std::env::var_os("IMGBUILD_TRACE").is_some() {
                    eprintln!("  trace load: {} of {} layer files", files.iter().flatten().count(), files.len());
                }
                return Ok(Some(tag));
            }
            Some(n) if n < from => from = n,
            Some(_) => return Ok(None),
        }
    }
}

/// Loads `cfg` as `tag` with the layer files given: None when loaded, else the first layer left out that the
/// daemon lacks. The archive is both an OCI layout, whose left-out layers a containerd image store finds by
/// digest, and a `docker save` archive, whose left-out layers the other stores find by diff id.
fn docker_load(daemon: Option<&str>, tag: &str, cfg: &Value, layers: &[Blob], files: &[Option<PathBuf>]) -> Result<Option<usize>> {
    let blob = |digest: &str| format!("blobs/sha256/{}", digest.trim_start_matches("sha256:"));
    let names: Vec<String> = layers.iter().zip(files).enumerate()
        .map(|(i, (l, f))| if f.is_some() { blob(&l.digest) } else { format!("absent/{i}.tar") }).collect();
    let (config, config_digest, image) = image_bytes(cfg, layers, None, false);
    let image_digest = sha(&image);
    let manifest = serde_json::to_vec(&json!([{"Config": blob(&config_digest), "RepoTags": [tag], "Layers": names}]))?;
    let index = serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": [{"mediaType": MANIFEST, "digest": image_digest, "size": image.len(),
        "annotations": {"io.containerd.image.name": format!("docker.io/library/{tag}")}}]}))?;
    let mut child = docker_cache::command(daemon).args(["load", "--quiet"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let written = (|| -> Result<()> {
        let mut t = tar::Builder::new(child.stdin.take().context("docker load stdin")?);
        for (name, data) in [("oci-layout", &br#"{"imageLayoutVersion":"1.0.0"}"#[..]), ("index.json", &index), ("manifest.json", &manifest),
            (&blob(&config_digest), &config), (&blob(&image_digest), &image)] {
            let mut hd = tar::Header::new_gnu();
            hd.set_size(data.len() as u64);
            hd.set_mode(0o644);
            t.append_data(&mut hd, name, data)?;
        }
        let mut sent = HashSet::new();
        for (f, name) in files.iter().zip(&names) {
            if let Some(p) = f && sent.insert(name) {
                t.append_path_with_name(p, name)?;
            }
        }
        t.into_inner()?;
        Ok(())
    })();
    let out = child.wait_with_output()?;
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    // A containerd image store exits with 0 and tags the image even when a layer to unpack is missing.
    let unpacked = !said.contains("Error unpacking image");
    if out.status.success() && unpacked && written.is_ok() {
        return Ok(None);
    }
    if !unpacked {
        docker_cache::remove_image(daemon, tag);
    }
    let missing = said.split("absent/").nth(1).and_then(|r| r.split(".tar").next()).and_then(|n| n.parse().ok())
        .or_else(|| said.split("content digest ").nth(1).and_then(|r| r.split(": not found").next()).and_then(|d| layers.iter().position(|l| l.digest == d)));
    if let Some(n) = missing.filter(|&n| files.get(n).is_some_and(|f| f.is_none())) {
        return Ok(Some(n));
    }
    bail!("docker load: {} {}", said.trim(), written.err().map(|e| format!("{e:#}")).unwrap_or_default())
}

fn used_image(daemon: Option<&str>, r: &str) {
    if let Some(d) = node_cache("images") {
        let id = format!("{}\n{r}", daemon.unwrap_or(""));
        let _ = fs::create_dir_all(&d).and_then(|_| put_file(&d.join(hex::encode(id)), b""));
    }
}

const KEEP_IMAGES: usize = 200;
const KEEP_BLOB_BYTES: u64 = 60 << 30;
const KEEP_SUBSET_BYTES: u64 = 20 << 30;
const MIN_FREE_BYTES: u64 = 20 << 30;

fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0)
        .then(|| (st.f_bavail as u64 * st.f_frsize as u64, st.f_blocks as u64 * st.f_frsize as u64))
}
const KEEP_STEPS: usize = 20000;

/// Least recently used first beyond the limits: docker images a RUN used, and downloaded blobs.
/// ponytail: one process prunes while another may be about to use the image; `docker run --pull missing`
/// then pulls it again. Limits are fixed; move them to flags if a node's disk calls for it.
fn prune_node_cache() {
    if let Some(d) = node_cache("tmp") {
        let fsname = Command::new("stat").args(["-f", "-c", "%T"]).arg(&d).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        eprintln!("profile: scratch filesystem {fsname}");
    }
    // ponytail: at most once a minute while the disk has room; listing the cache costs ~20 ms a time.
    let mark = node_cache("pruned");
    let recent = mark.as_ref().and_then(|m| fs::metadata(m).ok()?.modified().ok()?.elapsed().ok()).is_some_and(|a| a.as_secs() < 60);
    let space = node_cache("").and_then(|d| disk_space(&d));
    let low_disk = space.is_some_and(|(free, total)| free < total / 5);
    if recent && space.is_some_and(|(free, _)| free > MIN_FREE_BYTES) {
        return;
    }
    let _s = crate::prof::span("prune", String::new);
    if !recent && let Some(m) = &mark {
        let _ = put_file(m, b"");
        docker_cache::prune(None, low_disk);
        let mut daemons = [docker_for("amd64"), docker_for("arm64")];
        if daemons[0] == daemons[1] { daemons[1] = None; }
        for host in daemons.iter().flatten() {
            docker_cache::prune(Some(host), false);
        }
    }
    if let Some(dir) = node_cache("direct") { DirectLayer::prune(&dir); }
    for d in ["dirs", "copyseeds", "blobs", ""] {
        for e in node_cache(d).and_then(|d| fs::read_dir(d).ok()).into_iter().flatten().flatten() {
            let old = e.metadata().ok().and_then(|m| m.modified().ok()?.elapsed().ok()).is_some_and(|a| a.as_secs() > 3600);
            if old && e.path().extension().is_some_and(|x| x.to_string_lossy().starts_with("tmp-")) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    // Scratch directories of runs that were killed before cleaning up.
    for e in node_cache("tmp").and_then(|d| fs::read_dir(d).ok()).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with("del-") || e.metadata().ok().and_then(|m| m.modified().ok()?.elapsed().ok()).is_some_and(|a| a.as_secs() > 6 * 3600) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    let lru = |name: &str| -> Vec<(std::time::SystemTime, u64, PathBuf)> {
        let mut v: Vec<_> = node_cache(name).and_then(|d| fs::read_dir(d).ok()).into_iter().flatten().flatten()
            .filter_map(|e| { let m = e.metadata().ok()?; Some((m.modified().ok()?, m.len(), e.path())) })
            .filter(|(_, _, p)| p.extension().is_none())
            .map(|(t, n, p)| (t, n + fs::metadata(plain_of(&p)).map_or(0, |m| m.len()), p))
            .collect();
        v.sort();
        v
    };
    let images = lru("images");
    let _i = crate::prof::span("prune-images", || format!("{} of {}", images.len().saturating_sub(KEEP_IMAGES), images.len()));
    for (_, _, p) in images.iter().take(images.len().saturating_sub(KEEP_IMAGES)) {
        let id = p.file_name().and_then(|n| hex::decode(n.to_string_lossy().as_bytes()).ok()).map(|b| String::from_utf8_lossy(&b).into_owned());
        if let Some((daemon, r)) = id.as_deref().and_then(|i| i.split_once('\n'))
            && docker_cache::remove_image((!daemon.is_empty()).then_some(daemon), r)
        {
            let _ = fs::remove_file(p);
        }
    }
    for d in ["steps", "copyseeds"] {
        let steps = lru(d);
        for (_, _, p) in steps.iter().take(steps.len().saturating_sub(KEEP_STEPS)) {
            let _ = fs::remove_file(p);
        }
    }
    for (dir, keep) in [("subsets", KEEP_SUBSET_BYTES), ("blobs", KEEP_BLOB_BYTES)] {
        let files = lru(dir);
        let mut total: u64 = files.iter().map(|b| b.1).sum();
        let free = node_cache(dir).and_then(|d| disk_space(&d)).map_or(u64::MAX, |(free, _)| free);
        let keep = keep.min(total.saturating_sub(MIN_FREE_BYTES.saturating_sub(free)));
        let mut sp = crate::prof::span("prune-files", || format!("{dir}: {:.1} GB kept at most {:.1} GB", total as f64 / 1e9, keep as f64 / 1e9));
        let n0 = total;
        for (_, n, p) in &files {
            if total <= keep {
                break;
            }
            let _ = fs::remove_file(p);
            let _ = fs::remove_file(plain_of(p));
            total -= n;
        }
        crate::prof::note(&mut sp, &format!("removed {:.1} GB", (n0 - total) as f64 / 1e9));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_layer_is_pinned_by_the_reader_and_never_replaces_an_owner() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("imgbuild-direct-{}", uniq()));
        let dir = root.join("direct");
        fs::create_dir_all(&root)?;
        let source = &root.join("layer");
        fs::write(source, b"layer")?;
        let digest = sha(b"layer");
        let repo = "team/app";
        let path = dir.join(format!("{}-{}", &sha(repo.as_bytes())[7..], &digest[7..]));
        let owner = DirectLayer::link(&dir, repo, &digest, source).unwrap();
        let reader = File::open(&path)?;
        assert_eq!(reader.metadata()?.ino(), fs::metadata(source)?.ino());
        let other = root.join("other");
        fs::copy(source, &other)?;
        assert!(DirectLayer::link(&dir, repo, &digest, &other).is_none());
        assert_eq!(fs::metadata(&path)?.ino(), reader.metadata()?.ino());
        fs::remove_file(&path)?;
        let replacement = DirectLayer::link(&dir, repo, &digest, &other).unwrap();
        drop(owner);
        assert!(path.exists());
        drop(replacement);
        assert!(!path.exists());
        fs::remove_file(source)?;
        assert_eq!(reader.metadata()?.len(), 5);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn direct_layer_prunes_only_stale_unlocked_links() -> Result<()> {
        let root = std::env::temp_dir().join(format!("imgbuild-direct-prune-{}", uniq()));
        let dir = root.join("direct");
        fs::create_dir_all(&root)?;
        let layer = root.join("layer");
        let source = File::create(&layer)?;
        source.set_modified(std::time::UNIX_EPOCH)?;
        let link = DirectLayer::link(&dir, "repo", &sha(b""), &layer).unwrap();
        assert!(link.file.metadata()?.modified()?.elapsed()?.as_secs() < 3600);
        source.set_modified(std::time::UNIX_EPOCH)?;
        DirectLayer::prune(&dir);
        assert!(link.path.exists());
        drop(link);
        let stale = dir.join("stale");
        fs::hard_link(&layer, &stale)?;
        let fresh = dir.join("fresh");
        File::create(&fresh)?;
        DirectLayer::prune(&dir);
        assert!(!stale.exists());
        assert!(fresh.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn archive_context_matches_directory_copy() -> Result<()> {
        let root = std::env::temp_dir().join(format!("imgbuild-context-{}", uniq()));
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/main"), b"run")?;
        fs::set_permissions(root.join("src/main"), fs::Permissions::from_mode(0o755))?;
        fs::write(root.join("src/.wh.file"), b"not a whiteout")?;
        fs::write(root.join("src/skip"), b"ignored")?;
        std::os::unix::fs::symlink("main", root.join("src/link"))?;
        let mut tar = tar::Builder::new(Vec::new());
        tar.follow_symlinks(false);
        tar.append_dir_all("src", root.join("src"))?;
        let mut files = Files::context_tar(&tar.into_inner()?[..])?;
        files.ignore = Ignore::parse("src/skip");
        let archive = Tree::Image(&files);
        let dir = Tree::Context(&root, &files.ignore);
        let sources = ["src".into()];
        assert_eq!(context_key(dir, &sources)?, context_key(archive, &sources)?);
        let digest = |t: Tree<'_>| -> Result<String> {
            let mut entries = t.copy_entries(&sources, "/app/", None, None)?;
            assert_eq!(entries.len(), 3);
            for_context(&mut entries);
            Ok(write_layer(&entries, &root, Target::default())?.digest)
        };
        assert_eq!(digest(dir)?, digest(archive)?);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn cache_metadata_survives_a_manifest_round_trip_without_leaking_into_the_image() -> Result<()> {
        let source = Ref::parse("localhost/test:latest")?;
        let ids = [json!(sha(b"uncompressed"))];
        let manifest = json!({"layers": [{
            "digest": sha(b"compressed"), "size": 10, "mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip",
            "annotations": {"imgbuild.dirs": r#"{"app":[1000,1000,493,1]}"#}
        }]});
        assert!(remote_layers(&source, &manifest, &[]).is_err());
        let layers = remote_layers(&source, &manifest, &ids)?;
        let cfg = json!({"rootfs": {"type": "layers", "diff_ids": ids}});
        for key in [None, Some("step")] {
            let (body, digest, bytes) = image_bytes(&cfg, &layers, key, false);
            assert_eq!(digest, sha(&body));
            let m: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(m["config"]["digest"], digest);
            assert_eq!(m["layers"][0]["mediaType"], "application/vnd.oci.image.layer.v1.tar+gzip");
            if let Some(key) = key {
                assert_eq!(m["annotations"]["imgbuild.key"], key);
                assert_eq!(m["layers"][0]["annotations"]["imgbuild.diff_id"], ids[0]);
                assert_eq!(remote_layers(&source, &m, &ids)?[0].dirs.as_ref().unwrap()["app"].uid, 1000);
            } else {
                assert!(m.get("annotations").is_none() && m["layers"][0].get("annotations").is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn coordinated_reader_can_join_one_sealed_slot_late() -> Result<()> {
        let root = std::env::temp_dir().join(format!("imgbuild-late-{}", uniq()));
        let previous = Arc::new(Mutex::new(None));
        let build = |slot| -> Result<_> {
            let mut owner = GrowingLayer::new(&root, "team/app", &format!("build-ocean-warm-amd64-{slot}"));
            owner.previous = Some(previous.clone());
            owner.arm(slot).unwrap();
            let owner = Arc::new(owner);
            let target = Target { growing: Some(Arc::downgrade(&owner)), ..Target::default() };
            let layer = write_layer(&[], &root, target)?;
            Ok((owner.path.clone(), layer))
        };
        let (first, layer) = build(1)?;
        assert_eq!(sha(&fs::read(&first)?), layer.digest);
        let upload = DirectLayer::link(&root, "team/app", &layer.digest, &layer.path).unwrap();
        let (second, _) = build(2)?;
        assert!(!first.exists() && second.exists() && upload.path.exists());
        previous.lock().unwrap().take();
        assert!(!second.exists());
        drop(upload);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn coordinated_slots_follow_the_fresh_descriptor_not_the_layer_index() -> Result<()> {
        let root = std::env::temp_dir().join(format!("imgbuild-slots-{}", uniq()));
        let arm = || GrowingLayer::new(&root, "team/app", "build-ocean-warm-amd64-2");
        let mut owner = arm();
        owner.arm(2).unwrap();
        let mut reader = File::open(&owner.path)?;
        assert!(arm().arm(2).is_none());
        let owner = Arc::new(owner);
        let target = Target { growing: Some(Arc::downgrade(&owner)), ..Default::default() };
        let build = |target| write_layer(&[], &root, target).map(|l| local_blob(l, Default::default()));
        let base = build(Target::default())?;
        let fresh = build(target.clone())?;
        let mut bytes = vec![];
        reader.read_to_end(&mut bytes)?;
        assert_eq!(sha(&bytes), fresh.digest);
        assert!(!owner.path.exists());
        let split = build(target)?;
        let layers = [base.clone(), base, fresh, split];
        let (_, _, bytes) = image_bytes(&json!({}), &layers, None, true);
        let m: Value = serde_json::from_slice(&bytes)?;
        let slots: Vec<_> = m["layers"].as_array().unwrap().iter().map(|l| l["annotations"]["imgbuild.slot"].as_str()).collect();
        assert_eq!(slots, [None, None, Some("2"), None]);
        let mut cancelled = arm();
        cancelled.arm(2).unwrap();
        drop(cancelled);
        assert!(!owner.path.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn only_small_image_configs_are_embedded_when_requested() -> Result<()> {
        use base64::Engine;
        let limit = crate::INLINE_CONFIG_LIMIT;
        for (size, key, inline, embedded) in [(limit, None, true, true), (limit + 1, None, true, false), (64, Some("step"), true, false), (64, None, false, false)] {
            let cfg = json!({"x": "x".repeat(size - 8)});
            let (body, digest, bytes) = image_bytes(&cfg, &[], key, inline);
            let m: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(body.len(), size);
            assert_eq!(m["config"]["digest"], digest);
            assert_eq!(m["config"]["size"], size);
            assert_eq!(m["config"]["data"].is_string(), embedded);
            if embedded {
                assert_eq!(base64::engine::general_purpose::STANDARD.decode(m["config"]["data"].as_str().unwrap())?, body);
            }
        }
        Ok(())
    }

    #[test]
    fn context_digest_sees_a_rewrite_with_the_same_size_and_mtime() {
        let d = std::env::temp_dir().join(format!("imgbuild-sums-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let f = d.join("a");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::write(&f, "one").unwrap();
        File::options().write(true).open(&f).unwrap().set_modified(old).unwrap();
        let a = context_digest(&f).unwrap();
        assert_eq!(context_digest(&f).unwrap(), a);
        fs::write(&f, "two").unwrap();
        File::options().write(true).open(&f).unwrap().set_modified(old).unwrap();
        assert_ne!(context_digest(&f).unwrap(), a);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn list_dir_sees_a_new_entry_under_the_same_mtime() {
        let d = std::env::temp_dir().join(format!("imgbuild-dirs-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::write(d.join("a"), "").unwrap();
        File::open(&d).unwrap().set_modified(old).unwrap();
        assert_eq!(list_dir(&d).unwrap(), ["a"]);
        fs::write(d.join("b"), "").unwrap();
        File::open(&d).unwrap().set_modified(old).unwrap();
        let mut v = list_dir(&d).unwrap();
        v.sort();
        assert_eq!(v, ["a", "b"]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reads_free_disk_space() {
        assert!(disk_space(Path::new("/tmp")).is_some_and(|(free, total)| free > 0 && free <= total));
    }

    #[tokio::test]
    async fn killed_builder_releases_run_lock() -> Result<()> {
        use std::time::Duration;

        const HOLDER_DIR: &str = "IMGBUILD_TEST_RUN_LOCK_HOLDER_DIR";
        if let Some(dir) = std::env::var_os(HOLDER_DIR) {
            let dir = PathBuf::from(dir);
            let _lock = lock_run(&dir, "key", "holder").await?;
            fs::write(dir.join("ready"), b"")?;
            std::future::pending::<()>().await;
            unreachable!();
        }

        let dir = std::env::temp_dir().join(format!("imgbuild-run-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut holder = Command::new(std::env::current_exe()?)
            .args(["--exact", "exec::tests::killed_builder_releases_run_lock"])
            .env(HOLDER_DIR, &dir)
            .stdout(Stdio::null())
            .spawn()?;
        let ready = tokio::time::timeout(Duration::from_secs(10), async {
            while !dir.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await;
        let blocked = ready.is_ok() && tokio::time::timeout(
            Duration::from_millis(50), lock_run(&dir, "key", "waiter"),
        ).await.is_err();
        holder.kill()?;
        holder.wait()?;
        ready?;
        assert!(blocked, "a live builder must exclude another builder of the same step");
        tokio::time::timeout(Duration::from_secs(5), lock_run(&dir, "key", "waiter")).await??;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    #[ignore = "needs a local Docker daemon"]
    fn docker_loads_only_the_layers_it_lacks() -> Result<()> {
        let d = std::env::temp_dir().join(format!("imgbuild-load-{}", uniq()));
        let layer = |name: &str| -> Result<Blob> {
            fs::create_dir_all(&d)?;
            let file = d.join(name);
            fs::write(&file, format!("{name} {}", uniq()))?;
            let l = crate::layer::build(&crate::layer::Source { key: None, src: &file, dest: name, uid: 0, gid: 0, epoch: 0, exclude: &[] }, &d.join("layers"))?;
            Ok(local_blob(l, Default::default()))
        };
        let layers = [layer("a")?, layer("b")?, layer("c")?];
        let arch = arch_of(match std::env::consts::ARCH { "aarch64" => "linux/arm64", _ => "linux/amd64" }).to_string();
        let tag = |n: &str| format!("imgbuild-test:{}-{n}", d.file_name().unwrap().to_string_lossy());
        let load = |n: &str, layers: &[Blob], omit: usize| {
            let cfg = with_diff_ids(&json!({"os": "linux", "architecture": arch, "config": {"Cmd": ["/none"]}}), layers);
            let files: Vec<_> = layers.iter().enumerate().map(|(i, l)| l.local.clone().filter(|_| i >= omit)).collect();
            docker_load(None, &tag(n), &cfg, layers, &files)
        };
        let exists = |n: &str| Command::new("docker").args(["image", "inspect", &tag(n)]).output().unwrap().status.success();
        assert_eq!(load("base", &layers[..1], 1)?, Some(0));
        assert!(!exists("base"));
        assert_eq!(load("base", &layers[..1], 0)?, None);
        assert_eq!(load("top", &layers, 3)?, Some(1));
        assert!(!exists("top"));
        assert_eq!(load("top", &layers, 1)?, None);
        let name = format!("imgbuild-test-{}", uniq());
        sh(Command::new("docker").args(["create", "--name", &name, &tag("top")]))?;
        for f in ["a", "b", "c"] {
            let out = Command::new("docker").args(["cp", &format!("{name}:/{f}"), "-"]).output()?;
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains(&format!("{f} {}", uniq())), "{f} is not in the image");
        }
        sh(Command::new("docker").args(["rm", &name]))?;
        for n in ["top", "base"] { assert!(docker_cache::remove_image(None, &tag(n))); }
        fs::remove_dir_all(&d)?;
        Ok(())
    }

    #[test]
    fn a_load_waits_only_for_imports_of_layers_below_it() {
        let state = |names: &[&str]| State {
            layers: names.iter().map(|n| Blob { slot: None, shared_copy: false, digest: n.to_string(), diff_id: String::new(), size: 0, media_type: String::new(),
                host: String::new(), repo: String::new(), local: None, upload: None, dirs: None }).collect(),
            cfg: Value::Null, key: String::new(),
        };
        let first = Importing::start(None, &state(&["base", "deps"]));
        let second = Importing::start(None, &state(&["base", "deps"]));
        Importing::wait(None, &state(&["base", "other"]));
        Importing::wait(None, &state(&["other", "base", "deps"]));
        Importing::wait(Some("remote"), &state(&["base", "deps", "src"]));
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            Importing::wait(None, &state(&["base", "deps", "src"]));
            tx.send(()).unwrap();
        });
        let short = std::time::Duration::from_millis(100);
        assert!(rx.recv_timeout(short).is_err());
        drop(first);
        assert!(rx.recv_timeout(short).is_err());
        drop(second);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn one_load_of_a_state_at_a_time() {
        let d = std::env::temp_dir().join(format!("imgbuild-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        // This process's other tests do not read IMGBUILD_CACHE_DIR.
        unsafe { std::env::set_var("IMGBUILD_CACHE_DIR", &d) };
        let inside = std::sync::atomic::AtomicUsize::new(0);
        let max = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let _g = lock_load("abc123def456").unwrap();
                    let n = inside.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    max.fetch_max(n, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(40));
                    inside.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
        });
        unsafe { std::env::remove_var("IMGBUILD_CACHE_DIR") };
        let _ = fs::remove_dir_all(&d);
        assert_eq!(max.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn expands_like_docker() {
        let v: BTreeMap<String, String> = [("A".to_string(), "1".to_string()), ("E".to_string(), String::new())].into();
        assert_eq!(expand("$A/${A}/${B:-d}/${A:+x}/${E:-e}/\\$A", &v), "1/1/d/x/e/$A");
    }

    #[test]
    fn globs_and_ignores() {
        assert!(fnmatch(b"libstdc++.so.6*", b"libstdc++.so.6.0.33"));
        assert!(fnmatch(b"*-linux-gnu", b"aarch64-linux-gnu"));
        assert!(!fnmatch(b"[!a]*", b"abc"));
        let i = Ignore(vec![(false, vec!["**".into(), "node_modules".into()]), (false, vec![".venv".into()]), (true, vec![".venv".into(), "keep".into()])]);
        assert!(i.excluded("a/b/node_modules/x.js"));
        assert!(i.excluded(".venv/lib"));
        assert!(!i.excluded(".venv/keep"));
        assert!(!i.excluded("src/main.py"));
    }

    #[test]
    fn a_context_copy_keeps_the_source_mtime() {
        let root = std::env::temp_dir().join(format!("imgbuild-mt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let f = File::create(root.join("build.rs")).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000)).unwrap();
        std::os::unix::fs::symlink("/../build.rs", root.join("alias")).unwrap();
        let e = Tree::Context(&root, &Ignore(vec![])).copy_entries(&["*.rs".into(), "alias".into()], "/src/", None, None).unwrap();
        assert_eq!(e[1].path, "src/alias");
        assert!(matches!(&e[1].kind, Kind::File(path) if path == &root.join("build.rs")));
        assert_eq!(missing_parents(&e, "src"), ["src"]);
        assert_eq!(e.iter().find(|e| e.path == "src/build.rs").map(|e| e.meta.mtime), Some(1_800_000_000));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_delta_that_only_restates_the_copy_is_redundant() {
        let root = std::env::temp_dir().join(format!("imgbuild-rd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mk = |name: &str, entries: &[(&str, &str, u64)]| -> PathBuf {
            let p = root.join(name);
            let mut b = tar::Builder::new(File::create(&p).unwrap());
            for (path, data, mtime) in entries {
                let mut hd = tar::Header::new_gnu();
                hd.set_mode(0o644);
                hd.set_uid(0);
                hd.set_gid(0);
                hd.set_mtime(*mtime);
                hd.set_size(data.len() as u64);
                b.append_data(&mut hd, path, data.as_bytes()).unwrap();
            }
            b.finish().unwrap();
            p
        };
        let old = vec![mk("o1.tar", &[("v/.lock", "", 1), ("v/a", "A", 1)]), mk("o2.tar", &[("v/a", "B", 2)])];
        assert!(redundant(&mk("d1.tar", &[("v/.lock", "", 9)]), &old).unwrap());
        assert!(redundant(&mk("d2.tar", &[("v/a", "B", 9)]), &old).unwrap());
        assert!(!redundant(&mk("d3.tar", &[("v/a", "A", 9)]), &old).unwrap(), "the newer layer's v/a counts");
        assert!(!redundant(&mk("d4.tar", &[("v/new", "", 9)]), &old).unwrap());
        assert!(!redundant(&mk("d5.tar", &[("v/.wh.a", "", 9)]), &old).unwrap());
        let hidden = vec![old[0].clone(), mk("o3.tar", &[("v/.wh.a", "", 3)])];
        assert!(!redundant(&mk("d6.tar", &[("v/a", "A", 9)]), &hidden).unwrap(), "a whited-out file is not in the copy");
        let opaque = vec![old[0].clone(), mk("opaque.tar", &[("v/.wh..wh..opq", "", 4)])];
        assert!(!redundant(&root.join("d6.tar"), &opaque).unwrap());
        let sibling = vec![old[0].clone(), mk("sibling.tar", &[(".wh.v2", "", 4)])];
        assert!(redundant(&root.join("d6.tar"), &sibling).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_delta_maps_a_source_change_onto_its_copy() {
        let root = std::env::temp_dir().join(format!("imgbuild-cd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mk = |name: &str, entries: &[(&str, Option<&str>)]| -> PathBuf {
            let p = root.join(name);
            let mut b = tar::Builder::new(File::create(&p).unwrap());
            for (path, data) in entries {
                let mut hd = tar::Header::new_gnu();
                hd.set_mode(0o640);
                hd.set_uid(7);
                hd.set_gid(7);
                hd.set_mtime(1);
                match data {
                    Some(d) => {
                        hd.set_size(d.len() as u64);
                        b.append_data(&mut hd, path, d.as_bytes()).unwrap();
                    }
                    None => {
                        hd.set_entry_type(tar::EntryType::Directory);
                        hd.set_size(0);
                        b.append_data(&mut hd, format!("{path}/"), io::empty()).unwrap();
                    }
                }
            }
            b.finish().unwrap();
            p
        };
        let delta = mk("d.tar", &[("app", None), ("app/.venv", None), ("app/.venv/x", Some("X")), ("app/.venv/.wh.old", Some("")), ("app/.venv/sub/.wh..wh..opq", Some("")), ("other/y", Some("y"))]);
        let p = vec!["app/.venv".to_string()];
        let map = |fresh| CopyMap { src: "app/.venv".into(), dest: "srv/venv".into(), chown: Some((1000, 1000)), chmod: None, fresh };
        let out = root.join("out");
        let Delta::Layer(l, dirs) = copy_delta(&delta, &p, Some(&map(true)), &out).unwrap() else { panic!("no layer") };
        let got: Vec<(String, u64)> = tar::Archive::new(open_layer(&l.path).unwrap()).entries().unwrap()
            .map(|e| { let e = e.unwrap(); (norm_path(&e.path().unwrap()), e.header().uid().unwrap()) }).collect();
        assert_eq!(got, vec![("srv/venv/x".into(), 1000), ("srv/venv/.wh.old".into(), 0), ("srv/venv/sub/.wh..wh..opq".into(), 0)]);
        assert!(!dirs.contains_key("srv/venv"), "the destination directory is not the source's (BuildKit)");
        assert!(matches!(copy_delta(&delta, &p, Some(&map(false)), &out).unwrap(), Delta::Unsafe), "whiteouts over a destination that held files before");
        assert!(matches!(copy_delta(&delta, &p, None, &out).unwrap(), Delta::Unsafe), "a glob copy is not mapped");
        assert!(matches!(copy_delta(&delta, &["usr/lib".into()], None, &out).unwrap(), Delta::Untouched));
        let moved = mk("m.tar", &[("app/.wh..venv", Some(""))]);
        assert!(matches!(copy_delta(&moved, &p, Some(&map(true)), &out).unwrap(), Delta::Unsafe), "the source itself removed");
        let link = mk("s.tar", &[("app", Some("not a dir"))]);
        assert!(matches!(copy_delta(&link, &p, Some(&map(true)), &out).unwrap(), Delta::Unsafe), "a file above the source");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_kept_layer_tar_cut_short_is_made_again() {
        let root = std::env::temp_dir().join(format!("imgbuild-short-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let layer = root.join("l");
        let mut b = tar::Builder::new(File::create(&layer).unwrap());
        for (path, data) in [("app/a", vec![1u8; 3000]), ("app/b", b"bb".to_vec())] {
            let mut hd = tar::Header::new_gnu();
            hd.set_size(data.len() as u64);
            hd.set_mode(0o644);
            hd.set_uid(0);
            hd.set_gid(0);
            hd.set_mtime(0);
            b.append_data(&mut hd, path, data.as_slice()).unwrap();
        }
        b.finish().unwrap();
        drop(b);
        let whole = fs::read(&layer).unwrap();
        // Inside a's data, and right after it, where b's header was.
        for cut in [1500, 512 + 3072] {
            fs::write(plain_of(&layer), &whole[..cut]).unwrap();
            let files = extract(&root.join("fs"), std::slice::from_ref(&layer), &[]).unwrap();
            assert_eq!(files.read("app/a").unwrap(), vec![1u8; 3000]);
            assert_eq!(files.read("app/b").unwrap(), b"bb");
            assert!(!plain_of(&layer).exists());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keep_leaves_a_cached_file_in_place() {
        let root = std::env::temp_dir().join(format!("imgbuild-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (t, c) = (root.join("t"), root.join("subsets/c"));
        fs::create_dir_all(c.parent().unwrap()).unwrap();
        fs::write(&t, "new").unwrap();
        fs::write(&c, "in use").unwrap();
        keep(&t, &c).unwrap();
        assert_eq!(fs::read(&c).unwrap(), b"in use");
        fs::remove_file(&c).unwrap();
        keep(&t, &c).unwrap();
        assert_eq!(fs::read(&c).unwrap(), b"new");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keeps_a_hard_link_whose_target_is_outside_the_copied_paths() {
        let root = std::env::temp_dir().join(format!("imgbuild-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let layer = root.join("l.tar");
        let mut b = tar::Builder::new(File::create(&layer).unwrap());
        let mut hd = tar::Header::new_gnu();
        hd.set_size(3);
        hd.set_mode(0o644);
        hd.set_uid(0);
        hd.set_gid(0);
        hd.set_mtime(0);
        b.append_data(&mut hd, "root/.cache/uv/x.py", &b"abc"[..]).unwrap();
        let mut hd = tar::Header::new_gnu();
        hd.set_entry_type(tar::EntryType::Link);
        hd.set_size(0);
        hd.set_mode(0o644);
        hd.set_uid(0);
        hd.set_gid(0);
        hd.set_mtime(0);
        b.append_link(&mut hd, "app/.venv/lib/x.py", "root/.cache/uv/x.py").unwrap();
        b.finish().unwrap();
        drop(b);
        let files = extract(&root.join("fs"), std::slice::from_ref(&layer), &["app/.venv".into()]).unwrap();
        assert_eq!(files.read("app/.venv/lib/x.py").unwrap(), b"abc");
        let sub = root.join("sub.tar");
        layer_subset(&layer, &["app/.venv".into()], &sub).unwrap();
        let files = extract(&root.join("fs2"), &[sub], &[]).unwrap();
        assert_eq!(files.read("app/.venv/lib/x.py").unwrap(), b"abc");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn put_file_keeps_the_inode_when_the_content_is_the_same() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("imgbuild-put-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let f = root.join("memo");
        put_file(&f, b"one").unwrap();
        let ino = fs::metadata(&f).unwrap().ino();
        put_file(&f, b"one").unwrap();
        assert_eq!((fs::read(&f).unwrap(), fs::metadata(&f).unwrap().ino()), (b"one".to_vec(), ino));
        put_file(&f, b"two").unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"two");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn canonical_layers_ignore_source_order_and_new_mtimes() {
        let root = std::env::temp_dir().join(format!("imgbuild-canon-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        fs::write(&a, "one").unwrap();
        fs::write(&b, "two").unwrap();
        let ent = |p: &str, k: Kind, mtime| Entry { path: p.into(), kind: k, meta: Meta { uid: 0, gid: 0, mode: 0o644, mtime } };
        let layer = |mut v: Vec<Entry>, n: &str| {
            canonical(&mut v, 1000);
            write_layer(&v, &root.join(n), Target::default()).unwrap().digest
        };
        let x = vec![ent("d", Kind::Dir, 5000), ent("d/a", Kind::File(a.clone()), 5000), ent("d/b", Kind::File(b.clone()), 7)];
        let y = vec![ent("d/b", Kind::File(b), 7), ent("d/a", Kind::File(a), 9000), ent("d", Kind::Dir, 1234)];
        assert_eq!(layer(x, "x"), layer(y, "y"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn context_copy_is_newer_than_anything_below_and_reproducible() {
        let root = std::env::temp_dir().join(format!("imgbuild-ctx-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let a = root.join("a");
        fs::write(&a, "one").unwrap();
        let ent = |mtime| Entry { path: "d/a".into(), kind: Kind::File(a.clone()), meta: Meta { uid: 0, gid: 0, mode: 0o644, mtime } };
        let layer = |mtime, n: &str| {
            let mut v = vec![ent(mtime)];
            for_context(&mut v);
            assert_eq!(v[0].meta.mtime, CONTEXT_MTIME);
            canonical(&mut v, CONTEXT_MTIME);
            write_layer(&v, &root.join(n), Target::default()).unwrap().digest
        };
        assert_eq!(layer(1_700_000_000, "x"), layer(1_800_000_000, "y"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn split_by_package_keeps_a_packages_files_together_and_is_stable() {
        let ent = |p: &str, dir: bool| Entry { path: p.into(), kind: if dir { Kind::Dir } else { Kind::Link(PathBuf::from("x")) }, meta: Meta { uid: 1, gid: 1, mode: 0o755, mtime: 0 } };
        let sp = "app/.venv/lib/python3.14/site-packages";
        let mk = |pk: &[&str]| {
            let mut v = vec![ent("app", true), ent("app/.venv", true), ent("app/.venv/lib", true), ent("app/.venv/lib/python3.14", true), ent(sp, true), ent("app/.venv/bin", true), ent("app/.venv/bin/python", false)];
            for p in pk {
                v.push(ent(&format!("{sp}/{p}"), true));
                v.push(ent(&format!("{sp}/{p}/__init__.py"), false));
                v.push(ent(&format!("{sp}/{p}-1.0.dist-info"), true));
                v.push(ent(&format!("{sp}/{p}-1.0.dist-info/METADATA"), false));
            }
            v
        };
        assert_eq!(pkg_key("a/site-packages/Foo_Bar-1.2.3.dist-info/RECORD").as_deref(), Some("foo_bar"));
        assert_eq!(pkg_key("a/site-packages/numpy.libs/libx.so").as_deref(), Some("numpy"));
        assert_eq!(pkg_key("a/site-packages/_cffi_backend.cpython-314-x86_64-linux-gnu.so").as_deref(), Some("_cffi_backend"));
        assert_eq!(pkg_key("a/mysite-packages/x"), None);
        let paths = |g: &Vec<Entry>| { let mut p: Vec<String> = g.iter().map(|e| e.path.clone()).collect(); p.sort(); p };
        let before = split_by_package(mk(&["aaa", "bbb", "ccc", "ddd"]), 8);
        let after = split_by_package(mk(&["aaa", "bbb", "ccc", "ddd", "eee"]), 8);
        let all_files: usize = before.iter().flatten().filter(|e| !matches!(e.kind, Kind::Dir)).count();
        assert_eq!(all_files, 9, "every file lands in exactly one layer");
        for g in &before {
            let have: std::collections::HashSet<&str> = g.iter().map(|e| e.path.as_str()).collect();
            assert!(g.iter().all(|e| e.path.rsplit_once('/').is_none_or(|(d, _)| have.contains(d))), "each layer carries the directories above its files");
        }
        let unchanged = before.iter().filter(|g| after.iter().any(|a| paths(a) == paths(g))).count();
        assert!(unchanged >= before.len() - 1, "adding one package changes at most its own layer: {unchanged} of {}", before.len());
        assert_eq!(split_by_package(mk(&["aaa"]), 1).len(), 1);
    }

    #[test]
    fn stamp_pyc_sets_the_recorded_source_mtime_of_timestamp_pycs_only() {
        let mut ts = vec![0u8; 20];
        ts[8..12].copy_from_slice(&1794765322u32.to_le_bytes());
        let mut hashed = ts.clone();
        hashed[4] = 1;
        let before = hashed.clone();
        stamp_pyc(&mut ts, 1704067200);
        stamp_pyc(&mut hashed, 1704067200);
        assert_eq!(u32::from_le_bytes(ts[8..12].try_into().unwrap()), 1704067200);
        assert_eq!(hashed, before, "hash-checked pycs have no mtime");
        stamp_pyc(&mut [0u8; 4], 1);
    }

    #[test]
    fn pycs_land_in_other_buckets_than_their_sources_for_some_packages() {
        let ent = |p: &str| Entry { path: p.into(), kind: Kind::Link(PathBuf::from("x")), meta: Meta { uid: 1, gid: 1, mode: 0o644, mtime: 0 } };
        let sp = "a/site-packages";
        let mut v = vec![];
        for k in 0..40 {
            v.push(ent(&format!("{sp}/p{k}/m.py")));
            v.push(ent(&format!("{sp}/p{k}/__pycache__/m.cpython-314.pyc")));
        }
        let groups = split_by_package(v, 16);
        let together = groups.iter().filter(|g| g.iter().any(|e| e.path.ends_with(".py")) && g.iter().any(|e| e.path.ends_with(".pyc"))).count();
        assert!(together < groups.len(), "pycs are spread independently of sources");
        assert_eq!(groups.iter().map(|g| g.len()).sum::<usize>(), 80 + groups.iter().map(|g| g.iter().filter(|e| matches!(e.kind, Kind::Dir)).count()).sum::<usize>());
    }

    #[test]
    fn extracts_layers_with_whiteouts_and_copies_by_docker_rules() {
        let root = std::env::temp_dir().join(format!("imgbuild-exec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mk = |name: &str, entries: &[(&str, Option<&str>, Option<&str>)]| -> PathBuf {
            let p = root.join(name);
            fs::create_dir_all(&root).unwrap();
            let mut b = tar::Builder::new(File::create(&p).unwrap());
            for (path, data, link) in entries {
                let mut hd = tar::Header::new_gnu();
                hd.set_uid(7);
                hd.set_gid(7);
                hd.set_mode(0o640);
                match (data, link) {
                    (_, Some(l)) => {
                        hd.set_entry_type(tar::EntryType::Symlink);
                        hd.set_size(0);
                        b.append_link(&mut hd, path, l).unwrap();
                    }
                    (Some(d), None) => {
                        hd.set_size(d.len() as u64);
                        b.append_data(&mut hd, path, d.as_bytes()).unwrap();
                    }
                    (None, None) => {
                        hd.set_entry_type(tar::EntryType::Directory);
                        hd.set_mode(0o755);
                        hd.set_size(0);
                        b.append_data(&mut hd, format!("{path}/"), io::empty()).unwrap();
                    }
                }
            }
            b.finish().unwrap();
            p
        };
        let base = mk("base.tar", &[("a/nested/old", Some("x"), None), ("b/old", Some("x"), None), ("ab/keep", Some("y"), None)]);
        let delta = mk("delta.tar", &[(".wh.a", Some(""), None), ("b/.wh..wh..opq", Some(""), None), ("b/new", Some("z"), None)]);
        let (merged, _) = merge_layer(&base, &delta, &root.join("merged"), Target::default()).unwrap().unwrap();
        for layers in [vec![base, delta], vec![merged.path]] {
            let fs = extract(&root.join("deleted"), &layers, &[]).unwrap();
            let entries = Tree::Image(&fs).copy_entries(&["/".into()], "/", None, None).unwrap();
            assert_eq!(entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["ab", "ab/keep", "b", "b/new"]);
            assert!(!fs.at.contains_key("a/nested/old"));
            assert!(!fs.at.contains_key("b/old"));
        }
        let l1 = mk("l1.tar", &[("usr", None, None), ("usr/lib", None, None), ("lib", None, Some("usr/lib")), ("usr/lib/a.so.1", Some("A"), None), ("usr/lib/gone", Some("x"), None), ("etc/x", Some("e"), None)]);
        let l2 = mk("l2.tar", &[("usr/lib/.wh.gone", Some(""), None), ("lib/b.so.1", Some("B"), None)]);
        let scanned = scan_dirs(&l1).unwrap();
        assert_eq!(scanned.keys().collect::<Vec<_>>(), vec!["usr", "usr/lib"]);
        let d: Dirs = Arc::new(scanned);
        let back = dirs_from(&json!({"annotations": {"imgbuild.dirs": dirs_json(&d)}})).unwrap();
        assert_eq!((back["usr/lib"].mode, back["usr/lib"].uid), (0o755, 7));
        let fs_dir = root.join("fs");
        let files = extract(&fs_dir, &[l1, l2], &["usr".into(), "lib".into()]).unwrap();
        assert!(!files.at.contains_key("usr/lib/gone"), "whiteout applied");
        assert!(!files.at.contains_key("etc/x"), "filtered by prefix");
        assert_eq!(files.read("usr/lib/b.so.1").unwrap(), b"B", "written through the /lib symlink");
        assert_eq!(files.at["usr/lib/a.so.1"].1.uid, 7);
        let e = Tree::Image(&files).copy_entries(&["/lib/*.so.1".into()], "/opt/libs/", Some((1, 2)), None).unwrap();
        let paths: Vec<&str> = e.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["opt/libs/a.so.1", "opt/libs/b.so.1"]);
        assert_eq!((e[0].meta.uid, e[0].meta.gid, e[0].meta.mode), (1, 2, 0o640));
        let d = Tree::Image(&files).copy_entries(&["/usr/lib".into()], "/x", None, None).unwrap();
        assert_eq!(d.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["x/a.so.1", "x/b.so.1"], "the destination directory is not the source's (BuildKit)");
        let l = write_layer(&d, &root.join("out"), Target::default()).unwrap();
        assert_eq!(l.digest, write_layer(&d, &root.join("out2"), Target::default()).unwrap().digest, "layers are reproducible");
        fs::remove_dir_all(&root).unwrap();
    }
}
