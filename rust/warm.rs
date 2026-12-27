//! Warm publication for shared snapshots. Keep only dependency symbols,
//! proof totals and source headers, never the proof graph or posting lists.
//! Dependency rows retain relative order, with fresh global row numbers
//! assigned around the project's declarations on every publish.
use super::*;
use _native::incremental::{Counts as BaseCounts, Symbols};
use engine::{stamp, Stamp};
use std::sync::Arc;
type Counter = HashMap<String, u64>;

enum Link {
    Base(std::ops::Range<usize>),
    // Restarted on a delta. Only records differing from the immutable
    // base need owned storage. Future edits still target that same base.
    Inline(Box<[u8]>),
}
struct Header {
    group: String,
    imports: Vec<String>,
    implicit: bool,
    // Canonical mask ignores local shadowing. The graph key refers to
    // the actual mask in the snapshot used to initialize this watcher.
    mask: Vec<bool>,
    first: usize,
    slot: usize,
    key: String,
    link: Link,
}
struct Column {
    counts: BaseCounts,
    logs: Vec<f32>,
    external: Vec<String>,
}
impl Column {
    fn new(symbols: &Symbols, data: Counter) -> Result<Self> {
        let external = data
            .keys()
            .filter(|s| symbols.id(s).is_none())
            .cloned()
            .collect();
        let counts =
            BaseCounts::new(symbols, data.into_iter().collect()).map_err(|s| anyhow!(s))?;
        let logs = counts
            .values()
            .into_iter()
            .map(|n| (n as f32).ln_1p())
            .collect();
        Ok(Self {
            counts,
            logs,
            external,
        })
    }
    fn render(
        &self,
        symbols: &Symbols,
        mut additions: Counter,
        removed: &Counter,
        order: &[usize],
        local: &HashMap<&str, usize>,
        compact: bool,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        for name in self.external.iter().chain(removed.keys()) {
            additions.entry(name.clone()).or_default();
        }
        let edits: Vec<_> = additions.into_iter().collect();
        let ids = edits
            .iter()
            .map(|(name, _)| {
                local
                    .get(name.as_str())
                    .copied()
                    .or_else(|| symbols.id(name).map(|id| order[id]))
            })
            .collect::<Vec<_>>();
        let (json, totals) = if compact {
            let totals = edits
                .iter()
                .map(|(name, n)| {
                    self.counts
                        .total(symbols, name, 0)
                        .map_err(|s| anyhow!(s))?
                        .checked_sub(removed.get(name).copied().unwrap_or(0))
                        .and_then(|v| v.checked_add(*n))
                        .context("invalid proof count adjustment")
                })
                .collect::<Result<Vec<_>>>()?;
            (Vec::new(), totals)
        } else {
            self.counts
                .adjusted(symbols, edits, removed)
                .map_err(|s| anyhow!(s))?
        };
        let mut logs = vec![[0u8; 4]; order.len() + local.len()];
        for (&i, &log) in order.iter().zip(&self.logs) {
            logs[i] = log.to_le_bytes();
        }
        for (i, total) in ids.into_iter().zip(totals) {
            if let Some(id) = i {
                logs[id] = (total as f32).ln_1p().to_le_bytes();
            } else {
                // After a restart the pinned graph may still name a deleted
                // project declaration. Every contribution must be gone.
                ensure!(total == 0, "unknown proof reference");
            }
        }
        Ok((json, logs.into_flattened()))
    }
}
fn count(link: &Links, counts: &mut [Counter; 2]) {
    for name in &link.0 {
        *counts[0].entry(name.clone()).or_default() += 1;
    }
    for (_, uses) in &link.1 {
        for name in uses {
            *counts[1].entry(name.clone()).or_default() += 1;
        }
    }
}

#[path = "shadow.rs"]
mod shadow;
use shadow::{Patch, Prefixes};

// Store a short reverse list per watched suffix. Once it is too broad,
// retain the count sentinel and use the full linker for edits to that name.
// The pooled links avoid one allocation per identifier in large libraries.
const MAX_RELINK: u32 = 16;
#[derive(Default)]
struct Watches {
    heads: HashMap<Box<str>, (u32, u32)>,
    links: Vec<(u32, u32)>,
}

impl Watches {
    fn add(&mut self, word: String, file: usize) -> Result<()> {
        let (head, count) = self.heads.entry(word.into_boxed_str()).or_default();
        if *count < MAX_RELINK {
            self.links.push((u32::try_from(file)?, *head));
            *head = u32::try_from(self.links.len())?;
        }
        *count = (*count + 1).min(MAX_RELINK + 1);
        Ok(())
    }

