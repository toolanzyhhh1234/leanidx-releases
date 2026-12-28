//! Install only explicitly digest-pinned, self-contained v0.4 Mathlib packs.
//! A private staging directory keeps validation independent of the input
//! path. No archive member name is interpreted as a filesystem path.
use crate::{
    engine::{self, Archive, Entry, Groups, Sources},
    inference::CITE_IDENTITY,
};
use anyhow::{ensure, Context, Result};
use half::f16;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

const PACK: &str = "leanidx-mathlib-1";
const HP_PACK: &str = "leanidx-mathlib-hp-1";
const FORMAT: &str = "leanidx-source-2";
const LIMIT: u64 = 1 << 30;
const ROOT: &str = ".lake/packages/mathlib/";
pub(crate) const GRAPH_MEMBERS: [&str; 11] = [
    "manifest",
    "groups",
    "files",
    "names",
    "targets",
    "imports",
    "links",
    "degrees",
    "population",
    "logdeg",
    "logpop",
];

fn keys(entries: &[Entry]) -> Vec<(&str, &str)> {
    entries
        .iter()
        .map(|(_, m, h)| (m.as_str(), h.as_str()))
        .collect()
}

pub fn package_key(entries: &[Entry], hp: &[String]) -> Result<String> {
    let identity = (FORMAT, 2, "snowball", json!([]), hp, keys(entries));
    Ok(engine::hex(&serde_json::to_vec(&identity)?))
}

pub fn graph_dir(
    cache: &Path,
    mathlib: &[Entry],
    combined: bool,
    hp: &[String],
) -> Result<PathBuf> {
    let mut entries = mathlib.iter().collect::<Vec<_>>();
    entries.sort_unstable();
    let mut id = vec![
        json!(PACK),
        json!(FORMAT),
        json!(2),
        json!("snowball"),
        json!(entries),
        json!(combined),
    ];
    if !hp.is_empty() {
        id.extend([json!(HP_PACK), json!(hp)]);
    }
    Ok(cache.join(format!(
        "mathlib-{}",
        engine::hex(&serde_json::to_vec(&id)?)
    )))
}

pub(crate) fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    engine::private(path)
}

pub(crate) fn lock(path: &Path) -> Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        fs2::FileExt::try_lock_exclusive(&dir).context("another index build is in progress")?;
        Ok(dir)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let lock = path.join(".writer.lock");
        ensure!(!lock.is_symlink(), "unsafe index lock");
        Ok(File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
            .open(lock)?)
    }
}

fn pinned_copy(path: &Path, sha: &str, target: &Path) -> Result<()> {
    let input = engine::file(path)?;
    let size = input.metadata()?.len();
    ensure!(size <= LIMIT, "Mathlib pack too large");
    ensure!(
        copy_digest(input, size, File::create_new(target)?)? == sha,
        "Mathlib pack SHA-256 mismatch"
    );
    Ok(())
}

fn copy_digest(mut input: impl Read, size: u64, mut output: impl Write) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    let mut total = 0;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(total <= size, "Mathlib pack changed");
        hash.update(&buf[..n]);
        output.write_all(&buf[..n])?;
    }
    ensure!(total == size, "incomplete Mathlib data");
    Ok(format!("{:x}", hash.finalize()))
}

// The producer emits classic, single-disk ZIP files without comments. Check
// the entry count before allocation and after parsing: zip's name map would
// otherwise silently discard duplicate names.
fn count(path: &Path, max: usize) -> Result<usize> {
    let mut file = engine::file(path)?;
    let offset = file.seek(SeekFrom::End(-22))?;
    let mut end = [0; 22];
    file.read_exact(&mut end)?;
    let n = u16::from_le_bytes([end[10], end[11]]) as usize;
    let size = u32::from_le_bytes(end[12..16].try_into()?) as u64;
    let start = u32::from_le_bytes(end[16..20].try_into()?) as u64;
    ensure!(
        &end[..8] == b"PK\x05\x06\0\0\0\0"
            && end[8..10] == end[10..12]
            && end[20..] == [0, 0]
            && start + size == offset
            && n <= max
            && size <= (n as u64) * 4096,
        "invalid ZIP directory"
    );
    Ok(n)
}

