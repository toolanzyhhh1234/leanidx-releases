//! Data-only v0.4 reader shared by the standalone CLI, JSON Lines and MCP.
//! Paths from the workspace never select code, models or external files.
use crate::graph_delta::{self, Delta, FORMAT as DELTA};
use _native::sparse::{Builder, Index, Shard};
use anyhow::{anyhow, ensure, Context, Result};
use half::{f16, slice::HalfFloatSliceExt};
use rayon::prelude::*;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap},
    env,
    fs::{File, OpenOptions},
    io::{BufReader, Read},
    path::{Path, PathBuf},
};
use zip::{CompressionMethod, ZipArchive};

#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    target_arch = "x86_64"
))]
use crate::cuda as device;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::metal as device;

#[path = "rebind.rs"]
mod rebind;

pub const COMPACT: &str = "leanidx-source-5";
pub fn compact(m: &Value) -> bool {
    m["format"] == COMPACT || (m["format"] == DELTA && m.get("dependency_names").is_some())
}
pub fn shared(m: &Value) -> bool {
    matches!(
        m["format"].as_str(),
        Some("leanidx-source-4" | COMPACT | DELTA)
    )
}

pub type Entry = (String, String, String);
pub type Groups = BTreeMap<String, (String, Option<String>)>;
pub type Sources = BTreeMap<String, Vec<Entry>>;
pub type Links = (Vec<String>, Vec<(String, Vec<String>)>);
type Meta = (
    usize,
    String,
    usize,
    String,
    bool,
    bool,
    Option<(String, String)>,
);

#[derive(Clone, Default)]
pub struct Row {
    pub name: Arc<str>,
    pub module: Arc<str>,
    pub file: Arc<str>,
    pub kind: Arc<str>,
    pub line: usize,
    pub stmt: String,
    pub is_def: bool,
    pub is_thm: bool,
    pub private: bool,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize)]
pub enum DenseBackend {
    #[default]
    Cpu,
    Metal,
    Cuda,
}
impl DenseBackend {
    fn resolve(self) -> Self {
        if self == Self::Metal && !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            eprintln!("leanidx: Metal requires Apple Silicon macOS, using CPU");
            return Self::Cpu;
        }
        if self == Self::Cuda
            && !cfg!(all(
                any(target_os = "linux", target_os = "windows"),
                target_arch = "x86_64"
            ))
        {
            eprintln!("leanidx: CUDA requires x86-64 Windows or Linux, using CPU");
            return Self::Cpu;
        }
        self
    }
}

// The snapshot already stores binary16. On CPUs with native conversion
// keep it packed until scoring. Older machines use a single software
// conversion at load time.
pub enum DenseBlock {
    Packed(Vec<f16>),
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            any(target_os = "linux", target_os = "windows"),
            target_arch = "x86_64"
        )
    ))]
    Device(device::Matrix),
    Expanded(Vec<f32>),
}

impl DenseBlock {
    pub(crate) fn accelerated() -> bool {
        #[cfg(target_arch = "x86_64")]
        return std::arch::is_x86_feature_detected!("f16c");
        #[cfg(target_arch = "aarch64")]
        return std::arch::is_aarch64_feature_detected!("fp16");
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        false
    }

    fn decode(bytes: &[u8], packed: bool) -> Result<Self> {
        ensure!(bytes.len().is_multiple_of(512), "invalid dense byte count");
        let values = bytes
            .chunks_exact(2)
            .map(|v| f16::from_le_bytes([v[0], v[1]]));
        ensure!(values.clone().all(|x| x.is_finite()), "invalid dense value");
        Ok(if packed {
            Self::Packed(values.collect())
        } else {
            Self::Expanded(values.map(f16::to_f32).collect())
        })
    }