    fn affected(&self, name: &str, change: &mut Resolution) -> Option<()> {
        let Some(&(mut head, count)) = self.heads.get(name.rsplit('.').next()?) else {
            return Some(());
        };
        if count > MAX_RELINK {
            return None;
        }
        change.names.push(name.to_owned());
        while head != 0 {
            let (file, prior) = self.links[head as usize - 1];
            change.files.insert(file as usize);
            if change.files.len() > MAX_RELINK as usize {
                return None;
            }
            head = prior;
        }
        Some(())
    }
}

#[derive(Default)]
pub(super) struct Resolution {
    // Different names with the same suffix can change namespace lookup
    // even when they affect exactly the same files.
    names: Vec<String>,
    files: BTreeSet<usize>,
}

pub(super) struct Warm {
    dir: PathBuf,
    hidden: Vec<usize>,
    patch: Option<Patch>,
    graph: String,
    prefixes: Prefixes,
    delta: Option<Arc<Delta>>,
    graph_deltas: bool,
    name_pin: Option<String>,
    pins: Vec<(PathBuf, Stamp)>,
    groups: Groups,
    files: Sources,
    order: Vec<Source>,
    headers: Vec<Header>,
    watched: Watches,
    original: HashSet<String>,
    symbols: Symbols,
    columns: [Column; 2],
}

