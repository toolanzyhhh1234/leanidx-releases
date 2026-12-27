//! A snapshot carries at most one bounded edit stream against an immutable
//! full graph. All offsets refer to the base, never to a previous edit.
use crate::engine::{hex, valid_sha, Archive};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::ops::Range;

pub const FORMAT: &str = "leanidx-source-6";
pub const LIMIT: usize = 4 << 20;
const MAX_EDITS: usize = 4096;

pub struct Delta {
    pub base: String,
    pub raw: Vec<u8>,
    pub sha: String,
}

pub fn base_id(info: &Value) -> Result<&str> {
    let key = if info["format"] == FORMAT {
        "graph_base"
    } else {
        "dependency_graph"
    };
    info[key]
        .as_str()
        .filter(|s| valid_sha(s))
        .context("invalid graph ID")
}

impl Delta {
    pub fn read(info: &Value, archive: &mut Archive) -> Result<Option<Self>> {
        if info["format"] != FORMAT {
            return Ok(None);
        }
        let base = base_id(info)?.to_owned();
        let raw = archive.bytes("graph_delta", LIMIT)?;
        let sha = hex(&raw);
        ensure!(
            !raw.is_empty() && info["graph_delta_sha256"] == sha,
            "invalid graph delta"
        );
        Ok(Some(Self { base, raw, sha }))
    }

    pub fn apply(&self, base: Vec<u8>) -> Result<Vec<u8>> {
        self.apply_with_origins(base, |_, _| {})
    }

    // Each edit is start, end, replacement length (little-endian u32),
    // followed by replacement bytes. Reject overlap, truncation, excessive
    // fragmentation and expansion before allocating the result.
    pub fn apply_with_origins(
        &self,
        mut base: Vec<u8>,
        mut copied: impl FnMut(Range<usize>, usize),
    ) -> Result<Vec<u8>> {
        let mut edits = Vec::new();
        let original = base.len();
        let mut size = original;
        let mut shift = 0;
        let mut cursor = 0;
        let mut raw = self.raw.as_slice();
        while !raw.is_empty() {
            ensure!(edits.len() < MAX_EDITS, "too many graph edits");
            let (header, tail) = raw.split_at_checked(12).context("short graph edit")?;
            let field = |i| u32::from_le_bytes(header[i..i + 4].try_into().unwrap()) as usize;
            let (start, end, n) = (field(0), field(4), field(8));
            ensure!(
                cursor <= start && start <= end && end <= base.len(),
                "invalid graph edit range"
            );
            let (replacement, rest) = tail
                .split_at_checked(n)
                .context("short graph edit payload")?;
            size = size - (end - start) + n;
            shift = shift.max(size.saturating_sub(original));
            edits.push((cursor..start, replacement));
            cursor = end;
            raw = rest;
        }
        ensure!((2..=1 << 30).contains(&size), "invalid graph size");
        // Shift the source by the maximum prefix growth, then compact
        // forward. No write can reach the next unread range. Each byte
        // moves at most twice, even with alternating inserts and deletes.
        edits.push((cursor..original, &[]));
        if shift != 0 {
            base.try_reserve_exact(shift)?;
            base.resize(original + shift, 0);
            base.copy_within(..original, shift);
        }
        let mut dest = 0;
        for (keep, replacement) in edits {
            if !keep.is_empty() {
                copied(dest..dest + keep.len(), keep.start);
                base.copy_within(keep.start + shift..keep.end + shift, dest);
            }
            dest += keep.len();
            base[dest..dest + replacement.len()].copy_from_slice(replacement);
            dest += replacement.len();
        }
        debug_assert_eq!(dest, size);
        base.truncate(size);
        Ok(base)
    }
}

// Unchanged JSON values are anchors. Emit only the intervening gaps that
// differ, including punctuation and replacement keys. Fall back to a full
// object for large or fragmented updates.
pub struct Builder<'a> {
    base: &'a [u8],
    cursor: usize,
    pending: Vec<u8>,
    raw: Vec<u8>,
    count: usize,
}

