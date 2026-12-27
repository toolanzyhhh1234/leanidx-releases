//! Re-link dependency files with changed owners or name resolution.
//! Patch their contributions against the pinned
//! starting graph. Keep at most one alternative layout in memory.
use super::*;

pub(super) struct Patch {
    pub hidden: Vec<usize>,
    pub names_changed: Vec<String>,
    pub graph: String,
    pub delta: Option<Arc<Delta>>,
    pub names: Option<String>,
    pub removed: [Counter; 2],
    pub added: [Counter; 2],
    pub pins: Vec<(PathBuf, Stamp)>,
}

pub(super) fn pin(
    dir: &Path,
    kind: &str,
    raw: &[u8],
    pins: &mut Vec<(PathBuf, Stamp)>,
) -> Result<String> {
    pin_chunks(dir, kind, &[raw], hex(raw), pins)
}

// The original graph already contains all unchanged records. Compare or
// write them in place, without allocating a second graph-sized buffer.
fn pin_chunks(
    dir: &Path,
    kind: &str,
    chunks: &[&[u8]],
    sha: String,
    pins: &mut Vec<(PathBuf, Stamp)>,
) -> Result<String> {
    use std::io::{BufReader, BufWriter, Write};
    let len = chunks.iter().map(|c| c.len() as u64).sum::<u64>();
    ensure!(len <= 1 << 30, "dependency asset too large");
    let name = format!("{kind}-{sha}.json");
    let path = dir.join(&name);
    let valid = engine::file(&path)
        .and_then(|f| {
            let before = stamp(&path)?;
            ensure!(f.metadata()?.len() == len, "wrong asset length");
            let mut reader = BufReader::with_capacity(128 << 10, f);
            let mut buf = vec![0; 64 << 10];
            for chunk in chunks {
                for part in chunk.chunks(buf.len()) {
                    reader.read_exact(&mut buf[..part.len()])?;
                    if &buf[..part.len()] != part {
                        return Ok(false);
                    }
                }
            }
            Ok(stamp(&path)? == before)
        })
        .unwrap_or(false);
    if !valid {
        let mut tmp = NamedTempFile::new_in(dir)?;
        {
            let mut writer = BufWriter::with_capacity(128 << 10, tmp.as_file_mut());
            for part in chunks {
                writer.write_all(part)?;
            }
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(&path)?;
        #[cfg(target_os = "linux")]
        File::open(dir)?.sync_all()?;
    }
    pins.push((path.clone(), stamp(&path)?));
    Ok(sha)
}

// One SHA-256 state per MiB, produced by the initial full verification.
// Reuse only the prefix before the first changed byte. The digest remains
// exactly the one produced by a clean rebuild, including for moved keys.
#[derive(Default)]
pub(super) struct Prefixes(Vec<sha2::Sha256>);

impl Prefixes {
    const STRIDE: usize = 1 << 20;

    pub(super) fn verify(base: &[u8], expected: &str) -> Result<Self> {
        let mut hash = sha2::Sha256::new();
        let mut states = Vec::new();
        for block in base.chunks(Self::STRIDE) {
            states.push(hash.clone());
            hash.update(block);
        }
        ensure!(
            format!("{:x}", hash.finalize()) == expected,
            "invalid graph"
        );
        Ok(Self(states))
    }

    fn digest(&self, base: &[u8], chunks: &[&[u8]]) -> String {
        let mut prefix = 0;
        let mut tail = chunks;
        while let Some((part, rest)) = tail.split_first() {
            if !base[prefix..].starts_with(part) {
                break;
            }
            prefix += part.len();
            tail = rest;
        }
        let checkpoint = (prefix / Self::STRIDE).min(self.0.len().saturating_sub(1));
        let mut hash = self.0.get(checkpoint).cloned().unwrap_or_default();
        hash.update(&base[checkpoint * Self::STRIDE..prefix]);
        for part in tail {
            hash.update(part);
        }
        format!("{:x}", hash.finalize())
    }
}

impl Warm {
    fn pinned<T>(&self, name: String, read: impl FnOnce(File) -> Result<T>) -> Result<T> {
        let path = self.dir.join(name);
        let (_, expected) = self
            .pins
            .iter()
            .find(|(p, _)| *p == path)
            .context("unverified cache object")?;
        engine::read_pinned(&path, *expected, read)
    }

    pub(super) fn patch_links(
        &self,
        hidden: &[usize],
        names: &[String],
        resolution: &Resolution,
        relinked: &mut usize,
    ) -> Result<Patch> {
        if self.name_pin.is_none() || hidden.is_empty() {
            return self.patch_graph(hidden, names, resolution, relinked);
        }
        let table = || -> Result<_> {
            let mut skip = hidden.iter().copied().peekable();
            let kept: Vec<_> = (0..)
                .map_while(|id| self.symbols.name(id).map(|n| (id, n)))
                .filter_map(|(id, n)| skip.next_if_eq(&id).is_none().then_some(n))
                .collect();
            let mut pins = vec![];
            let sha = pin(&self.dir, "names", &serde_json::to_vec(&kept)?, &mut pins)?;
            Ok((sha, pins))
        };
        let mut graph = || self.patch_graph(hidden, names, resolution, relinked);
        let (mut patch, (sha, pins)) = if self.graph_deltas {
            let patch = graph()?;
            // Format 6 carries the mask next to the graph edits. Only
            // the complete-graph fallback needs a filtered name table.
            if patch.delta.is_some() {
                return Ok(patch);
            }
            (patch, table()?)
        } else {
            let (patch, table) = rayon::join(graph, table);
            (patch?, table?)
        };
        patch.names = Some(sha);
        patch.pins.extend(pins);
        Ok(patch)
    }

    fn patch_graph(
        &self,
        hidden: &[usize],
        names: &[String],
        resolution: &Resolution,
        relinked: &mut usize,
    ) -> Result<Patch> {
        let mut patch = Patch {
            hidden: hidden.to_vec(),
            names_changed: resolution.names.clone(),
            graph: self.graph.clone(),
            delta: self.delta.clone(),
            names: None,
            removed: Default::default(),
            added: Default::default(),
            pins: vec![],
        };
        if hidden == self.hidden && resolution.files.is_empty() {
            return Ok(patch);
        }
        let owner = |&id: &usize| self.headers.partition_point(|h| h.first <= id) - 1;
        let changed: BTreeSet<_> = self
            .hidden
            .iter()
            .chain(hidden)
            .map(owner)
            .chain(resolution.files.iter().copied())
            .collect();
        let mut requests = BTreeMap::new();
        for i in changed {
            let header = &self.headers[i];
            let mut ordinal = header.first;
            let mut mask = header.mask.clone();
            for active in &mut mask {
                if *active {
                    *active = hidden.binary_search(&ordinal).is_err();
                    ordinal += 1;
                }
            }
            let key = hex(&serde_json::to_vec(&(entry(&self.order[i]), &mask))?);
            if key == header.key && !resolution.files.contains(&i) {
                continue;
            }
            requests
                .entry(&header.group)
                .or_insert_with(Vec::new)
                .push((header, key, mask));
        }
        // Verify the package at startup, then read just the required
        // members from the pinned object. Open each archive once per edit.
        let mut work = Vec::new();
        let mut keys = Vec::new();
        for (group, files) in requests {
            let (id, sha) = &self.groups[group];
            let sha = sha.as_deref().context("missing package")?;
            self.pinned(format!("dep-{sha}.lidx"), |f| {
                let mut store = engine::package_file(f, id, None)?;
                for (header, key, mask) in files {
                    let mut source = source_row(&mut store, &format!("src/{}", header.slot))?;
                    ensure!(source.rows.len() == mask.len(), "invalid source length");
                    let mut keep = mask.into_iter();
                    source.rows.retain(|_| keep.next() == Some(true));
                    work.push(source);
                    keys.push((header, key));
                }
                Ok(())
            })?;
        }
        *relinked += work.len();
        let replacements =
            parse::active_links(&work.iter().collect::<Vec<_>>(), names, &self.symbols);
        // Copy untouched records as raw JSON. All keys and records were
        // checked on load. Check the pinned file again around this read.
        let base_id = self.delta.as_ref().map_or(&self.graph, |d| &d.base);
        let bytes = self.pinned(format!("graph-{base_id}.json"), engine::asset)?;
        let mut links = BTreeMap::new();
        for header in &self.headers {
            let (record, origin) = match &header.link {
                Link::Base(span) => (
                    bytes.get(span.clone()).context("invalid link span")?,
                    Some(span.clone()),
                ),
                Link::Inline(data) => (data.as_ref(), None),
            };
            links.insert(header.key.as_str(), (record, origin));
        }
        let encoded = replacements
            .iter()
            .map(serde_json::to_vec)
            .collect::<serde_json::Result<Vec<_>>>()?;
        let mut edited = false;
        for (((header, new), record), raw) in keys.iter().zip(replacements).zip(&encoded) {
            if new == &header.key && links.get(new.as_str()).map(|v| v.0) == Some(raw.as_slice()) {
                continue;
            }
            edited = true;
            let (prior, _) = links
                .remove(header.key.as_str())
                .context("missing original links")?;
            count(&serde_json::from_slice(prior)?, &mut patch.removed);
            count(&record, &mut patch.added);
            ensure!(
                links.insert(new, (raw, None)).is_none(),
                "duplicate file key"
            );
        }
        if !edited {
            return Ok(patch);
        }
        // Header keys are validated fixed-width hex strings. Keep the same
        // canonical ordering and byte representation as a clean rebuild.
        let mut builder = self.graph_deltas.then(|| graph_delta::Builder::new(&bytes));
        let mut chunks: Vec<&[u8]> = Vec::new();
        for (key, (record, origin)) in links {
            ensure!(engine::valid_sha(key), "invalid graph key");
            let separator = if chunks.is_empty() { b"{" } else { b"," };
            let prefix: [&[u8]; 4] = [separator, b"\"", key.as_bytes(), b"\":"];
            chunks.extend(prefix);
            chunks.push(record);
            if let Some(b) = &mut builder {
                if prefix
                    .iter()
                    .try_for_each(|part| b.push(part, None))
                    .and_then(|_| b.push(record, origin))
                    .is_none()
                {
                    builder = None;
                }
            }
        }
        chunks.push(b"}");
        let size: usize = chunks.iter().map(|chunk| chunk.len()).sum();
        ensure!(size <= 1 << 30, "dependency asset too large");
        let delta = builder.and_then(|mut b| {
            b.push(b"}", None)?;
            b.finish(base_id).filter(|d| d.raw.len() < size)
        });
        let replacement = self.prefixes.digest(&bytes, &chunks);
        patch.delta = None;
        patch.graph = if replacement == *base_id {
            replacement
        } else if let Some(d) = delta {
            patch.delta = Some(Arc::new(d));
            replacement
        } else {
            pin_chunks(&self.dir, "graph", &chunks, replacement, &mut patch.pins)?
        };
        Ok(patch)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_match_full_sha_at_boundaries_and_after_reordering() -> Result<()> {
        let n = Prefixes::STRIDE;
        let base: Vec<_> = (0..2 * n).map(|i| (i % 251) as u8).collect();
        assert!(Prefixes::verify(&base, &hex(b"wrong")).is_err());
        let states = Prefixes::verify(&base, &hex(&base))?;
        for end in [0, 1, n - 1, n, n + 1, 2 * n] {
            for chunks in [
                vec![&base[..end]],
                vec![&base[..end], b"", &base[end..]],
                vec![&base[..end], b"insert", &base[..17], &base[end..]],
                vec![&base[..end], &base[(end + 11).min(base.len())..]],
            ] {
                assert_eq!(states.digest(&base, &chunks), hex(&chunks.concat()));
            }
        }
        Ok(())
    }

    #[test]
    fn pinned_reads_reject_swaps_and_in_place_changes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("asset");
        fs::write(&path, b"original")?;
        let pin = stamp(&path)?;
        assert_eq!(engine::read_pinned(&path, pin, engine::asset)?, b"original");
        assert!(engine::read_pinned(&path, pin, |f| {
            let replacement = tmp.path().join("other");
            fs::write(&replacement, b"replaced")?;
            fs::rename(replacement, &path)?;
            engine::asset(f)
        })
        .is_err());
        assert!(engine::read_pinned(&path, pin, engine::asset).is_err());
        let new_pin = stamp(&path)?;
        assert!(engine::read_pinned(&path, new_pin, |f| {
            fs::write(&path, b"changed size")?;
            engine::asset(f)
        })
        .is_err());
        Ok(())
    }

    #[test]
    fn streamed_graph_repairs_corrupt_cache_and_reuses_exact_bytes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let data = vec![b'x'; 180_000];
        let chunks: &[&[u8]] = &[b"{", b"", &data, b"}"];
        let raw = chunks.concat();
        let sha = hex(&raw);
        let path = tmp.path().join(format!("graph-{sha}.json"));
        let mut pins = Vec::new();
        let mut publish = || pin_chunks(tmp.path(), "graph", chunks, sha.clone(), &mut pins);
        publish()?;
        assert_eq!(fs::read(&path)?, raw);
        let first = stamp(&path)?;
        publish()?;
        assert_eq!(stamp(&path)?, first);
        fs::write(&path, vec![0; raw.len()])?;
        publish()?;
        assert_eq!(engine::graph(tmp.path(), &sha)?, raw);
        assert_eq!(pins.last().unwrap().1, stamp(&path)?);
        Ok(())
    }
}