    pub(crate) fn for_backend(self, backend: DenseBackend) -> Self {
        if backend == DenseBackend::Cuda {
            #[cfg(all(
                any(target_os = "linux", target_os = "windows"),
                target_arch = "x86_64"
            ))]
            if let Self::Packed(data) = self {
                return match device::Matrix::upload(data) {
                    Ok(matrix) => Self::Device(matrix),
                    Err(data) => Self::Packed(data),
                };
            }
        } else if backend == DenseBackend::Metal {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            if let Self::Packed(data) = &self {
                if let Some(matrix) = device::Matrix::upload(data) {
                    return Self::Device(matrix);
                }
            }
        }
        self
    }

    fn len(&self) -> usize {
        match self {
            #[cfg(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(
                    any(target_os = "linux", target_os = "windows"),
                    target_arch = "x86_64"
                )
            ))]
            Self::Device(matrix) => matrix.packed().len(),
            Self::Packed(block) => block.len(),
            Self::Expanded(block) => block.len(),
        }
    }
}

// Global row numbers can shift after any edit. Keep the expensive decoded
// matrix in package order. Only this compact indirection changes on reload.
#[derive(Default)]
pub struct DenseRows {
    blocks: Vec<Arc<DenseBlock>>,
    rows: Vec<(u32, u32)>,
}
impl DenseRows {
    pub fn new(n: usize) -> Self {
        Self {
            blocks: Vec::new(),
            rows: vec![(u32::MAX, 0); n],
        }
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn bind(&mut self, block: Arc<DenseBlock>, targets: &[i32]) -> Result<()> {
        ensure!(block.len() == targets.len() * 256, "invalid dense block");
        let shard = u32::try_from(self.blocks.len())?;
        for (offset, &target) in targets.iter().enumerate() {
            if target < 0 {
                continue;
            }
            let slot = self
                .rows
                .get_mut(target as usize)
                .context("invalid dense target")?;
            ensure!(slot.0 == u32::MAX, "duplicate dense target");
            *slot = (shard, u32::try_from(offset)?);
        }
        self.blocks.push(block);
        Ok(())
    }
    // Scores stay in package order. Apply the current row mapping and scope
    // only when gathering, including after an incremental ownership change.
    pub fn device_scores(&self, query: &[f32], visible: &[bool]) -> Vec<Vec<f32>> {
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(
                any(target_os = "linux", target_os = "windows"),
                target_arch = "x86_64"
            )
        ))]
        if self
            .blocks
            .iter()
            .any(|b| matches!(**b, DenseBlock::Device(_)))
        {
            let mut counts = vec![0; self.blocks.len()];
            for (&(block, _), &ok) in self.rows.iter().zip(visible) {
                if ok {
                    counts[block as usize] += 1;
                }
            }
            let mut active = Vec::new();
            let mut visible_rows = 0;
            for (i, (block, count)) in self.blocks.iter().zip(counts).enumerate() {
                if let DenseBlock::Device(m) = &**block {
                    if m.eligible(count) {
                        visible_rows += count;
                        active.push((i, m));
                    }
                }
            }
            if visible_rows >= 4_096 {
                return device::score(&active, self.blocks.len(), query);
            }
        }
        let _ = (query, visible);
        Vec::new()
    }

    pub fn device_score(&self, scores: &[Vec<f32>], id: usize) -> Option<f32> {
        let (block, row) = self.rows[id];
        scores.get(block as usize)?.get(row as usize).copied()
    }

    pub fn row<'a>(&'a self, id: usize, scratch: &'a mut [f32; 256]) -> &'a [f32] {
        let (block, offset) = self.rows[id];
        let start = offset as usize * 256;
        match self.blocks[block as usize].as_ref() {
            #[cfg(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(
                    any(target_os = "linux", target_os = "windows"),
                    target_arch = "x86_64"
                )
            ))]
            DenseBlock::Device(matrix) => {
                matrix.packed()[start..start + 256].convert_to_f32_slice(scratch);
                scratch
            }
            DenseBlock::Packed(data) => {
                data[start..start + 256].convert_to_f32_slice(scratch);
                scratch
            }
            DenseBlock::Expanded(data) => &data[start..start + 256],
        }
    }
}

