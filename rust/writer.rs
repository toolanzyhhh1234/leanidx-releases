use super::*;
use crate::parse::Source;
#[derive(Args)]
pub struct Options {
    pub repo: PathBuf,
    /// Index directory, defaults to REPO/.leanidx.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Include Lake packages and locally installed toolchain sources.
    #[arg(long)]
    pub include_deps: bool,
    /// Use auto, none or the local Lean source directory.
    #[arg(long)]
    pub toolchain: Option<String>,
    /// Parser workers (0 selects automatically).
    #[arg(long)]
    pub workers: Option<usize>,
    /// Rebuild from source without reusing the previous snapshot.
    #[arg(long)]
    pub force: bool,
    /// Keep indexing after source edits.
    #[arg(long)]
    pub watch: bool,
    /// Defer the dense document session until an edit needs an embedding.
    #[arg(long, requires = "watch")]
    pub lazy_encoder: bool,
    /// Stop the watcher when its parent closes stdin.
    #[arg(long, requires = "watch")]
    pub stop_on_eof: bool,
    /// Use bundled symbolic ranking, a trusted bundle, or the model-free baseline.
    #[arg(
        long,
        default_value = symbolic::PROFILE,
        default_value_if("no_premises", "true", "baseline"),
        value_parser = ["baseline", "sparse-bag", symbolic::PROFILE, "hpsearch", "enhanced"]
    )]
    pub premise_profile: String,
    /// Publish project-only sparse results before the first dense build.
    #[arg(long)]
    pub sparse_first: bool,
    /// Reject neural profiles.
    #[arg(long)]
    pub no_dense: bool,
    /// Create a search-only snapshot.
    #[arg(long)]
    pub no_premises: bool,
    /// Choose how to store dependency data.
    #[arg(long,default_value="auto",value_parser=["auto","portable","shared"])]
    pub storage: String,
    /// Walk dependencies on every build and at one-second idle intervals.
    /// Useful on WSL2 Windows drives where file events can be missed.
    #[arg(long)]
    pub poll_deps: bool,
    /// Use smaller format 5 snapshots on warm shared updates (dev18+ readers).
    #[arg(long, requires_all = ["watch", "include_deps"])]
    pub compact: bool,
    /// Store small proof graph changes in the snapshot (dev23+ readers).
    #[arg(long, requires_all = ["watch", "include_deps"])]
    pub graph_deltas: bool,
}
impl Options {
    fn dependency_interval(&self) -> Duration {
        Duration::from_secs(if self.poll_deps { 1 } else { 15 })
    }
}
pub fn fingerprint(files: &[Source]) -> Result<String> {
    Ok(engine::hex(&serde_json::to_vec(
        &files
            .iter()
            .map(|s| (&s.path, &s.module, &s.hash))
            .collect::<Vec<_>>(),
    )?))
}
pub fn toolchain(repo: &Path, include: bool, tc: Option<&str>) -> Result<Option<PathBuf>> {
    if !include || tc == Some("none") {
        return Ok(None);
    }
    if let Some(p) = tc.filter(|p| *p != "auto") {
        return Ok(Some(Path::new(p).canonicalize()?));
    }
    let Ok(label) = std::fs::read_to_string(repo.join("lean-toolchain")) else {
        return Ok(None);
    };
    let label = label.trim_start_matches('\u{feff}').trim();
    if label.is_empty() || label.contains("..") || label.contains('\\') {
        return Ok(None);
    }
    let dir = std::env::var_os("ELAN_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| Path::new(&p).join(".elan")));
    Ok(dir
        .map(|d| {
            d.join("toolchains")
                .join(label.replace('/', "--").replace(':', "---"))
                .join("src/lean")
        })
        .filter(|p| p.is_dir()))
}
use crate::graph_delta::{self, Delta};
use anyhow::anyhow;
use engine::{hex, Archive, Entry, Groups, Links, Sources};
use parse::Parsed;
use rayon::prelude::*;
use serde::Serialize;
use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{Read, Seek},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

type Hash = [u8; 12];
type Catalog = (Vec<String>, bool, Vec<String>, Vec<String>);
type Vectors = HashMap<Hash, Vec<u8>>;
const PARSER: &str = "native-v1";

fn hash(s: &str) -> Hash {
    use blake2::{digest::consts::U12, Blake2b};
    Blake2b::<U12>::digest(s.as_bytes()).into()
}
fn entry(s: &Source) -> Entry {
    (s.path.clone(), s.module.clone(), s.hash.clone())
}
fn key(s: &Source) -> Option<&str> {
    if s.path.starts_with(".lake/packages/") || s.path.starts_with("lake-packages/") {
        let cut = if s.path.starts_with('.') { 2 } else { 1 };
        Some(
            s.path
                .match_indices('/')
                .nth(cut)
                .map_or(s.path.as_str(), |(i, _)| &s.path[..i]),
        )
    } else if s.path.starts_with("../") || Path::new(&s.path).is_absolute() {
        Some("toolchain")
    } else {
        None
    }
}
fn partitions(
    files: &[Source],
    buckets: usize,
    dependencies: bool,
) -> BTreeMap<String, Vec<usize>> {
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, s) in files.iter().enumerate() {
        let package = key(s);
        if package.is_some() != dependencies {
            continue;
        }
        let g = if let Some(name) = package {
            let path: Vec<_> = name.split('/').collect();
            format!(
                "d{}",
                hex(&serde_json::to_vec(&path).expect("string array"))
            )
        } else {
            let h = hash(&s.path);
            format!(
                "p{}",
                u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize % buckets
            )
        };
        groups.entry(g).or_default().push(i)
    }
    let mut parts = BTreeMap::new();
    for (g, ids) in groups {
        if g.starts_with('d') && ids.len() > 512 {
            let count = ids.len().div_ceil(512).next_power_of_two();
            for i in ids {
                let h = hash(&files[i].module);
                let j = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize % count;
                parts
                    .entry(format!("{g}-{j}"))
                    .or_insert_with(Vec::new)
                    .push(i);
            }
        } else {
            parts.insert(g, ids);
        }
    }
    parts
}
struct Output<'a>(ZipWriter<&'a mut File>, String);
impl<'a> Output<'a> {
    fn new(f: &'a mut File) -> Self {
        Self(ZipWriter::new(f), String::new())
    }
    fn put(&mut self, name: &str, data: &[u8]) -> Result<()> {
        self.0.start_file(
            format!("{}{name}", self.1),
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .last_modified_time(zip::DateTime::default()),
        )?;
        self.0.write_all(data)?;
        Ok(())
    }
    // Copy only known data columns. Never accept an archive-provided output path.
    fn reuse(&mut self, prev: &mut Archive, count: usize, dense: bool) -> Result<()> {
        let mut copy = |field: &str| -> Result<()> {
            let data = prev.bytes(&format!("{}{field}", self.1), 1 << 30)?;
            self.put(field, &data)
        };
        for i in 0..count {
            copy(&format!("src/{i}"))?
        }
        for name in ["keys", "catalog", "rows", "tokens", "dims"] {
            copy(name)?
        }
        for channel in ["I_all", "I_name", "I_stmt", "I_inf", "pidx", "sidx"] {
            for field in ["terms", "lengths", "indices", "ptr", "tf"] {
                copy(&format!("{channel}/{field}"))?
            }
        }
        if dense {
            copy("hp/vectors")?;
            copy("hp/hashes")?
        }
        Ok(())
    }
    fn json(&mut self, name: &str, data: &impl Serialize) -> Result<()> {
        self.put(name, &serde_json::to_vec(data)?)
    }
    fn finish(self) -> Result<()> {
        self.0.finish()?.sync_all()?;
        Ok(())
    }
}

