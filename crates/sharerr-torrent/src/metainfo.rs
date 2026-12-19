//! The `.torrent` file (BEP 3 metainfo), read and written just far enough for
//! sharerr's needs.
//!
//! The info dictionary is kept as the decoded [`Value`] it arrived as and
//! re-encoded canonically, never rebuilt from typed fields, so a parse-and-
//! re-encode round trip cannot move the info hash. Only the announce fields
//! are ever rewritten; everything else at the top level rides along untouched.

use std::collections::BTreeMap;

use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::bencode::{BencodeError, Field, Value, write_dict, write_fields};

/// A parsed `.torrent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Torrent {
    /// The primary tracker URL (`announce`).
    pub announce: Option<String>,
    /// Fallback tiers (`announce-list`, BEP 12), outermost list first.
    pub announce_list: Option<Vec<Vec<String>>>,
    /// The `info` dictionary, verbatim. Its canonical encoding is what the
    /// info hash is computed over.
    pub info: BTreeMap<Vec<u8>, Value>,
    /// Every other top-level field (`comment`, `created by`, ...), verbatim.
    pub extra: BTreeMap<Vec<u8>, Value>,
}

/// Why bytes are not a usable `.torrent`.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MetainfoError {
    #[error("not valid bencode: {0}")]
    Bencode(#[from] BencodeError),
    #[error("the top-level value is not a dictionary")]
    NotADictionary,
    #[error("there is no \"info\" dictionary")]
    MissingInfo,
    #[error("\"announce\" is not a string")]
    AnnounceNotAString,
    #[error("\"announce-list\" is not a list of lists of strings")]
    AnnounceListMalformed,
}

impl Torrent {
    /// Parse a `.torrent` from its bytes.
    pub fn read_from_bytes(bytes: &[u8]) -> Result<Torrent, MetainfoError> {
        let Value::Dict(mut top) = Value::decode(bytes)? else {
            return Err(MetainfoError::NotADictionary);
        };
        let info = match top.remove(b"info".as_slice()) {
            Some(Value::Dict(info)) => info,
            _ => return Err(MetainfoError::MissingInfo),
        };
        let announce = match top.remove(b"announce".as_slice()) {
            None => None,
            Some(value) => Some(
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or(MetainfoError::AnnounceNotAString)?,
            ),
        };
        let announce_list = match top.remove(b"announce-list".as_slice()) {
            None => None,
            Some(value) => Some(parse_announce_list(&value)?),
        };
        Ok(Torrent {
            announce,
            announce_list,
            info,
            extra: top,
        })
    }

    /// Point this torrent at `announce`: its primary as `announce`, and BEP
    /// 12's list only when there is more than one tier. The info dictionary,
    /// and so the info hash, is untouched.
    pub fn set_announce(&mut self, announce: &crate::AnnounceSet) {
        self.announce = Some(announce.primary().to_string());
        self.announce_list = announce.tier_list();
    }

    /// Canonical bytes for this torrent.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let announce = self.announce.as_deref().map(Value::string);
        let announce_list = self.announce_list.as_ref().map(|tiers| {
            Value::List(
                tiers
                    .iter()
                    .map(|tier| Value::List(tier.iter().map(|u| Value::string(u)).collect()))
                    .collect(),
            )
        });

        let mut top: BTreeMap<&[u8], Field<'_>> = self
            .extra
            .iter()
            .map(|(key, value)| (key.as_slice(), Field::Value(value)))
            .collect();
        if let Some(announce) = &announce {
            top.insert(b"announce", Field::Value(announce));
        }
        if let Some(tiers) = &announce_list {
            top.insert(b"announce-list", Field::Value(tiers));
        }
        top.insert(b"info", Field::Dict(&self.info));

