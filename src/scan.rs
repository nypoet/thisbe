//! Looks for passwords and keys in text that is about to be shared.
//!
//! This catches common mistakes. It cannot catch every secret, and it only looks at the text given.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::ops::Range;
use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::approval::to_hex;
use crate::status::clean_line;

/// Something that looks like a secret. Printing it never shows the whole text.
#[derive(Clone, PartialEq, Eq)]
pub struct Finding {
    pub kind: &'static str,
    text: String,
    span: Range<usize>,
}

impl Finding {
    /// The complete match, for showing to the person who decides whether it is a false alarm.
    pub fn reveal(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let length = self.text.chars().count();
        let start: String = self.text.chars().take(4.min(length / 4)).collect();
        write!(f, "{} ({:?}…, {length} characters)", self.kind, start)
    }
}

impl fmt::Debug for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Finding({self})")
    }
}

/// Text the person has marked as a false alarm, stored as salted hashes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Allowed {
    salt: String,
    hashes: BTreeSet<String>,
}

impl Allowed {
    pub fn new() -> Result<Self> {
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).context("could not get random data from the system")?;
        Ok(Allowed {
            salt: to_hex(&salt),
            hashes: BTreeSet::new(),
        })
    }

    pub fn add(&mut self, finding: &Finding) {
        self.hashes.insert(self.fingerprint(finding));
    }

    fn contains(&self, finding: &Finding) -> bool {
        self.hashes.contains(&self.fingerprint(finding))
    }

    fn fingerprint(&self, finding: &Finding) -> String {
        to_hex(&Sha256::digest(format!(
            "thisbe/allowed\0{}\0{}",
            self.salt, finding.text
        )))
    }
}

/// Words the person never wants sent, such as the names of private projects.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrivateWords(BTreeSet<String>);

impl PrivateWords {
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    pub fn add(&mut self, word: &str) -> Result<()> {
        let word = clean_line("the word", word, 60)?;
        ensure!(
            squash(&word).chars().count() >= 3,
            "a private word needs at least 3 letters or digits"
        );
        ensure!(self.0.insert(word), "that word is already on the list");
        Ok(())
    }

    pub fn remove(&mut self, word: &str) -> Result<()> {
        ensure!(self.0.remove(word.trim()), "that word is not on the list");
        Ok(())
    }

    /// The first private word in `text`. "My Client" also matches `my-client` and `myClient`, but
    /// not a longer word that happens to contain it.
    pub fn find(&self, text: &str) -> Option<&str> {
        let parts = split_words(text);
        self.0.iter().map(String::as_str).find(|private| {
            let wanted = squash(private);
            (0..parts.len()).any(|start| {
                let mut joined = String::new();
                for part in &parts[start..] {
                    joined.push_str(part);
                    if joined.len() >= wanted.len() {
                        break;
                    }
                }
                joined == wanted
            })
        })
    }
}

fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Splits at anything that isn't a letter or digit, and where camelCase starts a new word.
fn split_words(text: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut after_lowercase = false;
    for c in text.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && after_lowercase) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words.last_mut().expect("never empty").extend(c.to_lowercase());
        }
        after_lowercase = c.is_lowercase() || c.is_numeric();
    }
    words.retain(|w| !w.is_empty());
    words
}

struct Rule {
    kind: &'static str,
    pattern: Regex,
}

/// If a pattern has a capture group, the group is the secret; otherwise the whole match is.
static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    [
        ("private key", r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?s:.*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----)?"),
        ("age secret key", r"(?i)AGE-SECRET-KEY-1[0-9A-Z]{20,}"),
        ("AWS access key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
        ("GitHub token", r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})"),
        ("GitLab token", r"\bglpat-[A-Za-z0-9_-]{16,}"),
        ("Slack token", r"\bxox[a-z]-[A-Za-z0-9-]{10,}"),
        ("Slack webhook", r"https://hooks\.slack\.com/services/[A-Za-z0-9/]+"),
        ("Discord webhook", r"https://(?:\w+\.)?discord(?:app)?\.com/api/webhooks/\d+/[\w-]+"),
        ("Telegram bot token", r"\b\d{8,10}:[A-Za-z0-9_-]{35}"),
        ("AI provider key", r"\bsk-[A-Za-z0-9_-]{16,}"),
        ("Google API key", r"\bAIza[A-Za-z0-9_-]{30,}"),
        ("Google sign-in token", r"\bya29\.[A-Za-z0-9_-]{20,}"),
        ("Stripe key", r"\b(?:sk|rk|pk|whsec)_(?:(?:live|test)_)?[A-Za-z0-9]{16,}"),
        ("npm token", r"\bnpm_[A-Za-z0-9]{30,}"),
        ("Hugging Face token", r"\bhf_[A-Za-z0-9]{20,}"),
        ("signed web token", r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}(?:\.[A-Za-z0-9_-]*)?"),
        ("password in a web address", r"(?i)\b[a-z][a-z0-9+.-]*://[^\s/:@]*:([^\s/@]+)@"),
        ("authorization header", r"(?i)\b(?:bearer|basic)\s+([A-Za-z0-9._~+/=-]{16,})"),
    ]
    .into_iter()
    .map(|(kind, pattern)| Rule { kind, pattern: Regex::new(pattern).expect("built-in pattern") })
    .collect()
});