pub struct Corpus {
    pub names: Option<rebind::Lookup>,
    pub rows: rebind::Rows,
    pub logpop: Vec<f32>,
    pub imports: HashMap<String, Vec<String>>,
    pub examples: _native::catalog::Proofs,
    pub channels: HashMap<String, Index>,
    pub hp: DenseRows,
    pub profile: String,
}

pub fn hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
pub fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
pub type Stamp = (u64, u64, u64, i64, i64, i64, i64);

pub fn stamp(path: &Path) -> Result<Stamp> {
    metadata_stamp(&path.symlink_metadata()?)
}

fn metadata_stamp(m: &std::fs::Metadata) -> Result<Stamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(m.is_file(), "expected regular cache object");
        Ok((
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        anyhow::bail!("no reliable change time")
    }
}

pub fn file(path: &Path) -> Result<File> {
    ensure!(path.symlink_metadata()?.is_file(), "expected regular file");
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = opts.open(path)?;
    ensure!(f.metadata()?.is_file(), "invalid file");
    Ok(f)
}
// Check the opened descriptor as well as the directory entry. The path
// could be swapped between an earlier metadata check and the open.
pub fn read_pinned<T>(
    path: &Path,
    expected: Stamp,
    read: impl FnOnce(File) -> Result<T>,
) -> Result<T> {
    let f = file(path)?;
    ensure!(
        metadata_stamp(&f.metadata()?)? == expected,
        "cache object replaced"
    );
    let value = read(f.try_clone()?)?;
    ensure!(
        metadata_stamp(&f.metadata()?)? == expected && stamp(path)? == expected,
        "cache object changed during read"
    );
    Ok(value)
}

pub fn cache_path() -> Result<PathBuf> {
    let path = if let Some(dir) = env::var_os("LEANIDX_CACHE_DIR") {
        PathBuf::from(dir)
    } else if let Some(dir) = env::var_os(if cfg!(windows) {
        "LOCALAPPDATA"
    } else {
        "XDG_CACHE_HOME"
    }) {
        PathBuf::from(dir).join("leanidx")
    } else {
        PathBuf::from(env::var_os("HOME").context("no cache home")?).join(".cache/leanidx")
    };
    Ok(path.join("packages-v2"))
}
pub fn private(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_dir(), "unsafe cache path");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(meta.file_attributes() & 0x400 == 0, "unsafe cache junction");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o077 == 0 && meta.uid() == rustix::process::geteuid().as_raw(),
            "expected private cache directory owned by the current user with no group or other access (found mode {:04o}). Set LEANIDX_CACHE_DIR on a filesystem that supports mode 0700, such as the Linux home directory on WSL2",
            meta.mode() & 0o777
        );
    }
    Ok(())
}
pub struct Archive(pub ZipArchive<BufReader<File>>);
impl Archive {
    pub fn open(path: &Path, sha: Option<&str>) -> Result<Self> {
        Self::from_file(file(path)?, sha)
    }
    fn from_file(mut f: File, sha: Option<&str>) -> Result<Self> {
        ensure!(f.metadata()?.len() <= 8u64 << 30, "archive too large");
        if let Some(s) = sha {
            use std::io::Seek;
            let mut h = Sha256::new();
            std::io::copy(&mut f, &mut h)?;
            ensure!(
                format!("{:x}", h.finalize()) == s,
                "dependency digest mismatch"
            );
            f.rewind()?;
        }
        let z = ZipArchive::new(BufReader::new(f))?;
        ensure!(z.len() <= 200_000, "too many archive members");
        Ok(Self(z))
    }
    pub fn bytes(&mut self, name: &str, limit: usize) -> Result<Vec<u8>> {
        let mut f = self
            .0
            .by_name(name)
            .with_context(|| format!("missing {name}"))?;
        let size = f.size();
        ensure!(
            f.compression() == CompressionMethod::Stored
                && f.compressed_size() == size
                && size <= limit as u64,
            "invalid {name}"
        );
        let mut out = Vec::new();
        out.try_reserve_exact(size as usize)?;
        f.read_to_end(&mut out)?;
        ensure!(out.len() == size as usize, "short member");
        Ok(out)
    }
    pub fn json<T: DeserializeOwned>(&mut self, name: &str) -> Result<T> {
        Ok(serde_json::from_slice(&self.bytes(name, 1 << 30)?)?)
    }
    pub fn manifest(&mut self) -> Result<Value> {
        let m: Value = serde_json::from_slice(&self.bytes("manifest", 65536)?)?;
        ensure!(
            matches!(
                m["format"].as_str(),
                Some(
                    "leanidx-source-2" | "leanidx-source-3" | "leanidx-source-4" | COMPACT | DELTA
                )
            ) && m["stemmer"] == "snowball"
                && m["generation"]
                    .as_str()
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                && m["n"].as_u64().is_some_and(|n| n <= 5_000_000)
                && m["profile"].is_string()
                && m["rankers"].is_object(),
            "unsupported snapshot"
        );
        Ok(m)
    }
}
pub fn prefix(group: &str) -> Result<String> {
    ensure!(
        group.starts_with('p') && group.len() > 1 && group[1..].bytes().all(|b| b.is_ascii_digit()),
        "invalid project group"
    );
    Ok(if group == "p0" {
        String::new()
    } else {
        format!("{group}/")
    })
}
pub fn assets(dir: &Path, m: &Value) -> Result<PathBuf> {
    if shared(m) {
        let cache = cache_path()?;
        private(&cache)?;
        let p = cache.join("objects");
        private(&p)?;
        Ok(p)
    } else {
        Ok(dir.into())
    }
}
pub fn package(dir: &Path, key: &str, sha: &str) -> Result<Archive> {
    ensure!(valid_sha(sha) && valid_sha(key), "invalid package ID");
    package_file(file(&dir.join(format!("dep-{sha}.lidx")))?, key, Some(sha))
}