impl<'a> Builder<'a> {
    pub fn new(base: &'a [u8]) -> Self {
        Self {
            base,
            cursor: 0,
            pending: Vec::new(),
            raw: Vec::new(),
            count: 0,
        }
    }
    fn flush(&mut self, end: usize) -> Option<()> {
        let prior = self.base.get(self.cursor..end)?;
        if prior != self.pending {
            self.count += 1;
            if self.count > MAX_EDITS || self.raw.len() + 12 + self.pending.len() > LIMIT {
                return None;
            }
            for v in [self.cursor, end, self.pending.len()] {
                self.raw
                    .extend_from_slice(&u32::try_from(v).ok()?.to_le_bytes());
            }
            self.raw.extend_from_slice(&self.pending);
        }
        self.pending.clear();
        Some(())
    }
    pub fn push(&mut self, bytes: &[u8], origin: Option<Range<usize>>) -> Option<()> {
        if let Some(range) = origin {
            if self.cursor <= range.start && self.base.get(range.clone())? == bytes {
                self.flush(range.start)?;
                self.cursor = range.end;
                return Some(());
            }
        }
        if self.pending.len() + bytes.len() > LIMIT {
            return None;
        }
        self.pending.extend_from_slice(bytes);
        Some(())
    }
    pub fn finish(mut self, base: &str) -> Option<Delta> {
        self.flush(self.base.len())?;
        if self.raw.is_empty() || self.raw.len() >= self.base.len() {
            return None;
        }
        Some(Delta {
            base: base.to_owned(),
            sha: hex(&self.raw),
            raw: self.raw,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separated_edits_preserve_the_exact_bytes() {
        let mut base = vec![b'a'; 200];
        base[80..90].fill(b'b');
        let mut writer = Builder::new(&base);
        writer.push(b"first", None).unwrap();
        writer.push(&base[10..80], Some(10..80)).unwrap();
        writer.push(b"changed", Some(80..90)).unwrap();
        writer.push(&base[90..], Some(90..200)).unwrap();
        writer.push(b"last", None).unwrap();
        let delta = writer.finish(&hex(&base)).unwrap();
        assert_eq!(
            delta.apply(base.clone()).unwrap(),
            [
                b"first".as_slice(),
                &base[10..80],
                b"changed",
                &base[90..],
                b"last"
            ]
            .concat()
        );
        assert!(Builder::new(b"[]").finish("unused").is_none());
        assert!(Builder::new(&base)
            .push(&vec![0; LIMIT + 1], None)
            .is_none());
    }

    #[test]
    fn prefix_growth_and_shrinkage_match_out_of_place_edits() {
        let base: Vec<_> = (0..=255).collect();
        for n in [0, 1, 9, 33, 64] {
            for m in [0, 3, 21, 50] {
                let mut builder = Builder::new(&base);
                let mut expected = Vec::new();
                for (offset, add, keep) in [(0, n, 9..60), (60, m, 95..150), (150, n, 170..256)] {
                    let replacement = vec![42; add];
                    builder
                        .push(&replacement, Some(offset..keep.start))
                        .unwrap();
                    builder
                        .push(&base[keep.clone()], Some(keep.clone()))
                        .unwrap();
                    expected.extend(replacement);
                    expected.extend_from_slice(&base[keep]);
                }
                let delta = builder.finish(&hex(&base)).unwrap();
                assert_eq!(delta.apply(base.clone()).unwrap(), expected);
            }
        }
    }

    #[test]
    fn invalid_offsets_and_lengths_fail_closed() {
        for words in [
            vec![1],
            vec![2, 1, 0],
            vec![0, 11, 0],
            vec![1, 2, u32::MAX],
            vec![2, 5, 0, 4, 7, 0],
            vec![0; (MAX_EDITS + 1) * 3],
        ] {
            let d = Delta {
                base: String::new(),
                sha: String::new(),
                raw: words.into_iter().flat_map(u32::to_le_bytes).collect(),
            };
            assert!(d.apply(b"0123456789".to_vec()).is_err());
        }
    }
}
