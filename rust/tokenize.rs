//! Declaration and query tokens shared with the CLI indexer. Keep the notation,
//! stop words, and synonyms synchronized with leanidx/text.py.
use regex::Regex;
use rust_stemmers::{Algorithm, Stemmer};
use std::{collections::HashMap, sync::LazyLock};

const SYMBOLS: &[(&str, &str)] = &[
    ("<->", "iff"),
    ("|>.", ""),
    ("⁻¹'", "preimage"),
    ("→+*", "ring hom"),
    ("≃+*", "ring equiv"),
    ("ᵐᵒᵖ", "mop"),
    ("->", "imp"),
    ("<=", "le"),
    (">=", "le ge"),
    ("!=", "ne"),
    (":=", ""),
    ("=>", ""),
    ("<|", ""),
    ("![", "vec cons"),
    ("||", "or"),
    ("&&", "and"),
    ("''", "image"),
    ("→*", "monoid hom"),
    ("→+", "add monoid hom"),
    ("→ₗ", "linear map"),
    ("→L", "continuous linear map"),
    ("≃ₗ", "linear equiv"),
    ("≃*", "mul equiv"),
    ("≃+", "add equiv"),
    ("→ₐ", "alg hom"),
    ("≃ₐ", "alg equiv"),
    ("≃o", "order iso"),
    ("⁻¹", "inv"),
    ("∀ᶠ", "eventually"),
    ("∃ᶠ", "frequently"),
    ("=ᶠ", "eventually eq"),
    ("ᵒᵖ", "op"),
    ("↦", ""),
    ("↪", "embedding"),
    ("∑", "sum"),
    ("∏", "prod"),
    ("∫", "integral"),
    ("∮", "integral"),
    ("≤", "le"),
    ("≥", "le ge"),
    ("<", "lt"),
    (">", "lt gt"),
    ("≠", "ne"),
    ("=", "eq"),
    ("∣", "dvd"),
    ("∈", "mem"),
    ("∉", "not mem"),
    ("⊆", "subset"),
    ("⊂", "ssubset"),
    ("∩", "inter"),
    ("∪", "union"),
    ("⋃", "union iunion"),
    ("⋂", "inter iinter"),
    ("¬", "not"),
    ("∧", "and"),
    ("∨", "or"),
    ("↔", "iff"),
    ("→", "imp"),
    ("∀", "forall"),
    ("∃", "exists"),
    ("•", "smul"),
    ("∘", "comp"),
    ("≫", "comp"),
    ("⟶", "hom"),
    ("≅", "iso"),
    ("≃", "equiv"),
    ("⊤", "top"),
    ("⊥", "bot"),
    ("⊔", "sup"),
    ("⊓", "inf"),
    ("⨆", "isup supr"),
    ("⨅", "iinf infi"),
    ("‖", "norm"),
    ("√", "sqrt"),
    ("∞", "top infinity"),
    ("∅", "empty"),
    ("ℕ", "nat"),
    ("ℤ", "int"),
    ("ℚ", "rat"),
    ("ℝ", "real"),
    ("ℂ", "complex"),
    ("ℍ", "quaternion upper half plane"),
    ("π", "pi"),
    ("∂", "deriv"),
    ("∇", "grad"),
    ("⊗", "tensor"),
    ("⊕", "sum"),
    ("×", "prod"),
    ("ᵀ", "transpose"),
    ("†", "adjoint star"),
    ("⋆", "star"),
    ("ᶜ", "compl"),
    ("∆", "symm diff"),
    ("·", "smul mul"),
    ("+", "add"),
    ("*", "mul"),
    ("^", "pow"),
    ("/", "div"),
    ("%", "mod"),
    ("-", "sub neg"),
    ("|", "abs"),
    ("!", "factorial"),
    ("𝓝", "nhds"),
    ("≈", "equiv"),
    ("⌊", "floor"),
    ("⌈", "ceil"),
    ("∠", "angle"),
    ("⟪", "inner"),
    ("⧸", "quotient"),
    ("∗", "star"),
];
fn stop(w: &str) -> bool {
    matches!(
        w,
        "a" | "all"
            | "an"
            | "and"
            | "any"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "def"
            | "each"
            | "every"
            | "fact"
            | "for"
            | "from"
            | "given"
            | "how"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "lean"
            | "lemma"
            | "mathlib"
            | "of"
            | "on"
            | "or"
            | "proof"
            | "prove"
            | "result"
            | "show"
            | "some"
            | "statement"
            | "such"
            | "that"
            | "the"
            | "their"
            | "then"
            | "theorem"
            | "there"
            | "this"
            | "to"
            | "we"
            | "what"
            | "when"
            | "where"
            | "which"
            | "with"
    )
}
fn synonyms(w: &str) -> &'static str {
    match w {
        "absolute" => "abs",
        "addition" => "add",
        "adjoint" => "adjoint",
        "associative" => "assoc",
        "bijective" => "bijective",
        "binomial" => "choose",
        "bounded" => "bounded bdd",
        "cardinality" => "card",
        "category" => "category",
        "cauchy" => "cauchy",
        "ceiling" => "ceil",
        "choose" => "choose",
        "closed" => "closed is closed",
        "commutative" => "comm",
        "commute" => "comm",
        "compact" => "compact is compact",
        "complex" => "complex",
        "compose" => "comp",
        "composition" => "comp",
        "conjugate" => "conj",
        "connected" => "connected",
        "continuous" => "continuous",
        "convergence" => "tendsto",
        "converges" => "tendsto",
        "cosine" => "cos",
        "countable" => "countable",
        "decreasing" => "antitone",
        "derivative" => "deriv",
        "determinant" => "det",
        "differentiable" => "differentiable",
        "dimension" => "finrank dim",
        "distance" => "dist",
        "distributive" => "distrib",
        "divide" => "div",
        "divides" => "dvd",
        "divisible" => "dvd",
        "division" => "div",
        "divisor" => "dvd divisor",
        "eigenvalue" => "eigenvalue",
        "element" => "mem",
        "empty" => "empty",
        "equal" => "eq",
        "equals" => "eq",
        "equivalent" => "iff equiv",
        "even" => "even",
        "expectation" => "integral expectation",
        "exponent" => "pow exp",
        "exponential" => "exp",
        "factorial" => "factorial",
        "field" => "field",
        "finite" => "finite fintype",
        "finset" => "finset",
        "floor" => "floor",
        "function" => "function fun",
        "functor" => "functor",
        "gcd" => "gcd",
        "greater" => "lt le",
        "group" => "group",
        "homomorphism" => "hom",
        "ideal" => "ideal",
        "identity" => "id",
        "iff" => "iff",
        "image" => "image",
        "implies" => "imp",
        "increasing" => "monotone strict mono",
        "infimum" => "inf",
        "injective" => "injective inj",
        "inner" => "inner",
        "integer" => "int",
        "integers" => "int",
        "integral" => "integral",
        "intersection" => "inter",
        "inverse" => "inv",
        "isomorphic" => "iso equiv",
        "isomorphism" => "iso equiv",
        "kernel" => "ker",
        "lcm" => "lcm",
        "length" => "length",
        "less" => "lt le",
        "limit" => "tendsto lim",
        "linear" => "linear",
        "list" => "list",
        "logarithm" => "log",
        "map" => "map",
        "matrix" => "matrix",
        "maximum" => "max",
        "measurable" => "measurable",
        "measure" => "measure",
        "member" => "mem",
        "membership" => "mem",
        "metric" => "metric dist",
        "minimum" => "min",
        "minus" => "sub neg",
        "module" => "module",
        "modulo" => "mod",
        "monotone" => "monotone mono",
        "multiplication" => "mul",
        "multiply" => "mul",
        "natural" => "nat",
        "naturals" => "nat",
        "negation" => "neg",
        "negative" => "neg",
        "neighborhood" => "nhds",
        "neighbourhood" => "nhds",
        "nonnegative" => "nonneg",
        "nonzero" => "ne zero ne zero",
        "norm" => "norm",
        "not" => "not",
        "odd" => "odd",
        "one" => "one",
        "open" => "open is open",
        "orthogonal" => "orthogonal",
        "plus" => "add",
        "polynomial" => "polynomial",
        "positive" => "pos",
        "power" => "pow",
        "preimage" => "preimage",
        "prime" => "prime",
        "probability" => "probability",
        "product" => "prod mul",
        "quotient" => "quotient",
        "range" => "range",
        "rank" => "rank finrank",
        "rational" => "rat",
        "real" => "real",
        "reals" => "real",
        "reflexive" => "refl",
        "remainder" => "mod",
        "ring" => "ring",
        "root" => "root sqrt",
        "sequence" => "seq",
        "series" => "tsum summable",
        "set" => "set",
        "sine" => "sin",
        "square" => "sq",
        "subgroup" => "subgroup",
        "subset" => "subset",
        "subtraction" => "sub",
        "sum" => "sum add",
        "summable" => "summable",
        "supremum" => "sup",
        "surjective" => "surjective surj",
        "symmetric" => "symm",
        "tangent" => "tan",
        "topology" => "topology topological",
        "trace" => "trace",
        "transitive" => "trans",
        "transpose" => "transpose",
        "uniform" => "uniform",
        "union" => "union",
        "vector" => "vector module",
        "zero" => "zero",
        _ => "",
    }
}

static SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    let symbols = SYMBOLS
        .iter()
        .map(|(s, _)| regex::escape(s))
        .collect::<Vec<_>>();
    Regex::new(&symbols.join("|")).unwrap()
});
static SYM_MAP: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| SYMBOLS.iter().copied().collect());
static IDENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z_Ͱ-Ͽᴀ-ᶿ₀-ₜ℀-⅏𝐀-𝟿][\pL\pN_'!?₀-ₜᵢ-ᵪₐ-ₜ.]*").unwrap());
static CAMEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Z]+[a-z]*|[a-z]+|\d+").unwrap());
static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));

pub fn split_ident(ident: &str) -> Vec<String> {
    let mut out = Vec::new();
    let clean = ident.replace('\'', "");
    for part in clean.split(['.', '_']).filter(|s| !s.is_empty()) {
        let len = out.len();
        for m in CAMEL.find_iter(part) {
            let word = m.as_str();
            let caps = word.bytes().take_while(u8::is_ascii_uppercase).count();
            if caps > 1 && caps < word.len() {
                // XMLParser -> XML, Parser
                out.push(word[..caps - 1].to_ascii_lowercase());
                out.push(word[caps - 1..].to_ascii_lowercase());
            } else {
                out.push(word.to_ascii_lowercase());
            }
        }
        if out.len() == len {
            out.push(part.to_lowercase());
        }
    }
    out
}

