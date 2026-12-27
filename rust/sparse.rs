//! Share raw term-major blocks across snapshots. Bind each to current
//! global row numbers and exclude inactive postings from both DF and scores.
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

type Result<T> = std::result::Result<T, &'static str>;

/// Little-endian arrays from the data-only snapshot. No alignment assumptions.
pub struct Shard<'a> {
    pub terms: &'a [u8],
    pub lengths: &'a [u8],
    pub ptr: &'a [u8],
    pub indices: &'a [u8],
    pub tf: &'a [u8],
    pub target: &'a [u8],
}

fn words(bytes: &[u8]) -> Result<impl ExactSizeIterator<Item = u32> + '_> {
    if !bytes.len().is_multiple_of(4) {
        return Err("partial 32-bit word");
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])))
}

#[derive(Clone, Copy)]
struct Posting {
    row: u32,
    tf: f32,
}

/// Package-local IDs usually fit in 16 bits, and token counts are small
/// integers. Select the representation once per validated block. Older or
/// custom indexes with fractional counts retain the original float32 values.
enum Postings {
    Compact(Vec<[u8; 3]>),
    Wide(Vec<Posting>),
}

impl Postings {
    fn get(&self, i: usize) -> Posting {
        match self {
            Self::Compact(values) => {
                let [a, b, tf] = values[i];
                Posting {
                    row: u16::from_le_bytes([a, b]) as u32,
                    tf: tf as f32,
                }
            }
            Self::Wide(values) => values[i],
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Compact(v) => v.len(),
            Self::Wide(v) => v.len(),
        }
    }
}

/// Sorted UTF-8 keys in one pool with two 32-bit offsets per term.
/// The last offset pair is a sentinel, including in an empty shard.
pub struct Block {
    lengths: Vec<f32>,
    counts: OnceLock<Vec<u32>>,
    pool: Vec<u8>,
    offsets: Vec<(u32, u32)>,
    postings: Postings,
}

impl Block {
    fn push_offset(&mut self, start: usize) -> Result<()> {
        self.offsets.push((
            self.pool
                .len()
                .try_into()
                .map_err(|_| "term pool too large")?,
            start.try_into().map_err(|_| "too many postings")?,
        ));
        Ok(())
    }

    fn counts(&self) -> &[u32] {
        self.counts.get_or_init(|| {
            let mut counts = vec![0; self.lengths.len()];
            // The last posting offset was checked to fit in u32 on load.
            for i in 0..self.postings.len() {
                counts[self.postings.get(i).row as usize] += 1;
            }
            counts
        })
    }

    fn lookup(&self, word: &[u8]) -> Range<usize> {
        let (mut lo, mut hi) = (0, self.offsets.len() - 1);
        while lo < hi {
            let i = lo + (hi - lo) / 2;
            let (a, start) = self.offsets[i];
            let (b, end) = self.offsets[i + 1];
            match self.pool[a as usize..b as usize].cmp(word) {
                Ordering::Less => lo = i + 1,
                Ordering::Greater => hi = i,
                Ordering::Equal => return start as usize..end as usize,
            }
        }
        0..0
    }
}