impl Warm {
    pub(super) fn load(
        root: &Path,
        files: &[Source],
        info: &Value,
        compact: bool,
        graph_deltas: bool,
    ) -> Result<Self> {
        let mut snap = Snapshot::open(root)?;
        ensure!(
            snap.info["generation"] == info["generation"] && engine::shared(&snap.info),
            "index changed"
        );
        let hp: Vec<String> = serde_json::from_value(info["hp_identity"].clone())?;
        let graph = info["dependency_graph"]
            .as_str()
            .filter(|h| engine::valid_sha(h))
            .context("no graph")?
            .to_owned();
        let mut groups: Groups = snap.archive.json("groups")?;
        groups.retain(|g, _| g.starts_with('d'));
        let mut sources: Sources = snap.archive.json("files")?;
        sources.retain(|g, _| g.starts_with('d'));
        let deps: Vec<_> = files.iter().filter(|s| key(s).is_some()).cloned().collect();
        let layout = partitions(&deps, 1, true);
        ensure!(
            layout.keys().eq(groups.keys()) && layout.keys().eq(sources.keys()),
            "inconsistent dependencies"
        );
        let mut records = vec![None; deps.len()];
        let mut pins = Vec::new();
        // Check every immutable package on first use, then require an unchanged
        // inode, byte length, mtime and ctime before reusing its decoded data.
        let batches = layout
            .par_iter()
            .map(|(group, ids)| -> Result<_> {
                let (key, sha) = &groups[group];
                let sha = sha
                    .as_deref()
                    .filter(|h| engine::valid_sha(h))
                    .context("missing package")?;
                let entries = &sources[group];
                ensure!(
                    entries.len() == ids.len()
                        && entries.iter().zip(ids).all(|((p, m, h), &i)| {
                            let source = &deps[i];
                            (&source.path, &source.module, &source.hash) == (p, m, h)
                        }),
                    "wrong package sources"
                );
                ensure!(
                    *key == packs::package_key(entries, &hp)?
                        || *key == hex(&serde_json::to_vec(&(PARSER, entries, &hp))?),
                    "wrong package identity"
                );
                let path = snap.dir.join(format!("dep-{sha}.lidx"));
                let before = stamp(&path)?;
                let raw = engine::read_pinned(&path, before, |f| {
                    let mut package = engine::package_file(f, key, Some(sha))?;
                    package.bytes("catalog", 1 << 30)
                })?;
                Ok(((path, before), group, ids, raw))
            })
            .collect::<Result<Vec<_>>>()?;
        // Decode one catalog at a time: repeated watched identifiers across
        // thousands of Lean files need only a single retained string.
        let targets = _native::catalog::targets(
            &snap.archive.bytes("targets", 1 << 30)?,
            info["n"].as_u64().context("missing size")? as usize,
        )
        .map_err(|s| anyhow!(s))?;
        let mut watched = Watches::default();
        for (pin, group, ids, raw) in batches {
            pins.push(pin);
            let rows: Vec<Catalog> = serde_json::from_slice(&raw)?;
            ensure!(rows.len() == ids.len(), "wrong package metadata length");
            let mut target = targets
                .get(group)
                .context("missing dependency targets")?
                .as_slice();
            for (slot, (&i, (imports, implicit, declared, watch))) in
                ids.iter().zip(rows).enumerate()
            {
                let (active, rest) = target
                    .split_at_checked(declared.len())
                    .context("short dependency targets")?;
                target = rest;
                for word in watch {
                    watched.add(word, i)?;
                }
                records[i] = Some((group, imports, implicit, declared, slot, active));
            }
            ensure!(target.is_empty(), "long dependency targets");
        }
        let delta = Delta::read(info, &mut snap.archive)?.map(Arc::new);
        let base_id = graph_delta::base_id(info)?;
        let path = snap.dir.join(format!("graph-{base_id}.json"));
        let before = stamp(&path)?;
        let base = engine::read_pinned(&path, before, engine::asset)?;
        let prefixes = Prefixes::verify(&base, base_id)?;
        pins.push((path, before));
        // A restarted watcher maps unchanged values back to offsets in
        // the same immutable graph. It never stores a delta against a delta.
        let mut origins = Vec::new();
        let bytes = if let Some(d) = &delta {
            let data = d.apply_with_origins(base, |span, offset| origins.push((span, offset)))?;
            ensure!(hex(&data) == graph, "invalid restored graph");
            data
        } else {
            origins.push((0..base.len(), 0));
            base
        };
        let mut links = _native::indexing::split_links(&bytes).map_err(|s| anyhow!(s))?;
        let mut retained = 0;
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        let mut headers = Vec::new();
        let mut hidden = Vec::new();
        let mut totals = [Counter::new(), Counter::new()];
        for (source, record) in deps.iter().zip(records) {
            let (group, imports, implicit, declared, slot, target) =
                record.context("missing dependency")?;
            let first = names.len();
            let mut mask = Vec::with_capacity(declared.len());
            for (name, &id) in declared.into_iter().zip(target) {
                let active = seen.insert(name.clone());
                ensure!(active || id < 0, "inconsistent duplicate dependency");
                if active {
                    if id < 0 {
                        hidden.push(names.len());
                    }
                    names.push(name);
                }
                mask.push(active);
            }
            let actual: Vec<bool> = target.iter().map(|&i| i >= 0).collect();
            let id = hex(&serde_json::to_vec(&(entry(source), &actual))?);
            let link = links.remove(&id).context("missing dependency links")?;
            let raw = link.get();
            count(&serde_json::from_str(raw)?, &mut totals);
            let start = (raw.as_ptr() as usize)
                .checked_sub(bytes.as_ptr() as usize)
                .context("invalid link slice")?;
            let index = origins.partition_point(|(span, _)| span.end <= start);
            let original = origins
                .get(index)
                .filter(|(span, _)| span.start <= start && raw.len() <= span.end - start);
            let link = if let Some((span, offset)) = original {
                let pos = offset + (start - span.start);
                Link::Base(pos..pos + raw.len())
            } else {
                retained += raw.len();
                ensure!(retained <= graph_delta::LIMIT, "too many changed links");
                Link::Inline(raw.as_bytes().into())
            };
            headers.push(Header {
                group: group.clone(),
                first,
                slot,
                key: id,
                link,
                imports,
                implicit,
                mask,
            });
        }
        ensure!(links.is_empty(), "extra dependency links");
        drop(links);
        drop(origins);
        drop(bytes);
        let all: Vec<String> = serde_json::from_slice(&snap.names(&mut engine::Cache::default())?)?;
        let original = all.into_iter().filter(|n| !seen.contains(n)).collect();
        drop(seen);
        let symbols;
        let name_pin = if compact {
            symbols = Symbols::compact(&names).map_err(|s| anyhow!(s))?;
            let raw = serde_json::to_vec(&names)?;
            drop(names);
            let sha = shadow::pin(&snap.dir, "names", &raw, &mut pins)?;
            Some(sha)
        } else {
            symbols = Symbols::new(names).map_err(|s| anyhow!(s))?;
            None
        };
        let [a, b] = totals;
        let columns = [Column::new(&symbols, a)?, Column::new(&symbols, b)?];
        Ok(Self {
            dir: snap.dir,
            hidden,
            patch: None,
            graph,
            prefixes,
            delta,
            graph_deltas,
            name_pin,
            pins,
            groups,
            files: sources,
            order: deps,
            headers,
            original,
            watched,
            symbols,
            columns,
        })
    }