fn dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    ensure!(path.symlink_metadata()?.is_dir(), "unsafe index directory");
    Ok(())
}
fn private_cache() -> Result<PathBuf> {
    let cache = engine::cache_path()?;
    dir(&cache)?;
    engine::private(&cache)?;
    let objects = cache.join("objects");
    dir(&objects)?;
    engine::private(&objects)?;
    Ok(objects)
}
fn atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut f = NamedTempFile::new_in(dir)?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    f.persist(dir.join(name))?;
    Ok(())
}
fn cached(objects: &Path, id: &str) -> Result<(String, Archive)> {
    let mut sha = String::new();
    engine::file(&objects.parent().context("cache")?.join(format!("ref-{id}")))?
        .take(65)
        .read_to_string(&mut sha)?;
    let arc = engine::package(objects, id, &sha)?;
    Ok((sha, arc))
}
fn install(objects: &Path, id: &str, mut f: NamedTempFile, shared: bool) -> Result<String> {
    let mut h = sha2::Sha256::new();
    f.rewind()?;
    io::copy(&mut f, &mut h)?;
    let sha = format!("{:x}", h.finalize());
    let p = objects.join(format!("dep-{sha}.lidx"));
    if !p.exists() || engine::package(objects, id, &sha).is_err() {
        f.persist(p)?;
    }
    if shared {
        atomic(
            objects.parent().context("cache")?,
            &format!("ref-{id}"),
            sha.as_bytes(),
        )?;
    }
    Ok(sha)
}

#[derive(Default, Serialize)]
struct Counts {
    parsed: usize,
    relinked: usize,
    embedded: usize,
    reused_packages: usize,
    rebuilt_shards: usize,
    reused_pack_vectors: usize,
    seeded_links: usize,
}

fn header(f: &Parsed) -> Catalog {
    let watched: BTreeSet<_> = f.rows.iter().flat_map(parse::watched).collect();
    (
        f.imports.clone(),
        f.implicit,
        f.rows.iter().map(|r| r.name.clone()).collect(),
        watched.into_iter().map(String::from).collect(),
    )
}

fn documents(rows: &[&Parsed]) -> Vec<String> {
    rows.iter()
        .flat_map(|p| {
            p.rows
                .iter()
                .map(|r| tokenize::doc_text(&r.name, &r.source_text, &r.docstring))
        })
        .collect()
}
fn vectors(
    data: &mut Output<'_>,
    texts: &[String],
    model: &mut Models,
    cache: &mut Vectors,
    stats: &mut Counts,
    pack: Option<(&mut pack_rows::PackRows, &[Entry])>,
) -> Result<()> {
    let hashes: Vec<_> = texts.iter().map(|s| hash(s)).collect();
    if let Some((donor, entries)) = pack {
        cache.extend(donor.lookup(entries, &hashes));
        stats.reused_pack_vectors += hashes.iter().filter(|h| cache.contains_key(*h)).count();
    }
    let mut seen = HashSet::new();
    let missing: Vec<_> = hashes
        .iter()
        .zip(texts)
        .filter_map(|(h, t)| (!cache.contains_key(h) && seen.insert(*h)).then_some(t.clone()))
        .collect();
    for chunk in missing.chunks(2048) {
        let fresh = model.documents(chunk)?;
        ensure!(fresh.len() == chunk.len() * 256, "invalid embedding count");
        for (t, row) in chunk.iter().zip(fresh.chunks_exact(256)) {
            let v: Vec<u8> = row
                .iter()
                .flat_map(|&x| half::f16::from_f32(x).to_le_bytes())
                .collect();
            cache.insert(hash(t), v);
        }
        stats.embedded += chunk.len();
    }
    let mut raw = Vec::with_capacity(hashes.len() * 512);
    for h in &hashes {
        let v = cache.get(h).context("missing vector")?;
        ensure!(v.len() == 512, "invalid vector");
        raw.extend_from_slice(v);
    }
    data.put("hp/hashes", hashes.as_flattened())?;
    data.put("hp/vectors", &raw)?;
    Ok(())
}

