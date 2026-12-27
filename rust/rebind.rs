//! Reuse immutable dependency data while rebinding the current snapshot's
//! declaration order. A local insertion may shift every global row number.
use super::{checked_graph, file, Delta, Entry, Groups, Links, Row, Sources};
use _native::catalog::{Names, Proofs};
use anyhow::{anyhow, ensure, Context, Result};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    ops::Index,
    path::Path,
    sync::Arc,
};

#[derive(PartialEq)]
struct PackageLayout {
    group: String,
    key: String,
    digest: String,
    files: Vec<Entry>,
    // Physical package row -> dependency ordinal. Keep shadowed rows as -1.
    ordinals: Vec<i32>,
}

struct Record {
    hash: [u8; 32],
    len: usize,
    proofs: Proofs,
    external: bool,
}

// Offsets belong to this particular graph, even when the decoded record
// is shared by multiple graphs.
type Records = HashMap<String, (usize, Arc<Record>)>;
type Origins<'a> = &'a [(std::ops::Range<usize>, usize)];
type RawRecords<'a> = HashMap<String, &'a serde_json::value::RawValue>;

struct Graph {
    digest: String,
    pin: Option<(String, super::Stamp)>,
    records: Records,
    // Proofs use dependency slots followed by these project names.
    project: Vec<Arc<str>>,
}

impl Graph {
    // Keep at most one verified full layout for restoration. Shared records
    // cost only a reference. Bound the layout and any displaced payloads.
    fn can_retain(&self, next: &Self) -> bool {
        if self.records.len() > 32_768 || self.project.len() > 16_384 {
            return false;
        }
        let mut retained: usize = self.project.iter().map(|name| name.len()).sum();
        for (key, (_, old)) in &self.records {
            retained += key.len();
            if next
                .records
                .get(key)
                .is_none_or(|(_, new)| !Arc::ptr_eq(old, new))
            {
                retained += old.len;
            }
            if retained > crate::graph_delta::LIMIT {
                return false;
            }
        }
        retained <= crate::graph_delta::LIMIT
    }