pub fn package_file(f: File, key: &str, sha: Option<&str>) -> Result<Archive> {
    let mut a = Archive::from_file(f, sha)?;
    ensure!(
        a.bytes("identity", 64)? == key.as_bytes(),
        "incorrect package"
    );
    Ok(a)
}
// Reserve once for large regular files. Keep the read limit even if a
// cache object grows between metadata inspection and the read.
pub fn asset(f: File) -> Result<Vec<u8>> {
    let size = f.metadata()?.len();
    ensure!(size <= 1 << 30, "dependency asset too large");
    let mut data = Vec::new();
    data.try_reserve_exact(size as usize + 1)?;
    f.take(size + 1).read_to_end(&mut data)?;
    ensure!(data.len() == size as usize, "dependency asset changed");
    Ok(data)
}

pub(super) fn graph_bytes(dir: &Path, sha: &str) -> Result<Vec<u8>> {
    ensure!(valid_sha(sha), "invalid graph ID");
    asset(file(&dir.join(format!("graph-{sha}.json")))?)
}

pub fn graph(dir: &Path, sha: &str) -> Result<Vec<u8>> {
    let data = graph_bytes(dir, sha)?;
    ensure!(hex(&data) == sha, "invalid graph");
    Ok(data)
}

/// Overlap verification with a pure transformation of the bounded input.
/// Never publish, pin or cache the output until both operations succeed.
pub fn checked_graph<T: Send>(
    dir: &Path,
    sha: &str,
    delta: Option<&Delta>,
    verified_base: Option<Stamp>,
    parse: impl FnOnce(&[u8], &[(std::ops::Range<usize>, usize)]) -> Result<T> + Send,
) -> Result<T> {
    let mut origins = Vec::new();
    let data = match (delta, verified_base) {
        (Some(d), Some(pin)) => {
            ensure!(valid_sha(&d.base), "invalid graph ID");
            let path = dir.join(format!("graph-{}.json", d.base));
            let base = read_pinned(&path, pin, asset)?;
            d.apply_with_origins(base, |span, offset| origins.push((span, offset)))?
        }
        (Some(d), None) => d.apply(graph(dir, &d.base)?)?,
        (None, _) => graph_bytes(dir, sha)?,
    };
    let (digest, parsed) = rayon::join(|| hex(&data), || parse(&data, &origins));
    ensure!(digest == sha, "invalid graph");
    parsed
}

