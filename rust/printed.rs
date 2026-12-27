//! The BAG and SHAPE columns used by the frozen printed premise profiles.
//! These are ranking hints. Printed syntax does not establish applicability.
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
struct Tree(String, Vec<Tree>);

#[derive(Debug)]
enum Item {
    Word(String),
    Bracket(&'static str, Vec<Item>),
}

impl Item {
    fn word(&self) -> &str {
        match self {
            Self::Word(s) => s,
            Self::Bracket(_, _) => "",
        }
    }
}

fn precedence(token: &str) -> Option<u8> {
    Some(match token {
        "↔" => 0,
        "→" => 1,
        "∨" => 2,
        "∧" => 3,
        "=" | "≠" | "≤" | "≥" | "<" | ">" | "∈" | "∉" | "∣" | "⊆" | "⊂" | "≃" | "≅" | "⟶" => {
            4
        }
        "∪" | "∩" | "⊔" | "⊓" => 5,
        "+" | "-" => 6,
        "*" | "/" | "•" | "%" | "×" | "⊗" => 7,
        "∘" | "≫" => 8,
        "^" => 9,
        _ => return None,
    })
}

fn groups(text: &str) -> Vec<Item> {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"<->|->|<=|>=|!=|==|=>|:=|⁻¹|[\pL\pN_'✝]+(?:\.[\pL\pN_'✝]+)*|[^\s]").unwrap()
    });
    static COMMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)/-.*?-/|--[^\n]*").unwrap());
    const DELIMS: [(&str, &str); 5] = [("(", ")"), ("[", "]"), ("{", "}"), ("⟨", "⟩"), ("⦃", "⦄")];
    let clean = COMMENT.replace_all(text, " ");
    let mut stack: Vec<(&str, &str, Vec<Item>)> = vec![];
    let mut items = vec![];
    for token in TOKENS.find_iter(&clean).take(512) {
        let t = match token.as_str() {
            "<->" => "↔",
            "->" => "→",
            "<=" => "≤",
            ">=" => "≥",
            "!=" => "≠",
            "==" => "=",
            "=>" => "↦",
            s => s,
        };
        if let Some(&(open, close)) = DELIMS.iter().find(|(s, _)| *s == t) {
            if stack.len() >= 32 {
                return vec![];
            }
            stack.push((open, close, std::mem::take(&mut items)));
        } else if DELIMS.iter().any(|(_, s)| *s == t) {
            let Some((open, close, mut outer)) = stack.pop() else {
                return vec![];
            };
            if t != close {
                return vec![];
            }
            outer.push(Item::Bracket(open, items));
            items = outer;
        } else {
            items.push(Item::Word(t.to_string()));
        }
    }
    if stack.is_empty() {
        items
    } else {
        vec![]
    }
}

fn atom(t: &str, bound: &HashSet<String>) -> String {
    static SHORT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Zα-ωΑ-Ω][₀-₉0-9'✝_]*$").unwrap());
    if matches!(
        t,
        "ℕ" | "ℤ" | "ℚ" | "ℝ" | "ℂ" | "𝓝" | "π" | "∞" | "∅" | "⊤" | "⊥"
    ) {
        t.into()
    } else if t == "_" || bound.contains(t) || SHORT.is_match(t) {
        format!("?{t}")
    } else {
        t.rsplit('.').next().unwrap_or(t).into()
    }
}

