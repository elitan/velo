//! The Snowball English ("Porter2") stemmer and stop word list PostgreSQL's `english` text
//! search configuration uses.

/// PostgreSQL's `english.stop`, sorted for binary search.
const STOP_WORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "did",
    "do",
    "does",
    "doing",
    "don",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "me",
    "more",
    "most",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "s",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "t",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

pub fn is_english_stop_word(word: &str) -> bool {
    STOP_WORDS.binary_search(&word).is_ok()
}

fn is_vowel(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
}

/// A lower-case word being stemmed. A `Y` marks a `y` that acts as a consonant.
struct Word {
    w: Vec<char>,
    /// Start of the regions R1 and R2.
    p1: usize,
    p2: usize,
}

impl Word {
    fn ends_with(&self, suffix: &str) -> bool {
        self.ends_with_at(self.w.len(), suffix)
    }

    /// Does the part before `end` have `suffix`?
    fn ends_with_at(&self, end: usize, suffix: &str) -> bool {
        let n = suffix.len();
        n <= end && self.w[end - n..end].iter().copied().eq(suffix.chars())
    }

    /// The longest of `suffixes` the word ends with. The list must have longer ones first.
    fn longest<'a, T>(&self, suffixes: &'a [(&'static str, T)]) -> Option<&'a (&'static str, T)> {
        suffixes.iter().find(|(s, _)| self.ends_with(s))
    }

    fn replace(&mut self, suffix: &str, with: &str) {
        self.w.truncate(self.w.len() - suffix.len());
        self.w.extend(with.chars());
    }

    fn has_vowel_before(&self, end: usize) -> bool {
        self.w[..end].iter().any(|&c| is_vowel(c))
    }

    /// Does the part before `end` end in a short syllable?
    fn short_syllable(&self, end: usize) -> bool {
        let w = &self.w[..end];
        match *w {
            [.., a, b, c]
                if !is_vowel(a) && is_vowel(b) && !is_vowel(c) && !matches!(c, 'w' | 'x' | 'Y') =>
            {
                true
            }
            [a, b] => is_vowel(a) && !is_vowel(b),
            _ => false,
        }
    }
}

fn after_vowel_consonant(w: &[char], from: usize) -> usize {
    let Some(v) = (from..w.len()).find(|&i| is_vowel(w[i])) else {
        return w.len();
    };
    (v..w.len())
        .find(|&i| !is_vowel(w[i]))
        .map_or(w.len(), |c| c + 1)
}

/// Stem a lower-case English word.
pub fn stem_english(word: &str) -> String {
    match word {
        "skis" => return "ski".into(),
        "skies" => return "sky".into(),
        "dying" => return "die".into(),
        "lying" => return "lie".into(),
        "tying" => return "tie".into(),
        "idly" => return "idl".into(),
        "gently" => return "gentl".into(),
        "ugly" => return "ugli".into(),
        "early" => return "earli".into(),
        "only" => return "onli".into(),
        "singly" => return "singl".into(),
        "sky" | "news" | "howe" | "atlas" | "cosmos" | "bias" | "andes" => return word.into(),
        _ => {}
    }
    let mut w: Vec<char> = word.chars().collect();
    if w.len() < 3 {
        return word.into();
    }
    if w[0] == '\'' {
        w.remove(0);
    }
    for i in 0..w.len() {
        if w[i] == 'y' && (i == 0 || is_vowel(w[i - 1])) {
            w[i] = 'Y';
        }
    }
    const R1_PREFIXES: &[&str] = &["gener", "commun", "arsen"];
    let starts = |p: &str| w.len() >= p.len() && w[..p.len()].iter().copied().eq(p.chars());
    let p1 = (R1_PREFIXES.iter().find(|p| starts(p)))
        .map_or_else(|| after_vowel_consonant(&w, 0), |p| p.len());
    let p2 = after_vowel_consonant(&w, p1);
    let mut w = Word { w, p1, p2 };

    step_1a(&mut w);
    let done = [
        "inning", "outing", "canning", "herring", "earring", "proceed", "exceed", "succeed",
    ];
    if !done.iter().any(|d| w.w.iter().copied().eq(d.chars())) {
        step_1b(&mut w);
        step_1c(&mut w);
        step_2(&mut w);
        step_3(&mut w);
        step_4(&mut w);
        step_5(&mut w);
    }
    (w.w.iter())
        .map(|&c| if c == 'Y' { 'y' } else { c })
        .collect()
}

fn step_1a(w: &mut Word) {
    for s in ["'s'", "'s", "'"] {
        if w.ends_with(s) {
            w.replace(s, "");
            break;
        }
    }
    if w.ends_with("sses") {
        w.replace("sses", "ss");
    } else if w.ends_with("ied") || w.ends_with("ies") {
        let with = if w.w.len() > 4 { "i" } else { "ie" };
        w.replace("ies", with);
    } else if w.ends_with("s") && !w.ends_with("us") && !w.ends_with("ss") {
        // Delete it if there is a vowel before the letter in front of the `s`.
        if w.w.len() >= 2 && w.has_vowel_before(w.w.len() - 2) {
            w.replace("s", "");
        }
    }
}

fn step_1b(w: &mut Word) {
    for s in ["eedly", "eed"] {
        if w.ends_with(s) {
            if w.w.len() - s.len() >= w.p1 {
                w.replace(s, "ee");
            }
            return;
        }
    }
    let Some(s) = (["ingly", "edly", "ing", "ed"].into_iter()).find(|s| w.ends_with(s)) else {
        return;
    };
    let stem = w.w.len() - s.len();
    if !w.has_vowel_before(stem) {
        return;
    }
    w.replace(s, "");
    let n = w.w.len();
    if ["at", "bl", "iz"].iter().any(|s| w.ends_with(s)) {
        w.w.push('e');
    } else if n >= 2
        && w.w[n - 1] == w.w[n - 2]
        && matches!(
            w.w[n - 1],
            'b' | 'd' | 'f' | 'g' | 'm' | 'n' | 'p' | 'r' | 't'
        )
    {
        // Keep `add`, `egg` and `off`.
        if !(n == 3 && matches!(w.w[0], 'a' | 'e' | 'o')) {
            w.w.pop();
        }
    } else if n == w.p1 && w.short_syllable(n) {
        w.w.push('e');
    }
}

fn step_1c(w: &mut Word) {
    let n = w.w.len();
    if n > 2 && matches!(w.w[n - 1], 'y' | 'Y') && !is_vowel(w.w[n - 2]) {
        w.w[n - 1] = 'i';
    }
}

fn step_2(w: &mut Word) {
    const SUFFIXES: &[(&str, &str)] = &[
        ("ational", "ate"),
        ("ization", "ize"),
        ("fulness", "ful"),
        ("ousness", "ous"),
        ("iveness", "ive"),
        ("tional", "tion"),
        ("biliti", "ble"),
        ("lessli", "less"),
        ("entli", "ent"),
        ("ation", "ate"),
        ("alism", "al"),
        ("aliti", "al"),
        ("ousli", "ous"),
        ("iviti", "ive"),
        ("fulli", "ful"),
        ("enci", "ence"),
        ("anci", "ance"),
        ("abli", "able"),
        ("izer", "ize"),
        ("ator", "ate"),
        ("alli", "al"),
        ("bli", "ble"),
        ("ogi", "og"),
        ("li", ""),
    ];
    let Some(&(s, with)) = w.longest(SUFFIXES) else {
        return;
    };
    let stem = w.w.len() - s.len();
    let before = stem.checked_sub(1).map(|i| w.w[i]);
    let applies = match s {
        "ogi" => before == Some('l'),
        "li" => before.is_some_and(|c| "cdeghkmnrt".contains(c)),
        _ => true,
    };
    if stem >= w.p1 && applies {
        w.replace(s, with);
    }
}

fn step_3(w: &mut Word) {
    const SUFFIXES: &[(&str, &str)] = &[
        ("ational", "ate"),
        ("tional", "tion"),
        ("alize", "al"),
        ("icate", "ic"),
        ("iciti", "ic"),
        ("ative", ""),
        ("ical", "ic"),
        ("ness", ""),
        ("ful", ""),
    ];
    let Some(&(s, with)) = w.longest(SUFFIXES) else {
        return;
    };
    let stem = w.w.len() - s.len();
    if stem >= w.p1 && (s != "ative" || stem >= w.p2) {
        w.replace(s, with);
    }
}

fn step_4(w: &mut Word) {
    const SUFFIXES: &[(&str, ())] = &[
        ("ement", ()),
        ("ance", ()),
        ("ence", ()),
        ("able", ()),
        ("ible", ()),
        ("ment", ()),
        ("ant", ()),
        ("ent", ()),
        ("ism", ()),
        ("ate", ()),
        ("iti", ()),
        ("ous", ()),
        ("ive", ()),
        ("ize", ()),
        ("ion", ()),
        ("al", ()),
        ("er", ()),
        ("ic", ()),
    ];
    let Some(&(s, ())) = w.longest(SUFFIXES) else {
        return;
    };
    let stem = w.w.len() - s.len();
    let applies = s != "ion" || w.ends_with_at(stem, "s") || w.ends_with_at(stem, "t");
    if stem >= w.p2 && applies {
        w.replace(s, "");
    }
}

fn step_5(w: &mut Word) {
    let Some(stem) = w.w.len().checked_sub(1) else {
        return;
    };
    let delete = match w.w[stem] {
        'e' => stem >= w.p2 || (stem >= w.p1 && !w.short_syllable(stem)),
        'l' => stem >= w.p2 && w.ends_with_at(stem, "l"),
        _ => false,
    };
    if delete {
        w.w.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_words_are_sorted() {
        assert!(STOP_WORDS.is_sorted());
        assert!(is_english_stop_word("the") && !is_english_stop_word("cat"));
    }

    /// Expected values are from `ts_lexize('english_stem', ...)` of PostgreSQL 18.
    #[test]
    fn stems_like_postgres() {
        for (word, stem) in [
            ("running", "run"),
            ("databases", "databas"),
            ("branching", "branch"),
            ("generously", "generous"),
            ("queries", "queri"),
            ("dying", "die"),
            ("hoping", "hope"),
            ("hopping", "hop"),
            ("nationalization", "nation"),
            ("segmentation", "segment"),
            ("ties", "tie"),
            ("cries", "cri"),
            ("gas", "gas"),
            ("this", "this"),
            ("sky", "sky"),
            ("skies", "sky"),
            ("proceed", "proceed"),
            ("controlled", "control"),
            ("ox", "ox"),
        ] {
            assert_eq!(stem_english(word), stem, "{word}");
        }
    }
}
