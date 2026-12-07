//! Box metadata, stored as one line in the container description.
//!
//! The container config is the only state proxbox keeps. Only the service
//! writes this line; users hold no privilege to edit container config.

use serde::{Deserialize, Serialize};

/// Start of the metadata line in a container description.
pub const PREFIX: &str = "proxbox: ";

/// Current metadata format version.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoxMeta {
    pub v: u32,
    pub id: String,
    /// Proxmox API token ID that created the box, as `user@realm!name`.
    pub owner: String,
    pub request_id: String,
    pub image: String,
    /// Unix seconds.
    pub created: i64,
    /// Unix seconds when the idle lease ends.
    pub lease_until: i64,
    pub keep: bool,
}

impl BoxMeta {
    /// The description line for this metadata.
    pub fn to_line(&self) -> String {
        let json = serde_json::to_string(self).expect("BoxMeta always serialises");
        format!("{PREFIX}{json}")
    }

    /// Reads the metadata line from a container description.
    ///
    /// Returns `None` when there is no line, when it does not parse, when the
    /// version is unknown, or when there is more than one line. Callers treat
    /// `None` as "not a box", so a damaged line never gives access.
    pub fn from_description(description: &str) -> Option<Self> {
        let mut found = None;
        for line in description.lines() {
            let Some(rest) = line.trim_end().strip_prefix(PREFIX) else {
                continue;
            };
            if found.is_some() {
                return None;
            }
            found = Some(serde_json::from_str::<BoxMeta>(rest).ok()?);
        }
        found.filter(|meta| meta.v == VERSION && valid_id(&meta.id))
    }
}

/// Length of a box ID.
pub const ID_LEN: usize = 10;

/// Makes a new random box ID: 10 characters from `a-z0-9`.
pub fn new_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = [0u8; ID_LEN];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes.iter().map(|b| ALPHABET[usize::from(*b) % ALPHABET.len()] as char).collect()
}

/// True when `s` has the shape of a box ID.
pub fn valid_id(s: &str) -> bool {
    s.len() == ID_LEN && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    //! Ways description parsing could fail, written before these tests:
    //! 1. no proxbox line: must be `None`, not a default box;
    //! 2. other text before or after the line: must still find it;
    //! 3. Windows line ends or trailing spaces: must still parse;
    //! 4. malformed JSON: must be `None`;
    //! 5. two proxbox lines: ambiguous, must be `None`;
    //! 6. unknown version or bad ID: must be `None`;
    //! 7. round trip: `to_line` output must parse back to the same value.

    use super::*;

    fn sample() -> BoxMeta {
        BoxMeta {
            v: VERSION,
            id: "abc123def4".into(),
            owner: "user@pve!cli".into(),
            request_id: "r1".into(),
            image: "docker.io/library/debian:trixie".into(),
            created: 1_700_000_000,
            lease_until: 1_700_021_600,
            keep: false,
        }
    }

    #[test]
    fn missing_line_is_none() {
        assert_eq!(BoxMeta::from_description("just notes\n"), None);
    }

    #[test]
    fn finds_line_among_other_text() {
        let desc = format!("notes above\n{}\r\nnotes below  \n", sample().to_line());
        assert_eq!(BoxMeta::from_description(&desc), Some(sample()));
    }

    #[test]
    fn malformed_json_is_none() {
        assert_eq!(BoxMeta::from_description("proxbox: {not json"), None);
    }

    #[test]
    fn duplicate_lines_are_none() {
        let line = sample().to_line();
        assert_eq!(BoxMeta::from_description(&format!("{line}\n{line}\n")), None);
    }

    #[test]
    fn unknown_version_or_bad_id_is_none() {
        let mut meta = sample();
        meta.v = 2;
        assert_eq!(BoxMeta::from_description(&meta.to_line()), None);
        let mut meta = sample();
        meta.id = "../../etc".into();
        assert_eq!(BoxMeta::from_description(&meta.to_line()), None);
    }

    #[test]
    fn new_ids_are_valid() {
        for _ in 0..100 {
            assert!(valid_id(&new_id()));
        }
    }
}