impl Block {
    /// A block uses package-local row numbers for its whole lifetime.
    pub fn read(raw: Shard<'_>) -> Result<Self> {
        let terms: Vec<crate::Text> =
            serde_json::from_slice(raw.terms).map_err(|_| "invalid vocabulary")?;
        let ptr: Vec<_> = words(raw.ptr)?.collect();
        let ids: Vec<_> = words(raw.indices)?.collect();
        let tf: Vec<_> = words(raw.tf)?.map(f32::from_bits).collect();

        let lengths: Vec<_> = words(raw.lengths)?.map(f32::from_bits).collect();
        if ptr.len() != terms.len() + 1
            || ptr[0] != 0
            || ptr[terms.len()] as usize != ids.len()
            || ptr.windows(2).any(|w| w[1] < w[0])
            || tf.len() != ids.len()
            || lengths.len() != words(raw.target)?.len()
            || lengths.iter().any(|x| !x.is_finite() || *x < 0.)
        {
            return Err("inconsistent posting dimensions");
        }
        // Most comparisons are decided by the first eight bytes. Keep those
        // inline during sorting, comparing the full UTF-8 keys on ties (even
        // for short keys with embedded NULs). The index keeps no sort keys.
        let mut order: Vec<_> = terms
            .iter()
            .enumerate()
            .map(|(i, term)| {
                let bytes = term.0.as_bytes();
                let n = bytes.len().min(8);
                let mut head = [0; 8];
                head[..n].copy_from_slice(&bytes[..n]);
                (u64::from_be_bytes(head), i)
            })
            .collect();
        order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| terms[a.1].cmp(&terms[b.1])));
        if order
            .windows(2)
            .any(|w| w[0].0 == w[1].0 && terms[w[0].1] == terms[w[1].1])
        {
            return Err("duplicate term");
        }
        if ids.iter().any(|&row| row as usize >= lengths.len()) {
            return Err("invalid local row");
        }
        if tf.iter().any(|&v| !(v * 2.2).is_finite() || v <= 0.0) {
            return Err("invalid term frequency");
        }
        let postings = if lengths.len() <= u16::MAX as usize + 1
            && tf.iter().all(|&v| v == (v as u8) as f32)
        {
            Postings::Compact(Vec::with_capacity(ids.len()))
        } else {
            Postings::Wide(Vec::with_capacity(ids.len()))
        };
        // Avoid repeated allocation and copying in the long-lived server.
        let mut block = Block {
            counts: OnceLock::new(),
            lengths,
            pool: Vec::with_capacity(terms.iter().map(|t| t.0.len()).sum()),
            offsets: Vec::with_capacity(terms.len() + 1),
            postings,
        };
        for (_, i) in order {
            let start = ptr[i] as usize;
            let end = ptr[i + 1] as usize;
            let before = block.postings.len();
            if ids[start..end].windows(2).any(|w| w[0] >= w[1]) {
                return Err("unsorted or duplicate posting");
            }
            match &mut block.postings {
                Postings::Compact(v) => v.extend((start..end).map(|j| {
                    let [a, b] = (ids[j] as u16).to_le_bytes();
                    [a, b, tf[j] as u8]
                })),
                Postings::Wide(v) => v.extend((start..end).map(|j| Posting {
                    row: ids[j],
                    tf: tf[j],
                })),
            }
            if before != block.postings.len() {
                block.push_offset(before)?;
                block.pool.extend_from_slice(terms[i].0.as_bytes());
            }
        }
        block.push_offset(block.postings.len())?;
        block.offsets.shrink_to_fit();
        block.pool.shrink_to_fit();
        Ok(block)
    }
}

struct BoundBlock {
    data: Arc<Block>,
    rows: Vec<u32>,
    masked: bool,
}

pub struct Builder {
    lengths: Vec<f32>,
    blocks: Vec<BoundBlock>,
}

impl Builder {
    pub fn new(n: usize) -> Result<Self> {
        if n > 5_000_000 {
            return Err("too many declarations");
        }
        Ok(Self {
            lengths: vec![-1.0; n],
            blocks: Vec::new(),
        })
    }

    pub fn add(&mut self, raw: Shard<'_>) -> Result<Arc<Block>> {
        let target = raw.target;
        let block = Arc::new(Block::read(raw)?);
        self.bind(block.clone(), target)?;
        Ok(block)
    }

    pub fn bind(&mut self, data: Arc<Block>, target: &[u8]) -> Result<()> {
        let rows: Vec<_> = words(target)?.collect();
        if rows.len() != data.lengths.len() {
            return Err("inconsistent row mapping");
        }
        for (i, &row) in rows.iter().enumerate() {
            if row == u32::MAX {
                continue;
            }
            let slot = self
                .lengths
                .get_mut(row as usize)
                .ok_or("invalid global row")?;
            if *slot >= 0.0 {
                return Err("duplicate global row");
            }
            *slot = data.lengths[i];
        }
        let masked = rows.contains(&u32::MAX);
        self.blocks.push(BoundBlock { data, rows, masked });
        Ok(())
    }