fn parse(ts: &[Item], bound: &HashSet<String>, depth: u8) -> Tree {
    if ts.is_empty() || depth > 48 {
        return Tree::default();
    }
    let sub = |part: &[Item]| parse(part, bound, depth + 1);
    let first = ts[0].word();
    let last = ts[ts.len() - 1].word();
    if matches!(first, "∀" | "∃" | "fun" | "λ") {
        let sep = if matches!(first, "∀" | "∃") {
            ","
        } else {
            "↦"
        };
        if let Some(j) = ts.iter().position(|t| t.word() == sep) {
            return Tree(first.into(), vec![sub(&ts[j + 1..])]);
        }
    }
    let mut low = u8::MAX;
    let mut split = None;
    for i in 1..ts.len() - 1 {
        let t = ts[i].word();
        let Some(prec) = precedence(t) else { continue };
        if precedence(ts[i - 1].word()).is_some() {
            continue;
        }
        if prec < low || (prec == low && !matches!(t, "^" | "→" | "↔")) {
            low = prec;
            split = Some(i);
        }
    }
    if let Some(i) = split {
        return Tree(ts[i].word().into(), vec![sub(&ts[..i]), sub(&ts[i + 1..])]);
    }
    if ts.len() > 1
        && matches!(
            first,
            "¬" | "↑" | "⇑" | "-" | "√" | "#" | "∑" | "∏" | "⋃" | "⋂" | "∫"
        )
    {
        return Tree(first.into(), vec![sub(&ts[1..])]);
    }
    if ts.len() > 1 && matches!(last, "⁻¹" | "ᶜ" | "ᵀ" | "†") {
        return Tree(last.into(), vec![sub(&ts[..ts.len() - 1])]);
    }
    let unit = |item: &Item| match item {
        Item::Word(s) => Tree(atom(s, bound), vec![]),
        Item::Bracket("(", inner) => sub(inner),
        Item::Bracket(open, inner) => Tree((*open).into(), vec![sub(inner)]),
    };
    let mut head = unit(&ts[0]);
    if ts.len() > 1 {
        if head.0.starts_with('?') || !head.1.is_empty() {
            head = Tree("@".into(), vec![head]);
        }
        head.1.extend(ts[1..].iter().map(unit));
    }
    head
}

fn conclusion(statement: &str) -> Tree {
    let mut ts = groups(statement);
    if let Some(i) = ts.iter().position(|t| t.word() == ":=") {
        ts.truncate(i);
    }
    let Some(i) = ts.iter().position(|t| t.word() == ":") else {
        return Tree::default();
    };
    let mut bound = HashSet::new();
    for item in &ts[..i] {
        if let Item::Bracket(_, inner) = item {
            if let Some(end) = inner.iter().position(|t| t.word() == ":") {
                bound.extend(
                    inner[..end]
                        .iter()
                        .map(Item::word)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                );
            }
        }
    }
    let mut tree = parse(&ts[i + 1..], &bound, 0);
    while matches!(tree.0.as_str(), "→" | "∀") {
        let Some(last) = tree.1.pop() else {
            break;
        };
        tree = last;
    }
    tree
}

fn blocks(mut s: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if s.is_empty() {
            return None;
        }
        if let Some((i, _)) = s.match_indices('\n').find(|(i, _)| {
            s[*i + 1..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
        }) {
            let before = &s[..i];
            s = &s[i + 1..];
            Some(before)
        } else {
            Some(std::mem::take(&mut s))
        }
    })
}

fn state(s: &str) -> (Tree, Vec<Tree>) {
    let Some((prefix, body)) = s.split_once('⊢') else {
        return (Tree::default(), vec![]);
    };
    let mut bound = HashSet::new();
    let mut context = Vec::new();
    for line in blocks(prefix) {
        if let Some((names, ty)) = line.split_once(" : ") {
            let ty = ty.split(":=").next().unwrap_or_default();
            context.push(parse(&groups(ty), &bound, 0));
            bound.extend(names.split_whitespace().map(str::to_string));
        }
    }
    let goal = blocks(body.split('⊢').next().unwrap_or_default())
        .next()
        .unwrap_or_default();
    (parse(&groups(goal), &bound, 0), context)
}

fn label(head: &str) -> &str {
    if head.starts_with('?') {
        "?"
    } else {
        head
    }
}

#[derive(Default)]
struct Target<'a> {
    terms: HashSet<&'a str>,
    edges: HashSet<(&'a str, usize, &'a str)>,
    roots: HashMap<&'a str, Vec<&'a Tree>>,
    parts: HashMap<&'a str, Vec<&'a Tree>>,
}

impl<'a> Target<'a> {
    fn new(trees: &'a [Tree], structural: bool, lookup: bool) -> Self {
        let mut out = Self::default();
        for tree in trees {
            if !tree.0.is_empty() {
                if lookup && structural {
                    out.roots.entry(&tree.0).or_default().push(tree);
                }
                out.visit(tree, structural, lookup);
            }
        }
        out
    }
    fn visit(&mut self, tree: &'a Tree, structural: bool, lookup: bool) {
        let head = tree.0.as_str();
        if head.is_empty() {
            return;
        }
        if !head.starts_with('?') && !matches!(head, "@" | "," | ":" | ".") {
            self.terms.insert(head);
        }
        if lookup && structural && !tree.1.is_empty() {
            self.parts.entry(head).or_default().push(tree);
        }
        for (i, child) in tree.1.iter().enumerate() {
            if structural {
                self.edges.insert((label(head), i, label(&child.0)));
            }
            self.visit(child, structural, lookup);
        }
    }
}

