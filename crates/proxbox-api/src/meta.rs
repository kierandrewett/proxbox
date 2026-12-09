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
    /// Idle lease length in seconds. Boxes made before 0.2 have no field;
    /// `ttl()` works it out for them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ttl_secs: u64,
    /// Labels the creator gave the box. Since 0.7.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    /// User for commands and files that name none. Since 0.7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Shortest idle lease, in seconds.
pub const MIN_TTL_SECS: u64 = 60;

impl BoxMeta {
    /// The description line for this metadata.
    pub fn to_line(&self) -> String {
        let json = serde_json::to_string(self).expect("BoxMeta always serialises");
        format!("{PREFIX}{json}")
    }

    /// Idle lease length. A box made before the field existed got its first
    /// lease at creation, so the gap between the two is its length.
    pub fn ttl(&self) -> u64 {
        if self.ttl_secs > 0 {
            return self.ttl_secs;
        }
        u64::try_from(self.lease_until.saturating_sub(self.created)).unwrap_or(0).max(MIN_TTL_SECS)
    }

    /// When the lease ends if the box was last used at `last_used`: the
    /// stored end, or a full lease after `last_used`, whichever is later.
    pub fn lease_end(&self, last_used: Option<i64>) -> i64 {
        let ttl = i64::try_from(self.ttl()).unwrap_or(i64::MAX / 2);
        last_used.map_or(self.lease_until, |t| self.lease_until.max(t.saturating_add(ttl)))
    }

    /// `description` with its metadata line replaced by this metadata. Other
    /// lines stay as they are.
    pub fn replace_in(&self, description: &str) -> String {
        let mut lines: Vec<String> = description
            .lines()
            .map(|line| if line.trim_end().starts_with(PREFIX) { self.to_line() } else { line.to_owned() })
            .collect();
        if !lines.iter().any(|line| line.starts_with(PREFIX)) {
            lines.push(self.to_line());
        }
        lines.join("\n")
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
    //! 7. round trip: `to_line` output must parse back to the same value;
    //! 8. a lease renewal adds a second line instead of replacing the first,
    //!    which would make the box unreadable;
    //! 9. a line from before `ttl_secs` existed stops parsing, or gets a
    //!    lease length other than the one it was created with;
    //! 10. recent use in memory shortens a lease that the stored line gives.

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
            ttl_secs: 21_600,
            labels: std::collections::BTreeMap::new(),
            user: None,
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

    #[test]
    fn renewal_replaces_the_line() {
        let mut meta = sample();
        let description = format!("notes\n{}\nmore notes", meta.to_line());
        meta.lease_until += 600;
        let renewed = meta.replace_in(&description);
        assert_eq!(BoxMeta::from_description(&renewed), Some(meta.clone()));
        assert!(renewed.starts_with("notes\n") && renewed.ends_with("\nmore notes"));
        assert_eq!(BoxMeta::from_description(&meta.replace_in("")), Some(meta));
    }

    #[test]
    fn lines_without_ttl_keep_their_creation_lease() {
        let old = r#"proxbox: {"v":1,"id":"abc123def4","owner":"u@pve!t","request_id":"r","image":"debian:trixie","created":1000,"lease_until":2800,"keep":false}"#;
        let meta = BoxMeta::from_description(old).expect("old lines still parse");
        assert_eq!(meta.ttl(), 1800);
    }

    #[test]
    fn lease_end_takes_the_later_of_stored_and_recent_use() {
        let meta = sample();
        assert_eq!(meta.lease_end(None), meta.lease_until);
        assert_eq!(meta.lease_end(Some(meta.created)), meta.lease_until);
        assert_eq!(meta.lease_end(Some(meta.lease_until)), meta.lease_until + 21_600);
    }
}
