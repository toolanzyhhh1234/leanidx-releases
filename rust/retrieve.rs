//! CPU-only query execution. Match the v0.4 source selector's channel weights,
//! candidate pools, locality adjustments and feature column order.
use crate::engine::{Corpus, DenseRows};
use crate::inference::Models;
use crate::tokenize::{name_tokens, text_tokens};
use _native::sparse::Index;
use anyhow::{ensure, Context, Result};
use rayon::prelude::*;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

#[path = "printed.rs"]
mod printed;

// Ties are frequent (especially zero lexical scores), affect pool membership,
// and feed the model as rank features. Match the NumPy 2.5 x86-64 reference
// ordering on every CPU. Unified's second stage instead uses stable ordering.
pub(crate) fn argsort<T: PartialOrd>(values: &[T]) -> Vec<usize> {
    let mut ids: Vec<_> = (0..values.len()).collect();
    if !values.windows(2).all(|w| w[0] >= w[1]) {
        order(values, &mut ids, None);
    }
    ids
}

// Sort mirrored pairs, then halve the comparator span at each step.
// Use a virtual lowest score for padding the final incomplete block.
fn network<T: PartialOrd>(values: &[T], output: &mut [usize]) {
    let n = values.len();
    let mut buffer = [n; 256];
    let ids = &mut buffer[..output.len().next_power_of_two()];
    ids[..output.len()].copy_from_slice(output);
    let cmp = |block: &mut [usize], i: usize, j: usize| {
        if block[j] != n && (block[i] == n || values[block[i]] < values[block[j]]) {
            block.swap(i, j);
        }
    };
    let mut width = 2;
    while width <= ids.len() {
        for chunk in ids.chunks_exact_mut(width) {
            for i in 0..width / 2 {
                cmp(chunk, i, width - i - 1);
            }
        }
        let mut stride = width / 4;
        while stride > 0 {
            for chunk in ids.chunks_exact_mut(2 * stride) {
                for i in 0..stride {
                    cmp(chunk, i, i + stride);
                }
            }
            stride /= 2;
        }
        width *= 2;
    }
    output.copy_from_slice(&ids[..output.len()]);
}

fn order<T: PartialOrd>(values: &[T], ids: &mut [usize], k: Option<usize>) {
    partition(values, ids, k, ids.len().max(1).ilog2() * 2);
}

