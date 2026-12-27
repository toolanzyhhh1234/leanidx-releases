//! Cross-revision hpsearch reuse. Only a verified user-installed Mathlib pack
//! may seed the shared cache. Module names narrow the candidate shards, but
//! vector identity depends on the encoder and the rendered document hash.
use crate::engine::{cache_path, package, private, valid_sha, Entry, Groups, Snapshot, Sources};
use crate::packs::{check_vector, graph_dir, package_key, GRAPH_MEMBERS};
use anyhow::{ensure, Context, Result};
use half::f16;
use serde_json::json;
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

const PARSER: u32 = 2;
const STEMMER: &str = "snowball";

type Key = (String, String); // package key, file SHA-256
type Modules = HashMap<String, BTreeSet<Key>>;
type Hash = [u8; 12];
type Vectors = HashMap<Hash, Vec<u8>>;

fn pack_dir(cache: &Path, files: &Sources, identity: &[String]) -> Result<PathBuf> {
    let mut mathlib = Vec::new();
    let mut combined = false;
    for entry in files.values().flatten() {
        if entry.0.starts_with(".lake/packages/mathlib/") {
            mathlib.push(entry.clone());
        } else {
            combined = true;
        }
    }
    ensure!(!mathlib.is_empty(), "missing Mathlib sources");
    graph_dir(cache, &mathlib, combined, identity)
}

// Validate the complete catalog before exposing any shard for reuse.
fn donors(
    graph: &mut Snapshot,
    directory: &Path,
    identity: &[String],
) -> Result<Vec<(Key, Vec<Entry>)>> {
    let m = &graph.info;
    ensure!(
        m["format"] == "leanidx-source-4"
            && m["parser"] == PARSER
            && m["stemmer"] == STEMMER
            && m["include_deps"] == true
            && m["toolchain"] == false
            && m["profile"] == "baseline"
            && m["rankers"] == json!({})
            && m["search_dim"] == 0
            && m["search_identity"] == json!([])
            && m["hp_dim"] == if identity.is_empty() { 0 } else { 256 }
            && m["encoder_ids"] == json!(identity.get(1..).unwrap_or_default())
            && m["hp_identity"] == json!(identity),
        "incompatible Mathlib pack"
    );
    let archive = &mut graph.archive;
    ensure!(
        archive.0.len() == GRAPH_MEMBERS.len()
            && archive.0.file_names().all(|s| GRAPH_MEMBERS.contains(&s)),
        "invalid pack members"
    );
    let groups: Groups = serde_json::from_slice(&archive.bytes("groups", 1 << 20)?)?;
    let mut files: Sources = serde_json::from_slice(&archive.bytes("files", 64 << 20)?)?;
    ensure!(
        (1..=256).contains(&groups.len())
            && files.keys().eq(groups.keys())
            && m["files"] == files.values().map(Vec::len).sum::<usize>()
            && pack_dir(directory.parent().context("no cache")?, &files, identity)? == directory,
        "incorrect pack catalog"
    );
    let mut result = Vec::new();
    for (group, (key, sha)) in groups {
        let entries = files.remove(&group).context("missing shard")?;
        let sha = sha.context("missing shard digest")?;
        ensure!(
            group.starts_with('d')
                && entries.iter().all(|e| e.0.starts_with(".lake/packages/"))
                && valid_sha(&sha)
                && key == package_key(&entries, identity)?,
            "incorrect pack shard"
        );
        result.push(((key, sha), entries));
    }
    Ok(result)
}

fn catalogs(objects: &Path) -> Result<impl Iterator<Item = PathBuf>> {
    let cache = objects.parent().context("no cache")?;
    private(cache)?;
    private(objects)?;
    Ok(fs::read_dir(cache)?.flatten().filter_map(|item| {
        let filename = item.file_name();
        let name = filename.to_str()?;
        name.strip_prefix("mathlib-")
            .is_some_and(valid_sha)
            .then(|| item.path())
    }))
}

