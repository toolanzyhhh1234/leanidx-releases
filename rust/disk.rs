//! Logical storage used by one active snapshot. Never enumerate a workspace
//! or prune old generations. Only an active pin can identify a redundant copy.
use crate::engine::{self, Groups, Snapshot};
use crate::packs;
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, Metadata},
    io::{self, Read},
    path::Path,
};

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(unix)]
    meta.is_symlink()
}

fn regular(path: &Path) -> Result<Metadata> {
    let st = path.symlink_metadata()?;
    ensure!(
        st.is_file() && !is_link(&st),
        "expected a regular file at {}",
        path.display()
    );
    Ok(st)
}

fn pin(sha: &str) -> Result<&str> {
    ensure!(
        engine::valid_sha(sha) && !sha.bytes().any(|b| b.is_ascii_uppercase()),
        "invalid storage pin"
    );
    Ok(sha)
}

struct Pinned {
    handle: Handle,
    before: Metadata,
}

impl Pinned {
    fn new(file: File) -> Result<Self> {
        let before = file.metadata()?;
        ensure!(
            before.is_file() && !is_link(&before),
            "expected regular file"
        );
        Ok(Self {
            handle: Handle::from_file(file)?,
            before,
        })
    }

    fn matches(&self, size: u64, sha: &str) -> Result<bool> {
        if self.before.len() != size {
            return Ok(false);
        }
        let mut h = Sha256::new();
        let bytes = io::copy(
            &mut self.handle.as_file().take(size.saturating_add(1)),
            &mut h,
        )?;
        Ok(bytes == size && format!("{:x}", h.finalize()) == sha)
    }

    fn check(&self, file: File) -> Result<()> {
        let st = file.metadata()?;
        ensure!(
            self.handle == Handle::from_file(file)?
                && self.before.len() == st.len()
                && self.before.modified()? == st.modified()?,
            "file changed during verification"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                self.before.ctime() == st.ctime() && self.before.ctime_nsec() == st.ctime_nsec(),
                "file changed during verification"
            );
        }
        Ok(())
    }
}