fn validate_zip(archive: &mut Archive, count: usize, outer: bool) -> Result<()> {
    let z = &mut archive.0;
    ensure!(z.len() == count, "duplicate Mathlib pack members");
    let mut total = 0u64;
    for i in 0..count {
        let f = z.by_index_raw(i)?;
        ensure!(
            f.is_file()
                && !f.is_symlink()
                && !f.encrypted()
                && (f.compression() == CompressionMethod::Stored
                    && f.compressed_size() == f.size()
                    || outer && f.compression() == CompressionMethod::Deflated),
            "invalid Mathlib pack member"
        );
        ensure!(f.size() <= LIMIT, "oversized Mathlib pack member");
        total += f.size();
    }
    ensure!(
        total <= if outer { 4 * LIMIT } else { LIMIT },
        "oversized Mathlib pack"
    );
    Ok(())
}

fn copy_member(z: &mut Archive, name: &str, mut out: impl Write, max: u64) -> Result<()> {
    let f = z.0.by_name(name)?;
    let size = f.size();
    ensure!(size <= max, "oversized Mathlib member");
    ensure!(
        io::copy(&mut f.take(size + 1), &mut out)? == size,
        "incorrect member length"
    );
    Ok(())
}

fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(crate) fn valid_identity(id: &[String]) -> bool {
    id == CITE_IDENTITY
}

fn header(z: &mut Archive) -> Result<(Value, Vec<String>)> {
    let mut data = Vec::new();
    copy_member(z, "pack.json", &mut data, 4096)?;
    let h: Value = serde_json::from_slice(&data)?;
    let mut fields = 7;
    let hp = if h["pack"] == HP_PACK {
        fields += 1;
        let id: Vec<String> = serde_json::from_value(h["hp_identity"].clone())?;
        ensure!(valid_identity(&id), "invalid hpsearch identity");
        id
    } else {
        ensure!(h["pack"] == PACK, "invalid Mathlib pack format");
        vec![]
    };
    ensure!(
        h.as_object().is_some_and(|o| o.len() == fields)
            && h["parser"] == 2
            && h["stemmer"] == "snowball"
            && h["revision"].as_str().is_some_and(|s| hex(s, 40))
            && h["source"].as_str().is_some_and(|s| hex(s, 64))
            && h["files"].is_u64()
            && h["declarations"].is_u64(),
        "invalid Mathlib pack header"
    );
    Ok((h, hp))
}

pub(crate) fn check_vector(bytes: &[u8]) -> Result<()> {
    let norm = bytes
        .chunks_exact(2)
        .map(|b| {
            let x = f16::from_le_bytes([b[0], b[1]]).to_f32();
            x * x
        })
        .sum::<f32>()
        .sqrt();
    ensure!(
        bytes.len() == 512 && (norm - 1.).abs() <= 0.001,
        "invalid hpsearch vector"
    );
    Ok(())
}