/// Cache only checked package bytes. Source-to-global row mappings, proof
/// targets and BM25 normalization must be rebound on each generation.
#[derive(Default)]
pub struct Cache {
    backend: DenseBackend,
    packages: HashMap<(String, String), Package>,
    base: Option<rebind::Base>,
    names: Option<(String, _native::incremental::NameJson)>,
}
impl Cache {
    pub fn new(backend: DenseBackend) -> Self {
        Self {
            backend,
            ..Self::default()
        }
    }
}
#[derive(Default)]
struct Package {
    vectors: Option<Arc<DenseBlock>>,
    columns: HashMap<&'static str, std::sync::Arc<_native::sparse::Block>>,
}

struct GroupLoad<'a> {
    name: String,
    id: Option<(String, String)>,
    package: Package,
    needs_rows: bool,
    load: bool,
    target: &'a [i32],
    meta: Option<Vec<Meta>>,
}

impl GroupLoad<'_> {
    fn read(
        &mut self,
        store: &mut Archive,
        pre: &str,
        members: &[&'static str],
        dense: Option<DenseBackend>,
    ) -> Result<()> {
        if self.needs_rows {
            let meta: Vec<Meta> = store.json(&format!("{pre}rows"))?;
            ensure!(meta.len() == self.target.len(), "invalid rows");
            self.meta = Some(meta);
        }
        if let Some(backend) = dense.filter(|_| self.package.vectors.is_none()) {
            let bytes = store.bytes(&format!("{pre}hp/vectors"), 1 << 30)?;
            ensure!(
                bytes.len() == self.target.len() * 512,
                "invalid vector count"
            );
            let matrix =
                DenseBlock::decode(&bytes, DenseBlock::accelerated())?.for_backend(backend);
            self.package.vectors = Some(Arc::new(matrix));
        }
        let all: Vec<_> = self.target.iter().flat_map(|i| i.to_le_bytes()).collect();
        for &member in members {
            if self.package.columns.contains_key(member) {
                continue;
            }
            let mut read = |part: &str| store.bytes(&format!("{pre}{member}/{part}"), 1 << 30);
            let block = _native::sparse::Block::read(Shard {
                terms: &read("terms")?,
                lengths: &read("lengths")?,
                ptr: &read("ptr")?,
                indices: &read("indices")?,
                tf: &read("tf")?,
                target: &all,
            })
            .map_err(|s| anyhow!(s))?;
            self.package
                .columns
                .insert(member, std::sync::Arc::new(block));
        }

        Ok(())
    }
}

pub struct Snapshot {
    pub archive: Archive,
    pub info: Value,
    pub dir: PathBuf,
}
impl Snapshot {
    pub fn open(root: &Path) -> Result<Self> {
        let mut archive = Archive::open(&root.join("index.lidx"), None)?;
        let info = archive.manifest()?;
        let dir = assets(root, &info)?;
        Ok(Self { archive, info, dir })
    }
    fn names_pin(&self) -> Result<&str> {
        self.info["dependency_names"]
            .as_str()
            .filter(|s| valid_sha(s))
            .context("invalid name table ID")
    }