fn compile(data: &mut Output<'_>, entries: &[Entry], rows: &[&Parsed]) -> Result<()> {
    let mut postings = _native::indexing::Writer::default();
    let mut meta = Vec::new();
    let mut catalog = Vec::new();
    let mut keys = Vec::new();
    for (i, (entry, src)) in entries.iter().zip(rows).enumerate() {
        keys.push((&entry.1, &entry.2));
        catalog.push(header(src));
        let mut records = Vec::with_capacity(src.rows.len());
        let mut tokens = Vec::with_capacity(src.rows.len());
        for r in &src.rows {
            let statement = tokenize::statement_of(&r.source_text);
            let short: String = statement.chars().take(1500).collect();
            let mut row = serde_json::to_value(r)?;
            let name = tokenize::name_tokens(&r.name);
            let words = tokenize::text_tokens(&statement, false);
            let docs = tokenize::text_tokens(&r.docstring, false);
            row["module"] = json!(entry.1);
            row["_statement"] = json!(statement);
            row["_tokens"] = json!([name, words, docs, []]);
            records.push(row);
            tokens.push((
                name,
                words,
                docs,
                vec![],
                (short != statement).then(|| tokenize::text_tokens(&short, false)),
            ));
            meta.push((
                i,
                &r.kind,
                r.line,
                short,
                parse::is_theorem(&statement),
                parse::is_def(&r.source_text),
                Value::Null,
            ));
        }
        data.json(&format!("src/{i}"), &(&src.imports, src.implicit, records))?;
        postings.add(tokens).map_err(|s| anyhow!(s))?;
    }
    data.json("keys", &keys)?;
    data.json("rows", &meta)?;
    data.json("catalog", &catalog)?;
    for (member, bytes) in postings.finish().map_err(|s| anyhow!(s))? {
        data.put(&member, &bytes)?;
    }
    Ok(())
}

fn source_row(store: &mut Archive, name: &str) -> Result<Parsed> {
    let (imports, implicit, rows) = store.json(name)?;
    Ok(Parsed {
        imports,
        implicit,
        rows,
    })
}
fn old_project(
    prev: &mut Snapshot,
    hp: &[String],
    sources: &mut HashMap<Entry, (String, Catalog)>,
    vectors: &mut Vectors,
) -> Result<Sources> {
    let mut files: Sources = prev.archive.json("files")?;
    files.retain(|g, _| g.starts_with('p'));
    for (g, entries) in &files {
        let pre = engine::prefix(g)?;
        if prev.info["parser"] == PARSER {
            // Reading every source body and recomputing its watched
            // identifiers costs more than the edit for large projects.
            let catalog: Vec<Catalog> = prev.archive.json(&format!("{pre}catalog"))?;
            ensure!(
                catalog.len() == entries.len(),
                "wrong project catalog length"
            );
            for (i, (entry, record)) in entries.iter().cloned().zip(catalog).enumerate() {
                let old = sources.insert(entry, (format!("{pre}src/{i}"), record));
                ensure!(old.is_none(), "duplicate project source");
            }
        }
        if !hp.is_empty() && prev.info["hp_identity"] == json!(hp) {
            let hashes = prev.archive.bytes(&format!("{pre}hp/hashes"), 1 << 28)?;
            let raw = prev.archive.bytes(&format!("{pre}hp/vectors"), 1 << 30)?;
            ensure!(
                hashes.len() % 12 == 0 && hashes.len() / 12 * 512 == raw.len(),
                "inconsistent vector data"
            );
            for (h, v) in hashes.chunks_exact(12).zip(raw.chunks_exact(512)) {
                ensure!(
                    v.chunks_exact(2)
                        .all(|f| half::f16::from_le_bytes([f[0], f[1]]).is_finite()),
                    "invalid vector data"
                );
                vectors.insert(h.try_into()?, v.to_vec());
            }
        }
    }
    Ok(files)
}

/// Find an installed graph for unchanged package sources. Individual link
/// contributions are still checked against source hashes and name shadowing.
fn seed(files: &[Source], hp: &[String]) -> Option<Snapshot> {
    let cache = engine::cache_path().ok()?;
    engine::private(&cache).ok()?;
    let mathlib: Vec<_> = files
        .iter()
        .filter(|s| s.path.starts_with(".lake/packages/mathlib/"))
        .map(entry)
        .collect();
    if mathlib.is_empty() {
        return None;
    }
    for combined in [true, false] {
        let path = packs::graph_dir(&cache, &mathlib, combined, hp).ok()?;
        if path.is_symlink() {
            continue;
        }
        if let Ok(s) = Snapshot::open(&path) {
            if s.info["hp_identity"] == json!(hp)
                && s.info["parser"] == 2
                && s.info["format"] == "leanidx-source-4"
            {
                return Some(s);
            }
        }
    }
    None
}

fn previous(s: &mut Snapshot) -> Result<(HashSet<String>, HashMap<String, Links>)> {
    let names = serde_json::from_slice(&s.names(&mut engine::Cache::default())?)?;
    let mut links: HashMap<String, Links> = s.archive.json("links")?;
    if let Some(sha) = s.info["dependency_graph"].as_str() {
        let delta = Delta::read(&s.info, &mut s.archive)?;
        links.extend(engine::checked_graph(
            &s.dir,
            sha,
            delta.as_ref(),
            None,
            |raw, _| Ok(serde_json::from_slice::<HashMap<String, Links>>(raw)?),
        )?);
    }
    Ok((names, links))
}
fn changed_watch(watch: &[String], delta: &HashSet<&str>) -> bool {
    watch.iter().any(|s| delta.contains(s.as_str()))
}

struct Part {
    catalog: Catalog,
    parsed: Option<Parsed>,
    group: String,
    slot: usize,
}
// An unchanged project shard may nevertheless need relinking after
// another file introduces or removes a candidate for a referenced name.
fn load_project_source(part: &Part, old: &mut Snapshot) -> Result<Parsed> {
    let prefix = engine::prefix(&part.group)?;
    let parsed = source_row(&mut old.archive, &format!("{prefix}src/{}", part.slot))?;
    ensure!(
        header(&parsed) == part.catalog,
        "inconsistent project catalog"
    );
    Ok(parsed)
}