    pub(super) fn intact(&self) -> bool {
        self.pins
            .iter()
            .chain(self.patch.iter().flat_map(|p| &p.pins))
            .all(|(p, s)| stamp(p).ok().as_ref() == Some(s))
    }

    pub(super) fn compatible(&self, files: &[Source], old: &Snapshot, info: &Value) -> bool {
        (old.info["dependency_graph"] == self.graph
            || self
                .patch
                .as_ref()
                .is_some_and(|p| old.info["dependency_graph"] == p.graph))
            && old.info["hp_identity"] == info["hp_identity"]
            && files.iter().filter(|s| key(s).is_some()).eq(&self.order)
            && self.intact()
    }

    pub(super) fn dependency(&self, name: &str) -> bool {
        self.symbols.id(name).is_some()
    }

    // Always compare against the immutable starting graph, even if the
    // immediately preceding generation was already a patch.
    pub(super) fn resolution(&self, local: &HashSet<String>) -> Option<Resolution> {
        let mut change = Resolution::default();
        for name in self.original.symmetric_difference(local) {
            if !self.dependency(name) {
                self.watched.affected(name, &mut change)?;
            }
        }
        change.names.sort_unstable();
        // An incomplete catalog cannot justify removing a proof target.
        for col in &self.columns {
            if col
                .external
                .iter()
                .any(|name| !local.contains(name) && change.names.binary_search(name).is_err())
            {
                return None;
            }
        }
        Some(change)
    }
}