fn open_catalog(objects: &Path, path: &Path) -> Result<Snapshot> {
    private(path)?;
    let graph = Snapshot::open(path)?;
    ensure!(graph.dir == objects, "unexpected Mathlib object directory");
    Ok(graph)
}

#[derive(serde::Serialize, Default)]
pub(super) struct Inventory {
    available: bool,
    compared: bool,
    sparse: usize,
    dense: usize,
    sparse_matches: usize,
    dense_matches: usize,
    compatible: usize,
    skipped: usize,
}

fn inspect(objects: &Path, path: &Path) -> Result<(Vec<String>, Vec<Entry>)> {
    let mut graph = open_catalog(objects, path)?;
    let id: Vec<String> = serde_json::from_value(graph.info["hp_identity"].clone())?;
    ensure!(
        id.is_empty() || crate::packs::valid_identity(&id),
        "unknown pack identity"
    );
    let shards = donors(&mut graph, path, &id)?;
    graph.check_assets()?;
    Ok((
        id,
        shards
            .into_iter()
            .flat_map(|(_, entries)| entries)
            .collect(),
    ))
}

// Extra Lake packages are fine, extra Mathlib files change the graph key.
fn matches(files: &HashSet<Entry>, entries: &[Entry]) -> bool {
    let mathlib = |e: &&Entry| e.0.starts_with(".lake/packages/mathlib/");
    entries.iter().filter(mathlib).count() == files.iter().filter(mathlib).count()
        && entries.iter().all(|e| files.contains(e))
}

// Only inspect the catalogs and presence of assets. The writer verifies the
// bytes of the actual shards it uses, including partial reuse across revisions.
pub(super) fn inventory(repo: Option<&Path>, profile: &[String]) -> Result<Inventory> {
    let cache = crate::engine::cache_path()?;
    let objects = cache.join("objects");
    let mut report = Inventory {
        available: true,
        ..Default::default()
    };
    if matches!(cache.try_exists(), Ok(false)) {
        return Ok(report);
    }
    let Ok(paths) = catalogs(&objects) else {
        report.available = false;
        return Ok(report);
    };
    let mut sources = None;
    for path in paths {
        let Ok((id, entries)) = inspect(&objects, &path) else {
            report.skipped += 1;
            continue;
        };
        if id.is_empty() {
            report.sparse += 1;
        } else {
            report.dense += 1;
        }
        let Some(root) = repo else { continue };
        if sources.is_none() {
            sources = Some(
                crate::parse::scan(&root.canonicalize()?, true, None)?
                    .into_iter()
                    .filter(|s| s.path.starts_with(".lake/packages/"))
                    .map(|s| (s.path, s.module, s.hash))
                    .collect::<HashSet<Entry>>(),
            );
            report.compared = true;
        }
        if sources
            .as_ref()
            .is_some_and(|files| matches(files, &entries))
        {
            if id.is_empty() {
                report.sparse_matches += 1;
            } else {
                report.dense_matches += 1;
            }
            if id == profile {
                report.compatible += 1;
            }
        }
    }
    Ok(report)
}

fn discover(objects: &Path, identity: &[String]) -> Result<Modules> {
    ensure!(!identity.is_empty(), "missing dense identity");
    let mut modules = Modules::new();
    for path in catalogs(objects)? {
        let Ok(mut graph) = open_catalog(objects, &path) else {
            continue;
        };
        let Ok(shards) = donors(&mut graph, &path, identity) else {
            continue;
        };
        for (key, entries) in shards {
            for (_, module, _) in entries {
                modules.entry(module).or_default().insert(key.clone());
            }
        }
    }
    Ok(modules)
}