fn check_package(store: &mut Archive, entries: &[Entry], dense: bool) -> Result<()> {
    let mut names: BTreeSet<_> = ["identity", "keys", "rows", "catalog", "dims", "tokens"]
        .into_iter()
        .map(String::from)
        .collect();
    names.extend((0..entries.len()).map(|i| format!("src/{i}")));
    for field in ["I_all", "I_name", "I_stmt", "I_inf", "pidx", "sidx"] {
        for part in ["terms", "lengths", "indices", "ptr", "tf"] {
            names.insert(format!("{field}/{part}"));
        }
    }
    if dense {
        names.extend(["hp/hashes".into(), "hp/vectors".into()]);
    }
    ensure!(
        store
            .0
            .file_names()
            .map(String::from)
            .collect::<BTreeSet<_>>()
            == names,
        "unexpected package channels"
    );
    // Cap metadata separately from raw vectors and source arrays. In
    // particular, don't expand arbitrary JSON trees for every catalog row.
    let raw = store.bytes("keys", 32 << 20)?;
    let ids: Vec<(String, String)> = serde_json::from_slice(&raw)?;
    ensure!(
        ids.len() == entries.len()
            && ids
                .iter()
                .zip(entries)
                .all(|((m, h), (_, module, hash))| m == module && h == hash),
        "package source mismatch"
    );
    let dims: Value = serde_json::from_slice(&store.bytes("dims", 4096)?)?;
    if !dense {
        ensure!(dims == json!({}), "expected sparse dependency");
        return Ok(());
    }
    use serde::de::IgnoredAny;
    type Row = (IgnoredAny, bool, Vec<IgnoredAny>, IgnoredAny);
    let catalog: Vec<Row> = serde_json::from_slice(&store.bytes("catalog", 64 << 20)?)?;
    ensure!(catalog.len() == entries.len(), "invalid catalog length");
    let count = catalog.iter().map(|row| row.2.len() as u64).sum::<u64>();
    ensure!(
        dims == json!({"hp":if count>0 {256} else {0}})
            && store.0.by_name("hp/hashes")?.size() == count * 12,
        "invalid hpsearch dimensions"
    );
    let mut vectors = store.0.by_name("hp/vectors")?;
    ensure!(
        vectors.size() == count * 512,
        "invalid hpsearch matrix size"
    );
    let mut buf = [0; 512];
    for _ in 0..count {
        vectors.read_exact(&mut buf)?;
        check_vector(&buf)?;
    }
    ensure!(vectors.read(&mut buf)? == 0, "unexpected hpsearch data");
    Ok(())
}

fn stage_graph(
    z: &mut Archive,
    tmp: &Path,
    h: &Value,
    hp: &[String],
) -> Result<(Sources, Groups, String)> {
    copy_member(
        z,
        "LICENSE",
        File::create_new(tmp.join("LICENSE"))?,
        1 << 20,
    )?;
    let path = tmp.join("index.lidx");
    copy_member(z, "index.lidx", File::create_new(&path)?, LIMIT)?;
    let members = count(&path, GRAPH_MEMBERS.len())?;
    let mut graph = Archive::open(&path, None)?;
    validate_zip(&mut graph, members, false)?;
    ensure!(members == GRAPH_MEMBERS.len(), "unexpected graph members");
    let mut info = graph.manifest()?;
    ensure!(
        info["format"] == FORMAT
            && info["parser"] == 2
            && info["profile"] == "baseline"
            && info["source_digest"] == h["source"]
            && info["n"] == h["declarations"]
            && info["files"] == h["files"]
            && info["include_deps"] == true
            && info["toolchain"] == false
            && info["rankers"] == json!({})
            && info["search_dim"] == 0
            && info["search_identity"] == json!([])
            && info["hp_dim"] == if hp.is_empty() { 0 } else { 256 }
            && info["hp_identity"] == json!(hp)
            && info["encoder_ids"] == json!(hp.get(1..).unwrap_or_default()),
        "incompatible Mathlib snapshot"
    );
    let groups: Groups = serde_json::from_slice(&graph.bytes("groups", 1 << 20)?)?;
    let files: Sources = serde_json::from_slice(&graph.bytes("files", 64 << 20)?)?;
    ensure!(
        (1..=256).contains(&groups.len())
            && files.keys().eq(groups.keys())
            && h["files"] == files.values().map(Vec::len).sum::<usize>(),
        "inconsistent dependency groups"
    );
    // Re-encode the graph for shared-cache readers, externalizing links.
    let mut writer = ZipWriter::new(File::create_new(tmp.join("shared.lidx"))?);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for name in GRAPH_MEMBERS {
        if !matches!(name, "manifest" | "links") {
            writer.start_file(name, opts)?;
            copy_member(&mut graph, name, &mut writer, LIMIT)?;
        }
    }
    let links = graph.0.by_name("links")?;
    let size = links.size();
    ensure!(size >= 2, "missing dependency links");
    let digest = copy_digest(links, size, File::create_new(tmp.join("links"))?)?;
    info["format"] = json!("leanidx-source-4");
    info["dependency_graph"] = json!(digest);
    writer.start_file("links", opts)?;
    writer.write_all(b"{}")?;
    writer.start_file("manifest", opts)?;
    writer.write_all(&serde_json::to_vec(&info)?)?;
    writer.finish()?;
    Ok((files, groups, digest))
}

