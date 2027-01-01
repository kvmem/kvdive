//! Zero-LLM-latency, deterministic + phonetic/edit-distance Context-Grounded ASR Semantic Repair.
//!
//! Grounds raw speech transcripts against live desktop context (`ScreenVocab` extracted
//! dynamically from the active window title, visible UIA/AT-SPI control labels, and workspace
//! file names — with zero hardcoded application or website lists):
//! 1. Strips leading (and isolated inline) hesitation fillers cleanly when followed by a command.
//! 2. Normalizes spaced-out Latin letters, acronyms, and alphanumeric compounds against visible
//!    screen tokens (e.g. `"k v dive"` -> `"KV-Dive"`, `"q 4"` -> `"Q4"` when `"Q4_Budget.xlsx"`
//!    is visible).
//! 3. Repairs unambiguous high-confidence misheard tokens via phonetic + Damerau-Levenshtein
//!    matching and attaches compact, non-destructive `[Screen Context Hints: ...]` anchors when
//!    a spoken token corresponds to a fuller on-screen label (e.g. `"pending"` -> `"3. Pending"`).

use crate::types::{UiaTreeSnapshot, WindowInfo};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Whether context-grounded ASR repair is enabled (`DIVE_ASR_REPAIR`, default ON).
pub fn asr_repair_enabled_from_env() -> bool {
    match std::env::var("DIVE_ASR_REPAIR") {
        Ok(v) => {
            let t = v.trim();
            t.is_empty()
                || (t != "0"
                    && !t.eq_ignore_ascii_case("false")
                    && !t.eq_ignore_ascii_case("off")
                    && !t.eq_ignore_ascii_case("no"))
        }
        Err(_) => true,
    }
}

/// Dynamic runtime vocabulary extracted from the user's live desktop and workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScreenVocab {
    pub active_window_title: Option<String>,
    pub window_titles: Vec<String>,
    pub ui_labels: Vec<String>,
    pub workspace_files: Vec<String>,
    pub extra_terms: Vec<String>,
}

impl ScreenVocab {
    pub fn is_empty(&self) -> bool {
        self.active_window_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
            && self.window_titles.is_empty()
            && self.ui_labels.is_empty()
            && self.workspace_files.is_empty()
            && self.extra_terms.is_empty()
    }

    /// Build a `ScreenVocab` from explicit context terms (used by CLI `--context-vocab` and tests).
    pub fn from_terms<I, S>(terms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let extra_terms = terms
            .into_iter()
            .map(|s| s.into().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            extra_terms,
            ..Default::default()
        }
    }

