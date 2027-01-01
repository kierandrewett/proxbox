//! Box metadata, stored as a section at the end of the container
//! description (the Notes in the Proxmox web UI):
//!
//! ````text
//! ```proxbox
//! v = 2
//! id = 7md0cmzze6
//! owner = kieran@pve!laptop
//! created = 2026-12-07T10:15:38Z
//! label.task = build
//! sha256 = 4c1f...
//! ```
//! ````
//!
//! Proxmox shows Notes as Markdown, so the fenced block keeps one key per
//! line with no Markdown styling. proxbox writes a value as a JSON string
//! when it is empty, contains control characters, starts or ends with a
//! space or starts with `"`. The last line holds the SHA-256 of the lines
//! above it: after a hand edit or damage, proxbox reads the container as
//! "not a box" instead of a box with wrong values. The checksum catches
//! mistakes; it is not a signature.
//!
//! Nodes before 0.8 wrote one line, `proxbox: {json}`. proxbox still reads
//! it, and the first lease renewal replaces it with a section.
//!
//! Nodes before 0.10 could mark a box `keep`, never deleted for being idle.
//! proxbox still reads the mark but never writes it: the worker gives such a
//! box an ordinary `MAX_TTL_SECS` lease the first time it sees it.
//!
//! The container config is the only state proxbox keeps. Only the service
//! writes the section; users hold no privilege to edit container config.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Start of the one-line JSON metadata that nodes before 0.8 wrote.
pub const PREFIX: &str = "proxbox: ";

/// First line of the metadata section.
pub const FENCE: &str = "```proxbox";

/// Last line of the metadata section.
const FENCE_END: &str = "```";

/// Current metadata format version: the section.
pub const VERSION: u32 = 2;

/// Version of the one-line JSON metadata.
const JSON_VERSION: u32 = 1;

/// Keys a section may hold besides `label.*` and the closing `sha256`.
/// `keep` comes only from nodes before 0.10.
const KEYS: [&str; 10] =
    ["v", "id", "owner", "request_id", "image", "created", "lease_until", "ttl_secs", "keep", "user"];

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
    /// True only for a box that a node before 0.10 marked keep. Read, never
    /// written: the worker turns it into an ordinary lease.
    #[serde(rename = "keep", default, skip_serializing)]
    pub legacy_keep: bool,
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

/// Longest idle lease, in seconds: 4 days.
pub const MAX_TTL_SECS: u64 = 4 * 86_400;

impl BoxMeta {
    /// The metadata section for this metadata, fences included.
    pub fn to_section(&self) -> String {
        let mut lines = vec![
            format!("v = {VERSION}"),
            format!("id = {}", value_text(&self.id)),
            format!("owner = {}", value_text(&self.owner)),
            format!("request_id = {}", value_text(&self.request_id)),
            format!("image = {}", value_text(&self.image)),
            format!("created = {}", utc_text(self.created)),
            format!("lease_until = {}", utc_text(self.lease_until)),
            format!("ttl_secs = {}", self.ttl_secs),
        ];
        if let Some(user) = &self.user {
            lines.push(format!("user = {}", value_text(user)));
        }
        for (key, value) in &self.labels {
            lines.push(format!("label.{key} = {}", value_text(value)));
        }
        sealed(lines)
    }

    /// Idle lease length, at most `MAX_TTL_SECS` even when an older node
    /// stored more. A box made before the field existed got its first lease
    /// at creation, so the gap between the two is its length.
    pub fn ttl(&self) -> u64 {
        let ttl = if self.ttl_secs > 0 {
            self.ttl_secs
        } else {
            u64::try_from(self.lease_until.saturating_sub(self.created)).unwrap_or(0).max(MIN_TTL_SECS)
        };
        ttl.min(MAX_TTL_SECS)
    }

    /// When the lease ends if the box was last used at `last_used`: the
    /// stored end, or a full lease after `last_used`, whichever is later.
    pub fn lease_end(&self, last_used: Option<i64>) -> i64 {
        let ttl = i64::try_from(self.ttl()).unwrap_or(i64::MAX / 2);
        last_used.map_or(self.lease_until, |t| self.lease_until.max(t.saturating_add(ttl)))
    }

    /// When the box is deleted however much it is used: `max_age_secs`
    /// after it was made. No lease runs past it.
    pub fn age_end(&self, max_age_secs: u64) -> i64 {
        self.created.saturating_add(i64::try_from(max_age_secs).unwrap_or(i64::MAX / 2))
    }