fn publish(src: &Path, dst: &Path) -> Result<()> {
    File::options().write(true).open(src)?.sync_all()?;
    fs::rename(src, dst)?;
    Ok(())
}

fn publish_object(src: &Path, dst: &Path, sha: &str) -> Result<()> {
    // Reuse immutable files across installs. A corrupt object gets repaired.
    if let Ok(existing) = engine::file(dst) {
        let size = src.metadata()?.len();
        if existing.metadata()?.len() == size
            && copy_digest(existing, size, io::sink()).is_ok_and(|sum| sum == sha)
        {
            return Ok(());
        }
    }
    publish(src, dst)
}

fn install_at(cache: &Path, path: &Path, sha: &str) -> Result<Value> {
    ensure!(
        engine::valid_sha(sha),
        "expected a trusted SHA-256 digest for the Mathlib pack"
    );
    let sha = sha.to_ascii_lowercase();
    private_dir(cache)?;
    let objects = cache.join("objects");
    private_dir(&objects)?;
    let stage = tempfile::tempdir_in(cache)?;
    let tmp = stage.path();
    let pack = tmp.join("pack.zip");
    pinned_copy(path, &sha, &pack)?;
    let members = count(&pack, 259)?;
    let mut z = Archive(ZipArchive::new(BufReader::new(engine::file(&pack)?))?);
    validate_zip(&mut z, members, true)?;
    let (mut header, hp) = header(&mut z)?;
    let (files, groups, graph) = stage_graph(&mut z, tmp, &header, &hp)?;
    let mut deps = BTreeMap::new();
    let mut mathlib = Vec::new();
    for (group, (key, sum)) in groups {
        let entries = &files[&group];
        ensure!(
            group.starts_with('d')
                && entries.len() <= 65000
                && entries
                    .iter()
                    .all(|(p, _, h)| p.starts_with(".lake/packages/")
                        && !p.contains(['\\', '\0'])
                        && !p.split('/').any(|s| matches!(s, "" | "." | ".."))
                        && hex(h, 64)),
            "invalid source group"
        );
        mathlib.extend(entries.iter().filter(|e| e.0.starts_with(ROOT)).cloned());
        let sum = sum.context("missing dependency digest")?;
        ensure!(
            hex(&sum, 64) && key == package_key(entries, &hp)?,
            "invalid dependency key"
        );
        if let Some(previous) = deps.get(&key) {
            ensure!(previous == &sum, "ambiguous dependency key");
            continue;
        }
        let path = tmp.join(format!("dep-{sum}.lidx"));
        copy_member(
            &mut z,
            &format!("dep-{key}.lidx"),
            File::create_new(&path)?,
            LIMIT,
        )?;
        let n = count(&path, entries.len() + 38)?;
        let mut store = engine::package(tmp, &key, &sum)?;
        validate_zip(&mut store, n, false)?;
        check_package(&mut store, entries, !hp.is_empty())?;
        fs::write(tmp.join(format!("ref-{key}")), sum.as_bytes())?;
        deps.insert(key, sum);
    }
    ensure!(
        members == deps.len() + 3
            && mathlib
                .iter()
                .any(|e| e.0 == ".lake/packages/mathlib/Mathlib.lean"),
        "invalid Mathlib pack contents"
    );
    let combined = mathlib.len() < files.values().map(Vec::len).sum::<usize>();
    let dir = graph_dir(cache, &mathlib, combined, &hp)?;
    private_dir(&dir)?;
    let _lock = lock(&dir)?;
    // Graph readers can only observe references to complete immutable data.
    for (key, sum) in &deps {
        let name = format!("dep-{sum}.lidx");
        publish_object(&tmp.join(&name), &objects.join(&name), sum)?;
        let name = format!("ref-{key}");
        publish(&tmp.join(&name), &cache.join(&name))?;
    }
    publish_object(
        &tmp.join("links"),
        &objects.join(format!("graph-{graph}.json")),
        &graph,
    )?;
    publish(&tmp.join("LICENSE"), &dir.join("LICENSE"))?;
    #[cfg(unix)]
    {
        File::open(&objects)?.sync_all()?;
        File::open(cache)?.sync_all()?;
    }
    publish(&tmp.join("shared.lidx"), &dir.join("index.lidx"))?;
    #[cfg(unix)]
    _lock.sync_all()?;
    header["packages"] = json!(deps.len());
    header["sha256"] = json!(sha);
    Ok(header)
}