struct Build<'a> {
    warm: Option<&'a mut warm::Warm>,
    files: &'a [Source],
    out: &'a Path,
    objects: Option<PathBuf>,
    force: bool,
    models: Option<&'a mut Models>,
    hp: Vec<String>,
    stats: Counts,
    pending: &'a mut Vectors,
}
impl Build<'_> {
    fn write(
        &mut self,
        output: &mut Output<'_>,
        info: &mut Value,
        mut old: Option<Snapshot>,
    ) -> Result<()> {
        let mut sources = HashMap::new();
        let prev = if let Some(s) = old.as_mut() {
            let files = old_project(s, &self.hp, &mut sources, self.pending)?;
            if s.info["parser"] == PARSER && s.info["hp_identity"] == info["hp_identity"] {
                files
            } else {
                Sources::new()
            }
        } else {
            Sources::new()
        };
        let before = self.warm.as_ref().map(|_| {
            sources
                .values()
                .flat_map(|(_, catalog)| catalog.2.iter().cloned())
                .collect::<HashSet<_>>()
        });
        let mut manifest = Groups::new();
        let mut file_map = Sources::new();
        let mut slots: Vec<Option<Part>> = (0..self.files.len()).map(|_| None).collect();
        let cache = engine::cache_path()
            .ok()
            .filter(|p| engine::private(p).is_ok())
            .map(|p| p.join("objects"))
            .filter(|p| engine::private(p).is_ok());
        let assets = self.objects.as_deref().unwrap_or(self.out);
        let mut donor = pack_rows::PackRows::new(&self.hp);
        let count = self.files.iter().filter(|s| key(s).is_none()).count();
        let buckets = old
            .as_ref()
            .and_then(|s| s.info["buckets"].as_u64())
            .filter(|&b| (1..=256).contains(&b) && count <= b as usize * 64)
            .map_or_else(|| count.div_ceil(16).clamp(1, 256), |b| b as usize);
        info["buckets"] = json!(buckets);
        // Project shards first. Once all local declarations are known, a
        // stable dependency graph needs no package decoding or relinking.
        for dep in [false, true] {
            if dep {
                if let Some(w) = self.warm.as_deref_mut() {
                    let project_names = slots
                        .iter()
                        .flatten()
                        .flat_map(|p| p.catalog.2.iter().cloned())
                        .collect();
                    if let Some(resolution) = w.resolution(&project_names) {
                        let delta = before
                            .as_ref()
                            .context("missing project names")?
                            .symmetric_difference(&project_names)
                            .filter(|s| !w.dependency(s))
                            .map(|s| s.rsplit('.').next().unwrap().to_owned())
                            .collect();
                        let project = warm::Project {
                            files: self.files,
                            slots,
                            manifest,
                            file_map,
                            delta,
                            resolution,
                            old: old.as_mut().context("missing previous snapshot")?,
                        };
                        return w.write(project, output, info, &mut self.stats);
                    }
                    self.warm = None;
                }
            }
            for (group, ids) in partitions(self.files, buckets, dep).into_iter().rev() {
                let entries: Vec<_> = ids.iter().map(|&i| entry(&self.files[i])).collect();
                let native_key = if info["parser"] == 2 {
                    packs::package_key(&entries, &self.hp)?
                } else {
                    hex(&serde_json::to_vec(&(PARSER, &entries, &self.hp))?)
                };
                if dep && !self.force {
                    let official = packs::package_key(&entries, &self.hp)?;
                    let hit = cache.as_deref().and_then(|dir| {
                        [&official, &native_key]
                            .into_iter()
                            .find_map(|id| cached(dir, id).ok().map(|pair| (id.clone(), pair)))
                    });
                    if let Some((id, (sha, mut archive))) = hit {
                        let records: Vec<Catalog> = archive.json("catalog")?;
                        ensure!(records.len() == ids.len(), "wrong package metadata length");
                        for (slot, (&i, catalog)) in ids.iter().zip(records).enumerate() {
                            slots[i] = Some(Part {
                                catalog,
                                parsed: None,
                                group: group.clone(),
                                slot,
                            });
                        }
                        if self.objects.is_none() && engine::package(assets, &id, &sha).is_err() {
                            let mut tmp = NamedTempFile::new_in(assets)?;
                            let mut src = archive.0.into_inner();
                            src.rewind()?;
                            io::copy(&mut src, &mut tmp)?;
                            tmp.as_file().sync_all()?;
                            tmp.persist(assets.join(format!("dep-{sha}.lidx")))?;
                        }
                        self.stats.reused_packages += 1;
                        manifest.insert(group.clone(), (id, Some(sha)));
                        file_map.insert(group, entries);
                        continue;
                    }
                }
                if !dep && prev.get(&group) == Some(&entries) {
                    let previous = old.as_mut().context("missing project snapshot")?;
                    output.1 = engine::prefix(&group)?;
                    output.reuse(&mut previous.archive, entries.len(), !self.hp.is_empty())?;
                    output.1.clear();
                    for (slot, (&i, entry)) in ids.iter().zip(&entries).enumerate() {
                        let (_, catalog) =
                            sources.remove(entry).context("missing project record")?;
                        slots[i] = Some(Part {
                            catalog,
                            parsed: None,
                            group: group.clone(),
                            slot,
                        });
                    }
                    manifest.insert(group.clone(), (native_key, None));
                    file_map.insert(group, entries);
                    continue;
                }
                let mut jobs = Vec::with_capacity(ids.len());
                for (&i, entry) in ids.iter().zip(&entries) {
                    let prior = if dep { None } else { sources.remove(entry) };
                    let parsed = if let Some((member, _)) = prior {
                        let previous = old.as_mut().context("missing project snapshot")?;
                        Some(source_row(&mut previous.archive, &member)?)
                    } else {
                        None
                    };
                    jobs.push((i, parsed));
                }
                self.stats.parsed += jobs.iter().filter(|x| x.1.is_none()).count();
                let files = self.files;
                let parsed = jobs
                    .into_par_iter()
                    .map(|(i, p)| p.map_or_else(|| parse::parse(&files[i]), Ok))
                    .collect::<Result<Vec<_>>>()?;
                let rows: Vec<_> = parsed.iter().collect();
                let mut tmp = if dep {
                    Some(NamedTempFile::new_in(assets)?)
                } else {
                    None
                };
                let mut emit = |z: &mut Output<'_>| -> Result<()> {
                    if dep {
                        z.put("identity", native_key.as_bytes())?
                    }
                    compile(z, &entries, &rows)?;
                    let mut dims = json!({});
                    if !self.hp.is_empty() {
                        let texts = documents(&rows);
                        let mut scratch = Vectors::new();
                        let data = if dep {
                            &mut scratch
                        } else {
                            &mut *self.pending
                        };
                        let packs =
                            (dep && !self.force).then_some((&mut donor, entries.as_slice()));
                        vectors(
                            z,
                            &texts,
                            self.models.as_deref_mut().context("no encoder")?,
                            data,
                            &mut self.stats,
                            packs,
                        )?;
                        dims["hp"] = json!(if texts.is_empty() { 0 } else { 256 });
                    }
                    z.json("dims", &dims)
                };
                if let Some(f) = tmp.as_mut() {
                    let mut z = Output::new(f.as_file_mut());
                    emit(&mut z)?;
                    z.finish()?
                } else {
                    output.1 = engine::prefix(&group)?;
                    emit(output)?;
                    self.stats.rebuilt_shards += 1;
                    output.1.clear();
                }
                let sha = if let Some(tmp) = tmp {
                    Some(install(assets, &native_key, tmp, self.objects.is_some())?)
                } else {
                    None
                };
                manifest.insert(group.clone(), (native_key, sha));
                file_map.insert(group.clone(), entries);
                for (slot, (&i, p)) in ids.iter().zip(parsed).enumerate() {
                    slots[i] = Some(Part {
                        catalog: header(&p),
                        parsed: Some(p),
                        group: group.clone(),
                        slot,
                    });
                }
            }
        }
        let mut slots: Vec<_> = slots
            .into_iter()
            .collect::<Option<_>>()
            .context("missing source slot")?;
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        let mut imports = BTreeMap::new();
        let init = self.files.iter().any(|s| s.module == "Init");
        let mut targets: BTreeMap<String, Vec<i32>> = BTreeMap::new();
        let mut keys = Vec::new();
        let mut masks = Vec::new();
        for (s, p) in self.files.iter().zip(&slots) {
            let (direct, implicit, declared, _) = &p.catalog;
            let mut local = direct.clone();
            if init && *implicit && !local.iter().any(|t| t == "Init") {
                local.push("Init".into())
            }
            imports.insert(s.module.clone(), local);
            let target = targets.entry(p.group.clone()).or_default();
            let mut mask = Vec::new();
            for n in declared {
                let active = seen.insert(n.clone());
                mask.push(active);
                if active {
                    target.push(i32::try_from(names.len())?);
                    names.push(n.clone())
                } else {
                    target.push(-1)
                }
            }
            keys.push(hex(&serde_json::to_vec(&(entry(s), &mask))?));
            masks.push(mask);
        }
        let seeded = self.stats.reused_packages > 0
            && old.as_ref().is_none_or(|s| s.info["include_deps"] != true);
        // A dependency seed can supply links but never local source bodies.
        let mut donor = None;
        let link_source = if seeded {
            donor = seed(self.files, &self.hp);
            donor.as_mut()
        } else {
            old.as_mut()
        };
        let (before, mut links) = link_source
            .and_then(|s| previous(s).ok())
            .unwrap_or_default();
        drop(donor);
        let delta: HashSet<_> = before
            .symmetric_difference(&seen)
            .filter_map(|s| s.rsplit('.').next())
            .collect();
        let mut todo = Vec::new();
        let mut archives = HashMap::new();
        for (i, p) in slots.iter_mut().enumerate() {
            if links.contains_key(&keys[i]) && !changed_watch(&p.catalog.3, &delta) {
                if seeded {
                    self.stats.seeded_links += 1;
                }
                continue;
            }
            if p.parsed.is_none() && p.group.starts_with('p') {
                p.parsed = Some(load_project_source(
                    p,
                    old.as_mut().context("missing project snapshot")?,
                )?);
            }
            if p.parsed.is_none() {
                if !archives.contains_key(&p.group) {
                    let (key, sha) = manifest.get(&p.group).context("no package")?;
                    archives.insert(
                        p.group.clone(),
                        engine::package(assets, key, sha.as_deref().context("no package hash")?)?,
                    );
                }
                let src = source_row(
                    archives.get_mut(&p.group).context("no archive")?,
                    &format!("src/{}", p.slot),
                )?;
                p.parsed = Some(src);
            }
            let p = p.parsed.as_mut().context("no records")?;
            ensure!(p.rows.len() == masks[i].len(), "inconsistent source");
            let mut active = masks[i].iter();
            p.rows.retain(|_| active.next() == Some(&true));
            todo.push(i);
        }
        self.stats.relinked = todo.len();
        if !todo.is_empty() {
            let work: Vec<_> = todo
                .iter()
                .map(|&i| {
                    (
                        &self.files[i],
                        slots[i].parsed.as_ref().expect("loaded file"),
                    )
                })
                .collect();
            for (i, link) in todo.into_iter().zip(parse::links(&work, &names)) {
                links.insert(keys[i].clone(), link);
            }
        }
        drop(archives);
        let mut local = BTreeMap::new();
        let mut deps = BTreeMap::new();
        let mut degrees = HashMap::<String, u32>::new();
        let mut population = HashMap::<String, u32>::new();
        for (id, p) in keys.into_iter().zip(slots) {
            let link = links.remove(&id).context("missing link")?;
            for t in &link.0 {
                *degrees.entry(t.clone()).or_default() += 1;
            }
            for (_, used) in &link.1 {
                for t in used {
                    *population.entry(t.clone()).or_default() += 1;
                }
            }
            if self.objects.is_some() && p.group.starts_with('d') {
                deps.insert(id, link);
            } else {
                local.insert(id, link);
            }
        }
        if let Some(objects) = &self.objects {
            let raw = serde_json::to_vec(&deps)?;
            let sha = hex(&raw);
            if engine::graph(objects, &sha).is_err() {
                atomic(objects, &format!("graph-{sha}.json"), &raw)?;
            }
            info["dependency_graph"] = json!(sha);
        }
        output.json("links", &local)?;
        output.json("imports", &imports)?;
        output.json("targets", &targets)?;
        output.json("names", &names)?;
        output.json("files", &file_map)?;
        output.json("groups", &manifest)?;
        for (key, log, counters) in [
            ("degrees", "logdeg", degrees),
            ("population", "logpop", population),
        ] {
            output.json(key, &counters)?;
            let bytes: Vec<_> = names
                .iter()
                .flat_map(|n| {
                    (*counters.get(n).unwrap_or(&0) as f32)
                        .ln_1p()
                        .to_le_bytes()
                })
                .collect();
            output.put(log, &bytes)?;
        }
        info["n"] = json!(names.len());
        Ok(())
    }
}