fn duplicate(
    index: &Path,
    lock: Option<&File>,
    objects: &Path,
    name: &str,
    sha: &str,
    size: u64,
) -> Result<bool> {
    let candidate = index.join(name);
    let st = match candidate.symlink_metadata() {
        Ok(st) => st,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if !st.is_file() || is_link(&st) || st.len() != size {
        return Ok(false);
    }
    let open_candidate = || -> Result<File> {
        #[cfg(unix)]
        if let Some(dir) = lock {
            use rustix::fs::{openat, Mode, OFlags};
            let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            return Ok(openat(dir, name, flags, Mode::empty())?.into());
        }
        engine::file(&candidate)
    };
    let cache = objects.join(name);
    let copy = Pinned::new(open_candidate()?)?;
    let original = Pinned::new(engine::file(&cache)?)?;
    if copy.handle == original.handle
        || !copy.matches(size, sha)?
        || !original.matches(size, sha)?
    {
        return Ok(false);
    }
    if let Some(_dir) = lock {
        // Hold both handles through removal. A digest checked on an old file
        // must never authorize removing a replacement under the same name.
        original.check(engine::file(&cache)?)?;
        copy.check(open_candidate()?)?;
        #[cfg(unix)]
        rustix::fs::unlinkat(_dir, name, rustix::fs::AtFlags::empty())?;
        #[cfg(windows)]
        std::fs::remove_file(&candidate)?;
    }
    Ok(true)
}

fn report(index: &Path, lock: Option<&File>, snap: &mut Snapshot) -> Result<Value> {
    let shared = engine::shared(&snap.info);
    ensure!(
        shared || lock.is_none(),
        "only shared indexes can prune copies"
    );
    let mut local = regular(&index.join("index.lidx"))?.len();
    let groups: Groups = snap.archive.json("groups")?;
    let mut assets = BTreeMap::new();
    for (_, sha) in groups.into_values() {
        if let Some(sha) = sha {
            assets.insert(format!("dep-{}.lidx", pin(&sha)?), sha);
        }
    }
    let packages = assets.len();
    if !snap.info["dependency_graph"].is_null() {
        let sha = pin(crate::graph_delta::base_id(&snap.info)?)?;
        assets.insert(format!("graph-{sha}.json"), sha.to_owned());
    }
    // Resolve every active asset before removing any copy, so a missing or
    // symlinked cache entry fails without leaving a partially pruned index.
    let mut sizes = Vec::new();
    for (name, sha) in assets {
        let size = regular(&snap.dir.join(&name))?.len();
        sizes.push((name, sha, size));
    }
    // Name tables are only ever in the shared store. They are not
    // candidates for pruning from a user-controlled index directory.
    let mut external = if engine::compact(&snap.info) {
        let sha = pin(snap.info["dependency_names"]
            .as_str()
            .context("missing names")?)?;
        regular(&snap.dir.join(format!("names-{sha}.json")))?.len()
    } else {
        0u64
    };
    let mut copies = 0u64;
    for (name, sha, size) in sizes {
        let total = if shared { &mut external } else { &mut local };
        *total = total.checked_add(size).context("index size overflow")?;
        if shared && duplicate(index, lock, &snap.dir, &name, &sha, size)? {
            copies += size;
        }
    }
    #[cfg(unix)]
    if let Some(dir) = lock {
        dir.sync_all()?;
    }
    let removed = if lock.is_some() { copies } else { 0 };
    Ok(json!({
        "storage":if shared{"shared"}else{"portable"},
        "generation":snap.info["generation"],"index_bytes":local,
        "shared_bytes":external,"packages":packages,
        "duplicate_bytes":copies-removed,"removed_bytes":removed
    }))
}

pub fn usage(index: &Path, prune_copies: bool) -> Result<Value> {
    let meta = index.symlink_metadata()?;
    ensure!(meta.is_dir() && !is_link(&meta), "invalid index directory");
    #[cfg(windows)]
    if prune_copies {
        match index.join(".writer.lock").symlink_metadata() {
            Ok(st) => ensure!(st.is_file() && !is_link(&st), "invalid writer lock"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let guard = prune_copies.then(|| packs::lock(index)).transpose()?;
    let mut snap = Snapshot::open(index)?;
    #[cfg(windows)]
    if engine::shared(&snap.info) {
        let cache = snap.dir.parent().context("invalid cache")?;
        for dir in [cache, snap.dir.as_path()] {
            ensure!(!is_link(&dir.symlink_metadata()?), "unsafe cache path");
        }
    }
    report(index, guard.as_ref(), &mut snap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    fn fixture(dir: &Path) -> Result<(String, String)> {
        let package = engine::hex(b"package");
        let graph = engine::hex(b"{}");
        let mut z = ZipWriter::new(File::create(dir.join("index.lidx"))?);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        z.start_file("manifest", opts)?;
        serde_json::to_writer(
            &mut z,
            &json!({
                "format":"leanidx-source-3", "generation":"a".repeat(32),
                "stemmer":"snowball", "profile":"baseline","rankers":{},"n":0,
                "dependency_graph":graph
            }),
        )?;
        z.start_file("groups", opts)?;
        serde_json::to_writer(
            &mut z,
            &json!({
                "d0":["a".repeat(64),package], "d1":["a".repeat(64),package],
                "p0":["b".repeat(64),null]
            }),
        )?;
        z.finish()?;
        let package = format!("dep-{package}.lidx");
        let graph = format!("graph-{graph}.json");
        fs::write(dir.join(&package), b"package")?;
        fs::write(dir.join(&graph), b"{}")?;
        Ok((package, graph))
    }

    #[test]
    fn portable_totals_and_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fixture(root)?;
        let report = usage(root, false)?;
        assert_eq!(report["storage"], "portable");
        assert_eq!(report["packages"], 1);
        assert_eq!(report["shared_bytes"], 0);
        assert_eq!(
            report["index_bytes"],
            root.join("index.lidx").metadata()?.len() + 9
        );
        assert!(usage(root, true)
            .unwrap_err()
            .to_string()
            .contains("only shared"));
        let _lock = packs::lock(root)?;
        assert!(usage(root, true).is_err());
        assert!(usage(root, false).is_ok());
        Ok(())
    }

    #[test]
    fn prune_verified_copies_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = dir.path();
        let objects = cache.path();
        let (package, graph) = fixture(root)?;
        let untouched = root.join(format!("dep-{}.lidx", "f".repeat(64)));
        fs::write(&untouched, b"other")?;
        let mut snap = Snapshot::open(root)?;
        snap.dir = objects.to_owned();
        snap.info["format"] = json!("leanidx-source-4");
        let guard = packs::lock(root)?;
        let lock = Some(&guard);
        fs::copy(root.join(&package), objects.join(&package))?;
        assert!(report(root, lock, &mut snap).is_err());
        assert!(root.join(&package).exists());
        fs::copy(root.join(&graph), objects.join(&graph))?;
        let before = report(root, None, &mut snap)?;
        assert_eq!(before["duplicate_bytes"], 9);
        assert_eq!(before["shared_bytes"], 9);
        fs::write(root.join(&package), b"changed")?;
        fs::write(objects.join(&graph), b"[]")?;
        assert_eq!(report(root, lock, &mut snap)?["removed_bytes"], 0);
        fs::write(root.join(&package), b"package")?;
        fs::write(objects.join(&graph), b"{}")?;
        let after = report(root, lock, &mut snap)?;
        assert_eq!(after["removed_bytes"], 9);
        assert_eq!(after["duplicate_bytes"], 0);
        assert!(untouched.exists());
        for name in [&package, &graph] {
            assert!(!root.join(name).exists());
            assert!(objects.join(name).exists());
            fs::hard_link(objects.join(name), root.join(name))?;
        }
        assert_eq!(report(root, lock, &mut snap)?["removed_bytes"], 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_changed_files_cannot_be_pruned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = dir.path();
        let name = "test";
        let victim = cache.path().join(name);
        let path = root.join(name);
        fs::write(&victim, b"{}")?;
        std::os::unix::fs::symlink(&victim, &path)?;
        let guard = packs::lock(root)?;
        assert!(!duplicate(
            root,
            Some(&guard),
            cache.path(),
            name,
            &engine::hex(b"{}"),
            2
        )?);
        assert!(path.is_symlink());
        let verified = Pinned::new(engine::file(&victim)?)?;
        let next = cache.path().join("new");
        fs::write(&next, b"{}")?;
        fs::rename(next, &victim)?;
        assert!(verified.check(engine::file(&victim)?).is_err());
        assert!(pin("../other").is_err());
        Ok(())
    }
}