pub fn install(path: &Path, sha: &str) -> Result<Value> {
    install_at(&engine::cache_path()?, path, sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn archive(members: BTreeMap<String, Vec<u8>>, method: CompressionMethod) -> Result<Vec<u8>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(method);
        for (name, data) in members {
            writer.start_file(name, opts)?;
            writer.write_all(&data)?;
        }
        Ok(writer.finish()?.into_inner())
    }

    fn fixture(entries: &[Entry]) -> Result<BTreeMap<String, Vec<u8>>> {
        // One empty Mathlib module with no declarations or dense data.
        let key = package_key(entries, &[])?;
        let mut store = BTreeMap::from([
            ("identity".into(), key.as_bytes().to_vec()),
            ("keys".into(), serde_json::to_vec(&keys(entries))?),
            ("catalog".into(), b"[[[],false,[],[]]]".to_vec()),
            ("dims".into(), b"{}".to_vec()),
            ("tokens".into(), vec![]),
            ("rows".into(), b"[]".to_vec()),
            ("src/0".into(), vec![]),
        ]);
        for field in ["I_all", "I_name", "I_stmt", "I_inf", "pidx", "sidx"] {
            for part in ["terms", "lengths", "indices", "ptr", "tf"] {
                store.insert(format!("{field}/{part}"), vec![]);
            }
        }
        let shard = archive(store, CompressionMethod::Stored)?;
        let source = engine::hex(&serde_json::to_vec(entries)?);
        let manifest = json!({"format":FORMAT,"parser":2,"stemmer":"snowball","profile":"baseline",
            "source_digest":source,"generation":"0".repeat(32),"n":0,"files":1,"rankers":{},
            "include_deps":true,"toolchain":false,"search_identity":[],"search_dim":0,
            "encoder_ids":[],"hp_identity":[],"hp_dim":0});
        let mut graph = BTreeMap::new();
        for name in GRAPH_MEMBERS {
            let data = match name {
                "manifest" => serde_json::to_vec(&manifest)?,
                "groups" => serde_json::to_vec(&json!({"d0":[key,engine::hex(&shard)]}))?,
                "files" => serde_json::to_vec(&json!({"d0":entries}))?,
                "names" => b"[]".to_vec(),
                "logdeg" | "logpop" => vec![],
                _ => b"{}".to_vec(),
            };
            graph.insert(name.into(), data);
        }
        let header = json!({"pack":PACK,"parser":2,"stemmer":"snowball","source":source,
            "revision":"0".repeat(40),"files":1,"declarations":0});
        Ok(BTreeMap::from([
            ("pack.json".into(), serde_json::to_vec(&header)?),
            ("LICENSE".into(), b"license".to_vec()),
            (
                "index.lidx".into(),
                archive(graph, CompressionMethod::Stored)?,
            ),
            (format!("dep-{key}.lidx"), shard),
        ]))
    }

    #[test]
    fn dense_pack_requires_exact_cite_identity() {
        let id = CITE_IDENTITY.map(str::to_owned);
        assert!(valid_identity(&id));
        for i in 0..id.len() {
            let mut changed = id.clone();
            changed[i] = "a".repeat(64);
            assert!(!valid_identity(&changed));
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_private_cache_rejected_before_pack_access() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let cache = temp.path().join("packages-v2");
        fs::create_dir(&cache)?;
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o777))?;
        let err = install_at(&cache, &temp.path().join("missing.zip"), &"0".repeat(64))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("0777") && err.contains("LEANIDX_CACHE_DIR"),
            "{err}"
        );
        assert_eq!(fs::read_dir(cache)?.count(), 0);
        Ok(())
    }

    #[test]
    fn private_install_verifies_all_members_before_publishing() -> Result<()> {
        let entries = vec![(
            ".lake/packages/mathlib/Mathlib.lean".into(),
            "Mathlib".into(),
            engine::hex(&[]),
        )];
        let temp = tempfile::tempdir()?;
        let cache = temp.path().join("packages-v2");
        let path = temp.path().join("mathlib.zip");
        fs::write(&path, b"invalid ZIP")?;
        let err = install_at(&cache, &path, &"0".repeat(64)).unwrap_err();
        assert!(err.to_string().contains("SHA-256"));
        let good = fixture(&entries)?;
        let mut extra = good.clone();
        extra.insert("../../escaped".into(), vec![0]);
        let mut wrong = good.clone();
        wrong.insert(format!("dep-{}.lidx", package_key(&entries, &[])?), vec![0]);
        let dir = graph_dir(&cache, &entries, false, &[])?;
        for bad in [extra, wrong] {
            let bytes = archive(bad, CompressionMethod::Deflated)?;
            fs::write(&path, &bytes)?;
            assert!(install_at(&cache, &path, &engine::hex(&bytes)).is_err());
            assert!(!dir.exists());
            assert_eq!(fs::read_dir(cache.join("objects"))?.count(), 0);
            assert!(!temp.path().join("escaped").exists());
        }
        let bytes = archive(good, CompressionMethod::Deflated)?;
        fs::write(&path, &bytes)?;
        let sha = engine::hex(&bytes);
        let report = install_at(&cache, &path, &sha.to_uppercase())?;
        assert_eq!(report["packages"], 1);
        assert_eq!(report["sha256"], sha);
        let mut snapshot = Archive::open(&dir.join("index.lidx"), None)?;
        assert_eq!(snapshot.manifest()?["format"], "leanidx-source-4");
        assert_eq!(snapshot.bytes("links", 2)?, b"{}");
        drop(snapshot);
        let graph = cache
            .join("objects")
            .join(format!("graph-{}.json", engine::hex(b"{}")));
        fs::write(&graph, b"broken")?;
        install_at(&cache, &path, &sha)?;
        assert_eq!(fs::read(graph)?, b"{}");
        Ok(())
    }

    #[test]
    fn dense_rows_require_finite_unit_vectors() {
        let mut bytes = vec![0; 512];
        assert!(check_vector(&bytes).is_err());
        bytes[..2].copy_from_slice(&f16::ONE.to_le_bytes());
        assert!(check_vector(&bytes).is_ok());
        assert!(check_vector(&bytes[..510]).is_err());
        bytes[..2].copy_from_slice(&f16::NAN.to_le_bytes());
        assert!(check_vector(&bytes).is_err());
    }
}