fn matching_rows(objects: &Path, key: &Key, wanted: &HashSet<Hash>) -> Result<Vectors> {
    let mut store = package(objects, &key.0, &key.1)?;
    let hashes = store.bytes("hp/hashes", 12 * 5_000_000)?;
    ensure!(hashes.len() % 12 == 0, "invalid document hashes");
    let mut matches = HashMap::new();
    for (i, bytes) in hashes.chunks_exact(12).enumerate() {
        let h: Hash = bytes.try_into()?;
        if wanted.contains(&h) {
            matches.insert(h, i);
        }
    }
    let mut rows = Vectors::new();
    if !matches.is_empty() {
        let size = hashes.len() / 12 * 512;
        let matrix = store.bytes("hp/vectors", size.min(1 << 30))?;
        ensure!(
            matrix.len() == size
                && matrix
                    .chunks_exact(2)
                    .all(|b| f16::from_le_bytes([b[0], b[1]]).is_finite()),
            "invalid hpsearch matrix"
        );
        for (h, i) in matches {
            let row = &matrix[i * 512..(i + 1) * 512];
            check_vector(row)?;
            rows.insert(h, row.to_vec());
        }
    }
    Ok(rows)
}

pub struct PackRows {
    identity: Vec<String>,
    objects: Option<PathBuf>,
    modules: Option<Modules>,
}

impl PackRows {
    pub fn new(identity: &[String]) -> Self {
        Self {
            identity: identity.to_vec(),
            objects: cache_path().ok().map(|p| p.join("objects")),
            modules: None,
        }
    }