pub(super) struct Project<'a> {
    pub files: &'a [Source],
    pub slots: Vec<Option<Part>>,
    pub manifest: Groups,
    pub file_map: Sources,
    pub delta: HashSet<String>,
    pub resolution: Resolution,
    pub old: &'a mut Snapshot,
}
impl Warm {
    pub(super) fn write(
        &mut self,
        project: Project<'_>,
        output: &mut Output<'_>,
        info: &mut Value,
        stats: &mut super::Counts,
    ) -> Result<()> {
        let Project {
            files,
            mut slots,
            mut manifest,
            file_map,
            delta,
            resolution,
            old,
        } = project;
        let delta = delta.iter().map(String::as_str).collect();
        let mut previous: HashMap<String, Links> = old.archive.json("links")?;
        let mut deps = self.headers.iter();
        let init = files.iter().any(|s| s.module == "Init");
        let mut imports = BTreeMap::new();
        let mut targets: BTreeMap<&String, Vec<i32>> = BTreeMap::new();
        let mut order = Vec::new();
        let mut local = HashMap::new();
        let mut owners = HashMap::new();
        let mut hidden = Vec::new();
        let mut retained = 0;
        let mut row = 0;
        let mut names = Vec::new();
        let mut insertions = Vec::new();
        let mut links = BTreeMap::new();
        let mut work = Vec::new();
        let mut keys = Vec::new();
        for (source, slot) in files.iter().zip(&mut slots) {
            let (direct, implicit) = if let Some(part) = slot {
                let catalog = &part.catalog;
                let target = targets.entry(&part.group).or_default();
                let mut mask = Vec::new();
                for name in &catalog.2 {
                    // A local winner moves the dependency ordinal to this row.
                    // Later occurrences of either kind are inactive.
                    let active = if let Some(id) = self.symbols.id(name) {
                        if id < order.len() || owners.contains_key(&id) {
                            false
                        } else {
                            owners.insert(id, row);
                            true
                        }
                    } else if let std::collections::hash_map::Entry::Vacant(e) =
                        local.entry(name.as_str())
                    {
                        e.insert(row);
                        names.push(name.clone());
                        true
                    } else {
                        false
                    };
                    if active {
                        insertions.push((retained, name.clone()));
                        target.push(i32::try_from(row)?);
                        row += 1;
                    } else {
                        target.push(-1);
                    }
                    mask.push(active);
                }
                let id = hex(&serde_json::to_vec(&(entry(source), &mask))?);
                if let Some(link) = previous
                    .remove(&id)
                    .filter(|_| !changed_watch(&catalog.3, &delta))
                {
                    links.insert(id, link);
                } else {
                    if part.parsed.is_none() {
                        part.parsed = Some(load_project_source(part, old)?);
                    }
                    let parsed = part.parsed.as_mut().context("missing local source")?;
                    let mut active = mask.into_iter();
                    parsed.rows.retain(|_| active.next() == Some(true));
                    work.push(&*parsed);
                    keys.push(id);
                }
                (&catalog.0, catalog.1)
            } else {
                let header = deps.next().context("missing dependency header")?;
                let target = targets.entry(&header.group).or_default();
                for &active in &header.mask {
                    if active {
                        if let Some(&owner) = owners.get(&order.len()) {
                            hidden.push(order.len());
                            order.push(owner);
                            target.push(-1);
                        } else {
                            order.push(row);
                            target.push(i32::try_from(row)?);
                            retained += 1;
                            row += 1;
                        }
                    } else {
                        target.push(-1);
                    }
                }
                (&header.imports, header.implicit)
            };
            let mut direct = direct.clone();
            if init && implicit && !direct.iter().any(|n| n == "Init") {
                direct.push("Init".into())
            }
            imports.insert(&source.module, direct);
        }
        ensure!(deps.next().is_none(), "missing dependency source");
        ensure!(
            hidden.len() == owners.len() && row == order.len() + names.len(),
            "invalid shadow mapping"
        );
        stats.relinked = work.len();
        let patch = if !self.hidden.is_empty() || !hidden.is_empty() || !resolution.files.is_empty()
        {
            if self
                .patch
                .as_ref()
                .is_none_or(|p| p.hidden != hidden || p.names_changed != resolution.names)
            {
                self.patch =
                    Some(self.patch_links(&hidden, &names, &resolution, &mut stats.relinked)?);
            }
            self.patch.as_ref()
        } else {
            None
        };
        stats.reused_packages = self.groups.len();
        links.extend(
            keys.into_iter()
                .zip(parse::active_links(&work, &names, &self.symbols)),
        );
        let mut counts = patch.map(|p| p.added.clone()).unwrap_or_default();
        let empty = Counter::new();
        for link in links.values() {
            count(link, &mut counts);
        }
        info["n"] = json!(order.len() + names.len());
        info["dependency_graph"] = json!(patch.map_or(&self.graph, |p| &p.graph));
        manifest.extend(self.groups.clone());
        let file_map: BTreeMap<_, _> = file_map.iter().chain(&self.files).collect();
        output.json("groups", &manifest)?;
        output.json("files", &file_map)?;
        output.json("links", &links)?;
        output.json("imports", &imports)?;
        output.json("targets", &targets)?;
        if let Some(sha) = &self.name_pin {
            info["format"] = json!(engine::COMPACT);
            info["dependency_names"] = json!(patch.and_then(|p| p.names.as_ref()).unwrap_or(sha));
            output.json("insertions", &insertions)?;
        } else if !hidden.is_empty() {
            let mut current = vec![""; row];
            for (id, &dest) in order.iter().enumerate() {
                current[dest] = self.symbols.name(id).context("missing dependency name")?;
            }
            for (name, &dest) in &local {
                current[dest] = name;
            }
            output.json("names", &current)?;
        } else {
            output.put(
                "names",
                &self.symbols.render(insertions).map_err(|s| anyhow!(s))?,
            )?;
        }
        if let Some(d) = patch.map_or(self.delta.as_ref(), |p| p.delta.as_ref()) {
            if self.name_pin.is_some() {
                output.json("hidden_names", &hidden)?;
            }
            info["format"] = json!(graph_delta::FORMAT);
            info["graph_base"] = json!(d.base);
            info["graph_delta_sha256"] = json!(d.sha);
            output.put("graph_delta", &d.raw)?;
        }
        for (index, (((key, log), column), extra)) in
            [("degrees", "logdeg"), ("population", "logpop")]
                .into_iter()
                .zip(&self.columns)
                .zip(counts)
                .enumerate()
        {
            let (json, bytes) = column.render(
                &self.symbols,
                extra,
                patch.map_or(&empty, |p| &p.removed[index]),
                &order,
                &local,
                self.name_pin.is_some(),
            )?;
            if self.name_pin.is_none() {
                output.put(key, &json)?;
            }
            output.put(log, &bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warm() -> Result<Warm> {
        let symbols = Symbols::new(vec!["Lib.base".to_owned(), "Lib.unused".to_owned()]).unwrap();
        let degrees = Column::new(
            &symbols,
            Counter::from([("Lib.base".into(), 2), ("Main.cited".into(), 1)]),
        )?;
        let population = Column::new(&symbols, Counter::new())?;
        Ok(Warm {
            dir: PathBuf::new(),
            hidden: vec![],
            patch: None,
            graph: String::new(),
            prefixes: Prefixes::default(),
            delta: None,
            graph_deltas: false,
            name_pin: None,
            pins: vec![],
            groups: Groups::new(),
            files: Sources::new(),
            order: vec![],
            headers: vec![],
            watched: Watches::default(),
            original: HashSet::from(["Main.cited".into()]),
            symbols,
            columns: [degrees, population],
        })
    }

    #[test]
    fn broad_changes_and_removed_external_references_require_full_linker() -> Result<()> {
        let mut state = warm()?;
        let mut names = HashSet::from(["Main.fresh".to_owned()]);
        // Even if the original watch list was incomplete, never reuse
        // dependency counters referencing a removed local declaration.
        assert!(state.resolution(&names).is_none());
        names.insert("Main.cited".to_owned());
        assert!(state.resolution(&names).is_some());
        names.insert("Lib.base".to_owned());
        assert!(state.resolution(&names).is_some());
        names.insert("Main.ambiguous".into());
        for i in 0..MAX_RELINK {
            state.watched.add("ambiguous".into(), i as usize)?;
        }
        let change = state.resolution(&names).unwrap();
        assert_eq!(change.files.len(), MAX_RELINK as usize);
        assert_eq!(change.names, ["Main.ambiguous"]);
        state.watched.add("other".into(), 0)?;
        names.insert("Main.other".into());
        assert!(state.resolution(&names).is_some());
        state.watched.add("other".into(), MAX_RELINK as usize)?;
        assert!(state.resolution(&names).is_none());
        names.remove("Main.other");
        state.watched.add("ambiguous".into(), MAX_RELINK as usize)?;
        assert!(state.resolution(&names).is_none());
        Ok(())
    }

    #[test]
    fn deleting_a_cited_project_row_requires_complete_subtraction() -> Result<()> {
        let mut state = warm()?;
        state.watched.add("cited".into(), 0)?;
        let resolution = state.resolution(&HashSet::new()).unwrap();
        assert_eq!(resolution.names, ["Main.cited"]);
        assert_eq!(resolution.files, BTreeSet::from([0]));
        for compact in [false, true] {
            let render = |removed: &Counter| {
                state.columns[0].render(
                    &state.symbols,
                    Counter::new(),
                    removed,
                    &[0, 1],
                    &HashMap::new(),
                    compact,
                )
            };
            assert!(render(&Counter::new()).is_err());
            let (json, logs) = render(&Counter::from([("Main.cited".into(), 1)]))?;
            assert_eq!(logs.len(), 8);
            if !compact {
                assert_eq!(
                    serde_json::from_slice::<Counter>(&json)?,
                    Counter::from([("Lib.base".into(), 2)])
                );
            }
        }
        Ok(())
    }

    #[test]
    fn repeated_edits_patch_interleaved_rows_without_accumulating_counts() -> Result<()> {
        let state = warm()?;
        let local = HashMap::from([("Main.cited", 1), ("Main.new", 3)]);
        for n in [4, 1, 2] {
            let changes = Counter::from([("Lib.base".into(), n), ("Main.new".into(), 3)]);
            let (omitted, compact) = state.columns[0].render(
                &state.symbols,
                changes.clone(),
                &Counter::new(),
                &[0, 2],
                &local,
                true,
            )?;
            assert!(omitted.is_empty());
            let (json, logs) = state.columns[0].render(
                &state.symbols,
                changes,
                &Counter::new(),
                &[0, 2],
                &local,
                false,
            )?;
            let result: Counter = serde_json::from_slice(&json)?;
            assert_eq!(result["Lib.base"], n + 2);
            assert_eq!(result["Main.cited"], 1);
            assert_eq!(result["Main.new"], 3);
            let expected: Vec<_> = [n + 2, 1, 0, 3]
                .into_iter()
                .flat_map(|v| (v as f32).ln_1p().to_le_bytes())
                .collect();
            assert_eq!(logs, expected);
            assert_eq!(logs, compact);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_pinned_asset_invalidates_reuse() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("object");
        fs::write(&file, b"123")?;
        let mut state = warm()?;
        state.pins.push((file.clone(), stamp(&file)?));
        assert!(state.intact());
        let replacement = tmp.path().join("replacement");
        fs::write(&replacement, b"456")?;
        fs::rename(replacement, &file)?;
        assert!(!state.intact());
        Ok(())
    }
}
