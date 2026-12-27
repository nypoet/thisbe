//! Which Thisbe someone runs, so that connected people know who should update.

use std::cmp::Ordering;
use std::fmt;
use std::sync::LazyLock;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::status::clean_line;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub number: String,
    /// The commit it was built from and its time, unless that was unknown.
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub commit_time: u64,
}

static THIS: LazyLock<Version> = LazyLock::new(|| Version {
    number: env!("CARGO_PKG_VERSION").into(),
    commit: option_env!("THISBE_COMMIT").map(Into::into),
    commit_time: option_env!("THISBE_COMMIT_TIME")
        .and_then(|time| time.parse().ok())
        .unwrap_or_default(),
});

/// The version of this program.
pub fn this() -> &'static Version {
    &THIS
}

/// For `thisbe --version`.
pub fn text() -> &'static str {
    static TEXT: LazyLock<String> = LazyLock::new(|| THIS.to_string());
    &TEXT
}

impl Version {
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            clean_line("the version", &self.number, 40)? == self.number,
            "the version has extra spaces"
        );
        let ok = |commit: &String| commit.len() <= 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
        ensure!(self.commit.iter().all(ok), "unsuitable commit");
        Ok(())
    }

    /// Whether this one is older or newer, or `None` if that can't be told.
    pub fn compare(&self, other: &Self) -> Option<Ordering> {
        let numbers = numbers(&self.number)?.cmp(&numbers(&other.number)?);
        if numbers != Ordering::Equal || self.commit == other.commit {
            return Some(numbers);
        }
        let known = self.commit.is_some() && other.commit.is_some() && self.commit_time != other.commit_time;
        known.then(|| self.commit_time.cmp(&other.commit_time))
    }
}

fn numbers(text: &str) -> Option<Vec<u32>> {
    text.split('.').map(|part| part.parse().ok()).collect()
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.number)?;
        self.commit.iter().try_for_each(|commit| write!(f, " ({commit})"))
    }
}