    pub fn lengths(&self) -> Result<&[f32]> {
        if self.lengths.iter().any(|v| *v < 0.0) {
            return Err("missing row");
        }
        Ok(&self.lengths)
    }

    /// The host supplies the normalization array to retain NumPy's exact
    /// float32 mean and rounding, including when global declaration order changes.
    pub fn finish(self, norm: &[f32]) -> Result<Index> {
        if norm.len() != self.lengths()?.len() || norm.iter().any(|v| !v.is_finite() || *v <= 0.0) {
            return Err("invalid length normalization");
        }
        Ok(Index {
            blocks: self.blocks,
            norm: norm.to_vec(),
        })
    }
}

pub struct Index {
    blocks: Vec<BoundBlock>,
    norm: Vec<f32>,
}

impl Index {
    /// Only the premise overlap channel needs distinct-term counts.
    pub fn counts(&self) -> Vec<u32> {
        let mut out = vec![0; self.norm.len()];
        for block in &self.blocks {
            for (&row, &count) in block.rows.iter().zip(block.data.counts()) {
                if row != u32::MAX {
                    out[row as usize] = count;
                }
            }
        }
        out
    }

    /// Terms are distinct, in first-occurrence order. Keep accumulation order
    /// stable because candidate selection is sensitive to tied float32 scores.
    pub fn scores(&self, terms: &[(String, f32)], overlap: bool) -> (Vec<f32>, Option<Vec<u32>>) {
        let n = self.norm.len();
        let mut out = vec![0.0; n];
        let mut hits = overlap.then(|| vec![0; n]);
        let mut columns = Vec::with_capacity(self.blocks.len());
        for (term, weight) in terms {
            columns.clear();
            let mut df = 0;
            for block in &self.blocks {
                let col = block.data.lookup(term.as_bytes());
                df += if block.masked {
                    col.clone()
                        .filter(|&i| {
                            block.rows[block.data.postings.get(i).row as usize] != u32::MAX
                        })
                        .count()
                } else {
                    col.len()
                };
                columns.push((block, col));
            }
            if df == 0 {
                continue;
            }
            let idf = (1.0 + ((n - df) as f64 + 0.5) / (df as f64 + 0.5)).ln() as f32;
            for (block, col) in columns.drain(..) {
                for i in col {
                    let p = block.data.postings.get(i);
                    let id = block.rows[p.row as usize];
                    if id == u32::MAX {
                        continue;
                    }
                    let row = id as usize;
                    let tf = p.tf * 2.2 / (p.tf + self.norm[row]);
                    out[row] += tf * idf * weight;
                    if let Some(ref mut v) = hits {
                        v[row] += 1;
                    }
                }
            }
        }
        (out, hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(
        builder: &mut Builder,
        names: &str,
        ptr: &[u32],
        ids: &[u32],
        tf: &[f32],
        rows: &[u32],
    ) -> Result<()> {
        let pack = |values: &[u32]| {
            values
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let frequencies: Vec<_> = tf.iter().map(|v| v.to_bits()).collect();
        builder
            .add(Shard {
                terms: names.as_bytes(),
                ptr: &pack(ptr),
                indices: &pack(ids),
                tf: &pack(&frequencies),
                lengths: &pack(&vec![1f32.to_bits(); rows.len()]),
                target: &pack(rows),
            })
            .map(|_| ())
    }

    #[test]
    fn global_df_remapping_and_overlap() {
        let mut builder = Builder::new(3).unwrap();
        add(
            &mut builder,
            r#"["β","a","ab"]"#,
            &[0, 2, 3, 4],
            &[0, 1, 0, 1],
            &[2., 5., 1., 1.],
            &[2, u32::MAX],
        )
        .unwrap();
        add(
            &mut builder,
            r#"["β","ab"]"#,
            &[0, 1, 2],
            &[1, 0],
            &[1., 1.],
            &[0, 1],
        )
        .unwrap();
        let index = builder.finish(&[1.2; 3]).unwrap();
        let (out, hits) = index.scores(
            &[("β".into(), 1.), ("a".into(), 0.5), ("absent".into(), 1.)],
            true,
        );
        let common = (1.0f64 + 1.5 / 2.5).ln() as f32;
        let rare = (1.0f64 + 2.5 / 1.5).ln() as f32;
        assert_eq!(out, [0., common, 4.4 / 3.2 * common + rare * 0.5]);
        assert_eq!(hits.unwrap(), [0, 1, 2]);
        assert_eq!(index.counts(), [1, 1, 2]);
    }

    #[test]
    fn equal_prefixes_escapes_and_padding_keep_exact_ranges() {
        let mut builder = Builder::new(6).unwrap();
        add(
            &mut builder,
            r#"["12345678b","a\u0000","12345678","a","12345678a","β\""]"#,
            &[0, 1, 2, 3, 4, 5, 6],
            &[0, 1, 2, 3, 4, 5],
            &[1.; 6],
            &[0, 1, 2, 3, 4, 5],
        )
        .unwrap();
        let index = builder.finish(&[1.2; 6]).unwrap();
        for (i, word) in ["12345678b", "a\0", "12345678", "a", "12345678a", "β\""]
            .iter()
            .enumerate()
        {
            let mut hits = vec![0; 6];
            hits[i] = 1;
            assert_eq!(
                index.scores(&[(word.to_string(), 1.)], true).1.unwrap(),
                hits
            );
        }
        assert!(add(
            &mut Builder::new(0).unwrap(),
            r#"["a","\u0061"]"#,
            &[0, 0, 0],
            &[],
            &[],
            &[]
        )
        .is_err());
    }

    #[test]
    fn compact_boundaries_and_exact_fallbacks() {
        for (row, tf, compact) in [
            (65535, 255., true),
            (65536, 1., false),
            (1, 256., false),
            (1, 1.125, false),
        ] {
            let mut rows = vec![u32::MAX; row + 1];
            rows[row] = 0;
            let mut builder = Builder::new(1).unwrap();
            add(
                &mut builder,
                r#"["x"]"#,
                &[0, 1],
                &[row as u32],
                &[tf],
                &rows,
            )
            .unwrap();
            let index = builder.finish(&[1.2]).unwrap();
            let data = &index.blocks[0].data;
            assert_eq!(matches!(data.postings, Postings::Compact(_)), compact);
            assert_eq!(data.postings.get(0).tf, tf);
            assert!(data.counts.get().is_none());
            assert_eq!(index.counts(), [1]);
            assert_eq!(index.scores(&[("x".into(), 1.)], true).1.unwrap(), [1]);
        }
    }

    #[test]
    fn rejects_corrupt_columns_and_maps() {
        let bad = |terms: &str, ptr: &[u32], ids: &[u32], tf: &[f32], rows: &[u32]| {
            assert!(add(&mut Builder::new(2).unwrap(), terms, ptr, ids, tf, rows).is_err());
        };
        bad(r#"["x"]"#, &[0, 1], &[65536], &[1.], &[0]);
        bad("[]", &[1], &[], &[], &[]);
        bad(r#"["x","x"]"#, &[0, 0, 0], &[], &[], &[0]);
        bad(r#"["x"]"#, &[0, 1], &[2], &[1.], &[0]);
        bad(r#"["x"]"#, &[0, 2], &[0, 0], &[1., 1.], &[0]);
        bad(r#"["x"]"#, &[0, 1], &[0], &[f32::NAN], &[0]);
        bad("[]", &[0], &[], &[], &[0, 0]);
        bad("[]", &[0], &[], &[], &[2]);
        assert!(words(&[0, 0, 0]).is_err());
        assert!(Builder::new(1).unwrap().finish(&[1.]).is_err());
    }

    #[test]
    fn empty_index() {
        let index = Builder::new(0).unwrap().finish(&[]).unwrap();
        assert_eq!(index.scores(&[("x".into(), 1.)], false), (vec![], None));
    }
}