#[path = "warm.rs"]
mod warm;
// Keep an unfinished snapshot anonymous on Linux where possible. A
// terminated writer then leaves only the last published generation. Never
// sweep arbitrary .tmp files in the user-selected output directory.
struct Staging {
    file: File,
    path: Option<tempfile::TempPath>,
}

impl Staging {
    fn new(dir: &Path) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{open, Mode, OFlags};
            if let Ok(fd) = open(
                dir,
                OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            ) {
                return Ok(Self {
                    file: fd.into(),
                    path: None,
                });
            }
        }
        let (file, path) = NamedTempFile::new_in(dir)?.into_parts();
        Ok(Self {
            file,
            path: Some(path),
        })
    }

    fn publish(self, dir: &Path) -> Result<()> {
        let dest = dir.join("index.lidx");
        if let Some(path) = self.path {
            path.persist(dest)?;
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{linkat, AtFlags, CWD};
            use std::os::fd::AsRawFd;
            let mut file = self.file;
            // Older kernels can require /proc for an unprivileged link.
            let linked = tempfile::Builder::new().make_in(dir, |path| {
                linkat(&file, "", CWD, path, AtFlags::EMPTY_PATH)
                    .or_else(|_| {
                        linkat(
                            CWD,
                            format!("/proc/self/fd/{}", file.as_raw_fd()),
                            CWD,
                            path,
                            AtFlags::SYMLINK_FOLLOW,
                        )
                    })
                    .map_err(io::Error::from)
            });
            if let Ok(tmp) = linked {
                tmp.persist(dest)?;
            } else {
                // Some sandboxes allow O_TMPFILE but forbid linking it.
                let mut tmp = NamedTempFile::new_in(dir)?;
                file.rewind()?;
                let n = io::copy(&mut file, tmp.as_file_mut())?;
                ensure!(n == file.metadata()?.len(), "short snapshot copy");
                tmp.as_file().sync_all()?;
                tmp.persist(dest)?;
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        unreachable!("portable staging always has a path")
    }
}

struct Job<'a> {
    dependencies: parse::Watcher,
    warm: Option<warm::Warm>,
    pack: bool,
    config: &'a Options,
    root: &'a Path,
    out: &'a Path,
    pending: Vectors,
    models: Option<Models>,
}
impl Job<'_> {
    fn rankers(models: Option<&Models>, pack: bool) -> &[(String, Vec<u8>)] {
        models
            .filter(|_| !pack)
            .map(Models::rankers)
            .unwrap_or_default()
    }

    fn publish(&mut self, preview: bool, force: bool, start: Instant) -> Result<Option<Value>> {
        let opt = self.config;
        let include = opt.include_deps && !preview;
        let tc = toolchain(self.root, include, opt.toolchain.as_deref())?;
        let mut scan = || {
            if opt.watch && include && !opt.poll_deps {
                self.dependencies
                    .scan(self.root, true, tc.as_deref(), opt.dependency_interval())
            } else {
                parse::scan(self.root, include, tc.as_deref())
            }
        };
        let files = scan()?;
        let profile = if preview {
            "baseline"
        } else {
            &opt.premise_profile
        };
        let hashes: serde_json::Map<_, _> = Self::rankers(self.models.as_ref(), self.pack)
            .iter()
            .map(|(k, b)| (k.clone(), json!(hex(b))))
            .collect();
        let hp = self
            .models
            .as_ref()
            .map(Models::identity)
            .unwrap_or_default();
        let objects =
            if include && opt.storage != "portable" && files.iter().any(|s| key(s).is_some()) {
                match private_cache() {
                    Ok(path) => Some(path),
                    Err(e) if opt.storage == "shared" || opt.compact || opt.graph_deltas => {
                        return Err(e)
                    }
                    Err(_) => None,
                }
            } else {
                None
            };
        let storage = if objects.is_some() {
            "shared"
        } else {
            "portable"
        };
        let mut info = json!({"format":if objects.is_some(){"leanidx-source-4"}else{"leanidx-source-2"},"parser":PARSER,
        "stemmer":"snowball","profile":profile,"premises":!opt.no_premises,"search_identity":[],
        "encoder_ids":hp.iter().skip(1).collect::<Vec<_>>(),"hp_identity":hp,"rankers":hashes,
        "include_deps":include,"toolchain":tc.is_some(),"source_digest":fingerprint(&files)?,
        "extra_digest":hex(b"[]"),"files":files.len(),"search_dim":0,"hp_dim":if hp.is_empty(){0}else{256},"preview":preview});
        if self.pack {
            info["parser"] = json!(2);
        }
        let mut old = if force {
            None
        } else {
            Snapshot::open(self.out).ok()
        };
        let same = old.as_mut().is_some_and(|s| {
            info.as_object().unwrap().iter().all(|(k, v)| {
                s.info[k] == *v
                    || (opt.compact
                        && k == "format"
                        && objects.is_some()
                        && s.info["format"] == engine::COMPACT)
                    || (opt.graph_deltas
                        && k == "format"
                        && objects.is_some()
                        && s.info["format"] == graph_delta::FORMAT
                        && opt.compact == engine::compact(&s.info))
            }) && s.check_assets().is_ok()
        });
        let mut stats = Counts::default();
        if same {
            info = old.context("missing snapshot")?.info;
        } else {
            let mut tmp = Staging::new(self.out)?;
            let mut z = Output::new(&mut tmp.file);
            let mut build = Build {
                warm: self.warm.as_mut().filter(|w| {
                    objects.is_some()
                        && old.as_ref().is_some_and(|s| w.compatible(&files, s, &info))
                }),
                files: &files,
                out: self.out,
                objects,
                force,
                models: self.models.as_mut(),
                hp,
                stats,
                pending: &mut self.pending,
            };
            build.write(&mut z, &mut info, old)?;
            let reused = build.warm.is_some();
            stats = build.stats;
            if !reused {
                self.warm = None;
            }
            for (k, data) in Self::rankers(self.models.as_ref(), self.pack) {
                z.put(&format!("{k}.txt"), data)?
            }
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?;
            info["built"] = json!(stamp.as_secs_f64());
            info["generation"] = json!(
                &hex(format!("{}:{}", stamp.as_nanos(), std::process::id()).as_bytes())[..32]
            );
            z.json("manifest", &info)?;
            z.finish()?;
            if scan()? != files || self.warm.as_ref().is_some_and(|w| !w.intact()) {
                return Ok(None);
            }
            tmp.publish(self.out)?;
        }
        // Overlap a cache-only start with dependency verification. If the
        // initial build encoded documents, the existing pool is already warm.
        if let Some(model) = &mut self.models {
            model.prepare_documents();
        }
        if cfg!(unix) && opt.watch && storage == "shared" && self.warm.is_none() {
            self.warm =
                warm::Warm::load(self.out, &files, &info, opt.compact, opt.graph_deltas).ok();
        }
        self.pending.clear();
        info["ok"] = json!(true);
        info["op"] = json!("index");
        info["version"] = json!(1);
        info["index"] = json!(self.out);
        info["changed"] = json!(!same);
        info["seconds"] = json!(start.elapsed().as_secs_f64());
        info["storage"] = json!(storage);
        for (k, v) in serde_json::to_value(stats)?.as_object().unwrap() {
            info[k] = v.clone()
        }
        Ok(Some(info))
    }
}

