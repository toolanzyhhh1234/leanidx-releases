//! Read the fixed, numeric, single-output LightGBM models used by leanidx.
//! Model hashes are checked before parsing. No model-supplied code, objective
//! function or shared library is evaluated. We need untransformed scores.
use anyhow::{ensure, Context, Result};
use std::collections::HashMap;

struct Split {
    feature: usize,
    threshold: f64,
    left: i32,
    right: i32,
}

struct Tree {
    splits: Vec<Split>,
    leaves: Vec<f64>,
}

pub(super) struct Forest {
    width: usize,
    trees: Vec<Tree>,
}

fn values<T: std::str::FromStr>(
    fields: &HashMap<&str, &str>,
    key: &str,
    n: usize,
) -> Result<Vec<T>> {
    let field = fields.get(key).with_context(|| format!("missing {key}"))?;
    let values: Vec<_> = field
        .split_ascii_whitespace()
        .map(|x| {
            x.parse::<T>()
                .ok()
                .with_context(|| format!("invalid {key}"))
        })
        .collect::<Result<_>>()?;
    ensure!(values.len() == n, "unexpected {key} count");
    Ok(values)
}

impl Tree {
    fn read(text: &str, width: usize) -> Result<Self> {
        let fields: HashMap<_, _> = text.lines().filter_map(|l| l.split_once('=')).collect();
        ensure!(
            fields.get("num_cat") == Some(&"0"),
            "unsupported categorical splits"
        );
        let count = values::<usize>(&fields, "num_leaves", 1)?[0];
        ensure!((1..=65536).contains(&count), "invalid leaf count");
        let n = count - 1;
        let cols = values::<usize>(&fields, "split_feature", n)?;
        let cuts = values::<f64>(&fields, "threshold", n)?;
        let types = values::<u8>(&fields, "decision_type", n)?;
        let left = values::<i32>(&fields, "left_child", n)?;
        let right = values::<i32>(&fields, "right_child", n)?;
        let leaves = values::<f64>(&fields, "leaf_value", count)?;
        ensure!(leaves.iter().all(|x| x.is_finite()), "invalid leaf");
        let mut splits = Vec::with_capacity(n);
        for i in 0..n {
            // The frozen models contain finite numeric <= comparisons only.
            ensure!(
                cols[i] < width && cuts[i].is_finite() && types[i] == 2,
                "invalid split"
            );
            // LightGBM appends interior nodes after their parents. Requiring
            // forward edges keeps inference bounded without a cycle detector.
            for child in [left[i], right[i]] {
                ensure!(
                    (child < 0 && (!child as usize) < count)
                        || (child > i as i32 && child < n as i32),
                    "invalid tree edge"
                );
            }
            splits.push(Split {
                feature: cols[i],
                threshold: cuts[i],
                left: left[i],
                right: right[i],
            });
        }
        Ok(Self { splits, leaves })
    }

    #[inline]
    fn score(&self, row: &[f32]) -> f64 {
        if self.splits.is_empty() {
            return self.leaves[0];
        }
        let mut node: i32 = 0;
        while node >= 0 {
            let split = &self.splits[node as usize];
            node = if f64::from(row[split.feature]) <= split.threshold {
                split.left
            } else {
                split.right
            };
        }
        self.leaves[(!node) as usize]
    }
}

impl Forest {
    pub(super) fn read(model: &[u8], width: usize) -> Result<Self> {
        let model = std::str::from_utf8(model)?;
        let (body, _) = model
            .split_once("\nend of trees")
            .context("incomplete ranker")?;
        let mut parts = body.split("\nTree=");
        let header: HashMap<_, _> = parts
            .next()
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('='))
            .collect();
        ensure!(
            header.get("num_class") == Some(&"1")
                && header.get("num_tree_per_iteration") == Some(&"1")
                && width > 0
                && values::<usize>(&header, "max_feature_idx", 1)?[0] == width - 1,
            "unexpected ranker dimensions"
        );
        let trees = parts
            .map(|s| Tree::read(s, width))
            .collect::<Result<Vec<_>>>()?;
        ensure!(!trees.is_empty(), "empty ranker");
        Ok(Self { width, trees })
    }

    pub(super) fn score(&self, row: &[f32]) -> Result<f64> {
        ensure!(
            row.len() == self.width && row.iter().all(|x| x.is_finite()),
            "invalid feature row"
        );
        let sum = self.trees.iter().map(|t| t.score(row)).sum::<f64>();
        ensure!(sum.is_finite(), "invalid model output");
        Ok(sum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = "tree\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=1\nTree=0\nnum_leaves=3\nnum_cat=0\nsplit_feature=1 0\nthreshold=1 0.5\ndecision_type=2 2\nleft_child=-1 -2\nright_child=1 -3\nleaf_value=-0.5 1 2\nend of trees\n";

    #[test]
    fn finite_numeric_scores_and_threshold_equality() {
        let forest = Forest::read(MODEL.as_bytes(), 2).unwrap();
        assert_eq!(forest.score(&[1., 1.]).unwrap(), -0.5);
        assert_eq!(forest.score(&[0.5, 2.]).unwrap(), 1.);
        assert_eq!(forest.score(&[1., 2.]).unwrap(), 2.);
        assert!(forest.score(&[1.]).is_err());
        assert!(forest.score(&[f32::NAN, 1.]).is_err());
    }

    #[test]
    fn rejects_cycles_invalid_features_and_unsupported_splits() {
        for (old, new) in [
            ("1 -3", "1 0"),
            ("1 -3", "1 -4"),
            ("1 0\n", "1 2\n"),
            ("num_cat=0", "num_cat=1"),
            ("2 2", "1 1"),
        ] {
            assert!(Forest::read(MODEL.replace(old, new).as_bytes(), 2).is_err());
        }
    }
}