fn stem(word: &str) -> String {
    if word.len() > 3 && word.bytes().all(|b| b.is_ascii_alphabetic()) {
        STEMMER.stem(word).into_owned()
    } else {
        word.to_string()
    }
}

pub fn name_tokens(name: &str) -> Vec<String> {
    let mut out = vec![name.to_lowercase()];
    if let Some((_, last)) = name.rsplit_once('.') {
        out.push(last.to_lowercase());
    }
    out.extend(split_ident(name).into_iter().map(|w| stem(&w)));
    out
}

pub fn text_tokens(text: &str, expand: bool) -> Vec<String> {
    let mut out = Vec::new();
    for m in SYM_RE.find_iter(text) {
        out.extend(
            SYM_MAP[m.as_str()]
                .split_ascii_whitespace()
                .map(str::to_string),
        );
    }
    for m in IDENT.find_iter(text) {
        let id = m.as_str().trim_matches('.');
        if id.chars().count() > 2
            && (id.contains(['.', '_']) || id.chars().skip(1).any(char::is_uppercase))
        {
            out.push(id.to_lowercase());
        }
        for w in split_ident(id) {
            if w.chars().count() < 2 || stop(&w) {
                continue;
            }
            out.push(stem(&w));
            if expand {
                out.extend(synonyms(&w).split_ascii_whitespace().map(stem));
            }
        }
    }
    // Numeric words are deliberately appended after identifiers, in original order.
    let boundary = |c: char| c.is_alphanumeric() || c == '.' || c == '_';
    for (i, m) in text.match_indices(['0', '1', '2']) {
        if !text[..i].chars().next_back().is_some_and(boundary)
            && !text[i + 1..].chars().next().is_some_and(boundary)
        {
            out.push(
                match m {
                    "0" => "zero",
                    "1" => "one",
                    _ => "two",
                }
                .into(),
            );
        }
    }
    out
}