    // A compact snapshot is self-contained relative to its pinned assets.
    // Positions count preceding dependency declarations, never byte offsets.
    pub fn names(&mut self, cache: &mut Cache) -> Result<Vec<u8>> {
        if !compact(&self.info) {
            cache.names = None;
            return self.archive.bytes("names", 1 << 30);
        }
        let edits: Vec<(usize, String)> = self.archive.json("insertions")?;
        let hidden: Vec<usize> = if self.info["format"] == DELTA {
            serde_json::from_slice(&self.archive.bytes("hidden_names", 64 << 20)?)?
        } else {
            Vec::new()
        };
        let sha = self.names_pin()?;
        let f = file(&self.dir.join(format!("names-{sha}.json")))?;
        if cache.names.as_ref().is_none_or(|(id, _)| id != sha) {
            let raw = asset(f)?;
            ensure!(hex(&raw) == sha, "invalid dependency names");
            let base = _native::catalog::declaration_names(&raw).map_err(|s| anyhow!(s))?;
            ensure!(base.len() <= 5_000_000, "too many dependency names");
            let table = _native::incremental::NameJson::new(&base).map_err(|s| anyhow!(s))?;
            cache.names = Some((sha.to_owned(), table));
        }
        let table = &cache.names.as_ref().context("missing name table")?.1;
        ensure!(
            table.count() + edits.len()
                == self.info["n"].as_u64().context("missing size")? as usize + hidden.len(),
            "invalid name count"
        );
        table.render_masked(edits, &hidden).map_err(|s| anyhow!(s))
    }