/// A name that says that its value is a secret, such as `DB_PASSWORD`.
const SECRET_NAME: &str = r"(?i)(?:passw(?:or)?d|passphrase|pwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|credentials?)[\w.-]*";

/// `password=...`, `API_KEY: "..."`, `the token is ...`
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    let value = r#"["']?(\s*(?:=>|:=|=|:)\s*|\s+is\s+)(?:"([^"]{6,})"|'([^']{6,})'|([^\s"',;]{6,}))"#;
    Regex::new(&format!("{SECRET_NAME}{value}")).expect("built-in pattern")
});

static ENDS_WITH_SECRET_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("{SECRET_NAME}$")).expect("built-in pattern"));

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:<[^>]*>|\$\{?\w+\}?|\$?\{\{[^}]*\}\}|[*x.]+)$").expect("built-in pattern")
});

static LONG_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9+=]{20,}").expect("built-in pattern"));

/// Everything in `text` that looks like a secret and has not been marked as a false alarm.
pub fn scan(text: &str, allowed: &Allowed) -> Vec<Finding> {
    let mut findings = find(text, is_worth_reporting);
    findings.retain(|f| !allowed.contains(f));
    findings
}

/// Like [`scan`], for text that is mostly code, where `token = next_token()` is no secret.
pub(crate) fn scan_code(text: &str, allowed: &Allowed) -> Vec<Finding> {
    let mut findings = find(text, |c| is_worth_reporting(c) && is_written_out(c));
    findings.retain(|f| !allowed.contains(f));
    findings
}

/// Whether the name of a field makes its text a secret, as in `{"password": "swordfish"}`. What the text
/// itself contains is for [`scan`] to find.
pub(crate) fn is_named_secret(name: &str, text: &str, allowed: &Allowed) -> bool {
    // Counted as written in JSON, where a line break takes two characters.
    let long_enough = text.escape_debug().count() >= 6;
    let finding = Finding {
        kind: "password or key",
        text: text.to_owned(),
        span: 0..text.len(),
    };
    long_enough
        && ENDS_WITH_SECRET_NAME.is_match(name)
        && !PLACEHOLDER.is_match(text)
        && !allowed.contains(&finding)
}

/// Whether the value itself is there, and not a name or call that stands for it.
fn is_written_out(assignment: &Captures) -> bool {
    let Some(value) = assignment.get(4) else {
        return true;
    };
    let value = value.as_str();
    if value.contains(['(', ')', '[', ']', '{', '}', '<', '>', '&', '$']) || value.contains("::") {
        return false;
    }
    // As in a settings file: `DB_PASSWORD=swordfish`.
    let name = assignment[0].split(['=', ':', ' ']).next().unwrap_or_default();
    let constant = &assignment[1] == "=" && !name.chars().any(char::is_lowercase);
    constant || (value.contains(|c: char| c.is_ascii_digit()) && value.contains(char::is_alphabetic))
}

fn is_worth_reporting(assignment: &Captures) -> bool {
    let value = assignment.get(2).or_else(|| assignment.get(3));
    let value = value
        .or_else(|| assignment.get(4))
        .expect("one alternative matched");
    // "token: expired" is ordinary writing, so without `=` or quotes the value must look odd.
    let certain = assignment[1].contains('=') || assignment.get(4).is_none();
    let odd = value
        .as_str()
        .chars()
        .any(|ch| !ch.is_alphabetic() && !".-_)/".contains(ch));
    (certain || odd) && !PLACEHOLDER.is_match(value.as_str())
}

fn find(text: &str, counts: impl Fn(&Captures) -> bool) -> Vec<Finding> {
    let mut found: Vec<Finding> = Vec::new();
    let mut add = |kind, m: regex::Match| {
        // Rules overlap; the first and most specific one names the finding.
        if found
            .iter()
            .all(|f| m.end() <= f.span.start || m.start() >= f.span.end)
        {
            found.push(Finding {
                kind,
                text: m.as_str().to_owned(),
                span: m.range(),
            });
        }
    };
    for rule in RULES.iter() {
        for c in rule.pattern.captures_iter(text) {
            add(rule.kind, c.get(1).or_else(|| c.get(0)).expect("whole match"));
        }
    }
    for c in ASSIGNMENT.captures_iter(text).filter(counts) {
        let value = c.get(2).or_else(|| c.get(3)).or_else(|| c.get(4));
        add("password or key", value.expect("one alternative matched"));
    }
    for m in LONG_WORD.find_iter(text) {
        if looks_random(m.as_str()) {
            add("random-looking text", m);
        }
    }
    found.sort_by_key(|f| f.span.start);
    found
}

fn looks_random(word: &str) -> bool {
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let letters = word.bytes().filter(u8::is_ascii_alphabetic).count();
    if digits < 2 || letters < 2 {
        return false;
    }
    if word.bytes().all(|b| b.is_ascii_hexdigit()) {
        // A git commit. A password of this form is still found if its name is beside it.
        let commit = word.len() == 40 && !word.contains(|c: char| c.is_ascii_uppercase());
        return !commit && word.len() >= 32 && entropy(word) >= 3.0;
    }
    entropy(word) >= 3.5
}

/// Average information per character, in bits.
fn entropy(word: &str) -> f64 {
    let mut counts: HashMap<u8, f64> = HashMap::new();
    for b in word.bytes() {
        *counts.entry(b).or_default() += 1.0;
    }
    let total = word.len() as f64;
    counts.values().map(|n| -(n / total) * (n / total).log2()).sum()
}