    pub fn lookup(&mut self, entries: &[Entry], hashes: &[Hash]) -> Vectors {
        let mut found = Vectors::new();
        let Some(objects) = &self.objects else {
            return found;
        };
        if self.identity.is_empty() || hashes.is_empty() || entries.is_empty() {
            return found;
        }
        let modules = self
            .modules
            .get_or_insert_with(|| discover(objects, &self.identity).unwrap_or_default());
        let mut overlap = HashMap::new();
        for (_, module, _) in entries {
            for pair in modules.get(module).into_iter().flatten() {
                *overlap.entry(pair).or_insert(0usize) += 1;
            }
        }
        let mut candidates: Vec<_> = overlap
            .into_iter()
            .map(|(pair, n)| (Reverse(n), pair))
            .collect();
        candidates.sort_unstable();
        let mut wanted: HashSet<_> = hashes.iter().copied().collect();
        for (_, pair) in candidates {
            if wanted.is_empty() {
                break;
            }
            if let Ok(rows) = matching_rows(objects, pair, &wanted) {
                for (h, row) in rows {
                    wanted.remove(&h);
                    found.insert(h, row);
                }
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::hex;
    use std::io::{Cursor, Write};
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    fn fixture(objects: &Path, matrix: &[u8]) -> Result<PackRows> {
        let key = hex(b"donor");
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("identity", options)?;
        zip.write_all(key.as_bytes())?;
        zip.start_file("hp/hashes", options)?;
        zip.write_all(&[1; 12])?;
        zip.write_all(&[2; 12])?;
        zip.start_file("hp/vectors", options)?;
        zip.write_all(matrix)?;
        let bytes = zip.finish()?.into_inner();
        let sha = hex(&bytes);
        fs::write(objects.join(format!("dep-{sha}.lidx")), bytes)?;
        let pairs = BTreeSet::from([(key, sha)]);
        Ok(PackRows {
            objects: Some(objects.into()),
            modules: Some(HashMap::from([("Base".to_string(), pairs)])),
            identity: vec!["student".to_string()],
        })
    }

    #[test]
    fn setup_requires_every_pack_source_and_exact_mathlib_contents() {
        let base: Entry = (
            ".lake/packages/mathlib/Mathlib.lean".into(),
            "Mathlib".into(),
            hex(b"base"),
        );
        let other = (
            ".lake/packages/lib/Other.lean".into(),
            "Other".into(),
            hex(b"extra"),
        );
        let mut files = HashSet::from([base.clone(), other.clone()]);
        assert!(matches(&files, std::slice::from_ref(&base)));
        assert!(!matches(
            &files,
            &[(base.0.clone(), base.1.clone(), hex(b"edit"))]
        ));
        files.remove(&other);
        assert!(!matches(&files, &[base.clone(), other]));
        files.insert((
            ".lake/packages/mathlib/Extra.lean".into(),
            "Extra".into(),
            hex(b"more"),
        ));
        assert!(!matches(&files, &[base]));
    }

    #[test]
    fn donor_requires_the_pack_path_and_encoder_identity() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let identity = vec!["student".to_owned(), "model".to_owned()];
        let entries = vec![(
            ".lake/packages/mathlib/Mathlib.lean".into(),
            "Mathlib".into(),
            hex(b"import Base"),
        )];
        let dir = graph_dir(cache.path(), &entries, false, &identity)?;
        let key = package_key(&entries, &identity)?;
        let graph_file = cache.path().join("index.lidx");
        let mut zip = ZipWriter::new(fs::File::create(&graph_file)?);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for name in GRAPH_MEMBERS {
            zip.start_file(name, options)?;
            match name {
                "groups" => serde_json::to_writer(&mut zip, &json!({"d0":[key,hex(b"shard")]}))?,
                "files" => serde_json::to_writer(&mut zip, &json!({"d0":entries}))?,
                _ => {}
            }
        }
        zip.finish()?;
        let mut graph = Snapshot {
            archive: crate::engine::Archive::open(&graph_file, None)?,
            dir: cache.path().join("objects"),
            info: json!({
                "format":"leanidx-source-4","parser":2,"stemmer":"snowball","include_deps":true,
                "toolchain":false,"profile":"baseline","rankers":{},"search_dim":0,
                "search_identity":[],"hp_dim":256,"encoder_ids":["model"],"hp_identity":identity,
                "files":1
            }),
        };
        assert_eq!(donors(&mut graph, &dir, &identity)?[0].1, entries);
        assert!(donors(&mut graph, &cache.path().join(".leanidx"), &identity).is_err());
        graph.info["encoder_ids"] = json!(["other"]);
        assert!(donors(&mut graph, &dir, &identity).is_err());
        Ok(())
    }

    #[test]
    fn modules_are_hints_and_only_exact_hashes_match() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut matrix = vec![0u8; 1024];
        matrix[..2].copy_from_slice(&f16::ONE.to_le_bytes());
        matrix[514..516].copy_from_slice(&f16::ONE.to_le_bytes());
        let entries = vec![("Base.lean".into(), "Base".into(), hex(b"changed"))];
        let mut packs = fixture(tmp.path(), &matrix)?;
        let rows = packs.lookup(&entries, &[[2; 12], [3; 12], [2; 12]]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[&[2; 12]], matrix[512..]);
        assert!(packs
            .lookup(
                &[("Next.lean".into(), "Next".into(), hex(b"other"))],
                &[[2; 12]]
            )
            .is_empty());

        let archive = fs::read_dir(tmp.path())?.next().unwrap()?.path();
        let mut edited = fs::read(&archive)?;
        edited.push(0);
        fs::write(archive, edited)?;
        assert!(packs.lookup(&entries, &[[2; 12]]).is_empty());
        Ok(())
    }

    #[test]
    fn malformed_vectors_are_cache_misses() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let entries = vec![("Base.lean".into(), "Base".into(), hex(b"changed"))];
        let mut matrix = vec![0u8; 1024];
        matrix[..2].copy_from_slice(&f16::ONE.to_le_bytes());
        for value in [f16::NAN, f16::ZERO, f16::from_f32(1.2)] {
            matrix[512..514].copy_from_slice(&value.to_le_bytes());
            assert!(fixture(tmp.path(), &matrix)?
                .lookup(&entries, &[[1; 12], [2; 12]])
                .is_empty());
        }
        assert!(fixture(tmp.path(), &matrix[..512])?
            .lookup(&entries, &[[1; 12]])
            .is_empty());
        Ok(())
    }
}