// glibc keeps free pages in several arenas after loading the dependency graph
// and the encoder concurrently. Reclaim once when the watcher becomes idle,
// outside publication and only after excess inference workers have gone away.
#[derive(Default)]
struct IdleReclaim {
    pending: Option<Instant>,
}

impl IdleReclaim {
    fn published(&mut self, now: Instant) {
        self.pending = Some(now);
    }

    fn due(&mut self, now: Instant) -> bool {
        if self
            .pending
            .is_some_and(|start| now.duration_since(start) >= Duration::from_millis(400))
        {
            self.pending = None;
            return true;
        }
        false
    }

    fn on_idle(&mut self) {
        if self.due(Instant::now()) {
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            // SAFETY: glibc malloc_trim is MT-safe, takes no pointers and accepts
            // zero padding. It only releases unused heap pages. Failure is benign.
            #[expect(unsafe_code, reason = "glibc exposes malloc_trim only through FFI")]
            unsafe {
                libc::malloc_trim(0);
            }
        }
    }
}

// An editor can rename or overwrite a file between any two reads.
// Keep the last atomic publication until we have a stable scan again.
#[derive(Default)]
struct WatchRetry {
    failures: u32,
}

impl WatchRetry {
    fn wait(&mut self, error: &anyhow::Error, ready: bool) -> bool {
        let Some(issue) = error.downcast_ref::<parse::InputIssue>() else {
            return false;
        };
        // Fail on bad initial configuration. Allow a short startup race,
        // but never hang indefinitely before the first ready report.
        if !ready && (*issue == parse::InputIssue::Ignore || self.failures >= 5) {
            return false;
        }
        self.failures = self.failures.saturating_add(1);
        if matches!(
            (issue, self.failures),
            (parse::InputIssue::Ignore, 1) | (parse::InputIssue::Changed, 5)
        ) {
            eprintln!("Waiting for stable project inputs: {error:#}");
        }
        std::thread::sleep(Duration::from_millis(25 << (self.failures - 1).min(3)));
        true
    }
}