        let mut out = Vec::new();
        write_fields(&top, &mut out);
        out
    }

    /// Lowercase hex SHA-1 of the canonical info dictionary (BEP 3).
    ///
    /// SHA-1 here is the protocol's identifier, not a security decision.
    #[must_use]
    pub fn info_hash(&self) -> String {
        hex::encode(Sha1::digest(self.info_bytes()))
    }

    /// The v2 identity of a BEP 52 (v2 or hybrid) torrent, as a tracker sees
    /// it: SHA-256 of the canonical info dictionary truncated to 20 bytes, hex.
    /// `None` for a plain v1 torrent.
    #[must_use]
    pub fn info_hash_v2(&self) -> Option<String> {
        self.is_v2()
            .then(|| hex::encode(&Sha256::digest(self.info_bytes())[..20]))
    }

    /// [`Self::info_hash`] and [`Self::info_hash_v2`] from one serialisation
    /// of the info dictionary.
    #[must_use]
    pub fn info_hashes(&self) -> (String, Option<String>) {
        let info = self.info_bytes();
        let v2 = self
            .is_v2()
            .then(|| hex::encode(&Sha256::digest(&info)[..20]));
        (hex::encode(Sha1::digest(&info)), v2)
    }

    fn is_v2(&self) -> bool {
        self.info_field("meta version").and_then(Value::as_int) == Some(2)
    }

    /// The canonical info dictionary, as both hashes digest it.
    fn info_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_dict(&self.info, &mut out);
        out
    }

    fn info_field(&self, key: &str) -> Option<&Value> {
        self.info.get(key.as_bytes())
    }

    /// The `name` inside the info dictionary: the filename a client looks for.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.info_field("name").and_then(Value::as_str)
    }

    /// [`Self::length`] as the size a caller compares against the file on disk.
    ///
    /// A missing or negative value is not producible by anything sharerr writes;
    /// `0` just means a corrupt or hand-edited torrent reads as size zero, which
    /// never matches a real file and so still triggers the rebuild its caller
    /// falls back to on a mismatch.
    #[must_use]
    pub fn content_length(&self) -> u64 {
        self.length()
            .and_then(|length| u64::try_from(length).ok())
            .unwrap_or(0)
    }

    /// Total content length. For a single-file torrent this is `length`; for
    /// a multi-file one, the sum of each file's `length`.
    #[must_use]
    pub fn length(&self) -> Option<i64> {
        if let Some(length) = self.info_field("length").and_then(Value::as_int) {
            return Some(length);
        }
        let files = self.info_field("files")?.as_list()?;
        files
            .iter()
            .map(|file| file.as_dict()?.get(b"length".as_slice())?.as_int())
            .try_fold(0i64, |sum, length| sum.checked_add(length?))
    }

    /// True when the info dictionary describes one file (no `files` list).
    #[must_use]
    pub fn is_single_file(&self) -> bool {
        self.info_field("files").is_none()
    }

    /// A multi-file torrent's files, relative to its root and `/`-joined, in
    /// the order the pieces hash them. Empty for a single-file torrent.
    #[must_use]
    pub fn file_paths(&self) -> Vec<String> {
        let Some(files) = self.info_field("files").and_then(Value::as_list) else {
            return Vec::new();
        };
        files
            .iter()
            .filter_map(|file| {
                let parts = file.as_dict()?.get(b"path".as_slice())?.as_list()?;
                let parts: Option<Vec<&str>> = parts.iter().map(Value::as_str).collect();
                Some(parts?.join("/"))
            })
            .collect()
    }

    /// The `piece length` inside the info dictionary, when it is a positive
    /// integer.
    #[must_use]
    pub fn piece_length(&self) -> Option<u64> {
        let length = self.info_field("piece length").and_then(Value::as_int)?;
        u64::try_from(length).ok().filter(|&length| length > 0)
    }

    /// The concatenated v1 piece hashes (`pieces`), 20 bytes each.
    #[must_use]
    pub fn pieces(&self) -> Option<&[u8]> {
        self.info_field("pieces").and_then(Value::as_bytes)
    }

    /// The announce URLs as tiers, BEP 12's list when there is one and
    /// otherwise the lone `announce`, so a client's view of where it announces
    /// can be kept alongside other tiers.
    #[must_use]
    pub fn announce_tiers(&self) -> Vec<Vec<String>> {
        match (&self.announce_list, &self.announce) {
            (Some(tiers), _) if !tiers.is_empty() => tiers.clone(),
            (_, Some(announce)) => vec![vec![announce.clone()]],
            _ => Vec::new(),
        }
    }

    /// The BEP 27 private flag.
    #[must_use]
    pub fn is_private(&self) -> bool {
        self.info_field("private").and_then(Value::as_int) == Some(1)
    }
}