fn fits<'p, 't>(
    pattern: &'p Tree,
    target: &'t Tree,
    bindings: &mut HashMap<&'p str, &'t Tree>,
) -> bool {
    if pattern.0.starts_with('?') {
        return pattern.0 == "?_" || *bindings.entry(&pattern.0).or_insert(target) == target;
    }
    pattern.0 == target.0
        && pattern.1.len() == target.1.len()
        && pattern
            .1
            .iter()
            .zip(&target.1)
            .all(|(a, b)| fits(a, b, bindings))
}

fn matches(tree: &Tree, index: &HashMap<&str, Vec<&Tree>>) -> bool {
    index
        .get(tree.0.as_str())
        .is_some_and(|nodes| nodes.iter().any(|n| fits(tree, n, &mut HashMap::new())))
}

fn ratio(num: usize, denom: usize) -> f32 {
    num as f32 / denom.max(1) as f32
}

fn compare(tree: &Tree, doc: &Target<'_>, target: &Target<'_>, structural: bool) -> [f32; 9] {
    let mut overlap = 0;
    let mut ops = 0;
    for term in doc.terms.intersection(&target.terms) {
        overlap += 1;
        ops += usize::from(precedence(term).is_some());
    }
    let mut row = [0.0; 9];
    row[..4].copy_from_slice(&[
        overlap as f32,
        ratio(overlap, doc.terms.len()),
        ratio(overlap, target.terms.len()),
        ops as f32,
    ]);
    if structural {
        let common = doc.edges.intersection(&target.edges).count();
        let same = !tree.0.starts_with('?') && target.roots.contains_key(tree.0.as_str());
        let rewrite = matches!(tree.0.as_str(), "=" | "↔")
            && tree.1.len() == 2
            && tree
                .1
                .iter()
                .any(|side| !side.1.is_empty() && side.0 != "@" && matches(side, &target.parts));
        row[4..].copy_from_slice(&[
            u8::from(same) as f32,
            ratio(common, doc.edges.len()),
            ratio(common, doc.edges.len() + target.edges.len() - common),
            u8::from(same && matches(tree, &target.roots)) as f32,
            u8::from(rewrite) as f32,
        ]);
    }
    row
}

/// Append BAG, then (if selected) SHAPE features in research column order.
pub fn append<'a>(
    rows: &mut [Vec<f32>],
    statements: impl Iterator<Item = &'a str>,
    state_text: &str,
    structural: bool,
) {
    let (goal, context) = state(state_text);
    let goal = Target::new(std::slice::from_ref(&goal), structural, true);
    let context = Target::new(&context, structural, true);
    for (row, statement) in rows.iter_mut().zip(statements) {
        let tree = conclusion(statement);
        let doc = Target::new(std::slice::from_ref(&tree), structural, false);
        let g = compare(&tree, &doc, &goal, structural);
        let h = compare(&tree, &doc, &context, structural);
        row.extend_from_slice(&g[..4]);
        row.extend_from_slice(&h[..4]);
        if structural {
            row.extend_from_slice(&g[4..]);
            row.extend_from_slice(&[h[5], h[7], h[8]]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_variables_distinguish_equal_terms() {
        let mut rows = vec![vec![]; 2];
        append(
            &mut rows,
            ["lemma comm : x + y = y + x", "lemma wrong : x + y = x + y"].into_iter(),
            "a b : ℕ\nh : a ≤ b\n⊢ a + b = b + a",
            true,
        );
        assert_eq!(&rows[0][..8], &[2., 1., 1., 2., 0., 0., 0., 0.]);
        assert_eq!(rows[0][11], 1.);
        assert_eq!(rows[1][11], 0.);
    }
    #[test]
    fn first_goal_and_malformed() {
        let mut rows = vec![vec![]; 3];
        append(
            &mut rows,
            [
                "lemma bound : ∀ n : ℕ, n <= 3",
                "lemma add0 : a + 0 = a",
                "def bad (x : x = x",
            ]
            .into_iter(),
            "h : n ≤ 3\n⊢ f (n + 0) = n\n⊢ n ≤ 3",
            true,
        );
        assert_eq!(rows[0][14], 1.);
        assert_eq!(rows[0][11], 0.);
        assert_eq!(rows[1][12], 1.);
        assert_eq!(rows[2], vec![0.; 16]);
    }
}