    // Canonical writer records start with a fixed-width file key. Borrow
    // previously validated lengths only as hints. A matching SHA-256 proves
    // the complete JSON value is identical. Parse new values with serde,
    // and fall back to the general decoder on any layout mismatch.
    fn unchanged<'a>(
        &self,
        raw: &'a [u8],
        mut origins: Origins<'_>,
    ) -> Option<(Records, RawRecords<'a>)> {
        let mut rest = raw.strip_prefix(b"{")?;
        let mut kept = HashMap::with_capacity(self.records.len());
        let mut changed = HashMap::new();
        loop {
            let (name, tail) = rest.strip_prefix(b"\"")?.split_at_checked(64)?;
            let key = std::str::from_utf8(name).ok()?;
            if !super::valid_sha(key) {
                return None;
            }
            rest = tail.strip_prefix(b"\":")?;
            // A stable source key can have new links when a project
            // declaration changes lookup. Decode only that value again.
            let start = raw.len() - rest.len();
            while origins.first().is_some_and(|(span, _)| span.end <= start) {
                origins = &origins[1..];
            }
            let same = self
                .records
                .get(key)
                .filter(|(_, r)| !r.external)
                .and_then(|(pos, old)| {
                    let (record, tail) = rest.split_at_checked(old.len)?;
                    // An entire value copied from its verified base offset
                    // has already been authenticated. Crossing even one edit
                    // boundary requires a fresh comparison.
                    let copied = origins.first().is_some_and(|(span, offset)| {
                        span.start <= start
                            && start + old.len <= span.end
                            && offset + (start - span.start) == *pos
                    });
                    (copied || <[u8; 32]>::from(Sha256::digest(record)) == old.hash)
                        .then_some((old, tail))
                });
            if kept.contains_key(key) || changed.contains_key(key) {
                return None;
            }
            if let Some((old, tail)) = same {
                kept.insert(key.to_owned(), (start, old.clone()));
                rest = tail;
            } else {
                let mut stream = serde_json::Deserializer::from_slice(rest)
                    .into_iter::<&serde_json::value::RawValue>();
                changed.insert(key.to_owned(), stream.next()?.ok()?);
                rest = rest.get(stream.byte_offset()..)?;
            }
            if rest == b"}" {
                return Some((kept, changed));
            }
            rest = rest.strip_prefix(b",")?;
        }
    }

    fn read(
        raw: &[u8],
        sha: &str,
        prior: Option<&Self>,
        origins: Origins<'_>,
        exact: &HashMap<Arc<str>, u32>,
        local: &[Row],
    ) -> Result<Self> {
        let project: HashMap<_, _> = local
            .iter()
            .enumerate()
            .map(|(i, row)| (row.name.as_ref(), (exact.len() + i) as u32))
            .collect();
        let (mut records, parts) = match prior.and_then(|g| g.unchanged(raw, origins)) {
            Some(parts) => parts,
            None => (
                HashMap::new(),
                _native::indexing::link_records(raw).map_err(|s| anyhow!(s))?,
            ),
        };
        let decoded = parts
            .into_par_iter()
            .map(|(key, part)| -> Result<_> {
                let start = (part.get().as_ptr() as usize)
                    .checked_sub(raw.as_ptr() as usize)
                    .context("invalid graph span")?;
                let hash: [u8; 32] = Sha256::digest(part.get().as_bytes()).into();
                // A file key identifies source and active rows, but its
                // resolved links can change independently. Compare the actual
                // bytes and never carry project ordinals to a new graph.
                if let Some((_, old)) = prior.and_then(|g| g.records.get(&key)) {
                    if !old.external && old.hash == hash {
                        return Ok((key, (start, old.clone())));
                    }
                }
                let mut external = false;
                let proofs = Proofs::read_file(part.get(), |name| {
                    exact.get(name).copied().or_else(|| {
                        external = true;
                        project.get(name).copied()
                    })
                })
                .map_err(|s| anyhow!(s))?;
                Ok((
                    key,
                    (
                        start,
                        Arc::new(Record {
                            hash,
                            len: part.get().len(),
                            proofs,
                            external,
                        }),
                    ),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        records.extend(decoded);
        Ok(Self {
            digest: sha.to_owned(),
            pin: None,
            records,
            project: local.iter().map(|r| r.name.clone()).collect(),
        })
    }
}

pub(super) struct Base {
    layout: Vec<PackageLayout>,
    rows: Arc<Vec<Row>>,
    exact: HashMap<Arc<str>, u32>,
    folded: Option<Arc<Names>>,
    graph: Option<Graph>,
    full_graph: Option<Graph>,
    // A reader can start while a project declaration already shadows a
    // dependency. Keep a bounded set of the decoded but unnamed source
    // rows so their first activation need not rebuild every other index.
    hidden: HashMap<String, HashMap<usize, Row>>,
    hidden_bytes: usize,
}

impl Base {
    // Keep the initial dependency slots even when project rows temporarily
    // replace some of them. Only a source-ordered subsequence can reuse the
    // folded index. Never infer identity from names or a package key alone.
    fn remap(
        &self,
        names: &[std::borrow::Cow<'_, str>],
        groups: &Groups,
        files: &Sources,
        targets: &HashMap<String, Vec<i32>>,
    ) -> Option<(Vec<u32>, HashMap<u32, Row>)> {
        let mut restored = HashMap::new();
        let mut ids = vec![u32::MAX; self.rows.len()];
        let mut layout = self.layout.iter();
        for (group, (key, sha)) in groups {
            let Some(digest) = sha else { continue };
            let prior = layout.next()?;
            let target = targets.get(group)?;
            if &prior.group != group
                || &prior.key != key
                || &prior.digest != digest
                || &prior.files != files.get(group)?
                || prior.ordinals.len() != target.len()
            {
                return None;
            }
            for (pos, (&slot, &id)) in prior.ordinals.iter().zip(target).enumerate() {
                if id < 0 {
                    continue;
                }
                if slot < 0 {
                    // Never guess identity from a matching name. The package
                    // digest, source list and physical row above must agree.
                    // Bind via the small local table in current source order.
                    let row = self.hidden.get(group)?.get(&pos)?;
                    let mut active = row.clone();
                    active.name = Arc::from(names.get(id as usize)?.as_ref());
                    restored.insert(id as u32, active);
                } else {
                    *ids.get_mut(slot as usize)? = id as u32;
                }
            }
        }
        if layout.next().is_some() {
            return None;
        }
        let mut next = 0;
        for (&id, row) in ids.iter().zip(self.rows.iter()) {
            if id != u32::MAX {
                if id < next || names.get(id as usize)?.as_ref() != row.name.as_ref() {
                    return None;
                }
                next = id + 1;
            }
        }
        Some((ids, restored))
    }
}

pub struct Rows {
    deps: Arc<Vec<Row>>,
    local: Vec<Row>,
    slots: Vec<u32>,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.slots.len()
    }
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
    pub fn get(&self, i: usize) -> Option<&Row> {
        self.slots.get(i).map(|&slot| self.at(slot as usize))
    }
    pub fn iter(&self) -> impl Iterator<Item = &Row> {
        self.slots.iter().map(|&slot| self.at(slot as usize))
    }
    fn at(&self, slot: usize) -> &Row {
        if slot < self.deps.len() {
            &self.deps[slot]
        } else {
            &self.local[slot - self.deps.len()]
        }
    }
}

impl Index<usize> for Rows {
    type Output = Row;
    fn index(&self, i: usize) -> &Row {
        self.at(self.slots[i] as usize)
    }
}

pub struct Lookup {
    deps: Arc<Names>,
    local: Names,
    dep_ids: Vec<u32>,
    local_ids: Vec<u32>,
}

impl Lookup {
    pub fn candidates(&self, words: &[String]) -> Vec<u32> {
        let mut out = Vec::new();
        for word in words {
            let (d, ds) = self
                .deps
                .matches_active(word, |i| self.dep_ids[i as usize] != u32::MAX);
            let (p, ps) = self.local.matches(word);
            // Both partitions preserve source order. Apply each cap globally,
            // including ties between case variants in different partitions.
            for (dep, project, limit) in [(d, p, 1), (ds, ps, 20)] {
                let start = out.len();
                out.extend(dep.into_iter().map(|i| self.dep_ids[i as usize]));
                out.extend(project.into_iter().map(|i| self.local_ids[i as usize]));
                out[start..].sort_unstable();
                out.truncate(start + limit);
            }
        }
        out
    }
}

fn folded(rows: &[Row]) -> Result<Names> {
    Names::new(
        rows.iter().map(|x| x.name.to_lowercase()).collect(),
        rows.iter()
            .map(|x| x.name.rsplit('.').next().unwrap_or("").to_lowercase())
            .collect(),
    )
    .map_err(|s| anyhow!(s))
}

pub(super) struct Binding {
    base: Base,
    pub reused: bool,
    retained: HashSet<String>,
    local: Vec<Row>,
    dep_ids: Vec<u32>,
    local_ids: Vec<u32>,
    slots: Vec<u32>,
}

impl Binding {
    // catalog::targets has already checked bounds, uniqueness and coverage.
    pub fn new(
        previous: Option<Base>,
        raw: &[u8],
        n: usize,
        groups: &Groups,
        files: &Sources,
        targets: &HashMap<String, Vec<i32>>,
    ) -> Result<Self> {
        let names = _native::catalog::declaration_names(raw).map_err(|s| anyhow!(s))?;
        ensure!(names.len() == n, "invalid name count");
        let row = |&i: &u32| Row {
            name: Arc::from(names[i as usize].as_ref()),
            ..Row::default()
        };
        if let Some((dep_ids, mut restored)) = previous
            .as_ref()
            .and_then(|b| b.remap(&names, groups, files, targets))
        {
            let base = previous.context("missing dependency cache")?;
            let mut slots = vec![u32::MAX; n];
            for (slot, &id) in dep_ids.iter().enumerate() {
                if id != u32::MAX {
                    slots[id as usize] = slot as u32;
                }
            }
            let mut local_ids = Vec::new();
            for (id, slot) in slots.iter_mut().enumerate() {
                if *slot == u32::MAX {
                    *slot = (base.rows.len() + local_ids.len()) as u32;
                    local_ids.push(id as u32);
                }
            }
            return Ok(Self {
                base,
                reused: true,
                retained: HashSet::new(),
                local: local_ids
                    .iter()
                    .map(|id| restored.remove(id).unwrap_or_else(|| row(id)))
                    .collect(),
                dep_ids,
                local_ids,
                slots,
            });
        }
        let mut dependency = vec![false; n];
        for (group, (_, sha)) in groups {
            let ids = targets.get(group).context("unknown group")?;
            if sha.is_some() {
                for &i in ids {
                    if i >= 0 {
                        dependency[i as usize] = true;
                    }
                }
            }
        }
        let (dep_ids, local_ids): (Vec<_>, Vec<_>) =
            (0..n as u32).partition(|&i| dependency[i as usize]);
        let mut slots = vec![0; n];
        for (slot, &id) in dep_ids.iter().chain(&local_ids).enumerate() {
            slots[id as usize] = slot as u32;
        }
        let mut layout = Vec::new();
        for (group, (key, sha)) in groups {
            if let Some(digest) = sha {
                layout.push(PackageLayout {
                    group: group.clone(),
                    key: key.clone(),
                    digest: digest.clone(),
                    files: files[group].clone(),
                    ordinals: targets[group]
                        .iter()
                        .map(|&i| if i < 0 { -1 } else { slots[i as usize] as i32 })
                        .collect(),
                });
            }
        }
        let mut retained = HashSet::new();
        // A new package, a newly visible unvalidated row or a changed
        // order requires fresh indexes. Retain compatible package metadata.
        let mut rows: Vec<_> = (0..dep_ids.len()).map(|_| Row::default()).collect();
        if let Some(old) = previous {
            if let Ok(mut prior) = Arc::try_unwrap(old.rows) {
                for group in &layout {
                    let Ok(i) = old.layout.binary_search_by(|p| p.group.cmp(&group.group)) else {
                        continue;
                    };
                    let src = &old.layout[i];
                    if src.key != group.key
                        || src.digest != group.digest
                        || src.files != group.files
                        || src.ordinals.len() != group.ordinals.len()
                    {
                        continue;
                    }
                    let pairs = src
                        .ordinals
                        .iter()
                        .zip(&group.ordinals)
                        .filter(|(_, next)| **next >= 0);
                    if pairs.clone().all(|(&before, &next)| {
                        before >= 0
                            && prior[before as usize].name.as_ref()
                                == names[dep_ids[next as usize] as usize]
                    }) {
                        for (&before, &next) in pairs {
                            rows[next as usize] = std::mem::take(&mut prior[before as usize]);
                        }
                        retained.insert(group.group.clone());
                    }
                }
            }
        }
        for (r, &i) in rows.iter_mut().zip(&dep_ids) {
            if r.name.is_empty() {
                *r = row(&i);
            }
        }
        let exact: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.clone(), i as u32))
            .collect();
        ensure!(exact.len() == rows.len(), "duplicate dependency name");
        let base = Base {
            layout,
            rows: Arc::new(rows),
            exact,
            folded: None,
            graph: None,
            full_graph: None,
            hidden: HashMap::new(),
            hidden_bytes: 0,
        };
        let local = local_ids.iter().map(row).collect();
        Ok(Self {
            base,
            reused: false,
            retained,
            local,
            dep_ids,
            local_ids,
            slots,
        })
    }

    pub fn needs_rows(&self, group: &str) -> bool {
        !self.reused && !self.retained.contains(group)
    }

    pub fn remember_hidden(&mut self, group: &str, pos: usize, row: Row) {
        // Count shared strings conservatively too. A miss uses the same
        // checked package load as a reader without a prior snapshot.
        const BUDGET: usize = 4 << 20;
        let size = std::mem::size_of::<Row>()
            + row.stmt.len()
            + row.file.len()
            + row.module.len()
            + row.kind.len()
            + group.len();
        if size <= BUDGET - self.base.hidden_bytes {
            self.base.hidden_bytes += size;
            self.base
                .hidden
                .entry(group.to_owned())
                .or_default()
                .insert(pos, row);
        }
    }

    pub fn row_mut(&mut self, id: usize) -> Result<&mut Row> {
        let slot = self.slots[id] as usize;
        let offset = self.base.rows.len();
        if slot < offset {
            Ok(&mut Arc::get_mut(&mut self.base.rows).context("shared dependency row")?[slot])
        } else {
            Ok(&mut self.local[slot - offset])
        }
    }

    pub fn prepare(
        &mut self,
        links: Option<&[u8]>,
        dir: &Path,
        digest: Option<&str>,
        delta: Option<&Delta>,
        search: bool,
    ) -> Result<Proofs> {
        // On a partial rebind, the name index and the proof graph both
        // need new ordinals. They only share the immutable name column.
        if search
            && digest.is_some()
            && !self.retained.is_empty()
            && rayon::current_num_threads() > 1
        {
            let rows = self.base.rows.clone();
            let (names, proofs) =
                rayon::join(|| folded(&rows), || self.proofs(links, dir, digest, delta));
            self.base.folded = Some(Arc::new(names?));
            proofs
        } else {
            self.proofs(links, dir, digest, delta)
        }
    }

    fn proofs(
        &mut self,
        links: Option<&[u8]>,
        dir: &Path,
        digest: Option<&str>,
        delta: Option<&Delta>,
    ) -> Result<Proofs> {
        let local: HashMap<_, _> = self
            .local
            .iter()
            .zip(&self.local_ids)
            .map(|(r, &i)| (r.name.as_ref(), i))
            .collect();
        let active_dependency = |name: &str| {
            self.base
                .exact
                .get(name)
                .map(|&i| self.dep_ids[i as usize])
                .filter(|&id| id != u32::MAX)
        };
        ensure!(
            local.len() == self.local.len()
                && local.keys().all(|&s| active_dependency(s).is_none()),
            "duplicate name"
        );
        let Some(links) = links else {
            return Ok(Proofs::default());
        };
        let resolve = |name: &str| active_dependency(name).or_else(|| local.get(name).copied());
        let id = |name: &str| resolve(name).context("unknown proof reference");
        let mut project = Vec::new();
        let parts = _native::indexing::split_links(links).map_err(|s| anyhow!(s))?;
        for part in parts.values() {
            let (_, uses): Links = serde_json::from_str(part.get())?;
            for (t, p) in uses {
                if !p.is_empty() {
                    project.push((
                        id(&t)?,
                        p.iter().map(|s| id(s)).collect::<Result<Vec<_>>>()?,
                    ));
                }
            }
        }
        let n = self.slots.len();
        let Some(sha) = digest else {
            return Proofs::default()
                .rebase(n, &[], project)
                .map_err(|s| anyhow!(s));
        };
        ensure!(super::valid_sha(sha), "invalid dependency graph");
        // Bind cache reuse to the physical base and delta as well as the
        // logical hash. A second encoding must be checked independently.
        let identity =
            delta.map_or_else(|| sha.to_owned(), |d| format!("{sha}:{}:{}", d.base, d.sha));
        let base = delta.map_or(sha, |d| &d.base);
        let path = dir.join(format!("graph-{base}.json"));
        let pin = super::stamp(&path).ok().map(|s| (base.to_owned(), s));
        let pinned = |g: &Graph| pin.is_some() && g.pin == pin;
        let full = |g: &Graph| pinned(g) && g.digest == base;
        // Restoration needs no file read if the original verified graph
        // still names precisely the same object. Proof IDs are rebound below.
        if delta.is_none() && self.base.full_graph.as_ref().is_some_and(full) {
            self.base.graph = self.base.full_graph.take();
        }
        let prior = self.base.graph.as_ref();
        if prior
            .is_none_or(|g| g.digest != identity || g.pin != pin || (delta.is_some() && !pinned(g)))
        {
            let original = prior
                .filter(|g| full(g))
                .or_else(|| self.base.full_graph.as_ref().filter(|g| full(g)));
            let verified = pin
                .as_ref()
                .filter(|_| original.is_some() || prior.is_some_and(pinned))
                .map(|(_, stamp)| *stamp);
            let mut graph = checked_graph(dir, sha, delta, verified, |data, origins| {
                let copied = if original.is_some() { origins } else { &[] };
                Graph::read(
                    data,
                    &identity,
                    original.or(prior),
                    copied,
                    &self.base.exact,
                    &self.local,
                )
            })?;
            if let Some((_, before)) = &pin {
                ensure!(super::stamp(&path)? == *before, "graph changed during load");
            }
            let keep = delta.is_some() && original.is_some_and(|g| g.can_retain(&graph));
            if !keep {
                self.base.full_graph = None;
            } else if prior.is_some_and(full) {
                self.base.full_graph = self.base.graph.take();
            }
            graph.pin = pin;
            self.base.graph = Some(graph);
        } else {
            file(&path)?;
        }
        let graph = self.base.graph.as_ref().context("missing proof links")?;
        let mut ids = self.dep_ids.clone();
        // A hidden dependency still resolves by name to its local owner
        // in proof links. It must stay hidden from the search index.
        for (&name, &id) in &local {
            if let Some(&slot) = self.base.exact.get(name) {
                ids[slot as usize] = id;
            }
        }
        ids.extend(graph.project.iter().map(|s| resolve(s).unwrap_or(u32::MAX)));
        Proofs::merge(
            graph.records.values().map(|(_, r)| &r.proofs),
            n,
            &ids,
            project,
        )
        .map_err(|s| anyhow!(s))
    }

    pub fn finish(mut self, search: bool) -> Result<(Base, Rows, Option<Lookup>)> {
        let lookup = if search {
            if self.base.folded.is_none() {
                self.base.folded = Some(Arc::new(folded(&self.base.rows)?));
            }
            Some(Lookup {
                deps: self.base.folded.clone().context("missing name index")?,
                local: folded(&self.local)?,
                dep_ids: self.dep_ids,
                local_ids: self.local_ids,
            })
        } else {
            None
        };
        let rows = Rows {
            deps: self.base.rows.clone(),
            local: self.local,
            slots: self.slots,
        };
        Ok((self.base, rows, lookup))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn bind(previous: Option<Base>, names: &[&str], deps: &[i32], source: &str) -> Binding {
        let groups = Groups::from([
            ("lib".into(), ("key".into(), Some("digest".into()))),
            ("app".into(), ("app".into(), None)),
        ]);
        let files = Sources::from([
            (
                "lib".into(),
                vec![(source.into(), "Lib".into(), "sha".into())],
            ),
            ("app".into(), vec![]),
        ]);
        let project = (0..names.len() as i32)
            .filter(|i| !deps.contains(i))
            .collect();
        let targets = HashMap::from([("lib".into(), deps.to_vec()), ("app".into(), project)]);
        Binding::new(
            previous,
            &serde_json::to_vec(names).unwrap(),
            names.len(),
            &groups,
            &files,
            &targets,
        )
        .unwrap()
    }

    #[test]
    fn only_local_shifts_preserve_the_layout() {
        let first = || bind(None, &["A", "P", "B"], &[0, -1, 2], "Lib.lean").base;
        let next = |names: &[&str], deps: &[i32], source: &str| {
            bind(Some(first()), names, deps, source).reused
        };
        assert!(next(&["X", "A", "B", "Y"], &[1, -1, 2], "Lib.lean"));
        assert!(!next(&["A", "B"], &[0, 1, -1], "Lib.lean"));
        assert!(!next(&["A", "B"], &[1, -1, 0], "Lib.lean"));
        assert!(!next(&["A", "C"], &[0, -1, 1], "Lib.lean"));
        assert!(!next(&["A", "B"], &[0, -1, 1], "Other.lean"));
        let mut duplicate = bind(Some(first()), &["A", "B", "B"], &[0, -1, 1], "Lib.lean");
        assert!(duplicate.proofs(None, Path::new("."), None, None).is_err());
    }

    #[test]
    fn shadowing_retains_only_validated_physical_rows() {
        let mut start = bind(None, &["A", "B"], &[0, 1], "Lib.lean");
        start.row_mut(1).unwrap().line = 123;
        let moved = bind(Some(start.base), &["A", "B"], &[-1, 1], "Lib.lean");
        assert!(!moved.needs_rows("lib"));
        assert_eq!(moved.base.rows[1].line, 123);
        let unmasked = bind(Some(moved.base), &["A", "B"], &[0, 1], "Lib.lean");
        assert!(!unmasked.needs_rows("lib"));
        for (names, file) in [(["A", "C"], "Lib.lean"), (["A", "B"], "Other.lean")] {
            let first = bind(None, &["A", "B"], &[0, 1], "Lib.lean");
            assert!(bind(Some(first.base), &names, &[-1, 1], file).needs_rows("lib"));
        }
    }

    #[test]
    fn initially_hidden_rows_use_checked_sources_and_current_names() {
        let mut start = bind(None, &["P", "A", "C"], &[1, -1, 2], "Lib.lean");
        start.remember_hidden(
            "lib",
            1,
            Row {
                line: 41,
                module: "Lib".into(),
                ..Default::default()
            },
        );
        let (base, _, _) = start.finish(true).unwrap();
        let mut restored = bind(Some(base), &["A", "Lib.B", "C"], &[0, 1, 2], "Lib.lean");
        assert!(!restored.needs_rows("lib"));
        restored.proofs(None, Path::new("."), None, None).unwrap();
        let (base, rows, lookup) = restored.finish(true).unwrap();
        assert_eq!(rows[1].line, 41);
        assert_eq!(rows[1].name.as_ref(), "Lib.B");
        assert_eq!(lookup.unwrap().candidates(&["b".into()]), vec![1]);
        let back = bind(Some(base), &["Lib.B", "A", "C"], &[1, -1, 2], "Lib.lean");
        let (base, rows, _) = back.finish(true).unwrap();
        assert_eq!(rows[0].line, 0);
        let changed = bind(Some(base), &["A", "Lib.B", "C"], &[0, 1, 2], "Other.lean");
        assert!(changed.needs_rows("lib"));
    }

    #[test]
    fn oversized_hidden_source_falls_back_to_checked_package_load() {
        let mut start = bind(None, &["A"], &[-1], "Lib.lean");
        start.remember_hidden(
            "lib",
            0,
            Row {
                stmt: "x".repeat(4 << 20),
                ..Default::default()
            },
        );
        assert!(start.base.hidden.is_empty());
        assert!(bind(Some(start.base), &["A"], &[0], "Lib.lean").needs_rows("lib"));
    }

    #[test]
    fn merged_name_caps_apply_in_source_order() {
        let mut names: Vec<_> = (0..50).map(|i| format!("Ns{i}.foo")).collect();
        names[2] = "NS1.FOO".into();
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        let deps: Vec<_> = (0..50).step_by(2).collect();
        let first = bind(None, &refs, &deps, "Lib.lean");
        let (base, _, _) = first.finish(true).unwrap();
        let words = ["ns1.foo".into(), "foo".into()];
        let (_, _, lookup) = bind(Some(base), &refs, &deps, "Lib.lean")
            .finish(true)
            .unwrap();
        let expected = Names::new(
            names.iter().map(|s| s.to_lowercase()).collect(),
            vec!["foo".into(); 50],
        )
        .unwrap();
        assert_eq!(
            lookup.unwrap().candidates(&words),
            expected.candidates(&words)
        );
    }

    #[test]
    fn cached_graph_resolves_project_references_by_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data = br#"{"lib":[[],[["B",["P","A"]]]]}"#;
        let sha = super::super::hex(data);
        fs::write(dir.path().join(format!("graph-{sha}.json")), data)?;
        let links = serde_json::to_vec(&serde_json::json!({("a".repeat(64)):[[],[["P",["A"]]]]}))?;
        let read = |b: &mut Binding| b.proofs(Some(&links), dir.path(), Some(&sha), None);
        let mut first = bind(None, &["A", "P", "B"], &[0, 2], "Lib.lean");
        assert_eq!(read(&mut first)?.theorems, [1, 2]);
        let mut next = bind(Some(first.base), &["A", "B", "X", "P"], &[0, 1], "Lib.lean");
        assert!(next.reused);
        let proofs = read(&mut next)?;
        assert_eq!(proofs.theorems, [1, 3]);
        assert_eq!(proofs.get(0), Some(&[0, 3][..]));
        assert_eq!(proofs.get(1), Some(&[0][..]));
        let mut deleted = bind(Some(next.base), &["A", "B", "X"], &[0, 1], "Lib.lean");
        assert!(deleted
            .proofs(Some(b"{}"), dir.path(), Some(&sha), None)
            .is_err());
        Ok(())
    }

    #[test]
    fn masked_names_are_filtered_before_tie_limits() -> Result<()> {
        let mut names: Vec<_> = (0..26).map(|i| format!("Ns{i}.foo")).collect();
        names[1] = "NS0.FOO".to_string();
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        let deps: Vec<_> = (0..26).collect();
        let (base, _, _) = bind(None, &refs, &deps, "Lib.lean").finish(true)?;
        let cached = base.folded.clone().unwrap();
        // The formerly first case variant is now a project row at the end.
        let mut next = refs.clone();
        next.rotate_left(1);
        let ids: Vec<_> = (-1..25).collect();
        let mut moved = bind(Some(base), &next, &ids, "Lib.lean");
        assert!(moved.reused);
        moved.proofs(None, Path::new("."), None, None)?;
        let (base, rows, lookup) = moved.finish(true)?;
        assert!(Arc::ptr_eq(&cached, base.folded.as_ref().unwrap()));
        assert!(rows.iter().map(|r| r.name.as_ref()).eq(next));
        let word = ["ns0.foo".into()];
        let expected = (0..1).chain(0..20).collect::<Vec<_>>();
        assert_eq!(lookup.unwrap().candidates(&word), expected);
        let restored = bind(Some(base), &refs, &deps, "Lib.lean");
        assert!(restored.reused);
        assert_eq!(
            restored.finish(true)?.2.unwrap().candidates(&word),
            expected
        );
        Ok(())
    }

    #[test]
    fn proof_records_follow_owner_and_validate_changed_payloads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let publish = |data: &[u8]| -> Result<String> {
            let sha = super::super::hex(data);
            fs::write(dir.path().join(format!("graph-{sha}.json")), data)?;
            Ok(sha)
        };
        let start = publish(br#"{"a":[[],[["B",["A"]]]],"b":[[],[["C",["B"]]]]}"#)?;
        let changed = publish(br#"{"a":[[],[["B",["A"]]]],"b":[[],[["C",["A"]]]]}"#)?;
        let read = |b: &mut Binding, sha: &str| b.proofs(Some(b"{}"), dir.path(), Some(sha), None);
        let mut first = bind(None, &["A", "B", "C"], &[0, 1, 2], "Lib.lean");
        assert_eq!(read(&mut first, &start)?.get(1), Some(&[1][..]));
        let old = first.base.graph.as_ref().unwrap().records.clone();
        let mut moved = bind(Some(first.base), &["B", "C", "A"], &[-1, 0, 1], "Lib.lean");
        assert_eq!(read(&mut moved, &start)?.get(0), Some(&[2][..]));
        let p = read(&mut moved, &changed)?;
        assert_eq!(p.theorems, [0, 1]);
        assert_eq!(p.get(0), Some(&[2][..]));
        assert_eq!(p.get(1), Some(&[2][..]));
        let new = &moved.base.graph.as_ref().unwrap().records;
        assert!(Arc::ptr_eq(&old["a"].1, &new["a"].1));
        assert!(!Arc::ptr_eq(&old["b"].1, &new["b"].1));
        let mut missing = bind(Some(moved.base), &["B", "C"], &[-1, 0, 1], "Lib.lean");
        assert!(read(&mut missing, &changed).is_err());
        for bad in [
            r#"{"a":[[],[["B",["X"]]]]}"#,
            r#"{"a":[[],[["B",[]]]]}"#,
            r#"{"a":[[],[["B",["B"]]]],"b":[[],[["B",["C"]]]]}"#,
            r#"{"a":[[],[]],"a":[[],[]]}"#,
            r#"{"a":[[],[]]} {}"#,
        ] {
            assert!(read(&mut missing, &publish(bad.as_bytes())?).is_err());
        }
        let mut restored = bind(Some(missing.base), &["A", "B", "C"], &[0, 1, 2], "Lib.lean");
        let p = read(&mut restored, &start)?;
        assert_eq!(p.get(0), Some(&[0][..]));
        assert_eq!(p.get(1), Some(&[1][..]));
        Ok(())
    }

    #[test]
    fn changed_graph_does_not_reuse_stale_project_slots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let read = |b: &mut Binding, data: &[u8]| -> Result<Proofs> {
            let sha = super::super::hex(data);
            fs::write(dir.path().join(format!("graph-{sha}.json")), data)?;
            b.proofs(Some(b"{}"), dir.path(), Some(&sha), None)
        };
        let mut first = bind(None, &["A", "P"], &[0], "Lib.lean");
        assert_eq!(
            read(&mut first, br#"{"a":[[],[["A",["P"]]]]}"#)?.get(0),
            Some(&[1][..])
        );
        let mut next = bind(Some(first.base), &["A", "Q", "P"], &[0], "Lib.lean");
        assert_eq!(
            read(&mut next, br#"{"a":[[],[["A",["P"]]]],"b":[[],[]]}"#)?.get(0),
            Some(&[2][..])
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pinned_graph_restores_and_checks_interior_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let raw = format!(r#"{{"{a}":[[],[["A",["B"]]]],"{b}":[[],[["B",["C"]]]]}}"#);
        let sha = super::super::hex(raw.as_bytes());
        let path = dir.path().join(format!("graph-{sha}.json"));
        fs::write(&path, &raw)?;
        let mut binding = bind(None, &["A", "B", "C"], &[0, 1, 2], "Lib.lean");
        let read = |s: &mut Binding, hash: &str, d: Option<&Delta>| {
            s.proofs(Some(b"{}"), dir.path(), Some(hash), d)
        };
        assert_eq!(read(&mut binding, &sha, None)?.get(0), Some(&[1][..]));
        let original = binding.base.graph.as_ref().unwrap().records[&a].1.clone();
        let pos = raw.find(r#""B""#).unwrap() as u32 + 1;
        let patch = |value| {
            let mut bytes: Vec<u8> = [pos, pos + 1, 1]
                .iter()
                .flat_map(|n| n.to_le_bytes())
                .collect();
            bytes.push(value);
            Delta {
                base: sha.clone(),
                sha: super::super::hex(&bytes),
                raw: bytes,
            }
        };
        let delta = patch(b'C');
        let edited = super::super::hex(&delta.apply(raw.as_bytes().to_vec())?);
        assert_eq!(
            read(&mut binding, &edited, Some(&delta))?.get(0),
            Some(&[2][..])
        );
        let full = binding.base.full_graph.as_ref().unwrap();
        let changed = binding.base.graph.as_ref().unwrap();
        assert!(Arc::ptr_eq(&full.records[&b].1, &changed.records[&b].1));
        assert!(!Arc::ptr_eq(&original, &changed.records[&a].1));
        assert!(read(&mut binding, &edited, Some(&patch(b'A'))).is_err());
        assert_eq!(read(&mut binding, &sha, None)?.get(0), Some(&[1][..]));
        assert!(Arc::ptr_eq(
            &original,
            &binding.base.graph.as_ref().unwrap().records[&a].1
        ));
        assert!(binding.base.full_graph.is_none());
        read(&mut binding, &edited, Some(&delta))?;
        let replacement = dir.path().join("replacement");
        fs::write(&replacement, raw.replace('B', "A"))?;
        fs::rename(replacement, path)?;
        assert!(read(&mut binding, &sha, None).is_err());
        assert!(read(&mut binding, &edited, Some(&delta)).is_err());
        Ok(())
    }

    #[test]
    fn canonical_splices_require_matching_records_and_digest() -> Result<()> {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let c = "c".repeat(64);
        let source = serde_json::to_vec(&serde_json::json!({
            (a.clone()):[[],[["A",["B"]]]],
            (b.clone()):[[],[["B",["C"]]]],
        }))?;
        let replacement = serde_json::to_vec(&serde_json::json!({
            (a.clone()):[[],[["A",["B"]]]],
            (c.clone()):[[],[["C",["A"]]]],
        }))?;
        let mut base = bind(None, &["A", "B", "C"], &[0, 1, 2], "Lib.lean");
        let graph = Graph::read(&source, "old", None, &[], &base.base.exact, &[])?;
        let (kept, changed) = graph.unchanged(&replacement, &[]).unwrap();
        assert_eq!(kept.len(), 1);
        assert!(kept.contains_key(&a));
        assert_eq!(changed.len(), 1);
        assert!(changed.contains_key(&c));
        let other =
            String::from_utf8(source.clone())?.replace("[\"A\",[\"B\"]]", "[\"A\",[\"C\"]]");
        assert!(graph
            .unchanged(other.as_bytes(), &[])
            .unwrap()
            .1
            .contains_key(&a));
        let updated = Graph::read(
            other.as_bytes(),
            "new",
            Some(&graph),
            &[],
            &base.base.exact,
            &[],
        )?;
        assert_eq!(updated.records[&a].1.proofs.get(0), Some(&[2][..]));
        let duplicate = format!(r#"{{"{a}":[[],[["A",["B"]]]],"{a}":[[],[["A",["B"]]]]}}"#);
        for bad in [
            &source[..source.len() - 1],
            &[source.as_slice(), b"x"].concat(),
            duplicate.as_bytes(),
        ] {
            assert!(Graph::read(bad, "new", Some(&graph), &[], &base.base.exact, &[]).is_err());
        }
        let dir = tempfile::tempdir()?;
        let sha = super::super::hex(&replacement);
        let path = dir.path().join(format!("graph-{sha}.json"));
        base.base.graph = Some(graph);
        fs::write(&path, source)?;
        assert!(base
            .proofs(Some(b"{}"), dir.path(), Some(&sha), None)
            .is_err());
        assert_eq!(base.base.graph.as_ref().unwrap().digest, "old");
        fs::write(path, replacement)?;
        let p = base.proofs(Some(b"{}"), dir.path(), Some(&sha), None)?;
        assert_eq!(p.theorems, [0, 2]);
        Ok(())
    }
}