fn parse_announce_list(value: &Value) -> Result<Vec<Vec<String>>, MetainfoError> {
    value
        .as_list()
        .ok_or(MetainfoError::AnnounceListMalformed)?
        .iter()
        .map(|tier| {
            tier.as_list()
                .ok_or(MetainfoError::AnnounceListMalformed)?
                .iter()
                .map(|url| {
                    url.as_str()
                        .map(str::to_owned)
                        .ok_or(MetainfoError::AnnounceListMalformed)
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const MINIMAL: &[u8] =
        b"d8:announce17:http://t/announce4:infod6:lengthi3e4:name5:a.mkv12:piece lengthi16384e6:pieces20:00000000000000000000ee";

    #[test]
    fn parses_the_fields_sharerr_reads() {
        let torrent = Torrent::read_from_bytes(MINIMAL).unwrap();
        assert_eq!(torrent.announce.as_deref(), Some("http://t/announce"));
        assert_eq!(torrent.announce_list, None);
        assert_eq!(torrent.name(), Some("a.mkv"));
        assert_eq!(torrent.length(), Some(3));
        assert!(torrent.is_single_file());
        assert!(!torrent.is_private());
    }

    #[test]
    fn re_encoding_is_byte_identical_for_canonical_input() {
        let torrent = Torrent::read_from_bytes(MINIMAL).unwrap();
        assert_eq!(torrent.encode(), MINIMAL);
    }

    #[test]
    fn rewriting_announce_fields_leaves_the_info_hash_alone() {
        let mut torrent = Torrent::read_from_bytes(MINIMAL).unwrap();
        let before = torrent.info_hash();
        torrent.announce = Some("http://elsewhere/announce".to_owned());
        torrent.announce_list = Some(vec![
            vec!["http://elsewhere/announce".to_owned()],
            vec!["http://t/announce".to_owned()],
        ]);
        let again = Torrent::read_from_bytes(&torrent.encode()).unwrap();
        assert_eq!(again.info_hash(), before);
        assert_eq!(again.announce_list.unwrap().len(), 2);
    }

    #[test]
    fn unknown_top_level_fields_survive_a_round_trip() {
        let with_comment =
            b"d8:announce17:http://t/announce7:comment5:hello4:infod6:lengthi3e4:name5:a.mkv12:piece lengthi16384e6:pieces20:00000000000000000000ee";
        let torrent = Torrent::read_from_bytes(with_comment).unwrap();
        assert_eq!(
            torrent
                .extra
                .get(b"comment".as_slice())
                .and_then(Value::as_str),
            Some("hello")
        );
        assert_eq!(torrent.encode(), with_comment);
    }

    #[test]
    fn multi_file_length_is_the_sum() {
        let multi = b"d4:infod5:filesld6:lengthi5e4:pathl1:aeed6:lengthi7e4:pathl1:beee4:name1:d12:piece lengthi16384e6:pieces20:00000000000000000000ee";
        let torrent = Torrent::read_from_bytes(multi).unwrap();
        assert!(!torrent.is_single_file());
        assert_eq!(torrent.length(), Some(12));
        assert_eq!(torrent.file_paths(), vec!["a", "b"]);
        assert!(
            Torrent::read_from_bytes(MINIMAL)
                .unwrap()
                .file_paths()
                .is_empty()
        );
    }

    #[test]
    fn announce_tiers_prefer_the_list_and_fall_back_to_the_lone_announce() {
        let mut torrent = Torrent::read_from_bytes(MINIMAL).unwrap();
        assert_eq!(
            torrent.announce_tiers(),
            vec![vec!["http://t/announce".to_owned()]]
        );
        torrent.announce_list = Some(vec![
            vec!["http://a".to_owned()],
            vec!["http://b".to_owned()],
        ]);
        assert_eq!(torrent.announce_tiers().len(), 2);
        torrent.announce_list = None;
        torrent.announce = None;
        assert!(torrent.announce_tiers().is_empty());
        assert_eq!(torrent.piece_length(), Some(16384));
        assert_eq!(torrent.pieces().map(<[u8]>::len), Some(20));
    }

    #[test]
    fn rejects_what_is_not_a_torrent() {
        assert!(matches!(
            Torrent::read_from_bytes(b"not a torrent"),
            Err(MetainfoError::Bencode(_))
        ));
        assert_eq!(
            Torrent::read_from_bytes(b"li1ee"),
            Err(MetainfoError::NotADictionary)
        );
        assert_eq!(
            Torrent::read_from_bytes(b"d8:announce3:urle"),
            Err(MetainfoError::MissingInfo)
        );
        assert_eq!(
            Torrent::read_from_bytes(b"d8:announcei1e4:infodee"),
            Err(MetainfoError::AnnounceNotAString)
        );
        assert_eq!(
            Torrent::read_from_bytes(b"d13:announce-listl3:urle4:infodee"),
            Err(MetainfoError::AnnounceListMalformed)
        );
    }
}