    pub fn check_assets(&mut self) -> Result<()> {
        if compact(&self.info) {
            file(&self.dir.join(format!("names-{}.json", self.names_pin()?)))?;
        }
        if shared(&self.info) || self.info["format"] == "leanidx-source-3" {
            let sha = graph_delta::base_id(&self.info)?;
            ensure!(
                self.info["dependency_graph"]
                    .as_str()
                    .is_some_and(valid_sha),
                "invalid graph"
            );
            Delta::read(&self.info, &mut self.archive)?;
            file(&self.dir.join(format!("graph-{sha}.json")))?;
        }
        let groups: Groups = self.archive.json("groups")?;
        for (_, sha) in groups.values() {
            if let Some(sha) = sha {
                ensure!(valid_sha(sha), "invalid package id");
                file(&self.dir.join(format!("dep-{sha}.lidx")))?;
            }
        }
        Ok(())
    }
    pub fn load(&mut self, cache: &mut Cache, [premise, search]: [bool; 2]) -> Result<Corpus> {
        let names = self.names(cache)?;
        let a = &mut self.archive;
        let m = &self.info;
        ensure!(
            (!premise && !search) || (m["search_dim"] == 0 && m["rankers"].get("search").is_none()),
            "use the v0.4 reader for learned declaration search"
        );
        let n = m["n"].as_u64().context("missing size")? as usize;
        let targets =
            _native::catalog::targets(&a.bytes("targets", 1 << 30)?, n).map_err(|s| anyhow!(s))?;
        let groups: Groups = a.json("groups")?;
        let files: Sources = a.json("files")?;
        ensure!(
            targets.len() == groups.len() && files.keys().eq(groups.keys()),
            "inconsistent groups"
        );
        let imports = a.json("imports")?;
        let mut binding =
            rebind::Binding::new(cache.base.take(), &names, n, &groups, &files, &targets)?;
        drop(names);
        let digest = if premise && m["format"] != "leanidx-source-2" {
            Some(m["dependency_graph"].as_str().context("missing graph")?)
        } else {
            None
        };
        let links = premise.then(|| a.bytes("links", 1 << 30)).transpose()?;
        let delta = if digest.is_some() {
            Delta::read(m, a)?
        } else {
            None
        };
        let examples =
            binding.prepare(links.as_deref(), &self.dir, digest, delta.as_ref(), search)?;
        let mut exids = vec![-1i32; n];
        for (i, &row) in examples.theorems.iter().enumerate() {
            exids[row as usize] = i as i32;
        }
        let mut logpop = Vec::with_capacity(n);
        for key in ["logpop", "logdeg"] {
            let data = a.bytes(key, n * 4)?;
            ensure!(data.len() == n * 4, "invalid counts");
            for chunk in data.chunks_exact(4) {
                let value = f32::from_le_bytes(chunk.try_into()?);
                ensure!(value.is_finite(), "invalid count");
                if key == "logpop" {
                    logpop.push(value);
                }
            }
        }
        let dense = premise && m["hp_dim"] == 256;
        ensure!(
            m["hp_dim"] == 256 || m["hp_dim"] == 0,
            "unknown embedding dimension"
        );
        let mut hp = DenseRows::new(if dense { n } else { 0 });
        let mut builders = Vec::new();
        for key in ["I_all", "I_name", "pidx", "sidx", "tidx"] {
            if !(if key.starts_with("I_") {
                search
            } else {
                premise
            }) {
                continue;
            }
            let proof = matches!(key, "sidx" | "tidx");
            builders.push((
                key,
                proof,
                Builder::new(if proof { examples.theorems.len() } else { n })
                    .map_err(|s| anyhow!(s))?,
            ));
        }
        let members: Vec<_> = builders
            .iter()
            .map(|&(key, _, _)| if key == "tidx" { "I_name" } else { key })
            .collect();
        let mut work = Vec::with_capacity(groups.len());
        for (name, (key, sha)) in groups {
            let target = targets.get(&name).context("unknown group")?;
            let id = sha.map(|sha| (key, sha));
            let package = id
                .as_ref()
                .and_then(|id| cache.packages.remove(id))
                .unwrap_or_default();
            let needs_rows = id.is_none() || binding.needs_rows(&name);
            let load = needs_rows
                || (dense && package.vectors.is_none())
                || members
                    .iter()
                    .any(|member| !package.columns.contains_key(member));
            work.push(GroupLoad {
                name,
                id,
                package,
                needs_rows,
                load,
                target,
                meta: None,
            });
        }
        let mut warmed = HashMap::new();
        let backend = dense.then(|| {
            cache.backend = cache.backend.resolve();
            cache.backend
        });
        // Bound the number of open packages and temporary decoding buffers.
        // Workers only touch independent archives. Bind sequentially so
        // source order and floating point reductions stay deterministic.
        let width = rayon::current_num_threads().min(4);
        for batch in work.chunks_mut(width) {
            let read_dep = |group: &mut GroupLoad<'_>| -> Result<()> {
                if let Some((key, sha)) = &group.id {
                    if group.load {
                        let mut archive = package(&self.dir, key, sha)?;
                        group.read(&mut archive, "", &members, backend)?;
                    } else {
                        file(&self.dir.join(format!("dep-{sha}.lidx")))?;
                    }
                }
                Ok(())
            };
            if batch.iter().filter(|g| g.id.is_some() && g.load).count() > 1 {
                batch.par_iter_mut().try_for_each(read_dep)?;
            } else {
                batch.iter_mut().try_for_each(read_dep)?;
            }
            for group in batch {
                if group.id.is_none() {
                    group.read(a, &prefix(&group.name)?, &members, backend)?;
                }
                let target = group.target;
                if let Some(meta) = group.meta.take() {
                    // Share repeated source strings within each package. A row
                    // can still override its file and module independently.
                    let locations: Vec<(Arc<str>, Arc<str>)> = files[&group.name]
                        .iter()
                        .map(|(path, module, _)| {
                            (Arc::from(path.as_str()), Arc::from(module.as_str()))
                        })
                        .collect();
                    let mut kinds = HashMap::<String, Arc<str>>::new();
                    let mut privacy = _native::catalog::Privacy::default();
                    for (pos, (i, (file_id, kind, line, stmt, is_thm, is_def, extra))) in
                        target.iter().zip(meta).enumerate()
                    {
                        let private = privacy.read(file_id, line as i64, &kind, &stmt);
                        let mut hidden;
                        let row = if *i >= 0 {
                            binding.row_mut(*i as usize)?
                        } else if group.id.is_some() && file_id < locations.len() {
                            hidden = Row::default();
                            &mut hidden
                        } else {
                            continue;
                        };
                        let location = locations.get(file_id).context("unknown source")?;
                        (row.file, row.module) = match extra {
                            None => location.clone(),
                            Some((path, module)) => (path.into(), module.into()),
                        };
                        row.kind = kinds
                            .entry(kind)
                            .or_insert_with_key(|s| Arc::from(s.as_str()))
                            .clone();
                        row.line = line;
                        row.stmt = stmt;
                        row.is_def = is_def;
                        row.is_thm = is_thm;
                        row.private = private;
                        if *i < 0 {
                            let source = std::mem::take(row);
                            binding.remember_hidden(&group.name, pos, source);
                        }
                    }
                }
                let cached = &mut group.package;
                if dense {
                    hp.bind(
                        cached
                            .vectors
                            .as_ref()
                            .context("missing dense vectors")?
                            .clone(),
                        target,
                    )?;
                }
                let all: Vec<_> = target.iter().flat_map(|i| i.to_le_bytes()).collect();
                let ex: Vec<_> = target
                    .iter()
                    .flat_map(|&i| (if i < 0 { -1 } else { exids[i as usize] }).to_le_bytes())
                    .collect();
                for (field, proof, builder) in &mut builders {
                    let member = if *field == "tidx" { "I_name" } else { *field };
                    let block = cached.columns.get(member).context("missing channel")?;
                    builder
                        .bind(block.clone(), if *proof { &ex } else { &all })
                        .map_err(|s| anyhow!(s))?;
                }
                if let Some(id) = group.id.take() {
                    warmed.insert(id, std::mem::take(cached));
                } else {
                    *cached = Package::default();
                }
            }
        }
        ensure!(
            hp.rows.iter().all(|t| t.0 != u32::MAX),
            "missing dense target"
        );
        cache.packages = warmed;
        let mut channels = HashMap::new();
        for (key, _, builder) in builders {
            let lens = builder.lengths().map_err(|s| anyhow!(s))?;
            let total = lens.iter().map(|&x| x as f64).sum::<f64>() as f32;
            let mean = if total > 0. {
                total / lens.len() as f32
            } else {
                1.
            };
            let norm: Vec<_> = lens
                .iter()
                .map(|&l| 1.2f32 * (0.25 + 0.75 * l / mean))
                .collect();
            channels.insert(
                key.to_owned(),
                builder.finish(&norm).map_err(|s| anyhow!(s))?,
            );
        }
        let (base, rows, names) = binding.finish(search)?;
        cache.base = Some(base);
        Ok(Corpus {
            logpop,
            names,
            rows,
            imports,
            examples,
            channels,
            hp,
            profile: m["profile"].as_str().context("profile")?.to_owned(),
        })
    }
}