    /// `description` with its metadata (an old JSON line or a section)
    /// taken out and this metadata's section put at the end. Other lines
    /// stay as they are.
    pub fn replace_in(&self, description: &str) -> String {
        let mut kept: Vec<&str> = Vec::new();
        let mut in_section = false;
        for line in description.lines() {
            let bare = line.trim_end();
            if in_section {
                in_section = bare != FENCE_END;
            } else if bare == FENCE {
                in_section = true;
            } else if !bare.starts_with(PREFIX) {
                kept.push(line);
            }
        }
        let notes = kept.join("\n");
        let notes = notes.trim_end();
        if notes.is_empty() { self.to_section() } else { format!("{notes}\n\n{}", self.to_section()) }
    }

    /// Reads the metadata from a container description.
    ///
    /// Returns `None` when there is none, when it does not parse or fails
    /// its checksum, when the version is unknown, or when there is more than
    /// one. Callers treat `None` as "not a box", so damaged metadata never
    /// gives access.
    pub fn from_description(description: &str) -> Option<Self> {
        let lines: Vec<&str> = description.lines().map(str::trim_end).collect();
        let mut found = None;
        let mut i = 0;
        while i < lines.len() {
            let record = if let Some(json) = lines[i].strip_prefix(PREFIX) {
                Some(from_json(json))
            } else if lines[i] == FENCE {
                let end = i + 1 + lines[i + 1..].iter().position(|line| *line == FENCE_END)?;
                let section = from_section(&lines[i + 1..end]);
                i = end;
                Some(section)
            } else {
                None
            };
            i += 1;
            if let Some(record) = record {
                if found.is_some() {
                    return None;
                }
                found = Some(record?);
            }
        }
        found.filter(|meta| valid_id(&meta.id))
    }
}

/// Metadata from an old `proxbox: {json}` line.
fn from_json(json: &str) -> Option<BoxMeta> {
    let meta: BoxMeta = serde_json::from_str(json).ok()?;
    (meta.v == JSON_VERSION).then_some(BoxMeta { v: VERSION, ..meta })
}

/// Metadata from the lines between a section's fences.
fn from_section(lines: &[&str]) -> Option<BoxMeta> {
    let (last, body) = lines.split_last()?;
    if last.strip_prefix("sha256 = ")? != checksum(body) {
        return None;
    }
    let mut fields = BTreeMap::new();
    let mut labels = BTreeMap::new();
    for line in body {
        let (key, raw) = line.split_once(" = ")?;
        let value = value_from(raw)?;
        let new = match key.strip_prefix("label.") {
            Some(label) if !label.is_empty() => labels.insert(label.to_owned(), value).is_none(),
            Some(_) => false,
            None => KEYS.contains(&key) && fields.insert(key, value).is_none(),
        };
        if !new {
            return None;
        }
    }
    if fields.remove("v")? != VERSION.to_string() {
        return None;
    }
    Some(BoxMeta {
        v: VERSION,
        id: fields.remove("id")?,
        owner: fields.remove("owner")?,
        request_id: fields.remove("request_id")?,
        image: fields.remove("image")?,
        created: utc_parse(&fields.remove("created")?)?,
        lease_until: utc_parse(&fields.remove("lease_until")?)?,
        ttl_secs: fields.remove("ttl_secs")?.parse().ok()?,
        legacy_keep: match fields.remove("keep").as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            _ => return None,
        },
        labels,
        user: fields.remove("user"),
    })
}

/// `lines` between fences, with the checksum line last.
fn sealed(mut lines: Vec<String>) -> String {
    let sum = checksum(&lines);
    lines.push(format!("sha256 = {sum}"));
    format!("{FENCE}\n{}\n{FENCE_END}", lines.join("\n"))
}

/// SHA-256 in hex of `lines`, each ended by `\n`.
fn checksum(lines: &[impl AsRef<str>]) -> String {
    let mut hash = Sha256::new();
    for line in lines {
        hash.update(line.as_ref().as_bytes());
        hash.update(b"\n");
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A value as written: as it is when that reads back the same, else as a
/// JSON string.
fn value_text(value: &str) -> String {
    let plain =
        !value.is_empty() && value.trim() == value && !value.starts_with('"') && !value.chars().any(char::is_control);
    if plain { value.to_owned() } else { serde_json::to_string(value).expect("a string always serialises") }
}

/// A value as `value_text` wrote it.
fn value_from(raw: &str) -> Option<String> {
    if raw.starts_with('"') { serde_json::from_str(raw).ok() } else { Some(raw.to_owned()) }
}

/// Unix seconds as UTC, `2026-12-11T15:00:01Z`. Years past 9999 get more
/// digits, so a far-future lease still reads back.
fn utc_text(secs: i64) -> String {
    let (days, time) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", time / 3600, time / 60 % 60, time % 60)
}

/// Unix seconds from `utc_text` output; `None` for any other text,
/// including dates that do not exist.
fn utc_parse(text: &str) -> Option<i64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.rsplitn(3, '-');
    let (day, month, year) = (date.next()?, date.next()?, date.next()?);
    let mut time = time.split(':');
    let part =
        |n: Option<&str>| n.filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))?.parse::<i64>().ok();
    let (hour, minute, second) = (part(time.next())?, part(time.next())?, part(time.next())?);
    let (year, month, day) = (part(Some(year))?, part(Some(month))?, part(Some(day))?);
    // Bounds first, so the arithmetic below cannot overflow; the read-back
    // check refuses days that the month does not have.
    let in_range = year <= 999_999_999_999
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    if time.next().is_some() || !in_range {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days.checked_mul(86_400)?.checked_add(hour * 3600 + minute * 60 + second)?;
    // Only the canonical text of a real time reads back to itself.
    (utc_text(secs) == text).then_some(secs)
}