pub(super) fn run(config: Options, settings: &Settings) -> Result<()> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::thread;
    ensure!(
        !(config.compact || config.graph_deltas) || (cfg!(unix) && config.storage != "portable"),
        "compact updates and graph deltas require a Unix watcher with shared storage"
    );
    let workers = config.workers.filter(|&n| n > 0).unwrap_or_else(|| {
        thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(8)
    });
    ensure!(workers <= 256, "invalid worker count");
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(settings.threads))
        .build_global()?;
    let dense = config.premise_profile.starts_with("hpsearch");
    ensure!(
        !config.lazy_encoder || dense,
        "--lazy-encoder requires an hpsearch profile"
    );
    ensure!(
        !dense || !config.no_dense,
        "dense profile requires an encoder"
    );
    ensure!(
        !config.sparse_first || dense,
        "--sparse-first requires an hpsearch profile"
    );
    ensure!(
        !config.no_premises || config.premise_profile == "baseline",
        "invalid profile without premises"
    );
    let root = config.repo.canonicalize()?;
    #[cfg(target_os = "linux")]
    if config.watch && !config.poll_deps {
        // A successful inotify registration on 9P does not guarantee events.
        // Only probe the project root once. A failed probe is non-fatal.
        const V9FS_MAGIC: u32 = 0x0102_1997; // linux/magic.h
        if rustix::fs::statfs(&root).is_ok_and(|s| s.f_type as u32 == V9FS_MAGIC) {
            eprintln!(
                "leanidx: 9P project filesystem may miss file events. Use a Linux filesystem for fast updates or enable --poll-deps for more frequent scans (higher disk I/O)."
            );
        }
    }
    let out = config.out.clone().unwrap_or_else(|| root.join(".leanidx"));
    dir(&out)?;
    let _guard = packs::lock(&out)?;
    let stop = Arc::new(AtomicBool::new(false));
    if config.stop_on_eof {
        let signal = stop.clone();
        thread::spawn(move || {
            let _ = io::copy(&mut io::stdin(), &mut io::sink());
            signal.store(true, Ordering::Release);
        });
    }
    let mut job = Job {
        dependencies: parse::Watcher::default(),
        warm: None,
        pack: false,
        config: &config,
        root: &root,
        out: &out,
        pending: Vectors::new(),
        models: None,
    };
    let mut preview =
        config.sparse_first && Snapshot::open(&out).map_or(true, |s| s.info["preview"] == true);
    let mut force = config.force;
    let mut local_events = parse::Watcher::default();
    let mut reclaim = IdleReclaim::default();
    let mut previous = None;
    let mut full = Instant::now();
    let mut retry = WatchRetry::default();
    loop {
        if config.watch
            && stop.load(Ordering::Acquire)
            && (previous.is_some() || retry.failures > 0)
        {
            return Ok(());
        }
        let start = Instant::now();
        let local = if config.watch {
            match local_events.scan(&root, false, None, Duration::from_secs(15)) {
                Ok(files) => files,
                Err(e) if retry.wait(&e, previous.is_some()) => continue,
                Err(e) => return Err(e),
            }
        } else {
            Vec::new()
        };
        if previous.as_ref() == Some(&local)
            && (!config.include_deps
                || (full.elapsed() < config.dependency_interval() && !job.dependencies.changed()))
        {
            retry = WatchRetry::default();
            // Preserve the 200 ms shutdown, dependency and memory checks.
            // Avoid reopening every project file while the local change
            // queue stays quiet. Still reread sources every two seconds
            // for writes that do not generate a notification.
            for _ in 0..10 {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                reclaim.on_idle();
                if !local_events.wait_quiet(Duration::from_millis(200))
                    || config.poll_deps
                    || (config.include_deps
                        && (full.elapsed() >= config.dependency_interval()
                            || job.dependencies.changed()))
                {
                    break;
                }
            }
            continue;
        }
        if !preview && job.models.is_none() {
            job.models = settings.models(
                &config.premise_profile,
                config.watch && !config.lazy_encoder,
            )?;
        }
        let publication = match job.publish(preview, force, start) {
            Ok(result) => result,
            Err(e) if config.watch && retry.wait(&e, previous.is_some()) => continue,
            Err(e) => return Err(e),
        };
        retry = WatchRetry::default();
        let Some(result) = publication else {
            ensure!(config.watch, "repository changed during indexing, retry");
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            continue;
        };
        // The snapshot file is already synced. Persist its atomic rename
        // before announcing the generation to a Linux watcher client.
        #[cfg(target_os = "linux")]
        if result["changed"] == true {
            _guard.sync_all()?;
        }
        if previous.is_none() || result["changed"] == true {
            if settings.json && (!preview || config.watch) {
                println!("{result}");
                io::stdout().flush()?;
            } else {
                eprintln!(
                    "{} declarations in {} files ({:.3}s)",
                    result["n"],
                    result["files"],
                    start.elapsed().as_secs_f64()
                )
            }
        }
        if preview {
            preview = false;
            continue;
        }
        if !config.watch || stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(model) = job.models.as_mut() {
            model.release_workers();
        }
        if dense && (previous.is_none() || result["changed"] == true) {
            reclaim.published(Instant::now());
        }
        previous = Some(local);
        force = false;
        full = Instant::now();
    }
}