    /// Parse comma/semicolon/newline-separated terms into `ScreenVocab`.
    pub fn from_comma_separated(raw: &str) -> Self {
        let terms = raw
            .split([',', '，', ';', '；', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self::from_terms(terms)
    }

    /// Extract live screen & workspace vocabulary from desktop state without touching password fields.
    pub fn from_runtime_sources(
        windows: &[WindowInfo],
        uia_snap: Option<&UiaTreeSnapshot>,
        workspace_dir: Option<&Path>,
        extra_terms: &[String],
    ) -> Self {
        let mut vocab = Self::default();
        let mut seen = HashSet::new();

        for w in windows {
            if w.is_self_window() {
                continue;
            }
            let title = w.title.trim();
            if !title.is_empty() {
                if w.active && !w.min && vocab.active_window_title.is_none() {
                    vocab.active_window_title = Some(title.to_string());
                    seen.insert(title.to_ascii_lowercase());
                } else if !w.min
                    && vocab.window_titles.len() < 16
                    && seen.insert(title.to_ascii_lowercase())
                {
                    vocab.window_titles.push(title.to_string());
                }
            }
            if let Some(p) = w.doc_path.as_deref() {
                if let Some(name) = Path::new(p).file_name().and_then(|n| n.to_str()) {
                    let clean = name.trim();
                    if !clean.is_empty()
                        && vocab.workspace_files.len() < 64
                        && seen.insert(clean.to_ascii_lowercase())
                    {
                        vocab.workspace_files.push(clean.to_string());
                    }
                }
            }
            for f in &w.selected_files {
                let clean = Path::new(f)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(f.as_str())
                    .trim();
                if !clean.is_empty()
                    && vocab.workspace_files.len() < 64
                    && seen.insert(clean.to_ascii_lowercase())
                {
                    vocab.workspace_files.push(clean.to_string());
                }
            }
        }

        if let Some(snap) = uia_snap {
            if vocab.active_window_title.is_none() && !snap.title.trim().is_empty() {
                vocab.active_window_title = Some(snap.title.trim().to_string());
            }
            for el in &snap.elements {
                if el.password {
                    continue;
                }
                let name = el.name.trim();
                if !name.is_empty()
                    && name.chars().count() <= 80
                    && vocab.ui_labels.len() < 80
                    && seen.insert(name.to_ascii_lowercase())
                {
                    vocab.ui_labels.push(name.to_string());
                }
                if let Some(val) = el.value.as_deref().map(str::trim) {
                    if !val.is_empty()
                        && val.chars().count() <= 64
                        && vocab.ui_labels.len() < 80
                        && seen.insert(val.to_ascii_lowercase())
                    {
                        vocab.ui_labels.push(val.to_string());
                    }
                }
            }
        }

        if let Some(dir) = workspace_dir {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for entry in rd.flatten() {
                    if vocab.workspace_files.len() >= 64 {
                        break;
                    }
                    let fname = entry.file_name();
                    let s = fname.to_string_lossy();
                    let clean = s.trim();
                    if clean.is_empty() || clean.starts_with('.') {
                        continue;
                    }
                    if seen.insert(clean.to_ascii_lowercase()) {
                        vocab.workspace_files.push(clean.to_string());
                    }
                }
            }
        }

        for t in extra_terms {
            let clean = t.trim();
            if !clean.is_empty()
                && vocab.extra_terms.len() < 64
                && seen.insert(clean.to_ascii_lowercase())
            {
                vocab.extra_terms.push(clean.to_string());
            }
        }

        vocab
    }

    /// Format a compact prompt hint string suitable for Whisper `prompt` biasing (`DIVE_ASR_PROMPT`).
    pub fn to_asr_prompt_bias(&self, max_chars: usize) -> Option<String> {
        let mut parts: Vec<&str> = Vec::new();
        if let Some(ref t) = self.active_window_title {
            parts.push(t.as_str());
        }
        for s in self.ui_labels.iter().take(12) {
            parts.push(s.as_str());
        }
        for s in self.workspace_files.iter().take(10) {
            parts.push(s.as_str());
        }
        for s in self.extra_terms.iter().take(10) {
            parts.push(s.as_str());
        }
        if parts.is_empty() {
            return None;
        }
        let mut out = String::new();
        for p in parts {
            let sep = if out.is_empty() { "" } else { ", " };
            if out.chars().count() + sep.len() + p.chars().count() > max_chars {
                break;
            }
            out.push_str(sep);
            out.push_str(p);
        }
        (!out.is_empty()).then_some(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairHint {
    pub spoken_span: String,
    pub matched_label: String,
    pub source: String,
    pub confidence_pct: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsrRepairOutcome {
    pub raw: String,
    pub repaired: String,
    pub planner_text: String,
    pub stripped_fillers: Vec<String>,
    pub token_repairs: Vec<(String, String)>,
    pub context_hints: Vec<RepairHint>,
}

impl AsrRepairOutcome {
    pub fn changed(&self) -> bool {
        self.repaired != self.raw || !self.context_hints.is_empty()
    }
}

#[derive(Debug, Clone)]
struct VocabEntry {
    label: String,
    source: &'static str,
    priority: u8, // lower = higher priority
}

#[derive(Debug, Clone)]
struct VocabToken {
    canonical: String,
    lower: String,
    phonetic: String,
    parent_label: String,
    source: &'static str,
    priority: u8,
    is_compound: bool,
}

struct VocabIndex {
    entries: Vec<VocabEntry>,
    tokens: Vec<VocabToken>,
    by_skeleton: HashMap<String, Vec<usize>>,
    by_lower: HashMap<String, Vec<usize>>,
}

impl VocabIndex {
    fn build(vocab: &ScreenVocab) -> Self {
        let mut entries = Vec::new();
        if let Some(ref title) = vocab.active_window_title {
            let t = title.trim();
            if !t.is_empty() {
                entries.push(VocabEntry {
                    label: t.to_string(),
                    source: "window_title",
                    priority: 0,
                });
            }
        }
        for l in &vocab.ui_labels {
            let t = l.trim();
            if !t.is_empty() {
                entries.push(VocabEntry {
                    label: t.to_string(),
                    source: "ui_label",
                    priority: 1,
                });
            }
        }
        for f in &vocab.workspace_files {
            let t = f.trim();
            if !t.is_empty() {
                entries.push(VocabEntry {
                    label: t.to_string(),
                    source: "workspace_file",
                    priority: 2,
                });
            }
        }
        for t in &vocab.extra_terms {
            let clean = t.trim();
            if !clean.is_empty() {
                entries.push(VocabEntry {
                    label: clean.to_string(),
                    source: "context",
                    priority: 1,
                });
            }
        }
        for w in &vocab.window_titles {
            let t = w.trim();
            if !t.is_empty() {
                entries.push(VocabEntry {
                    label: t.to_string(),
                    source: "window_title",
                    priority: 3,
                });
            }
        }

        let mut tokens: Vec<VocabToken> = Vec::new();
        let mut by_skeleton: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_lower: HashMap<String, Vec<usize>> = HashMap::new();
        let mut dedup: HashSet<(String, String)> = HashSet::new();

        for entry in &entries {
            for (tok, is_compound) in extract_ascii_vocab_tokens(&entry.label) {
                let lower = tok.to_ascii_lowercase();
                let skeleton = alnum_skeleton(&tok);
                if skeleton.len() < 2 {
                    continue;
                }
                // Avoid duplicate (canonical_lower, parent_label) entries
                if !dedup.insert((lower.clone(), entry.label.clone())) {
                    continue;
                }
                let idx = tokens.len();
                let phonetic = ascii_phonetic_key(&lower);
                tokens.push(VocabToken {
                    canonical: tok,
                    lower: lower.clone(),
                    phonetic,
                    parent_label: entry.label.clone(),
                    source: entry.source,
                    priority: entry.priority,
                    is_compound,
                });
                by_skeleton.entry(skeleton).or_default().push(idx);
                by_lower.entry(lower).or_default().push(idx);
            }
        }

        Self {
            entries,
            tokens,
            by_skeleton,
            by_lower,
        }
    }
}

/// Extract compound and sub-component ASCII/alphanumeric tokens from a visible label/filename.
/// E.g., `"Q4_Budget.xlsx"` -> `[("Q4_Budget.xlsx", true), ("Q4_Budget", true), ("Q4", false), ("Budget", false)]`
/// E.g., `"KV-Dive Studio"` -> `[("KV-Dive", true), ("KV", false), ("Dive", false), ("Studio", false)]`
/// E.g., `"3. Pending"` -> `[("Pending", false)]`
fn extract_ascii_vocab_tokens(label: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |s: &str, is_compound: bool| {
        let trimmed = s.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if trimmed.len() >= 2
            && trimmed.chars().any(|c| c.is_ascii_alphabetic())
            && seen.insert(trimmed.to_string())
        {
            out.push((trimmed.to_string(), is_compound));
        }
    };

    // Pass 1: maximal ASCII compound chunks (allowing '-', '_', '.')
    let bytes = label.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b'.'))
            {
                i += 1;
            }
            let raw_chunk = label[start..i].trim_matches(|c: char| !c.is_ascii_alphanumeric());
            if raw_chunk.len() >= 2 {
                let has_sep = raw_chunk.contains(['-', '_', '.']);
                push(raw_chunk, has_sep);
                // If filename with extension (e.g. Q4_Budget.xlsx), also index stem (Q4_Budget)
                if let Some((stem, ext)) = raw_chunk.rsplit_once('.') {
                    if !stem.is_empty() && (1..=5).contains(&ext.len()) {
                        push(stem, stem.contains(['-', '_']));
                    }
                }
                // Split into sub-components on '-', '_', '.'
                for part in raw_chunk.split(['-', '_', '.']) {
                    if part.len() >= 2 {
                        push(part, false);
                        // Also split CamelCase parts like "SlideDeck" -> "Slide", "Deck"
                        for sub in split_camel_case(part) {
                            if sub.len() >= 2 {
                                push(&sub, false);
                            }
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn split_camel_case(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 4 {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let cur = chars[i];
        let boundary = (prev.is_ascii_lowercase() && cur.is_ascii_uppercase())
            || (prev.is_ascii_alphabetic() && cur.is_ascii_digit())
            || (prev.is_ascii_digit() && cur.is_ascii_alphabetic());
        if boundary && i - start >= 2 {
            parts.push(chars[start..i].iter().collect());
            start = i;
        }
    }
    if start > 0 && chars.len() - start >= 2 {
        parts.push(chars[start..].iter().collect());
    }
    parts
}

fn alnum_skeleton(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Lightweight deterministic ASCII phonetic key (Metaphone-inspired, zero external deps).
pub fn ascii_phonetic_key(raw: &str) -> String {
    let lower: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if lower.is_empty() {
        return String::new();
    }
    // Normalize common English phonetic digraphs
    let norm = lower
        .replace("ph", "f")
        .replace("ck", "k")
        .replace("dg", "j")
        .replace("dj", "j")
        .replace("sh", "s")
        .replace("ch", "k")
        .replace("th", "t")
        .replace("gh", "")
        .replace("kn", "n")
        .replace("wr", "r")
        .replace("qu", "k");

    let chars: Vec<char> = norm.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut prev_out: Option<char> = None;

    for (idx, &ch) in chars.iter().enumerate() {
        let mapped = match ch {
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' => {
                if idx == 0 {
                    'a'
                } else {
                    continue;
                }
            }
            'c' => {
                let next = chars.get(idx + 1).copied();
                if matches!(next, Some('e' | 'i' | 'y')) {
                    's'
                } else {
                    'k'
                }
            }
            'q' => 'k',
            'z' => 's',
            'v' => 'f',
            'p' => 'b',
            'd' => 't',
            'g' => 'k',
            'h' | 'w' => {
                if idx == 0 {
                    ch
                } else {
                    continue;
                }
            }
            other => other,
        };
        if prev_out != Some(mapped) {
            out.push(mapped);
            prev_out = Some(mapped);
        }
    }
    out
}

/// Group phonetically confusable initial letters (voiced/unvoiced stops, fricatives,
/// unstressed initial vowels, and dropped initial `e` before `x`) so high-confidence
/// vocabulary grounding handles typical bilingual ASR initial-sound drift.
fn same_phonetic_initial(a: Option<char>, b: Option<char>) -> bool {
    let (Some(ca), Some(cb)) = (a, b) else {
        return false;
    };
    if ca == cb {
        return true;
    }
    matches!(
        (ca, cb),
        ('c' | 'k' | 'q', 'c' | 'k' | 'q')
            | ('p' | 'b', 'p' | 'b')
            | ('t' | 'd', 't' | 'd')
            | ('g' | 'k', 'g' | 'k')
            | ('f' | 'v' | 'w', 'f' | 'v' | 'w')
            | ('s' | 'z' | 'x', 's' | 'z' | 'x')
            | ('a' | 'e' | 'i' | 'o' | 'u', 'a' | 'e' | 'i' | 'o' | 'u')
            | ('e', 'x')
            | ('x', 'e')
    )
}

/// Optimal string alignment (Damerau-Levenshtein) edit distance supporting adjacent transpositions.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let sa: Vec<char> = a.chars().collect();
    let sb: Vec<char> = b.chars().collect();
    let n = sa.len();
    let m = sb.len();
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in dp.iter_mut().enumerate().take(n + 1) {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate().take(m + 1) {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(sa[i - 1] != sb[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && sa[i - 1] == sb[j - 2] && sa[i - 2] == sb[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[n][m]
}

fn is_common_english_word(lower: &str) -> bool {
    matches!(
        lower,
        "a" | "an" | "the" | "and" | "or" | "but" | "for" | "nor" | "not" | "yet" | "so" | "in"
            | "on" | "at" | "to" | "of" | "by" | "up" | "as" | "if" | "is" | "am" | "are" | "was"
            | "were" | "be" | "been" | "have" | "has" | "had" | "do" | "does" | "did" | "will"
            | "would" | "can" | "could" | "may" | "might" | "must" | "shall" | "should" | "this"
            | "that" | "these" | "those" | "here" | "there" | "then" | "than" | "when" | "where"
            | "what" | "which" | "who" | "how" | "why" | "all" | "any" | "some" | "more" | "most"
            | "only" | "very" | "just" | "also" | "with" | "from" | "into" | "over" | "under"
            | "after" | "before" | "about" | "your" | "my" | "our" | "their" | "its" | "his"
            | "her" | "you" | "we" | "they" | "he" | "she" | "it" | "me" | "him" | "us" | "them"
            // Common desktop/UI verbs & nouns that must never be fuzzy-corrupted into another word
            | "open" | "close" | "click" | "save" | "send" | "file" | "files" | "page" | "next"
            | "back" | "help" | "stop" | "exit" | "quit" | "copy" | "paste" | "cut" | "edit"
            | "view" | "find" | "play" | "pause" | "text" | "note" | "mail" | "home" | "tab"
            | "line" | "list" | "code" | "test" | "work" | "time" | "name" | "date" | "move"
            | "show" | "hide" | "make" | "take" | "give" | "keep" | "turn" | "pull" | "push"
            | "read" | "book" | "call" | "chat" | "plan" | "step" | "task" | "part" | "form"
            | "item" | "menu" | "icon" | "link" | "type" | "font" | "size" | "bold" | "left"
            | "right" | "down" | "high" | "dark" | "full" | "auto" | "main" | "mode" | "done"
            | "pass" | "fail" | "good" | "fine" | "true" | "false" | "none" | "zero" | "ship"
            | "raft" | "card" | "dock" | "port" | "path" | "root" | "user" | "data" | "info"
            | "need" | "want" | "change" | "update" | "create" | "delete" | "select" | "search"
            | "switch" | "window" | "screen" | "button" | "folder" | "scroll" | "check"
            | "start" | "write" | "print" | "clear" | "reset" | "apply" | "cancel" | "confirm"
            | "status" | "state" | "field" | "title" | "label" | "value" | "count" | "total"
            | "please" | "hello" | "thanks" | "thank" | "ppt" | "pdf" | "doc" | "csv" | "json"
    )
}

fn is_common_english_function_word(lower: &str) -> bool {
    matches!(
        lower,
        "i" | "a"
            | "an"
            | "in"
            | "on"
            | "to"
            | "of"
            | "is"
            | "at"
            | "or"
            | "as"
            | "be"
            | "by"
            | "do"
            | "go"
            | "if"
            | "it"
            | "my"
            | "no"
            | "so"
            | "up"
            | "we"
            | "he"
            | "me"
            | "us"
            | "am"
            | "are"
            | "was"
            | "the"
            | "and"
            | "for"
            | "not"
    )
}

fn is_common_english_bigram(w1: &str, w2: &str) -> bool {
    matches!(
        (w1, w2),
        ("i", "am")
            | ("i", "is")
            | ("i", "was")
            | ("i", "will")
            | ("i", "have")
            | ("i", "can")
            | ("i", "do")
            | ("i", "want")
            | ("i", "need")
            | ("in", "a")
            | ("on", "a")
            | ("to", "a")
            | ("of", "a")
            | ("at", "a")
            | ("is", "a")
            | ("it", "is")
            | ("to", "do")
            | ("to", "be")
            | ("in", "it")
            | ("on", "it")
            | ("by", "a")
            | ("a", "bit")
            | ("a", "lot")
            | ("a", "new")
            | ("a", "big")
            | ("a", "file")
            | ("a", "page")
            | ("a", "tab")
            | ("a", "line")
            | ("no", "one")
            | ("so", "far")
            | ("up", "to")
    )
}

/// Stage 1: Strip leading hesitation fillers when followed by substantive command text,
/// and clean isolated inline Chinese hesitation `呃` sandwiched next to Latin tokens or punctuation.
fn strip_hesitation_fillers(raw: &str) -> (String, Vec<String>) {
    let mut current = raw.trim().to_string();
    let mut stripped = Vec::new();

    // Leading hesitation fillers (must be followed by punctuation/space OR a non-empty command body)
    const LEADING_FILLERS_WITH_SEP: &[&str] = &[
        "呃，",
        "呃,",
        "呃。",
        "呃、",
        "呃 ",
        "嗯，",
        "嗯,",
        "嗯。",
        "嗯、",
        "嗯 ",
        "额，",
        "额,",
        "额。",
        "额、",
        "额 ",
        "啊，",
        "啊,",
        "啊 ",
        "哦，",
        "哦,",
        "哦 ",
        "那个，",
        "那个,",
        "那个 ",
        "就是，",
        "就是,",
        "uh,",
        "uh ",
        "um,",
        "um ",
        "er,",
        "er ",
        "erm,",
        "erm ",
    ];

    loop {
        let lower_prefix = current.to_ascii_lowercase();
        let mut matched_len: Option<(usize, String)> = None;
        for &pat in LEADING_FILLERS_WITH_SEP {
            if pat.is_ascii() {
                if lower_prefix.starts_with(pat) {
                    let rest = current[pat.len()..].trim_start();
                    if has_substantive_content(rest) {
                        matched_len = Some((pat.len(), current[..pat.len()].trim().to_string()));
                        break;
                    }
                }
            } else if let Some(stripped_rest) = current.strip_prefix(pat) {
                let rest = stripped_rest.trim_start();
                if has_substantive_content(rest) {
                    matched_len = Some((pat.len(), pat.trim().to_string()));
                    break;
                }
            }
        }
        if let Some((len, filler)) = matched_len {
            stripped.push(filler);
            current = current[len..].trim_start().to_string();
            continue;
        }
        // Also strip bare leading `呃` / `嗯` when followed by another filler or >=2-char command
        // (e.g. `"嗯呃，接下来..."` -> `"接下来..."`, `"呃帮我打开设置"` -> `"帮我打开设置"`),
        // without touching standalone interjections (`"嗯"`, `"嗯哼"`) or real words (`"总额"`).
        let mut stripped_bare = false;
        for bare in ["呃", "嗯"] {
            if let Some(rest) = current.strip_prefix(bare) {
                let trimmed = rest.trim_start();
                let is_part_of_interjection = trimmed.starts_with('哼')
                    || trimmed.starts_with('嗯')
                    || trimmed.starts_with('啊');
                if !is_part_of_interjection
                    && trimmed.chars().count() >= 2
                    && has_substantive_content(trimmed)
                {
                    stripped.push(bare.to_string());
                    current = trimmed.to_string();
                    stripped_bare = true;
                    break;
                }
            }
        }
        if !stripped_bare {
            break;
        }
    }

    // Clean isolated inline `呃` between ASCII/Latin tokens (e.g. `"PPT呃pending"` -> `"PPT pending"`)
    // or surrounded by Chinese commas (`"，呃，"` -> `"，"`).
    let (cleaned_inline, inline_removed) = clean_inline_hesitation(&current);
    if inline_removed > 0 {
        stripped.push("呃".to_string());
        current = cleaned_inline;
    }

    (current, stripped)
}

fn has_substantive_content(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_alphanumeric() || ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

fn clean_inline_hesitation(input: &str) -> (String, usize) {
    let chars: Vec<char> = input.chars().collect();
    if chars.len() < 3 {
        return (input.to_string(), 0);
    }
    let mut out = String::with_capacity(input.len());
    let mut removed = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '呃' && i > 0 && i + 1 < chars.len() {
            let prev = chars[i - 1];
            let next = chars[i + 1];
            let prev_is_latin = prev.is_ascii_alphanumeric();
            let next_is_latin = next.is_ascii_alphanumeric();
            let prev_is_sep = prev.is_whitespace() || matches!(prev, '，' | ',' | '、');
            let next_is_sep = next.is_whitespace() || matches!(next, '，' | ',' | '、');

            if prev_is_latin && next_is_latin {
                // "PPT呃pending" -> "PPT pending"
                out.push(' ');
                removed += 1;
                i += 1;
                continue;
            }
            if (prev_is_latin && next_is_sep) || (prev_is_sep && next_is_latin) {
                if !out.ends_with(' ') && next_is_latin {
                    out.push(' ');
                }
                removed += 1;
                i += 1;
                continue;
            }
            if prev_is_sep && next_is_sep {
                // "把，呃，这个" -> "把，这个" (skip trailing duplicate comma)
                removed += 1;
                i += 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, removed)
}

#[derive(Debug, Clone)]
struct AsciiSpan {
    start: usize,
    end: usize,
    text: String,
    lower: String,
}

fn find_ascii_word_spans(s: &str) -> Vec<AsciiSpan> {
    let mut spans = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphanumeric() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || (matches!(bytes[i], b'-' | b'_' | b'.')
                        && i + 1 < bytes.len()
                        && bytes[i + 1].is_ascii_alphanumeric()))
            {
                i += 1;
            }
            let text = s[start..i].to_string();
            let lower = text.to_ascii_lowercase();
            spans.push(AsciiSpan {
                start,
                end: i,
                text,
                lower,
            });
        } else {
            i += 1;
        }
    }
    spans
}

fn pick_best_vocab_token<'a>(index: &'a VocabIndex, ids: &[usize]) -> Option<&'a VocabToken> {
    ids.iter()
        .map(|&id| &index.tokens[id])
        .min_by_key(|t| (t.priority, !t.is_compound, usize::MAX - t.canonical.len()))
}

/// Stage 2: Collapse spaced-out Latin letters/acronyms/compounds matching `ScreenVocab`
/// (e.g., `"k v dive"` -> `"KV-Dive"`, `"q 4"` -> `"Q4"`).
fn repair_spaced_acronyms(
    input: &str,
    index: &VocabIndex,
    token_repairs: &mut Vec<(String, String)>,
    hints: &mut Vec<RepairHint>,
) -> String {
    if index.by_skeleton.is_empty() {
        return input.to_string();
    }
    let spans = find_ascii_word_spans(input);
    if spans.len() < 2 {
        return input.to_string();
    }

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < spans.len() {
        let mut best_match: Option<(usize, &VocabToken, String)> = None;
        let max_j = (i + 7).min(spans.len() - 1);

        for j in (i + 1)..=max_j {
            // Ensure consecutive spans are separated ONLY by horizontal whitespace or hyphen
            let mut contiguous = true;
            for k in i..j {
                let between = &input[spans[k].end..spans[k + 1].start];
                if between.is_empty() || !between.chars().all(|c| c == ' ' || c == '\t' || c == '-')
                {
                    contiguous = false;
                    break;
                }
            }
            if !contiguous {
                break;
            }

            let group = &spans[i..=j];
            // Guard common English 2-word phrases like "I am", "in a", "to do"
            if group.len() == 2 {
                let w1 = group[0].lower.as_str();
                let w2 = group[1].lower.as_str();
                if is_common_english_bigram(w1, w2) {
                    continue;
                }
                if is_common_english_function_word(w1)
                    && w2.len() >= 2
                    && w2.chars().all(|c| c.is_ascii_alphabetic())
                {
                    continue;
                }
            }

            let skeleton: String = group.iter().map(|s| alnum_skeleton(&s.text)).collect();
            if skeleton.len() < 2 {
                continue;
            }
            if let Some(ids) = index.by_skeleton.get(&skeleton) {
                if let Some(best_tok) = pick_best_vocab_token(index, ids) {
                    // Allow exact skeleton joins when:
                    // - the target is a hyphenated/underscored/dotted compound (e.g. "KV dive" -> "KV-Dive"),
                    // - the speaker spelled out short tokens (e.g. "q 4" -> "Q4", "a p i" -> "API"), OR
                    // - a non-common multi-part technical/proper token (>=5 chars or CamelCase) was
                    //   split by ASR whitespace (e.g. "kv mem" -> "kvmem", "Git hub" -> "GitHub",
                    //   "Post gre SQL" -> "PostgreSQL", "Excali draw" -> "Excalidraw").
                    let single_char_count = group.iter().filter(|s| s.text.len() == 1).count();
                    let short_count = group.iter().filter(|s| s.text.len() <= 2).count();
                    let has_internal_upper = best_tok
                        .canonical
                        .chars()
                        .skip(1)
                        .any(|c| c.is_ascii_uppercase());
                    let is_split_technical_exact = !is_common_english_word(&best_tok.lower)
                        && (skeleton.len() >= 5 || has_internal_upper)
                        && !group.iter().all(|s| is_common_english_word(&s.lower));
                    if !best_tok.is_compound
                        && single_char_count == 0
                        && short_count < 2
                        && !is_split_technical_exact
                    {
                        continue;
                    }
                    let raw_slice = input[spans[i].start..spans[j].end].to_string();
                    if raw_slice != best_tok.canonical {
                        // Prefer longest matching span
                        best_match = Some((j, best_tok, raw_slice));
                    }
                }
            }
        }

        // Also check 2- to 3-word split fuzzy compounds (e.g. "Excala draw" / "Ex cali draw" ->
        // "Excalidraw", "Post gre S Q L" -> "PostgreSQL") when combined length >= 7 and not a
        // common English phrase.
        if best_match.is_none() {
            for span_len in [3usize, 2usize] {
                if i + span_len > spans.len() {
                    continue;
                }
                let end_i = i + span_len - 1;
                let mut contiguous = true;
                for k in i..end_i {
                    let gap = &input[spans[k].end..spans[k + 1].start];
                    if gap.is_empty() || !gap.chars().all(|c| c.is_whitespace() || c == '-') {
                        contiguous = false;
                        break;
                    }
                }
                if !contiguous {
                    continue;
                }
                if span_len == 2
                    && (is_common_english_bigram(&spans[i].lower, &spans[i + 1].lower)
                        || (is_common_english_function_word(&spans[i].lower)
                            && spans[i + 1].lower.len() >= 2
                            && spans[i + 1].lower.chars().all(|c| c.is_ascii_alphabetic())))
                {
                    continue;
                }
                let combined: String = spans[i..=end_i]
                    .iter()
                    .map(|s| alnum_skeleton(&s.text))
                    .collect();
                if combined.len() < 7 {
                    continue;
                }
                let comb_ph = ascii_phonetic_key(&combined);
                let comb_first = combined.chars().next();
                let comb_last = combined.chars().last();
                let mut fuzzy_cands: Vec<(usize, bool, &VocabToken)> = Vec::new();
                for tok in &index.tokens {
                    if tok.lower.len() < 7 || tok.lower.len().abs_diff(combined.len()) > 2 {
                        continue;
                    }
                    let dist = damerau_levenshtein(&combined, &tok.lower);
                    if dist == 0 || dist > 2 {
                        continue;
                    }
                    let ph = !comb_ph.is_empty() && comb_ph == tok.phonetic;
                    let same_init = same_phonetic_initial(comb_first, tok.lower.chars().next());
                    let same_end = comb_last == tok.lower.chars().last();
                    let same_edges = same_init && same_end;
                    if (dist == 1 && (ph || same_edges)) || (dist == 2 && same_edges && ph) {
                        fuzzy_cands.push((dist, ph, tok));
                    }
                }
                fuzzy_cands.sort_by_key(|(d, ph, tok)| (*d, !*ph, tok.priority));
                if let Some((bd, bph, btok)) = fuzzy_cands.first().copied() {
                    let tied = fuzzy_cands.iter().skip(1).any(|(d, ph, tok)| {
                        *d == bd && *ph == bph && !tok.lower.eq_ignore_ascii_case(&btok.lower)
                    });
                    if !tied {
                        let raw_slice = input[spans[i].start..spans[end_i].end].to_string();
                        if raw_slice != btok.canonical {
                            best_match = Some((end_i, btok, raw_slice));
                            break;
                        }
                    }
                }
            }
        }

        if let Some((end_idx, tok, raw_slice)) = best_match {
            replacements.push((spans[i].start, spans[end_idx].end, tok.canonical.clone()));
            token_repairs.push((raw_slice, tok.canonical.clone()));
            if !tok.parent_label.eq_ignore_ascii_case(&tok.canonical)
                && !input.contains(&tok.parent_label)
            {
                hints.push(RepairHint {
                    spoken_span: tok.canonical.clone(),
                    matched_label: tok.parent_label.clone(),
                    source: tok.source.to_string(),
                    confidence_pct: 95,
                });
            }
            i = end_idx + 1;
        } else {
            i += 1;
        }
    }

    apply_byte_replacements(input, &replacements)
}

/// Stage 3: High-confidence token normalization / fuzzy phonetic+edit-distance repair
/// and non-destructive `[Screen Context Hints]` anchor extraction.
fn ground_tokens_and_build_hints(
    input: &str,
    index: &VocabIndex,
    token_repairs: &mut Vec<(String, String)>,
    hints: &mut Vec<RepairHint>,
) -> String {
    if index.entries.is_empty() {
        return input.to_string();
    }

    let spans = find_ascii_word_spans(input);
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();

    for span in &spans {
        let skel = alnum_skeleton(&span.text);
        if skel.len() < 2 {
            continue;
        }

        // 1. Exact lowercase or skeleton match against visible vocab token
        let exact_ids = index
            .by_lower
            .get(&span.lower)
            .or_else(|| index.by_skeleton.get(&skel));
        if let Some(ids) = exact_ids {
            if let Some(best_tok) = pick_best_vocab_token(index, ids) {
                let common = is_common_english_word(&span.lower);
                // Repair casing/punctuation in-place if skeleton matched a compound (e.g. "kvdive" -> "KV-Dive")
                // OR if non-common token matches a structured vocab label with richer casing (e.g. "pending" -> "Pending").
                let differs_in_form = span.text != best_tok.canonical;
                let has_richer_casing = best_tok.canonical.chars().any(|c| c.is_ascii_uppercase())
                    || best_tok.canonical.contains(['-', '_']);
                if differs_in_form && has_richer_casing && (!common || best_tok.is_compound) {
                    replacements.push((span.start, span.end, best_tok.canonical.clone()));
                    token_repairs.push((span.text.clone(), best_tok.canonical.clone()));
                }
                // Emit non-destructive anchor hint if parent label adds context (e.g. "pending" -> "3. Pending")
                if !common
                    && !best_tok.parent_label.eq_ignore_ascii_case(&span.text)
                    && !input.contains(&best_tok.parent_label)
                {
                    hints.push(RepairHint {
                        spoken_span: span.text.clone(),
                        matched_label: best_tok.parent_label.clone(),
                        source: best_tok.source.to_string(),
                        confidence_pct: 95,
                    });
                }
                continue;
            }
        }

        // 2a. Stuttered trailing letter on uppercase vocab acronym (e.g. "PDFf" -> "PDF")
        if span.lower.len() >= 4 && !is_common_english_word(&span.lower) {
            let mut chs = span.lower.chars();
            let last = chs.next_back();
            let second_last = chs.next_back();
            if last.is_some() && last == second_last {
                let trimmed = &span.lower[..span.lower.len() - 1];
                if trimmed.len() >= 3 {
                    if let Some(ids) = index.by_lower.get(trimmed) {
                        if let Some(best_tok) = pick_best_vocab_token(index, ids) {
                            if best_tok.canonical.chars().all(|c| !c.is_ascii_lowercase()) {
                                replacements.push((span.start, span.end, best_tok.canonical.clone()));
                                token_repairs.push((span.text.clone(), best_tok.canonical.clone()));
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // 2. Fuzzy phonetic + Damerau-Levenshtein matching (strictly length >= 4)
        if span.lower.len() < 4 {
            continue;
        }
        let is_common = is_common_english_word(&span.lower);
        let span_phonetic = ascii_phonetic_key(&span.lower);
        let span_first = span.lower.chars().next();
        let span_last = span.lower.chars().last();

        // Check prefix-stem hint for common short words matching a longer visible label
        // (e.g. spoken "ship" when visible label is "3. Shipped" -> non-destructive hint ONLY!)
        if is_common {
            let mut stem_matches: Vec<&VocabToken> = index
                .tokens
                .iter()
                .filter(|t| {
                    t.lower.len() > span.lower.len()
                        && t.lower.starts_with(&span.lower)
                        && (span.lower.len() * 10 >= t.lower.len() * 5)
                })
                .collect();
            stem_matches.sort_by_key(|t| (t.priority, t.lower.len()));
            if let Some(best) = stem_matches.first() {
                if !input.contains(&best.parent_label) {
                    hints.push(RepairHint {
                        spoken_span: span.text.clone(),
                        matched_label: best.parent_label.clone(),
                        source: best.source.to_string(),
                        confidence_pct: 80,
                    });
                }
            }
            continue;
        }

        // Non-common token: evaluate phonetic + edit-distance candidates
        let max_dist = if span.lower.len() >= 5 { 2 } else { 1 };
        let mut candidates: Vec<(usize, bool, &VocabToken)> = Vec::new();
        for tok in &index.tokens {
            if tok.lower.len() < 4 {
                continue;
            }
            // Fast check for spoken voiceless `-ed` past-tense reduction (e.g. `"Shipped"`
            // pronounced `/shipt/` misheard as `"shift"`/`"shipt"`, `"Checked"` -> `"checkt"`):
            // strictly requires the target word in live screen vocab, length >= 5, identical
            // >=3-char prefix + final `t`/`d`, and edit distance <= 1 against the reduced form.
            if span.lower.len() >= 5 {
                if let Some(approx) = spoken_past_tense_approx(&tok.lower) {
                    let approx_dist = damerau_levenshtein(&span.lower, &approx);
                    if approx_dist <= 1
                        && common_ascii_prefix_len(&span.lower, &approx) >= 3
                        && span_last == approx.chars().last()
                    {
                        candidates.push((approx_dist.max(1), true, tok));
                        continue;
                    }
                }
            }
            if tok.lower.len().abs_diff(span.lower.len()) > max_dist {
                continue;
            }
            let dist = damerau_levenshtein(&span.lower, &tok.lower);
            if dist == 0 || dist > max_dist {
                continue;
            }
            let phonetic_match = !span_phonetic.is_empty() && span_phonetic == tok.phonetic;
            let same_first = same_phonetic_initial(span_first, tok.lower.chars().next());
            let same_last = span_last == tok.lower.chars().last();
            let accepted = if dist == 1 {
                same_first || phonetic_match
            } else if span.lower.len() < 7 {
                // dist == 2 on 5-6 char tokens requires strict exact phonetic skeleton match
                // plus compatible initial & identical ending (e.g. "Krypto" -> "Crypto").
                phonetic_match && same_first && same_last
            } else {
                // dist == 2 (len >= 7): require phonetically compatible initial AND either
                // exact phonetic match or same ending + phonetic/letter ordered subsequence
                // (e.g. "Opidian"->"Obsidian", "PostgsQL"->"PostgreSQL", "Xcalidraw"->"Excalidraw").
                same_first
                    && (phonetic_match
                        || (same_last
                            && (is_ordered_subseq(&span.lower, &tok.lower)
                                || is_ordered_subseq(&tok.lower, &span.lower)
                                || (!span_phonetic.is_empty()
                                    && (is_ordered_subseq(&span_phonetic, &tok.phonetic)
                                        || is_ordered_subseq(&tok.phonetic, &span_phonetic))))))
            };
            if accepted {
                candidates.push((dist, phonetic_match, tok));
            }
        }

        if candidates.is_empty() {
            continue;
        }
        candidates.sort_by_key(|(d, ph, tok)| (*d, !*ph, tok.priority));
        let (best_dist, best_ph, best_tok) = candidates[0];

        // Ambiguity guard: if a DIFFERENT canonical word ties at the exact same distance & phonetic score,
        // refuse destructive rewrite to avoid corrupting user intent.
        let ambiguous = candidates.iter().skip(1).any(|(d, ph, tok)| {
            *d == best_dist && *ph == best_ph && !tok.lower.eq_ignore_ascii_case(&best_tok.lower)
        });
        if ambiguous {
            continue;
        }

        // High-confidence unambiguous fuzzy repair
        replacements.push((span.start, span.end, best_tok.canonical.clone()));
        token_repairs.push((span.text.clone(), best_tok.canonical.clone()));
        let conf = if best_dist == 1 && best_ph {
            92
        } else if best_dist == 1 {
            88
        } else {
            84
        };
        if !best_tok
            .parent_label
            .eq_ignore_ascii_case(&best_tok.canonical)
            && !input.contains(&best_tok.parent_label)
        {
            hints.push(RepairHint {
                spoken_span: span.text.clone(),
                matched_label: best_tok.parent_label.clone(),
                source: best_tok.source.to_string(),
                confidence_pct: conf,
            });
        }
    }

    let after_latin = apply_byte_replacements(input, &replacements);

    // 3. Non-destructive CJK anchor hints: match >= 3-char CJK phrases against visible labels/filenames
    add_cjk_anchor_hints(&after_latin, index, hints);

    after_latin
}

fn is_cjk(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
}

/// Approximate spoken voiceless past-tense pronunciation for regular `-ed` English words
/// (e.g. `"shipped"` -> `"shipt"`, `"dropped"` -> `"dropt"`, `"checked"` -> `"checkt"`).
fn spoken_past_tense_approx(word_lower: &str) -> Option<String> {
    if word_lower.len() < 6 || !word_lower.ends_with("ed") {
        return None;
    }
    let stem = &word_lower[..word_lower.len() - 2];
    let bytes = stem.as_bytes();
    if bytes.len() < 3 {
        return None;
    }
    let collapsed = if bytes.len() >= 4
        && bytes[bytes.len() - 1] == bytes[bytes.len() - 2]
        && matches!(bytes[bytes.len() - 1], b'p' | b'b' | b'k' | b'f' | b's')
    {
        &stem[..stem.len() - 1]
    } else if matches!(
        bytes[bytes.len() - 1],
        b'p' | b'k' | b'f' | b's' | b'h' | b'x'
    ) {
        stem
    } else {
        return None;
    };
    Some(format!("{collapsed}t"))
}

fn common_ascii_prefix_len(a: &str, b: &str) -> usize {
    a.bytes()
        .zip(b.bytes())
        .take_while(|(x, y)| x == y)
        .count()
}

fn is_ordered_subseq(needle: &str, haystack: &str) -> bool {
    let mut n_it = needle.chars();
    let Some(mut target) = n_it.next() else {
        return true;
    };
    for h in haystack.chars() {
        if h == target {
            match n_it.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}

fn add_cjk_anchor_hints(text: &str, index: &VocabIndex, hints: &mut Vec<RepairHint>) {
    // Extract contiguous CJK runs from the spoken text
    let mut text_runs: Vec<String> = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if is_cjk(c) {
            cur.push(c);
        } else if !cur.is_empty() {
            if cur.chars().count() >= 3 {
                text_runs.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 3 {
        text_runs.push(cur);
    }
    if text_runs.is_empty() {
        return;
    }

    for entry in &index.entries {
        if text.contains(&entry.label) {
            continue;
        }
        let label_cjk: String = entry.label.chars().filter(|&c| is_cjk(c)).collect();
        let label_chars: Vec<char> = label_cjk.chars().collect();
        if label_chars.len() < 3 {
            continue;
        }
        // Check if any >=3-char CJK substring of the label appears in the spoken text
        // (e.g. spoken "打开季度报告" matching visible file "第三季度报告.xlsx")
        let mut best_span: Option<String> = None;
        for run in &text_runs {
            let run_chars: Vec<char> = run.chars().collect();
            let max_len = run_chars.len().min(label_chars.len()).min(8);
            'len_loop: for sub_len in (3..=max_len).rev() {
                for start in 0..=(label_chars.len() - sub_len) {
                    let sub: String = label_chars[start..start + sub_len].iter().collect();
                    if run.contains(&sub) {
                        if best_span.as_ref().is_none_or(|b| sub.len() > b.len()) {
                            best_span = Some(sub);
                        }
                        break 'len_loop;
                    }
                }
            }
        }
        if let Some(span) = best_span {
            hints.push(RepairHint {
                spoken_span: span,
                matched_label: entry.label.clone(),
                source: entry.source.to_string(),
                confidence_pct: 86,
            });
        }
    }
}

fn apply_byte_replacements(input: &str, replacements: &[(usize, usize, String)]) -> String {
    if replacements.is_empty() {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 16);
    let mut cursor = 0usize;
    for (start, end, repl) in replacements {
        if *start < cursor || *end > input.len() {
            continue;
        }
        out.push_str(&input[cursor..*start]);
        out.push_str(repl);
        cursor = *end;
    }
    out.push_str(&input[cursor..]);
    out
}

/// Run the full Context-Grounded ASR Semantic Repair pipeline (<1 ms, zero LLM calls).
pub fn repair_transcript(raw: &str, vocab: &ScreenVocab) -> AsrRepairOutcome {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return AsrRepairOutcome {
            raw: trimmed.to_string(),
            repaired: String::new(),
            planner_text: String::new(),
            stripped_fillers: Vec::new(),
            token_repairs: Vec::new(),
            context_hints: Vec::new(),
        };
    }

    // Stage 1: Strip leading / isolated inline hesitation fillers
    let (after_fillers, stripped_fillers) = strip_hesitation_fillers(trimmed);

    if vocab.is_empty() {
        return AsrRepairOutcome {
            raw: trimmed.to_string(),
            repaired: after_fillers.clone(),
            planner_text: after_fillers,
            stripped_fillers,
            token_repairs: Vec::new(),
            context_hints: Vec::new(),
        };
    }

    let index = VocabIndex::build(vocab);
    let mut token_repairs = Vec::new();
    let mut raw_hints = Vec::new();

    // Stage 2: Spaced-out acronyms & compound words
    let after_acronyms =
        repair_spaced_acronyms(&after_fillers, &index, &mut token_repairs, &mut raw_hints);

    // Stage 3: High-confidence token grounding + non-destructive anchor hints
    let repaired =
        ground_tokens_and_build_hints(&after_acronyms, &index, &mut token_repairs, &mut raw_hints);

    // Deduplicate hints by matched_label (keep highest confidence) and cap at 4
    let mut best_by_label: HashMap<String, RepairHint> = HashMap::new();
    for h in raw_hints {
        let key = h.matched_label.to_ascii_lowercase();
        match best_by_label.get(&key) {
            Some(prev) if prev.confidence_pct >= h.confidence_pct => {}
            _ => {
                best_by_label.insert(key, h);
            }
        }
    }
    let mut context_hints: Vec<RepairHint> = best_by_label.into_values().collect();
    context_hints.sort_by(|a, b| {
        b.confidence_pct
            .cmp(&a.confidence_pct)
            .then_with(|| a.matched_label.cmp(&b.matched_label))
    });
    context_hints.truncate(4);

    let planner_text = if context_hints.is_empty() {
        repaired.clone()
    } else {
        let joined: Vec<String> = context_hints
            .iter()
            .map(|h| format!("\"{}\" -> \"{}\"", h.spoken_span, h.matched_label))
            .collect();
        format!(
            "{}\n[Screen Context Hints: {}]",
            repaired,
            joined.join("; ")
        )
    };

    AsrRepairOutcome {
        raw: trimmed.to_string(),
        repaired,
        planner_text,
        stripped_fillers,
        token_repairs,
        context_hints,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UiaElement;

    #[test]
    fn repairs_live_ppt_pending_to_shipped_example_with_screen_hint() {
        let vocab = ScreenVocab {
            active_window_title: Some("Q4 Roadmap Slides".into()),
            ui_labels: vec!["3. Pending".into(), "Status: Draft".into()],
            workspace_files: vec!["Q4_Budget.xlsx".into()],
            ..Default::default()
        };
        let out = repair_transcript("呃，帮我把当前这些PPT呃pending改成ship。", &vocab);
        assert_eq!(out.repaired, "帮我把当前这些PPT Pending改成ship。");
        assert!(out.stripped_fillers.iter().any(|f| f.contains('呃')));
        assert!(out
            .context_hints
            .iter()
            .any(|h| h.matched_label == "3. Pending" && h.spoken_span == "pending"));
        assert!(out
            .planner_text
            .contains("[Screen Context Hints: \"pending\" -> \"3. Pending\"]"));
    }

    #[test]
    fn normalizes_spaced_out_latin_compound_kv_dive_from_title() {
        let vocab = ScreenVocab {
            active_window_title: Some("KV-Dive Control Center".into()),
            ..Default::default()
        };
        let out = repair_transcript("帮我打开 k v dive 设置面板", &vocab);
        assert_eq!(out.repaired, "帮我打开 KV-Dive 设置面板");
        assert_eq!(
            out.token_repairs,
            vec![("k v dive".to_string(), "KV-Dive".to_string())]
        );

        let out2 = repair_transcript("嗯，这是我们用 rust写的开源桌面智能体KV dive。", &vocab);
        assert_eq!(out2.repaired, "这是我们用 rust写的开源桌面智能体KV-Dive。");
        assert_eq!(
            out2.token_repairs,
            vec![("KV dive".to_string(), "KV-Dive".to_string())]
        );
    }

    #[test]
    fn strips_unseparated_stacked_chinese_fillers_before_command() {
        let vocab = ScreenVocab::default();
        let out = repair_transcript("嗯呃，接下来是我的一些演示。", &vocab);
        assert_eq!(out.repaired, "接下来是我的一些演示。");
    }

    #[test]
    fn normalizes_spaced_q4_and_hints_workspace_budget_file() {
        let vocab = ScreenVocab {
            workspace_files: vec!["Q4_Budget.xlsx".into(), "notes.md".into()],
            ..Default::default()
        };
        let out = repair_transcript("嗯，帮我打开 q 4 表格", &vocab);
        assert_eq!(out.repaired, "帮我打开 Q4 表格");
        assert!(out
            .context_hints
            .iter()
            .any(|h| h.matched_label == "Q4_Budget.xlsx"));
        assert!(out.planner_text.contains("Q4_Budget.xlsx"));
    }

    #[test]
    fn normalizes_three_letter_spaced_acronym_against_ui_label() {
        let vocab = ScreenVocab::from_terms(["API-Key Settings", "Refresh Token"]);
        let out = repair_transcript("fill in the a p i key field", &vocab);
        assert!(out.repaired.contains("API-Key"));
    }

    #[test]
    fn strips_stacked_leading_hesitation_fillers_when_command_follows() {
        let vocab = ScreenVocab::default();
        let out = repair_transcript("嗯，呃，打开记事本", &vocab);
        assert_eq!(out.repaired, "打开记事本");
        assert_eq!(out.stripped_fillers.len(), 2);
    }

    #[test]
    fn strips_english_leading_hesitation_fillers() {
        let vocab = ScreenVocab::default();
        let out = repair_transcript("uh, um, open the terminal window", &vocab);
        assert_eq!(out.repaired, "open the terminal window");
    }

    #[test]
    fn preserves_standalone_filler_without_collapsing_to_empty() {
        let vocab = ScreenVocab::from_terms(["3. Pending"]);
        let out = repair_transcript("嗯", &vocab);
        assert_eq!(out.repaired, "嗯");
        assert!(out.stripped_fillers.is_empty());
    }

    #[test]
    fn fuzzy_repairs_phonetically_misheard_vocab_token() {
        let vocab = ScreenVocab {
            ui_labels: vec!["3. Pending".into(), "Q4_Budget.xlsx".into()],
            ..Default::default()
        };
        let out = repair_transcript("把 panding 改成已完成并检查 budjet", &vocab);
        assert_eq!(out.repaired, "把 Pending 改成已完成并检查 Budget");
        assert!(out
            .context_hints
            .iter()
            .any(|h| h.matched_label == "3. Pending"));
        assert!(out
            .context_hints
            .iter()
            .any(|h| h.matched_label == "Q4_Budget.xlsx"));
    }

    #[test]
    fn fuzzy_repairs_adjacent_transposition_typo_in_vocab_token() {
        let vocab = ScreenVocab::from_terms(["Status: Draft"]);
        let out = repair_transcript("switch status to drfat", &vocab);
        assert_eq!(out.repaired, "switch status to Draft");
        assert!(out
            .context_hints
            .iter()
            .any(|h| h.matched_label == "Status: Draft"));
    }

    #[test]
    fn never_corrupts_common_english_words_near_vocab_labels() {
        let vocab = ScreenVocab::from_terms(["Status: Draft", "3. Shipped", "OpenAPI"]);
        let out = repair_transcript("open a raft and ship it home", &vocab);
        // Must NEVER overwrite "raft" -> "Draft" or "ship" -> "Shipped" or "open" -> "OpenAPI"
        assert_eq!(out.repaired, "open a raft and ship it home");
        assert!(out.token_repairs.is_empty());
        // Prefix stem "ship" may safely appear only as a non-destructive hint to "3. Shipped"
        assert!(out
            .context_hints
            .iter()
            .any(|h| h.spoken_span == "ship" && h.matched_label == "3. Shipped"));
        assert!(!out.context_hints.iter().any(|h| h.spoken_span == "raft"));
    }

    #[test]
    fn never_collapses_common_english_bigrams_like_i_am_into_acronym() {
        let vocab = ScreenVocab::from_terms(["IAM Console", "INBOX"]);
        let out = repair_transcript("I am checking in a folder", &vocab);
        assert_eq!(out.repaired, "I am checking in a folder");
        assert!(out.token_repairs.is_empty());
    }

    #[test]
    fn refuses_destructive_fuzzy_overwrite_when_two_vocab_tokens_tie() {
        let vocab = ScreenVocab::from_terms(["Beta_Config", "Bata_Config"]);
        let out = repair_transcript("check bita now", &vocab);
        assert_eq!(out.repaired, "check bita now");
        assert!(out.token_repairs.is_empty());
    }

    #[test]
    fn emits_non_destructive_cjk_anchor_hint_for_visible_chinese_filename() {
        let vocab = ScreenVocab {
            workspace_files: vec!["第三季度预算报告.xlsx".into()],
            ..Default::default()
        };
        let out = repair_transcript("帮我打开季度预算报告", &vocab);
        // Chinese prose stays completely untouched
        assert_eq!(out.repaired, "帮我打开季度预算报告");
        assert!(out
            .context_hints
            .iter()
            .any(|h| h.matched_label == "第三季度预算报告.xlsx"));
        assert!(out.planner_text.contains("第三季度预算报告.xlsx"));
    }

    #[test]
    fn does_not_emit_redundant_hint_when_exact_label_already_spoken() {
        let vocab = ScreenVocab::from_terms(["3. Pending"]);
        let out = repair_transcript("把 3. Pending 改成已完成", &vocab);
        assert_eq!(out.repaired, "把 3. Pending 改成已完成");
        assert!(out.context_hints.is_empty());
        assert_eq!(out.planner_text, out.repaired);
    }

    #[test]
    fn repairs_bilingual_split_compounds_stuttered_acronyms_and_long_tech_terms() {
        let vocab = ScreenVocab::from_terms([
            "Excalidraw",
            "Obsidian",
            "PDF",
            "PostgreSQL",
            "3. Pending",
            "Shipped",
        ]);
        let r1 = repair_transcript("Excala draw pending shipped.", &vocab);
        assert!(r1.repaired.contains("Excalidraw"), "got: {}", r1.repaired);
        assert!(r1.repaired.contains("Pending"), "got: {}", r1.repaired);
        assert!(r1.repaired.contains("Shipped"), "got: {}", r1.repaired);

        let r2 = repair_transcript("Opidian Q4.", &vocab);
        assert!(r2.repaired.contains("Obsidian"), "got: {}", r2.repaired);

        let r3 = repair_transcript("export to PDFf now", &vocab);
        assert!(r3.repaired.contains("PDF "), "got: {}", r3.repaired);
        assert!(!r3.repaired.contains("PDFf"), "got: {}", r3.repaired);

        let r4 = repair_transcript("Chrome PostgsQL.", &vocab);
        assert!(r4.repaired.contains("PostgreSQL"), "got: {}", r4.repaired);

        // Exact split technical tokens, 3-token fuzzy splits, and phonetic initial drift
        let vocab_ext = ScreenVocab::from_terms([
            "GitHub",
            "kvmem",
            "Issues",
            "Excalidraw",
            "Obsidian",
            "PostgreSQL",
            "Chrome",
        ]);
        let r5 = repair_transcript("打开 Git hub 上 kv mem 的 issue 页面", &vocab_ext);
        assert!(r5.repaired.contains("GitHub"), "got: {}", r5.repaired);
        assert!(r5.repaired.contains("kvmem"), "got: {}", r5.repaired);
        assert!(r5.repaired.contains("Issues"), "got: {}", r5.repaired);

        let r6 = repair_transcript("用 Ex cali draw 和 Post gre SQL", &vocab_ext);
        assert!(r6.repaired.contains("Excalidraw"), "got: {}", r6.repaired);
        assert!(r6.repaired.contains("PostgreSQL"), "got: {}", r6.repaired);

        let r7 = repair_transcript("打开 Krome 里的 Xcalidraw 和 Opsidian", &vocab_ext);
        assert!(r7.repaired.contains("Chrome"), "got: {}", r7.repaired);
        assert!(r7.repaired.contains("Excalidraw"), "got: {}", r7.repaired);
        assert!(r7.repaired.contains("Obsidian"), "got: {}", r7.repaired);
    }

    #[test]
    fn does_not_strip_chinese_character_inside_real_words() {
        let vocab = ScreenVocab::default();
        let out = repair_transcript("查询本月总额和限额", &vocab);
        assert_eq!(out.repaired, "查询本月总额和限额");
        assert!(out.stripped_fillers.is_empty());
    }

    #[test]
    fn from_runtime_sources_skips_password_fields_and_self_windows() {
        let windows = vec![
            WindowInfo {
                id: "1".into(),
                title: "KV-Dive HUD".into(),
                exe: "kv-dive".into(),
                active: false,
                ..Default::default()
            },
            WindowInfo {
                id: "2".into(),
                title: "Project Plan - Editor".into(),
                exe: "editor".into(),
                active: true,
                doc_path: Some("/tmp/Q4_Budget.xlsx".into()),
                ..Default::default()
            },
        ];
        let snap = UiaTreeSnapshot {
            window_id: "2".into(),
            title: "Project Plan - Editor".into(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: vec![
                UiaElement {
                    key: "1".into(),
                    kind: "Text".into(),
                    name: "3. Pending".into(),
                    password: false,
                    ..Default::default()
                },
                UiaElement {
                    key: "2".into(),
                    kind: "Edit".into(),
                    name: "Password".into(),
                    value: Some("SuperSecret99".into()),
                    password: true,
                    ..Default::default()
                },
            ],
        };
        let vocab = ScreenVocab::from_runtime_sources(&windows, Some(&snap), None, &[]);
        assert_eq!(
            vocab.active_window_title.as_deref(),
            Some("Project Plan - Editor")
        );
        assert!(vocab.ui_labels.contains(&"3. Pending".to_string()));
        assert!(!vocab.ui_labels.iter().any(|l| l.contains("SuperSecret")));
        assert!(vocab
            .workspace_files
            .contains(&"Q4_Budget.xlsx".to_string()));
        assert!(!vocab
            .window_titles
            .iter()
            .any(|t| t.contains("KV-Dive HUD")));
    }

    #[test]
    fn comma_separated_vocab_and_prompt_bias_work_cleanly() {
        let vocab = ScreenVocab::from_comma_separated("3. Pending, Status: Draft; Q4_Budget.xlsx");
        assert_eq!(vocab.extra_terms.len(), 3);
        let bias = vocab.to_asr_prompt_bias(120).unwrap();
        assert!(bias.contains("3. Pending"));
        assert!(bias.contains("Q4_Budget.xlsx"));
    }

    #[test]
    fn caps_screen_context_hints_to_four_compact_entries() {
        let vocab = ScreenVocab::from_terms([
            "1. AlphaTask",
            "2. BravoTask",
            "3. CharlieTask",
            "4. DeltaTask",
            "5. EchoTask",
            "6. FoxtrotTask",
        ]);
        let out = repair_transcript(
            "check alphatask bravotask charlietask deltatask echotask foxtrottask",
            &vocab,
        );
        assert!(out.context_hints.len() <= 4);
    }

    #[test]
    fn repairs_voiceless_past_tense_ed_against_live_screen_vocab_without_false_positives() {
        let vocab = ScreenVocab::from_terms(["3. Pending", "Shipped", "Checked"]);
        let out = repair_transcript("把 pending 改成 shift", &vocab);
        assert_eq!(out.repaired, "把 Pending 改成 Shipped");

        let out2 = repair_transcript("mark item as checkt", &vocab);
        assert_eq!(out2.repaired, "mark item as Checked");

        // Without "Shipped" in screen vocab, normal "shift" must stay untouched
        let empty = ScreenVocab::from_terms(["Settings", "Layout"]);
        let safe = repair_transcript("按住 shift 键点击", &empty);
        assert_eq!(safe.repaired, "按住 shift 键点击");
    }
}