/// Year, month and day of a day count from 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// Day count from 1970-01-01 of a date (Howard Hinnant's
/// `days_from_civil`). Month must be 1 to 12; an impossible day gives a
/// count that `utc_parse` then refuses.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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
    //! 1. no proxbox metadata: must be `None`, not a default box;
    //! 2. other text before or after it: must still find it;
    //! 3. Windows line ends or trailing spaces: must still parse;
    //! 4. malformed JSON in an old line: must be `None`;
    //! 5. two proxbox lines or sections, or an old line and a section:
    //!    ambiguous, must be `None`;
    //! 6. unknown version or bad ID: must be `None`;
    //! 7. round trip: `to_section` output must parse back to the same value;
    //! 8. a lease renewal adds a second section instead of replacing the
    //!    first, which would make the box unreadable;
    //! 9. a line from before `ttl_secs` existed stops parsing, or gets a
    //!    lease length other than the one it was created with;
    //! 10. recent use in memory shortens a lease that the stored line gives;
    //! 11. a hand edit of a value that leaves the checksum as it was: must be
    //!     `None`, not a box with the edited value;
    //! 12. a section with no closing fence, no checksum, or the checksum not
    //!     last: must be `None`;
    //! 13. an unknown or repeated key: must be `None`;
    //! 14. values with spaces at the ends, empty values, quotes, line breaks
    //!     or " = " in them (label values, request IDs from MCP): must come
    //!     back unchanged, not shift other keys or break the fence;
    //! 15. renewing a box that still has an old JSON line: must leave one
    //!     section, no JSON line, and the other notes;
    //! 16. UTC times: wrong dates around leap days or the epoch, a far
    //!     future lease that cannot be read back, or a date that does not
    //!     exist being accepted.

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
            legacy_keep: false,
            ttl_secs: 21_600,
            labels: std::collections::BTreeMap::new(),
            user: None,
        }
    }

    /// The one-line JSON form that nodes before 0.8 wrote.
    fn json_line(meta: &BoxMeta) -> String {
        let old = BoxMeta { v: JSON_VERSION, ..meta.clone() };
        format!("{PREFIX}{}", serde_json::to_string(&old).expect("serialises"))
    }

    /// `body` lines as a section with a correct checksum.
    fn crafted(body: &[&str]) -> String {
        sealed(body.iter().map(|line| (*line).to_owned()).collect())
    }

    #[test]
    fn missing_metadata_is_none() {
        assert_eq!(BoxMeta::from_description("just notes\n"), None);
    }

    #[test]
    fn section_round_trips_among_other_text() {
        let desc = format!("notes above\n\n{}\nnotes below  \n", sample().to_section());
        assert_eq!(BoxMeta::from_description(&desc), Some(sample()));
        assert_eq!(BoxMeta::from_description(&desc.replace('\n', "\r\n")), Some(sample()));
    }

    #[test]
    fn old_json_lines_still_read() {
        let desc = format!("notes above\n{}\r\nnotes below  \n", json_line(&sample()));
        assert_eq!(BoxMeta::from_description(&desc), Some(sample()));
        assert_eq!(BoxMeta::from_description("proxbox: {not json"), None);
    }

    #[test]
    fn two_records_are_none() {
        let line = json_line(&sample());
        let section = sample().to_section();
        assert_eq!(BoxMeta::from_description(&format!("{line}\n{line}\n")), None);
        assert_eq!(BoxMeta::from_description(&format!("{section}\n{section}\n")), None);
        assert_eq!(BoxMeta::from_description(&format!("{line}\n\n{section}\n")), None);
    }

    #[test]
    fn unknown_version_or_bad_id_is_none() {
        let v2_json = format!("{PREFIX}{}", serde_json::to_string(&sample()).expect("serialises"));
        assert_eq!(BoxMeta::from_description(&v2_json), None);
        let v3 = sample().to_section().replace("v = 2\n", "v = 3\n");
        let body: Vec<&str> = v3.lines().skip(1).take_while(|l| !l.starts_with("sha256 = ")).collect();
        assert_eq!(BoxMeta::from_description(&crafted(&body)), None);
        let mut meta = sample();
        meta.id = "../../etc".into();
        assert_eq!(BoxMeta::from_description(&meta.to_section()), None);
    }

    #[test]
    fn hand_edits_fail_the_checksum() {
        let section = sample().to_section();
        let edited = section.replace("owner = user@pve!cli", "owner = user@pve!other");
        assert_ne!(edited, section);
        assert_eq!(BoxMeta::from_description(&edited), None);
    }

    #[test]
    fn broken_sections_are_none() {
        let section = sample().to_section();
        let unclosed = section.trim_end_matches("```").to_owned();
        assert_eq!(BoxMeta::from_description(&unclosed), None);
        let unsealed: String =
            section.lines().filter(|l| !l.starts_with("sha256 = ")).map(|l| format!("{l}\n")).collect();
        assert_eq!(BoxMeta::from_description(&unsealed), None);
        let lines: Vec<&str> = section.lines().collect();
        let n = lines.len();
        let mut moved = lines.clone();
        moved.swap(n - 2, n - 3);
        assert_eq!(BoxMeta::from_description(&moved.join("\n")), None);
    }

    #[test]
    fn unknown_or_repeated_keys_are_none() {
        let section = sample().to_section();
        let body: Vec<&str> = section.lines().skip(1).take_while(|l| !l.starts_with("sha256 = ")).collect();
        let mut unknown = body.clone();
        unknown.push("colour = blue");
        assert_eq!(BoxMeta::from_description(&crafted(&unknown)), None);
        let mut repeated = body.clone();
        repeated.push("owner = user@pve!other");
        assert_eq!(BoxMeta::from_description(&crafted(&repeated)), None);
        let mut labels = body;
        labels.extend(["label.a = 1", "label.a = 2"]);
        assert_eq!(BoxMeta::from_description(&crafted(&labels)), None);
    }

    #[test]
    fn awkward_values_round_trip() {
        let mut meta = sample();
        meta.request_id = "line\nbreak \"and\" = more".into();
        meta.user = Some("dev".into());
        for (k, v) in [("a", " padded "), ("b", ""), ("c", "\"quoted\""), ("d", "x = y"), ("e", "```"), ("f", "tab\t")]
        {
            meta.labels.insert(k.into(), v.into());
        }
        let section = meta.to_section();
        assert_eq!(section.lines().filter(|l| l.trim_end() == "```").count(), 1, "{section}");
        assert_eq!(BoxMeta::from_description(&section), Some(meta.clone()));
        assert_eq!(BoxMeta::from_description(&format!("notes\n\n{section}\n")), Some(meta));
    }

    #[test]
    fn renewal_leaves_one_section_and_the_notes() {
        let mut meta = sample();
        let description = format!("notes\n{}\nmore notes", json_line(&meta));
        meta.lease_until += 600;
        let renewed = meta.replace_in(&description);
        assert_eq!(BoxMeta::from_description(&renewed), Some(meta.clone()));
        assert!(!renewed.contains(PREFIX), "{renewed}");
        assert!(renewed.starts_with("notes\nmore notes\n\n```proxbox\n"), "{renewed}");
        meta.lease_until += 600;
        let again = meta.replace_in(&renewed);
        assert_eq!(again.matches(FENCE).count(), 1, "{again}");
        assert_eq!(BoxMeta::from_description(&again), Some(meta.clone()));
        assert_eq!(BoxMeta::from_description(&meta.replace_in("")), Some(meta.clone()));
        assert_eq!(meta.replace_in(""), meta.to_section());
    }

    #[test]
    fn utc_times() {
        assert_eq!(utc_text(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_text(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_text(1_797_001_201), "2026-12-11T15:00:01Z");
        assert!(sample().to_section().contains("created = 2023-11-14T22:13:20Z\n"));
        for secs in [0, 1, 951_782_399, 951_782_400, 1_797_001_201, 253_402_300_800, i64::MAX / 2] {
            assert_eq!(utc_parse(&utc_text(secs)), Some(secs), "{secs}");
        }
        for bad in ["2026-02-30T00:00:00Z", "2026-12-11 15:00:01Z", "2026-12-11T15:00:01", "2026-12-11T24:00:00Z", "x"]
        {
            assert_eq!(utc_parse(bad), None, "{bad}");
        }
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