// Very skewed scores can exhaust the eight-sample partition budget. The
// Linux reference then uses a median-of-three introsort. Preserve that
// tie order too, including its stable finish on small runs.
fn fallback<T: PartialOrd>(values: &[T], ids: &mut [usize], depth: u32) {
    let n = ids.len();
    if n <= 16 || depth == 0 {
        ids.sort_by(|&a, &b| {
            values[b]
                .partial_cmp(&values[a])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        return;
    }
    let (a, b, c) = (1, n / 2, n - 1);
    let before = |a: usize, b: usize| values[ids[a]] > values[ids[b]];
    let median = if before(a, b) {
        if before(b, c) {
            b
        } else if before(a, c) {
            c
        } else {
            a
        }
    } else if before(a, c) {
        a
    } else if before(b, c) {
        c
    } else {
        b
    };
    ids.swap(0, median);
    let pivot = &values[ids[0]];
    let (mut l, mut r) = (1, n - 1);
    loop {
        while &values[ids[l]] > pivot {
            l += 1;
        }
        while &values[ids[r]] < pivot {
            r -= 1;
        }
        if l >= r {
            break;
        }
        ids.swap(l, r);
        l += 1;
        r -= 1;
    }
    let (left, right) = ids.split_at_mut(l);
    fallback(values, left, depth - 1);
    fallback(values, right, depth - 1);
}

// Median of eight evenly spaced samples. Pack high scores to the left and
// low scores to the right, keeping the input order inside each eight-lane
// group. Blocks are read from the side with the least available space.
fn partition<T: PartialOrd>(values: &[T], ids: &mut [usize], k: Option<usize>, depth: u32) {
    let n = ids.len();
    if depth == 0 {
        return fallback(values, ids, n.max(1).ilog2() * 2);
    }
    if n <= 256 {
        return network(values, ids);
    }
    let cmp = |&a: &usize, &b: &usize| {
        values[b]
            .partial_cmp(&values[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    };
    let step = (n - 1) / 8;
    let mut sample = std::array::from_fn::<_, 8, _>(|i| ids[(i + 1) * step]);
    sample.sort_by(cmp);
    let pivot = &values[sample[4]];
    let (mut lo, mut hi) = (0, n);
    for _ in 0..n % 32 {
        if &values[ids[lo]] > pivot {
            lo += 1;
        } else {
            hi -= 1;
            ids.swap(lo, hi);
        }
    }
    // Delaying both boundary blocks frees space to pack directly into ids
    // even when an entire block compares to the same side of the pivot.
    let block =
        |input: &[usize], start| -> [usize; 32] { input[start..start + 32].try_into().unwrap() };
    let first = block(ids, lo);
    let last = block(ids, hi - 32);
    let (mut front, mut back) = (lo + 32, hi - 32);
    for remaining in (0..n / 32).rev() {
        let next = match remaining {
            0 => last,
            1 => first,
            _ if hi - back < front - lo => {
                back -= 32;
                block(ids, back)
            }
            _ => {
                front += 32;
                block(ids, front - 32)
            }
        };
        for batch in next.chunks_exact(8) {
            let mut end = hi;
            for &i in batch {
                if &values[i] > pivot {
                    ids[lo] = i;
                    lo += 1;
                } else {
                    end -= 1;
                    ids[end] = i;
                }
            }
            ids[end..hi].reverse();
            hi = end;
        }
    }
    debug_assert_eq!(lo, hi);
    let (better, rest) = ids.split_at_mut(lo);
    if !better.is_empty() && k.is_none_or(|i| i < lo) {
        partition(values, better, k, depth - 1);
    }
    if k.is_none_or(|i| i >= lo) && rest.iter().any(|&i| &values[i] < pivot) {
        partition(values, rest, k.map(|i| i - lo), depth - 1);
    }
}

fn top(scores: &[f32], limit: usize) -> Vec<usize> {
    let mut ids: Vec<_> = (0..scores.len()).collect();
    if scores.len() > limit {
        order(scores, &mut ids, Some(limit));
        ids.truncate(limit);
    }
    ids
}

fn add_nonzero(candidates: &mut Vec<usize>, scores: &[f32], mask: Option<&[bool]>, limit: usize) {
    let indices: Vec<_> = (0..scores.len())
        .filter(|&i| scores[i] != 0. && mask.is_none_or(|m| m[i]))
        .collect();
    let values = column(&indices, scores);
    candidates.extend(argsort(&values).into_iter().take(limit).map(|i| indices[i]));
}

fn column(ids: &[usize], scores: &[f32]) -> Vec<f32> {
    ids.iter().map(|&i| scores[i]).collect()
}

fn ranks(ids: &[usize], scores: &[f32]) -> Vec<f32> {
    let mut dest = vec![0.; ids.len()];
    for (rank, j) in argsort(&column(ids, scores)).into_iter().enumerate() {
        dest[j] = rank as f32;
    }
    dest
}

fn terms(tokens: Vec<String>) -> Vec<(String, f32)> {
    let mut seen = HashSet::new();
    tokens
        .into_iter()
        .filter(|t| seen.insert(t.clone()))
        .map(|t| (t, 1.))
        .collect()
}

fn channel<'a>(c: &'a Corpus, key: &str) -> Result<&'a Index> {
    c.channels
        .get(key)
        .with_context(|| format!("missing sparse channel {key}"))
}

pub fn search(
    c: &Corpus,
    query: &str,
    k: usize,
    exclude_private: bool,
) -> Result<Vec<(usize, f64)>> {
    static IDENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[A-Za-z_][\pL\pN_.'₀-₉]*").unwrap());
    if c.rows.is_empty() || k == 0 {
        return Ok(Vec::new());
    }
    let query_terms = terms(text_tokens(query, true));
    let mut all = channel(c, "I_all")?.scores(&query_terms, false).0;
    let mut names = channel(c, "I_name")?.scores(&query_terms, false).0;
    if exclude_private {
        for (i, row) in c.rows.iter().enumerate() {
            if row.private {
                all[i] = f32::NEG_INFINITY;
                names[i] = f32::NEG_INFINITY;
            }
        }
    }
    let mut cand = top(&all, 100);
    cand.extend(top(&names, 30));
    let words: Vec<_> = IDENT
        .find_iter(query)
        .map(|m| m.as_str().trim_matches('.').to_lowercase())
        .collect();
    cand.extend(
        c.names
            .as_ref()
            .context("missing search catalog")?
            .candidates(&words)
            .into_iter()
            .map(|i| i as usize),
    );
    if exclude_private {
        cand.retain(|&i| !c.rows[i].private);
    }
    cand.sort_unstable();
    cand.dedup();
    let order = argsort(&column(&cand, &all));
    Ok(order
        .into_iter()
        .take(k)
        .map(|j| (cand[j], all[cand[j]] as f64))
        .collect())
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/')
        .or_else(|| path.rsplit_once('.'))
        .map_or(path, |(dir, _)| dir)
}

fn package(path: &str) -> &str {
    path.split(['.', '/']).next().unwrap_or_default()
}

struct Scope {
    visible: Vec<bool>,
    same_package: Vec<bool>,
    bonus: f64,
    file_use: HashMap<usize, usize>,
    dir_use: HashMap<usize, usize>,
    recent: Vec<usize>,
    frequent: Vec<usize>,
}

fn scope(c: &Corpus, file: &str, line: usize, exclude_private: bool) -> Scope {
    let mut imported = HashSet::new();
    let mut work = vec![file];
    while let Some(module) = work.pop() {
        if let Some(deps) = c.imports.get(module) {
            for dep in deps {
                if dep != file && imported.insert(dep.as_str()) {
                    work.push(dep);
                }
            }
        }
    }
    let package_name = package(file);
    let mut recent = Vec::new();
    let mut visible = Vec::with_capacity(c.rows.len());
    let mut same_package = Vec::with_capacity(c.rows.len());
    let mut same_directory = Vec::with_capacity(c.rows.len());
    let dir = directory(file);
    // Consecutive rows normally share a module. Compute these predicates
    // once per run. Line visibility must still be evaluated per declaration.
    let mut last = None;
    let (mut in_file, mut accessible, mut in_package, mut in_dir) = (false, false, false, false);
    for (i, row) in c.rows.iter().enumerate() {
        if last.is_none_or(|prev| !Arc::ptr_eq(prev, &row.module)) {
            last = Some(&row.module);
            let module = row.module.as_ref();
            in_file = module == file;
            accessible = file.is_empty() || imported.contains(module);
            in_package = !package_name.is_empty() && package(module) == package_name;
            in_dir = !file.is_empty() && directory(module) == dir;
        }
        let local = in_file && row.line < line;
        visible.push(local || (accessible && !(exclude_private && row.private)));
        if local {
            recent.push(i);
        }
        same_package.push(in_package);
        same_directory.push(in_dir);
    }
    recent.sort_by_key(|&i| std::cmp::Reverse(c.rows[i].line));
    recent.truncate(60);
    let count = same_package.iter().filter(|&&x| x).count();
    let bonus = if count == 0 {
        0.
    } else {
        0.3 * (c.rows.len() as f64 / count as f64).ln()
    };
    let mut file_use = HashMap::new();
    let mut dir_use = HashMap::new();
    let mut frequent = Vec::new();
    if !file.is_empty() {
        for (row, proof) in c.examples.examples() {
            if !same_directory[row as usize] {
                continue;
            }
            let module = c.rows[row as usize].module.as_ref();
            for &pr in proof {
                let pr = pr as usize;
                *dir_use.entry(pr).or_insert(0usize) += 1;
                if module == file {
                    let count = file_use.entry(pr).or_insert(0usize);
                    if *count == 0 {
                        frequent.push(pr);
                    }
                    *count += 1;
                }
            }
        }
        frequent.sort_by_key(|i| std::cmp::Reverse(file_use[i]));
        frequent.truncate(40);
    }
    Scope {
        visible,
        same_package,
        bonus,
        file_use,
        dir_use,
        recent,
        frequent,
    }
}

struct Votes {
    total: Vec<f32>,
    count: Vec<f32>,
    largest: Vec<f32>,
}

fn votes(c: &Corpus, terms: &[(String, f32)], thm: &str, by_name: bool) -> Result<Votes> {
    let n = c.rows.len();
    let mut result = Votes {
        total: vec![0.; n],
        count: vec![0.; n],
        largest: vec![0.; n],
    };
    if c.examples.theorems.is_empty() {
        return Ok(result);
    }
    let (key, limit) = if by_name { ("tidx", 30) } else { ("sidx", 100) };
    let scores = channel(c, key)?.scores(terms, false).0;
    let ids = top(&scores, limit);
    let best = denominator(&scores);
    for j in ids {
        let row = c.examples.theorems[j] as usize;
        let proof = c.examples.get(j).context("missing proof")?;
        if scores[j] <= 0. || c.rows[row].name.as_ref() == thm {
            continue;
        }
        let w = scores[j] / best;
        let mut seen = HashSet::new();
        for &i in proof {
            let i = i as usize;
            if by_name && !seen.insert(i) {
                continue;
            }
            result.total[i] += w;
            result.count[i] += 1.;
            result.largest[i] = result.largest[i].max(w);
        }
    }
    Ok(result)
}

fn mask(mut scores: Vec<f32>, visible: &[bool]) -> Vec<f32> {
    for (s, &ok) in scores.iter_mut().zip(visible) {
        if !ok {
            *s = 0.;
        }
    }
    scores
}

fn denominator(scores: &[f32]) -> f32 {
    scores.iter().copied().fold(0., f32::max) + 1e-9
}

fn dense(
    c: &Corpus,
    models: Option<&mut Models>,
    state: &str,
    visible: &[bool],
) -> Result<Vec<f32>> {
    if !c.profile.starts_with("hpsearch") {
        return Ok(Vec::new());
    }
    let models = models.context("hpsearch requires matching state encoder")?;
    let q = models.state(state)?;
    ensure!(
        q.len() == 256 && c.hp.len() == c.rows.len(),
        "incompatible hpsearch vectors"
    );
    ensure!(q.iter().all(|s| s.is_finite()), "non-finite state vector");
    Ok(similarity(&c.hp, &q, visible, models.threads()))
}

// Split by rows only, keeping the reduction order independent of thread
// count. Skip inaccessible declarations and avoid spawning tiny tasks.
// Each worker expands at most one packed row into its own 1 KiB buffer.
fn similarity(matrix: &DenseRows, q: &[f32], visible: &[bool], threads: usize) -> Vec<f32> {
    let device = matrix.device_scores(q, visible);
    if !device.is_empty() {
        static FIRST_DISPATCH: std::sync::Once = std::sync::Once::new();
        FIRST_DISPATCH.call_once(|| {
            let backend = if cfg!(target_os = "macos") {
                "Metal"
            } else {
                "CUDA"
            };
            eprintln!("leanidx: {backend} dense scoring active");
        });
    }
    let mut out = vec![-1.; visible.len()];
    let workers = threads.min(visible.len() / 16384);
    let score = |base: usize, scores: &mut [f32]| {
        let mut scratch = [0.; 256];
        for (offset, dst) in scores.iter_mut().enumerate() {
            let id = base + offset;
            if visible[id] {
                if !device.is_empty() {
                    if let Some(value) = matrix.device_score(&device, id) {
                        *dst = value;
                        continue;
                    }
                }
                *dst = matrix
                    .row(id, &mut scratch)
                    .iter()
                    .zip(q)
                    .map(|(v, w)| v * w)
                    .sum::<f32>();
            }
        }
    };
    if workers <= 1 {
        score(0, &mut out)
    } else {
        let size = visible.len().div_ceil(workers);
        out.par_chunks_mut(size)
            .enumerate()
            .for_each(|(i, scores)| score(i * size, scores));
    }
    out
}

fn namespace(name: &str) -> Vec<&str> {
    let mut parts: Vec<_> = name.split('.').collect();
    parts.pop();
    parts
}

fn log_count(n: usize) -> f32 {
    (n as f64).ln_1p() as f32
}

#[allow(clippy::too_many_arguments)]
fn feature_rows(
    c: &Corpus,
    ids: &[usize],
    state: &str,
    file: &str,
    line: usize,
    thm: &str,
    scope: &Scope,
    b: &[f32],
    knn: &Votes,
    tn: &[f32],
    bn: &[f32],
    dense: &[f32],
    overlaps: &[u32],
) -> Result<Vec<Vec<f32>>> {
    let pidx = channel(c, "pidx")?;
    let goal = state
        .split('\n')
        .filter(|s| s.starts_with(['⊢', ' ']))
        .collect::<Vec<_>>()
        .join("\n");
    let bg = mask(
        pidx.scores(&terms(text_tokens(&goal, false)), false).0,
        &scope.visible,
    );
    let counts = pidx.counts();
    let bmax = denominator(b);
    let kmax = denominator(&knn.total);
    let bgmax = denominator(&bg);
    let tnmax = denominator(tn);
    let bnmax = denominator(bn);
    let rb = ranks(ids, b);
    let rk = ranks(ids, &knn.total);
    let ns = namespace(thm);
    let mut rows = Vec::with_capacity(ids.len());
    for (j, &i) in ids.iter().enumerate() {
        let row = &c.rows[i];
        let same = row.module.as_ref() == file;
        let (dist, logdist) = if same {
            let d = line.saturating_sub(row.line);
            (d as f32, log_count(d))
        } else {
            (-1., -1.)
        };
        let path = namespace(&row.name);
        let common = path.iter().zip(&ns).take_while(|(a, b)| a == b).count();
        let count = counts[i] as f32;
        let r = vec![
            b[i],
            b[i] / bmax,
            rb[j],
            bg[i],
            bg[i] / bgmax,
            knn.total[i],
            knn.total[i] / kmax,
            knn.largest[i],
            knn.count[i],
            rk[j],
            c.logpop[i],
            u8::from(same) as f32,
            dist,
            logdist,
            common as f32,
            path.len() as f32,
            u8::from(row.is_def) as f32,
            row.stmt.chars().count() as f32,
            overlaps[i] as f32 / (count + 1.),
            count,
            log_count(*scope.file_use.get(&i).unwrap_or(&0)),
            log_count(*scope.dir_use.get(&i).unwrap_or(&0)),
            tn[i],
            tn[i] / tnmax,
            bn[i],
            bn[i] / bnmax,
        ];
        rows.push(r);
    }
    if !dense.is_empty() {
        let rd = ranks(ids, dense);
        let best = ids
            .iter()
            .map(|&i| dense[i])
            .fold(f32::NEG_INFINITY, f32::max);
        for (j, &i) in ids.iter().enumerate() {
            rows[j].extend_from_slice(&[dense[i], dense[i] - best, rd[j]]);
        }
    }
    let structural = c.profile == "sparse-both";
    if structural || c.profile.ends_with("-bag") {
        printed::append(
            &mut rows,
            ids.iter().map(|&i| c.rows[i].stmt.as_str()),
            state,
            structural,
        );
    }
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub fn premises(
    c: &Corpus,
    mut models: Option<&mut Models>,
    state: &str,
    file: &str,
    line: usize,
    thm: &str,
    k: usize,
    exclude_private: bool,
) -> Result<Vec<(usize, f64)>> {
    if c.rows.is_empty() || k == 0 {
        return Ok(Vec::new());
    }
    // Keep proof-state whitespace stable across editors, JSON and state files.
    // Do not strip indentation or alter the indexed Lean source.
    let normalized;
    let state = if state.contains('\r') {
        normalized = state.replace("\r\n", "\n").replace('\r', "\n");
        normalized.as_str()
    } else {
        state
    };
    let local = scope(c, file, line, exclude_private);
    if !local.visible.iter().any(|&x| x) {
        return Ok(Vec::new());
    }
    let learned = c.profile != "baseline";
    let query = terms(text_tokens(state, false));
    let pidx = channel(c, "pidx")?;
    let (scores, overlap) = pidx.scores(&query, learned);
    let b = mask(scores, &local.visible);
    let mut knn = votes(c, &query, thm, false)?;
    knn.total = mask(knn.total, &local.visible);
    let mut ids = top(&b, 200);
    add_nonzero(&mut ids, &knn.total, None, 300);
    let (tn, bn) = if thm.is_empty() {
        (vec![0.; b.len()], vec![0.; b.len()])
    } else {
        let name = terms(name_tokens(thm));
        let tn = mask(votes(c, &name, thm, true)?.total, &local.visible);
        let bn = mask(pidx.scores(&name, false).0, &local.visible);
        add_nonzero(&mut ids, &tn, None, 100);
        ids.extend(top(&bn, 50));
        (tn, bn)
    };
    if local.bonus > 0. {
        add_nonzero(&mut ids, &b, Some(&local.same_package), 100);
        if !thm.is_empty() {
            add_nonzero(&mut ids, &bn, Some(&local.same_package), 50);
        }
    }
    ids.extend_from_slice(&local.recent);
    ids.extend_from_slice(&local.frequent);
    let dense = dense(c, models.as_deref_mut(), state, &local.visible)?;
    if !dense.is_empty() {
        ids.extend(top(&dense, 100));
    }
    ids.retain(|&i| local.visible[i]);
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let bonus: Vec<_> = ids
        .iter()
        .map(|&i| {
            if local.same_package[i] {
                local.bonus
            } else {
                0.
            }
        })
        .collect();
    let ranked = if learned {
        let features = feature_rows(
            c,
            &ids,
            state,
            file,
            line,
            thm,
            &local,
            &b,
            &knn,
            &tn,
            &bn,
            &dense,
            &overlap.context("missing token counts")?,
        )?;
        models
            .context("missing ranker")?
            .rank(&features, &bonus, k.saturating_add(1))?
    } else {
        let bmax = denominator(&b);
        let kmax = denominator(&knn.total);
        let scores: Vec<f64> = ids
            .iter()
            .zip(bonus)
            // Locality was calibrated for tree logits. On this normalized
            // scale even one full-strength channel must beat locality alone.
            .map(|(&i, adjustment)| {
                f64::from(b[i] / bmax + knn.total[i] / kmax) + adjustment.min(0.3)
            })
            .collect();
        argsort(&scores)
            .into_iter()
            .map(|i| (i, scores[i]))
            .collect()
    };
    Ok(ranked
        .into_iter()
        .map(|(offset, score)| (ids[offset], score))
        .filter(|&(i, _)| c.rows[i].name.as_ref() != thm)
        .take(k)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_short_pool_numpy_ties() {
        let mut s = [0f32; 16];
        s[10] = 1.;
        assert_eq!(
            argsort(&s),
            [10, 0, 2, 1, 4, 5, 6, 3, 7, 8, 9, 11, 12, 13, 14, 15]
        );
        assert_eq!(argsort(&s[..3]), [0, 1, 2]);
        assert!(argsort(&s[..0]).is_empty());
        assert_eq!(top(&s, 1), [10]);
        assert_eq!(top(&s[..1], 40), [0]);
    }
    #[test]
    fn preserves_large_pool_numpy_ties() {
        let s: Vec<f32> = (0..461).map(|i| ((i * 17 + i / 5) % 7) as f32).collect();
        let head = [
            457, 2, 409, 400, 411, 83, 85, 422, 328, 13, 15, 260, 258, 317, 304, 306,
        ];
        assert_eq!(
            &top(&[0.; 461], 100)[..8],
            &[440, 441, 442, 443, 444, 445, 446, 447]
        );
        assert_eq!(&top(&s, 100)[..16], &head);
        let sorted = argsort(&s);
        assert_eq!(&sorted[..16], &head);
        assert_eq!(&sorted[451..], &[396, 394, 407, 70, 57, 44, 289, 46, 9, 0]);
    }

    #[test]
    fn skewed_ties_at_candidate_boundary() {
        let scores: Vec<_> = (0..550)
            .map(|i| ((i * 7 + i * i * 11 + i / 7 + 127) % 3) as f32)
            .collect();
        let expected = [
            381, 353, 363, 361, 122, 360, 371, 357, 356, 105, 119, 127, 126, 125,
        ];
        assert_eq!(&top(&scores, 200)[186..], &expected);
        assert_eq!(&argsort(&scores)[186..200], &expected);
    }

    #[test]
    fn dense_rebind_skips_shadowed_and_remaps_interleaved_rows() {
        let block = std::sync::Arc::new(crate::engine::DenseBlock::Expanded(
            (0..768).map(|x| x as f32).collect(),
        ));
        let mut scratch = [0.; 256];
        let mut first = DenseRows::new(2);
        first.bind(block.clone(), &[1, -1, 0]).unwrap();
        assert_eq!(first.row(1, &mut scratch)[0], 0.);
        assert_eq!(first.row(0, &mut scratch)[0], 512.);
        let mut next = DenseRows::new(3);
        next.bind(block.clone(), &[0, 2, 1]).unwrap();
        assert_eq!(next.row(2, &mut scratch)[0], 256.);
        assert_eq!(
            next.row(1, &mut scratch).as_ptr(),
            first.row(0, &mut scratch).as_ptr()
        );
        assert!(next.bind(block, &[0, 1, 2]).is_err());
    }

    #[test]
    fn similarity_respects_scope_and_thread_count() {
        let rows = 32769;
        let mut data = vec![0.; rows * 256];
        for (i, row) in data.chunks_mut(256).enumerate() {
            row[i % 256] = 1.;
        }
        let query: Vec<_> = (0..256).map(|i| i as f32 / 256.).collect();
        let visible: Vec<_> = (0..rows).map(|i| i % 3 != 0).collect();
        let mut matrix = DenseRows::new(rows);
        matrix
            .bind(
                std::sync::Arc::new(crate::engine::DenseBlock::Expanded(data)),
                &(0..rows as i32).collect::<Vec<_>>(),
            )
            .unwrap();
        let scores = similarity(&matrix, &query, &visible, 2);
        assert_eq!(scores, similarity(&matrix, &query, &visible, 1));
        assert_eq!(scores[0], -1.);
        assert_eq!(scores[rows - 2], 255. / 256.);
        assert_eq!(scores[rows - 1], 0.);
    }

    // This opt-in hardware check must fail if the driver is unavailable or
    // dispatch falls back. Uses no model artifacts or Lean installations.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "requires a real Metal device"]
    fn metal_dense_reader() {
        verify_dense_reader(crate::engine::DenseBackend::Metal, "metal");
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    ))]
    #[test]
    #[ignore = "requires a real CUDA device"]
    fn cuda_dense_reader() {
        use crate::engine::{DenseBackend, DenseBlock};
        use half::f16;
        use std::sync::Arc;
        verify_dense_reader(DenseBackend::Cuda, "cuda");

        // A hidden row overflows on the device. Visible rows are finite
        // even for the largest query component. Retry this very request.
        let mut data = vec![f16::from_bits(1); 4097 * 256];
        data[0] = f16::MAX;
        let mut reader = DenseRows::new(4097);
        let block = DenseBlock::Packed(data).for_backend(DenseBackend::Cuda);
        reader
            .bind(Arc::new(block), &(0..4097).collect::<Vec<_>>())
            .unwrap();
        let mut mask = vec![true; 4097];
        mask[0] = false;
        let mut q = [0.; 256];
        q[0] = 1.;
        let min = f16::from_bits(1).to_f32();
        assert_eq!(reader.device_scores(&q, &mask)[0][1], min);
        q[0] = f32::MAX;
        let scores = similarity(&reader, &q, &mask, 4);
        assert_eq!(scores[0], -1.);
        assert!(scores[1..].iter().all(|&x| x == min * f32::MAX));
        assert!(reader.device_scores(&[1.; 256], &mask).is_empty());
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    ))]
    #[test]
    #[ignore = "run with CUDA_VISIBLE_DEVICES=-1"]
    fn cuda_without_device() {
        use crate::engine::{DenseBackend, DenseBlock};
        use half::f16;
        let block = DenseBlock::Packed(vec![f16::ONE; 4096 * 256]).for_backend(DenseBackend::Cuda);
        assert!(matches!(block, DenseBlock::Packed(_)));
        let mut reader = DenseRows::new(4096);
        reader
            .bind(std::sync::Arc::new(block), &(0..4096).collect::<Vec<_>>())
            .unwrap();
        assert_eq!(
            similarity(&reader, &[1.; 256], &[true; 4096], 4),
            vec![256.; 4096]
        );
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            any(target_os = "linux", target_os = "windows"),
            target_arch = "x86_64"
        )
    ))]
    fn verify_dense_reader(backend: crate::engine::DenseBackend, name: &str) {
        use crate::engine::DenseBlock;
        use half::f16;
        use std::{sync::Arc, time::Instant};

        assert!(DenseBlock::accelerated());
        let label = name.to_ascii_uppercase();
        // Synthetic values with the block sizes of a local Mathlib snapshot.
        let layouts = [
            &[65_539usize][..],
            &[
                13_158, 14_841, 15_059, 15_599, 15_677, 15_905, 15_926, 16_030, 16_369, 16_505,
                16_534, 16_791, 16_832, 17_547, 17_783, 17_845,
            ][..],
        ];
        // One declaration is shadowed, leaving exactly 4K, 8K, ... device rows.
        let sweep: &[&[usize]] = if name == "cuda" {
            &[&[4097], &[8193], &[16385], &[32769]]
        } else {
            &[]
        };
        for sizes in layouts.into_iter().chain(sweep.iter().copied()) {
            let n: usize = sizes.iter().sum();
            let mut seed = 42u32;
            let mut next = || {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 8) as f32 / 16777216.0 - 0.5) * 0.2
            };
            let mut cpu = Vec::new();
            let mut gpu = Vec::new();
            let mut prepare = std::time::Duration::ZERO;
            for &size in sizes {
                let packed = (0..size * 256)
                    .map(|_| f16::from_f32(next()))
                    .collect::<Vec<_>>();
                cpu.push(Arc::new(DenseBlock::Packed(packed.clone())));
                let start = Instant::now();
                let block = DenseBlock::Packed(packed).for_backend(backend);
                prepare += start.elapsed();
                assert!(
                    !matches!(block, DenseBlock::Packed(_)),
                    "{label} upload failed"
                );
                gpu.push(Arc::new(block));
            }
            println!(
                "{label} blocks={} prepare_ms={:.3} rows={n}",
                sizes.len(),
                prepare.as_secs_f64() * 1000.
            );
            let small =
                Arc::new(DenseBlock::Packed(vec![f16::from_f32(0.05); 256]).for_backend(backend));
            assert!(matches!(*small, DenseBlock::Packed(_)));
            let bind = |blocks: &[Arc<DenseBlock>], local: usize| {
                let mut matrix = DenseRows::new(n);
                let mut targets = (0..n as i32).rev().collect::<Vec<_>>();
                targets[n - 1 - local] = -1;
                let mut base = 0;
                for (block, &size) in blocks.iter().zip(sizes) {
                    matrix
                        .bind(block.clone(), &targets[base..base + size])
                        .unwrap();
                    base += size;
                }
                matrix.bind(small.clone(), &[local as i32]).unwrap();
                matrix
            };
            let visible = (0..n).map(|i| n < 65_539 || i % 7 != 0).collect::<Vec<_>>();
            let query = (0..256).map(|_| next()).collect::<Vec<_>>();
            let reference = bind(&cpu, 1);
            let reader = bind(&gpu, 1);
            let check = |cpu: &DenseRows, gpu: &DenseRows, q: &[f32], scope: &[bool]| {
                let expected = similarity(cpu, q, scope, 1);
                let actual = similarity(gpu, q, scope, 4);
                let different = actual
                    .iter()
                    .zip(&expected)
                    .filter(|(a, b)| a.to_bits() != b.to_bits())
                    .count();
                let error = actual
                    .iter()
                    .zip(&expected)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                println!("{label} different={different} max_error={error}");
                assert_eq!(top(&actual, 40), top(&expected, 40));
                assert_eq!(top(&actual, 100), top(&expected, 100));
                assert_eq!(different, 0);
            };
            let measure = |scope: &str, mask: &[bool]| {
                for (scan, matrix, threads) in [
                    ("cpu1", &reference, 1),
                    ("cpu4", &reference, 4),
                    (name, &reader, 4),
                ] {
                    let mut times = Vec::new();
                    for _ in 0..24 {
                        let t = Instant::now();
                        std::hint::black_box(similarity(matrix, &query, mask, threads));
                        times.push(t.elapsed().as_secs_f64() * 1000.);
                    }
                    let first = times[0];
                    let warm = &mut times[3..];
                    warm.sort_by(f64::total_cmp);
                    println!(
                        "{label} scan={scan} rows={n} median_ms={:.3} p95_ms={:.3} first_ms={first:.3} scope={scope}",
                        warm[10], warm[19]
                    );
                }
            };
            measure("broad", &visible);
            let scores = reader.device_scores(&query, &visible);
            assert_eq!(scores.len(), sizes.len() + 1);
            for (group, size) in scores.iter().zip(sizes) {
                assert_eq!(group.len(), *size);
            }
            assert!(scores.last().unwrap().is_empty());
            if sizes.len() > 1 {
                let mut partial = visible.clone();
                partial[n - sizes[0]..].fill(false);
                let selected = reader.device_scores(&query, &partial);
                assert!(selected[0].is_empty());
                assert_eq!(selected[1].len(), sizes[1]);
                check(&reference, &reader, &query, &partial);
            }
            check(&reference, &reader, &query, &visible);
            let query2 = (0..256).map(|_| next()).collect::<Vec<_>>();
            check(&bind(&cpu, n - 2), &bind(&gpu, n - 2), &query2, &visible);
            let narrow = (0..n).map(|i| i % 128 == 0).collect::<Vec<_>>();
            assert!(reader.device_scores(&query, &narrow).is_empty());
            check(&reference, &reader, &query, &narrow);
            measure("narrow", &narrow);
            if name == "cuda" && n == 65_539 {
                for (scope, stride) in [("eighth", 8), ("quarter", 4)] {
                    let mask = (0..n).map(|i| i % stride == 0).collect::<Vec<_>>();
                    assert!(!reader.device_scores(&query, &mask).is_empty());
                    check(&reference, &reader, &query, &mask);
                    measure(scope, &mask);
                }
            }
            assert!(!reader.device_scores(&query, &visible).is_empty());
            // Inject invalid output to exercise the circuit breaker and CPU readback.
            assert!(reader.device_scores(&[f32::NAN; 256], &visible).is_empty());
            assert!(reader.device_scores(&query, &visible).is_empty());
            check(&reference, &reader, &query, &visible);
        }
        println!("{label} reader verification passed");
    }
}