/// Build the portable graph in a private staging area. Only parser v2
/// compatible package data is exported. Rankers remain with the user.
pub fn build_pack(root: &Path, out: &Path, settings: &Settings) -> Result<Value> {
    let config = Options {
        repo: root.into(),
        out: Some(out.into()),
        include_deps: true,
        toolchain: Some("none".into()),
        workers: None,
        force: true,
        watch: false,
        lazy_encoder: false,
        stop_on_eof: false,
        premise_profile: "baseline".into(),
        sparse_first: false,
        no_dense: false,
        no_premises: false,
        storage: "portable".into(),
        poll_deps: false,
        compact: false,
        graph_deltas: false,
    };
    dir(out)?;
    let models = if settings.bundle.is_some() {
        settings.models("hpsearch", false)?
    } else {
        None
    };
    let mut job = Job {
        dependencies: parse::Watcher::default(),
        warm: None,
        pack: true,
        config: &config,
        root,
        out,
        pending: Vectors::new(),
        models,
    };
    job.publish(false, true, Instant::now())?
        .context("inputs changed while preparing pack")
}

#[cfg(test)]
mod reclaim_tests {
    use super::*;

    #[test]
    fn reclaim_once_after_a_quiet_period() {
        let start = Instant::now();
        let mut reclaim = IdleReclaim::default();
        assert!(!reclaim.due(start));
        reclaim.published(start);
        let next = start + Duration::from_millis(300);
        assert!(!reclaim.due(next));
        reclaim.published(next);
        assert!(!reclaim.due(start + Duration::from_millis(400)));
        assert!(reclaim.due(next + Duration::from_millis(400)));
        assert!(!reclaim.due(next + Duration::from_secs(30)));
    }
}