pub fn statement_of(source: &str) -> String {
    static DOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)/--.*?-/").unwrap());
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"--[^\n]*").unwrap());
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?m)^\s*(?:@\[[^\]]*\]\s*)*(?:(?:private|protected|noncomputable|nonrec|unsafe|partial)\s+)*(theorem|lemma|def|abbrev|instance|structure|class|inductive|axiom|opaque|example)\b"
    ).unwrap()
    });
    let s = DOC.replace_all(source, " ");
    let s = COMMENT.replace_all(&s, " ");
    let s = &s[DECL.find(&s).map_or(0, |m| m.start())..];
    let mut depth = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '(' | '[' | '{' | '⟨' | '⦃' => depth += 1,
            ')' | ']' | '}' | '⟩' | '⦄' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                let suffix = &s[i..];
                if suffix.starts_with(":=")
                    || (suffix.starts_with(" where")
                        && !suffix[6..]
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric))
                    || (c == '\n' && suffix[1..].trim_start_matches(' ').starts_with("| "))
                {
                    return s[..i].to_string();
                }
            }
            _ => (),
        }
    }
    s.chars().take(2000).collect()
}

pub fn doc_text(name: &str, source: &str, docstring: &str) -> String {
    let clean = |s: &str, n| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(n)
            .collect::<String>()
    };
    let mut text = format!("{name} : {}", clean(&statement_of(source), 600));
    let doc = clean(docstring, 400);
    if !doc.is_empty() {
        text.push('\n');
        text.push_str(&doc);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_order() {
        assert_eq!(
            name_tokens("XMLParser.fooCOMM"),
            [
                "xmlparser.foocomm",
                "foocomm",
                "xml",
                "parser",
                "foo",
                "comm"
            ]
        );
        assert_eq!(
            text_tokens("∀ x : ℝ, x * x ≥ 0", true),
            ["forall", "real", "mul", "le", "ge", "zero"]
        );
        assert_eq!(
            text_tokens("continuous multiplication", true),
            ["continu", "continu", "multipl", "mul"]
        );
        assert_eq!(
            text_tokens("⨆ x ∈ ℕ, x", false),
            ["isup", "supr", "mem", "nat"]
        );
        // Snowball 3.2 treats inter- and univers- specially. Older
        // stemmers silently produce incompatible sparse postings.
        assert_eq!(
            text_tokens("internal universal", false),
            ["internal", "universal"]
        );
        assert_eq!(text_tokens("1 20 .0 0. a2 2", false), ["one", "two"]);
    }

    #[test]
    fn document_text_omits_proof() {
        let source = "/-- description -/\nlemma demo (n : ℕ := 0) : n = n := by rfl";
        assert_eq!(
            doc_text("A.demo", source, "  more  detail\n"),
            "A.demo : lemma demo (n : ℕ := 0) : n = n\nmore detail"
        );
    }
}