#[cfg(test)]
mod dense_tests {
    use super::*;

    #[test]
    fn packed_rows_match_scalar_conversion_for_every_finite_half() -> Result<()> {
        let values: Vec<_> = (0..=u16::MAX)
            .map(f16::from_bits)
            .filter(|v| v.is_finite())
            .collect();
        let mut bytes: Vec<_> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let targets: Vec<_> = (0..(values.len() / 256) as i32).collect();
        for packed in [false, true] {
            let mut matrix = DenseRows::new(targets.len());
            matrix.bind(Arc::new(DenseBlock::decode(&bytes, packed)?), &targets)?;
            let mut scratch = [0.; 256];
            for (i, row) in values.chunks_exact(256).enumerate() {
                assert!(matrix
                    .row(i, &mut scratch)
                    .iter()
                    .zip(row)
                    .all(|(out, input)| out.to_bits() == input.to_f32().to_bits()));
            }
            assert!(DenseBlock::decode(&bytes[..511], packed).is_err());
        }
        for bad in [f16::INFINITY, f16::NEG_INFINITY, f16::NAN] {
            bytes[..2].copy_from_slice(&bad.to_le_bytes());
            assert!(DenseBlock::decode(&bytes, true).is_err());
            assert!(DenseBlock::decode(&bytes, false).is_err());
        }
        Ok(())
    }
}
