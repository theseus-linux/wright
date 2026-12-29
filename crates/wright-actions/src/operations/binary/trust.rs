//! Pure-Rust `theseus-tuf-v1` Ed25519 trust verification and durable anti-rollback state (ADR-0088).
//!
//! Matches `theseus-repo/tools/release_trust.py` and `promotion.py` byte-for-byte
//! using `aws-lc-rs` Ed25519 and `sha2` SHA-256 with zero external binary dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::invalid;
use crate::error::{Result, WrightError};

const DOMAIN_PREFIX: &[u8] = b"theseus-tuf-v1\n";
const MIN_CHANNEL_TTL_SECS: i64 = 60;
const MAX_CHANNEL_TTL_SECS: i64 = 31 * 86_400;
pub(super) const BINARY_STATE_SUBDIR: &str = "var/lib/wright/binary-state";
pub(super) const MAX_METADATA_BYTES: u64 = 256 * 1024;
pub(super) const MAX_ROOT_STEPS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RoleSpec {
    pub threshold: usize,
    pub key_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct TrustRoot {
    pub version: u64,
    pub repo: String,
    pub arch: String,
    pub mirror: String,
    pub issued: i64,
    pub expires: i64,
    pub max_channel_ttl: i64,
    pub keys: BTreeMap<String, [u8; 32]>,
    pub roles: BTreeMap<String, RoleSpec>,
    pub revoked_releases: BTreeSet<String>,
    pub min_channel_seq: BTreeMap<String, u64>,
    pub raw_envelope: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VerifiedChannel {
    pub repo: String,
    pub arch: String,
    pub mirror: String,
    pub channel: String,
    pub root_version: u64,
    pub seq: u64,
    pub approval_id: String,
    pub release: String,
    pub issued: i64,
    pub expires: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VerifiedApproval {
    pub approval_id: String,
    pub repo: String,
    pub arch: String,
    pub mirror: String,
    pub channel: String,
    pub seq: u64,
    pub previous: Option<String>,
    pub issued: i64,
    pub expires: i64,
    pub release: String,
    pub release_signers: Vec<String>,
    pub reproduced_by: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ChannelHeadState {
    pub seq: u64,
    pub approval_id: String,
    pub release: String,
    pub issued: i64,
    pub expires: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BinaryTrustState {
    pub format: u32,
    pub root: Value,
    pub channels: BTreeMap<String, ChannelHeadState>,
}

/// Strictly parse UTF-8 JSON rejecting duplicate keys and floating-point numbers.
pub(super) fn parse_strict_json(raw: &[u8]) -> Result<Value> {
    struct StrictValue(Value);

    impl<'de> Deserialize<'de> for StrictValue {
        fn deserialize<D: Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            struct StrictVisitor;
            impl<'de> Visitor<'de> for StrictVisitor {
                type Value = StrictValue;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("strict canonicalizable JSON without floats or duplicate keys")
                }
                fn visit_bool<E>(self, v: bool) -> std::result::Result<Self::Value, E> {
                    Ok(StrictValue(Value::Bool(v)))
                }
                fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
                    Ok(StrictValue(Value::Number(v.into())))
                }
                fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
                    Ok(StrictValue(Value::Number(v.into())))
                }
                fn visit_f64<E: serde::de::Error>(
                    self,
                    _v: f64,
                ) -> std::result::Result<Self::Value, E> {
                    Err(E::custom(
                        "floating-point numbers are forbidden in signed metadata",
                    ))
                }
                fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
                    Ok(StrictValue(Value::String(v.to_owned())))
                }
                fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
                    Ok(StrictValue(Value::String(v)))
                }
                fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                    Ok(StrictValue(Value::Null))
                }
                fn visit_seq<A: SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut items = Vec::new();
                    while let Some(elem) = seq.next_element::<StrictValue>()? {
                        items.push(elem.0);
                    }
                    Ok(StrictValue(Value::Array(items)))
                }
                fn visit_map<A: MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut out = Map::new();
                    while let Some((k, v)) = map.next_entry::<String, StrictValue>()? {
                        if out.insert(k.clone(), v.0).is_some() {
                            return Err(serde::de::Error::custom(format!(
                                "duplicate key `{k}` in JSON metadata"
                            )));
                        }
                    }
                    Ok(StrictValue(Value::Object(out)))
                }
            }
            deserializer.deserialize_any(StrictVisitor)
        }
    }

    let mut de = serde_json::Deserializer::from_slice(raw);
    let parsed = StrictValue::deserialize(&mut de)
        .map_err(|e| WrightError::context("parse strict JSON metadata", e))?;
    de.end()
        .map_err(|e| WrightError::context("trailing bytes in JSON metadata", e))?;
    Ok(parsed.0)
}

/// Deterministic ASCII canonical JSON matching Python's
/// `json.dumps(obj, sort_keys=True, ensure_ascii=True, allow_nan=False, separators=(",", ":"))`.
pub(super) fn canonical_json(value: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.extend_from_slice(i.to_string().as_bytes());
            } else if let Some(u) = n.as_u64() {
                out.extend_from_slice(u.to_string().as_bytes());
            } else {
                return Err(invalid(
                    "floating-point values are forbidden in signed metadata",
                ));
            }
        }
        Value::String(s) => write_canonical_str(s, out),
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical(item, out)?;
            }
            out.push(b']');
        }
        Value::Object(map) => {
            out.push(b'{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_str(k, out);
                out.push(b':');
                write_canonical(&map[*k], out)?;
            }
            out.push(b'}');
        }
    }
    Ok(())
}

fn write_canonical_str(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for ch in s.chars() {
        match ch {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\u{08}' => out.extend_from_slice(b"\\b"),
            '\u{0c}' => out.extend_from_slice(b"\\f"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as u32;
                out.extend_from_slice(format!("\\u{code:04x}").as_bytes());
            }
            c if c.is_ascii() => out.push(c as u8),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.extend_from_slice(format!("\\u{unit:04x}").as_bytes());
                }
            }
        }
    }
    out.push(b'"');
}

fn decode_hex_fixed<const N: usize>(s: &str, label: &str) -> Result<[u8; N]> {
    if s.len() != N * 2 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(invalid(format!("expected lowercase {}-hex {label}", N * 2)));
    }
    let mut out = [0u8; N];
    for (idx, pair) in s.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = if pair[0] <= b'9' {
            pair[0] - b'0'
        } else {
            pair[0] - b'a' + 10
        };
        let lo = if pair[1] <= b'9' {
            pair[1] - b'0'
        } else {
            pair[1] - b'a' + 10
        };
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

fn valid_hex64(s: &str, label: &str) -> Result<String> {
    let _ = decode_hex_fixed::<32>(s, label)?;
    Ok(s.to_owned())
}

pub(super) fn key_id_for_public(pub_hex: &str) -> Result<String> {
    let _ = decode_hex_fixed::<32>(pub_hex, "Ed25519 public key")?;
    let mut hasher = Sha256::new();
    hasher.update(b"ed25519:");
    hasher.update(pub_hex.as_bytes());
    Ok(format!("{:x}", hasher.finalize()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn signing_payload(kind: &str, signed: &Value) -> Result<Vec<u8>> {
    let canon = canonical_json(signed)?;
    let mut msg = Vec::with_capacity(DOMAIN_PREFIX.len() + kind.len() + 1 + canon.len());
    msg.extend_from_slice(DOMAIN_PREFIX);
    msg.extend_from_slice(kind.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(&canon);
    Ok(msg)
}

fn exact_keys(obj: &Map<String, Value>, expected: &[&str], label: &str) -> Result<()> {
    if obj.len() != expected.len() || !expected.iter().all(|k| obj.contains_key(*k)) {
        return Err(invalid(format!("invalid fields in {label}")));
    }
    Ok(())
}

fn req_str<'a>(obj: &'a Map<String, Value>, key: &str, label: &str) -> Result<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("missing or non-string `{key}` in {label}")))
}

fn req_i64(obj: &Map<String, Value>, key: &str, label: &str) -> Result<i64> {
    obj.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid(format!("missing or non-integer `{key}` in {label}")))
}

fn req_u64(obj: &Map<String, Value>, key: &str, label: &str) -> Result<u64> {
    obj.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid(format!("missing or non-u64 `{key}` in {label}")))
}

fn valid_channel_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && (value.as_bytes()[0].is_ascii_lowercase() || value.as_bytes()[0].is_ascii_digit())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

fn valid_mirror_url(value: &str) -> bool {
    if !value.starts_with("https://") || value.ends_with('/') || !value.is_ascii() {
        return false;
    }
    let Ok(uri) = value.parse::<http::Uri>() else {
        return false;
    };
    let Some(host) = uri.host() else {
        return false;
    };
    if host.is_empty() || value.contains(['@', '?', '#', '%', '\\']) || uri.port_u16() == Some(0) {
        return false;
    }
    let path = uri.path();
    // `http::Uri` reports `path == "/"` for bare origins (`https://host`), while
    // explicit trailing slashes (`https://host/`) are already rejected above.
    if path == "/" {
        return true;
    }
    path.split('/').skip(1).all(|seg| {
        !matches!(seg, "" | "." | "..")
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._~+-".contains(&b))
    })
}

pub(super) fn verify_envelope(
    kind: &str,
    envelope: &Value,
    keys: &BTreeMap<String, [u8; 32]>,
    role: &RoleSpec,
) -> Result<Vec<String>> {
    let obj = envelope
        .as_object()
        .ok_or_else(|| invalid(format!("malformed {kind} envelope")))?;
    exact_keys(obj, &["signed", "signatures"], &format!("{kind} envelope"))?;
    let signed = &obj["signed"];
    let signed_obj = signed
        .as_object()
        .ok_or_else(|| invalid(format!("malformed signed object in {kind} envelope")))?;
    if signed_obj.get("format").and_then(Value::as_u64) != Some(1)
        || signed_obj.get("kind").and_then(Value::as_str) != Some(kind)
    {
        return Err(invalid(format!(
            "unexpected format or kind in {kind} envelope"
        )));
    }
    let sigs = obj["signatures"]
        .as_array()
        .ok_or_else(|| invalid(format!("missing signatures list in {kind} envelope")))?;
    if sigs.is_empty() {
        return Err(invalid(format!("empty signatures list in {kind} envelope")));
    }
    let payload = signing_payload(kind, signed)?;
    let authorized: BTreeSet<&str> = role.key_ids.iter().map(String::as_str).collect();
    let mut seen = BTreeSet::new();
    let mut verified = Vec::new();
    for entry in sigs {
        let row = entry
            .as_object()
            .ok_or_else(|| invalid(format!("malformed signature entry in {kind} envelope")))?;
        exact_keys(row, &["key_id", "sig"], "signature entry")?;
        let kid = valid_hex64(req_str(row, "key_id", "signature entry")?, "key_id")?;
        let sig_bytes =
            decode_hex_fixed::<64>(req_str(row, "sig", "signature entry")?, "signature")?;
        if !seen.insert(kid.clone()) {
            return Err(invalid(format!(
                "duplicate signature for key {kid} in {kind} envelope"
            )));
        }
        if !authorized.contains(kid.as_str()) {
            continue;
        }
        let pub_bytes = keys
            .get(&kid)
            .ok_or_else(|| invalid(format!("missing public key for authorized key {kid}")))?;
        UnparsedPublicKey::new(&ED25519, pub_bytes)
            .verify(&payload, &sig_bytes)
            .map_err(|_| invalid(format!("invalid {kind} Ed25519 signature for key {kid}")))?;
        verified.push(kid);
    }
    if verified.len() < role.threshold {
        return Err(invalid(format!(
            "insufficient valid {kind} signatures: got {}, need {}",
            verified.len(),
            role.threshold
        )));
    }
    verified.sort();
    Ok(verified)
}

pub(super) fn parse_root(envelope: &Value) -> Result<TrustRoot> {
    let obj = envelope
        .as_object()
        .ok_or_else(|| invalid("malformed root envelope"))?;
    exact_keys(obj, &["signed", "signatures"], "root envelope")?;
    let signed = obj["signed"]
        .as_object()
        .ok_or_else(|| invalid("malformed root signed object"))?;
    exact_keys(
        signed,
        &[
            "format",
            "kind",
            "version",
            "repo",
            "arch",
            "mirror",
            "issued",
            "expires",
            "max_channel_ttl",
            "keys",
            "roles",
            "revoked_releases",
            "min_channel_seq",
        ],
        "root metadata",
    )?;
    if req_u64(signed, "format", "root")? != 1 || req_str(signed, "kind", "root")? != "root" {
        return Err(invalid("unsupported root format or kind"));
    }
    let version = req_u64(signed, "version", "root")?;
    if version < 1 {
        return Err(invalid("root version must be >= 1"));
    }
    let repo = req_str(signed, "repo", "root")?.to_owned();
    let arch = req_str(signed, "arch", "root")?.to_owned();
    let mirror = req_str(signed, "mirror", "root")?.to_owned();
    if !valid_mirror_url(&mirror) {
        return Err(invalid("invalid canonical HTTPS mirror URL in root"));
    }
    let issued = req_i64(signed, "issued", "root")?;
    let expires = req_i64(signed, "expires", "root")?;
    let max_channel_ttl = req_i64(signed, "max_channel_ttl", "root")?;
    if issued < 0
        || expires <= issued
        || !(MIN_CHANNEL_TTL_SECS..=MAX_CHANNEL_TTL_SECS).contains(&max_channel_ttl)
    {
        return Err(invalid("invalid timestamps or max_channel_ttl in root"));
    }

    let raw_keys = signed["keys"]
        .as_object()
        .ok_or_else(|| invalid("root.keys must be an object"))?;
    if raw_keys.is_empty() {
        return Err(invalid("root.keys must not be empty"));
    }
    let mut keys = BTreeMap::new();
    let mut seen_pubs = BTreeSet::new();
    for (kid, spec_val) in raw_keys {
        let spec = spec_val
            .as_object()
            .ok_or_else(|| invalid(format!("invalid key spec for {kid}")))?;
        exact_keys(spec, &["type", "public"], "root key spec")?;
        if req_str(spec, "type", "root key spec")? != "ed25519" {
            return Err(invalid("only ed25519 keys are supported in root"));
        }
        let pub_hex = req_str(spec, "public", "root key spec")?;
        let pub_bytes = decode_hex_fixed::<32>(pub_hex, "Ed25519 public key")?;
        if key_id_for_public(pub_hex)? != *kid {
            return Err(invalid(format!("key_id mismatch for {kid}")));
        }
        if !seen_pubs.insert(pub_bytes) {
            return Err(invalid("duplicate public key in root"));
        }
        keys.insert(kid.clone(), pub_bytes);
    }

    let raw_roles = signed["roles"]
        .as_object()
        .ok_or_else(|| invalid("root.roles must be an object"))?;
    exact_keys(raw_roles, &["root", "release", "approval"], "root.roles")?;
    let mut roles = BTreeMap::new();
    let mut used_keys = BTreeSet::new();
    for role_name in ["root", "release", "approval"] {
        let spec = raw_roles[role_name]
            .as_object()
            .ok_or_else(|| invalid(format!("invalid role spec for {role_name}")))?;
        exact_keys(
            spec,
            &["threshold", "key_ids"],
            &format!("role {role_name}"),
        )?;
        let threshold = req_u64(spec, "threshold", role_name)? as usize;
        let raw_kids = spec["key_ids"]
            .as_array()
            .ok_or_else(|| invalid(format!("role {role_name}.key_ids must be an array")))?;
        let mut kids = Vec::with_capacity(raw_kids.len());
        let mut role_seen = BTreeSet::new();
        for item in raw_kids {
            let kid = item
                .as_str()
                .ok_or_else(|| invalid(format!("non-string key_id in role {role_name}")))?;
            if !keys.contains_key(kid) {
                return Err(invalid(format!("unknown key {kid} in role {role_name}")));
            }
            if !role_seen.insert(kid) {
                return Err(invalid(format!("duplicate key {kid} in role {role_name}")));
            }
            if !used_keys.insert(kid.to_owned()) {
                return Err(invalid(format!(
                    "key {kid} cannot be shared across root, release and approval roles"
                )));
            }
            kids.push(kid.to_owned());
        }
        if kids.is_empty() || threshold < 1 || threshold > kids.len() {
            return Err(invalid(format!("invalid threshold for role {role_name}")));
        }
        roles.insert(
            role_name.to_owned(),
            RoleSpec {
                threshold,
                key_ids: kids,
            },
        );
    }
    if used_keys.len() != keys.len() {
        return Err(invalid("root contains unassigned keys"));
    }

    let raw_revoked = signed["revoked_releases"]
        .as_array()
        .ok_or_else(|| invalid("root.revoked_releases must be an array"))?;
    let mut revoked_releases = BTreeSet::new();
    for item in raw_revoked {
        let rid = valid_hex64(
            item.as_str()
                .ok_or_else(|| invalid("non-string entry in revoked_releases"))?,
            "revoked release ID",
        )?;
        if !revoked_releases.insert(rid) {
            return Err(invalid("duplicate entry in revoked_releases"));
        }
    }

    let raw_min_seq = signed["min_channel_seq"]
        .as_object()
        .ok_or_else(|| invalid("root.min_channel_seq must be an object"))?;
    let mut min_channel_seq = BTreeMap::new();
    for (ch, val) in raw_min_seq {
        if !valid_channel_name(ch) {
            return Err(invalid(format!(
                "invalid channel name `{ch}` in min_channel_seq"
            )));
        }
        let seq = val
            .as_u64()
            .ok_or_else(|| invalid(format!("invalid seq for channel `{ch}`")))?;
        if seq < 1 {
            return Err(invalid(format!("min_channel_seq for `{ch}` must be >= 1")));
        }
        min_channel_seq.insert(ch.clone(), seq);
    }

    Ok(TrustRoot {
        version,
        repo,
        arch,
        mirror,
        issued,
        expires,
        max_channel_ttl,
        keys,
        roles,
        revoked_releases,
        min_channel_seq,
        raw_envelope: envelope.clone(),
    })
}

pub(super) fn verify_initial_root(envelope: &Value, now: Option<i64>) -> Result<TrustRoot> {
    let root = parse_root(envelope)?;
    verify_envelope("root", envelope, &root.keys, &root.roles["root"])?;
    if let Some(ts) = now
        && !(root.issued <= ts && ts < root.expires)
    {
        return Err(invalid(format!(
            "trust root v{} is expired or not yet valid",
            root.version
        )));
    }
    Ok(root)
}

pub(super) fn verify_root_transition(
    previous: &TrustRoot,
    next_envelope: &Value,
) -> Result<TrustRoot> {
    let candidate = parse_root(next_envelope)?;
    if candidate.version != previous.version + 1 {
        return Err(invalid(format!(
            "expected root v{}, got v{}",
            previous.version + 1,
            candidate.version
        )));
    }
    if candidate.repo != previous.repo || candidate.arch != previous.arch {
        return Err(invalid(
            "root rotation cannot change repository or architecture",
        ));
    }
    verify_envelope(
        "root",
        next_envelope,
        &previous.keys,
        &previous.roles["root"],
    )?;
    verify_envelope(
        "root",
        next_envelope,
        &candidate.keys,
        &candidate.roles["root"],
    )?;
    Ok(candidate)
}

pub(super) fn verify_release_envelope(
    root: &TrustRoot,
    envelope: &Value,
    expected_release: &str,
) -> Result<Vec<String>> {
    let expected_release = valid_hex64(expected_release, "release ID")?;
    if root.revoked_releases.contains(&expected_release) {
        return Err(invalid(format!(
            "release {expected_release} has been revoked by trust root v{}",
            root.version
        )));
    }
    let signers = verify_envelope("release", envelope, &root.keys, &root.roles["release"])?;
    let signed = envelope["signed"]
        .as_object()
        .ok_or_else(|| invalid("malformed release signature payload"))?;
    exact_keys(
        signed,
        &["format", "kind", "repo", "arch", "release"],
        "release signature",
    )?;
    if req_str(signed, "repo", "release signature")? != root.repo
        || req_str(signed, "arch", "release signature")? != root.arch
        || req_str(signed, "release", "release signature")? != expected_release
    {
        return Err(invalid(
            "release signature does not match release ID or root",
        ));
    }
    Ok(signers)
}

pub(super) fn authenticate_channel(
    root: &TrustRoot,
    envelope: &Value,
    expected_channel: &str,
    now: i64,
) -> Result<VerifiedChannel> {
    verify_envelope("channel", envelope, &root.keys, &root.roles["approval"])?;
    let signed = envelope["signed"]
        .as_object()
        .ok_or_else(|| invalid("malformed channel payload"))?;
    exact_keys(
        signed,
        &[
            "format",
            "kind",
            "repo",
            "arch",
            "mirror",
            "channel",
            "root_version",
            "seq",
            "approval_id",
            "release",
            "issued",
            "expires",
        ],
        "channel metadata",
    )?;
    let repo = req_str(signed, "repo", "channel")?;
    let arch = req_str(signed, "arch", "channel")?;
    let mirror = req_str(signed, "mirror", "channel")?;
    let channel = req_str(signed, "channel", "channel")?;
    if repo != root.repo
        || arch != root.arch
        || mirror != root.mirror
        || channel != expected_channel
    {
        return Err(invalid(
            "channel metadata differs from trusted root or channel name",
        ));
    }
    let root_version = req_u64(signed, "root_version", "channel")?;
    if root_version < 1 || root_version > root.version {
        return Err(invalid("channel root_version violates verified trust root"));
    }
    let seq = req_u64(signed, "seq", "channel")?;
    let min_seq = root
        .min_channel_seq
        .get(expected_channel)
        .copied()
        .unwrap_or(1);
    if seq < min_seq {
        return Err(invalid(format!(
            "channel `{expected_channel}` seq {seq} is below root minimum {min_seq}"
        )));
    }
    let approval_id = valid_hex64(req_str(signed, "approval_id", "channel")?, "approval_id")?;
    let release = valid_hex64(req_str(signed, "release", "channel")?, "release")?;
    if root.revoked_releases.contains(&release) {
        return Err(invalid(format!(
            "channel `{expected_channel}` selects revoked release {release}"
        )));
    }
    let issued = req_i64(signed, "issued", "channel")?;
    let expires = req_i64(signed, "expires", "channel")?;
    if expires <= issued
        || expires - issued > root.max_channel_ttl
        || !(issued <= now && now < expires)
    {
        return Err(invalid(
            "channel metadata is expired, not yet valid, or exceeds root max_channel_ttl",
        ));
    }
    Ok(VerifiedChannel {
        repo: repo.to_owned(),
        arch: arch.to_owned(),
        mirror: mirror.to_owned(),
        channel: channel.to_owned(),
        root_version,
        seq,
        approval_id,
        release,
        issued,
        expires,
    })
}

pub(super) fn authenticate_approval(
    root: &TrustRoot,
    envelope: &Value,
    expected_id: &str,
    now: i64,
) -> Result<VerifiedApproval> {
    let expected_id = valid_hex64(expected_id, "approval_id")?;
    verify_envelope("approval", envelope, &root.keys, &root.roles["approval"])?;
    let signed_val = &envelope["signed"];
    let actual_id = sha256_hex(&canonical_json(signed_val)?);
    if actual_id != expected_id {
        return Err(invalid(
            "approval payload differs from requested approval_id",
        ));
    }
    let signed = signed_val
        .as_object()
        .ok_or_else(|| invalid("malformed approval payload"))?;
    exact_keys(
        signed,
        &[
            "format",
            "kind",
            "repo",
            "arch",
            "mirror",
            "channel",
            "seq",
            "previous",
            "issued",
            "expires",
            "release",
            "release_signers",
            "report",
            "reproduced_by",
        ],
        "approval metadata",
    )?;
    let repo = req_str(signed, "repo", "approval")?;
    let arch = req_str(signed, "arch", "approval")?;
    let mirror = req_str(signed, "mirror", "approval")?;
    let channel = req_str(signed, "channel", "approval")?;
    if repo != root.repo
        || arch != root.arch
        || mirror != root.mirror
        || !valid_channel_name(channel)
    {
        return Err(invalid(
            "approval differs from trusted root mirror, repo or arch",
        ));
    }
    let seq = req_u64(signed, "seq", "approval")?;
    let previous = match &signed["previous"] {
        Value::Null => None,
        Value::String(s) => Some(valid_hex64(s, "previous approval ID")?),
        _ => return Err(invalid("invalid `previous` field in approval")),
    };
    if seq < 1 || (seq == 1) != previous.is_none() {
        return Err(invalid("invalid approval sequence or previous pointer"));
    }
    let min_seq = root.min_channel_seq.get(channel).copied().unwrap_or(1);
    if seq < min_seq {
        return Err(invalid(format!(
            "approval seq {seq} is below root minimum {min_seq} for channel `{channel}`"
        )));
    }
    let release = valid_hex64(req_str(signed, "release", "approval")?, "release")?;
    if root.revoked_releases.contains(&release) {
        return Err(invalid(format!(
            "approval selects revoked release {release}"
        )));
    }
    let issued = req_i64(signed, "issued", "approval")?;
    let expires = req_i64(signed, "expires", "approval")?;
    if expires <= issued
        || expires - issued > root.max_channel_ttl
        || !(issued <= now && now < expires)
    {
        return Err(invalid(
            "approval is expired, not yet valid, or exceeds root max_channel_ttl",
        ));
    }
    let raw_signers = signed["release_signers"]
        .as_array()
        .ok_or_else(|| invalid("approval.release_signers must be an array"))?;
    let mut release_signers = Vec::with_capacity(raw_signers.len());
    let authorized: BTreeSet<&str> = root.roles["release"]
        .key_ids
        .iter()
        .map(String::as_str)
        .collect();
    for item in raw_signers {
        let kid = valid_hex64(
            item.as_str()
                .ok_or_else(|| invalid("non-string entry in approval.release_signers"))?,
            "release signer key_id",
        )?;
        if !authorized.contains(kid.as_str()) {
            return Err(invalid("approval names unauthorized release signer"));
        }
        release_signers.push(kid);
    }
    let mut sorted = release_signers.clone();
    sorted.sort();
    sorted.dedup();
    if sorted != release_signers || release_signers.len() < root.roles["release"].threshold {
        return Err(invalid(
            "approval release_signers do not satisfy root release role",
        ));
    }
    let reproduced_by = req_u64(signed, "reproduced_by", "approval")?;
    if reproduced_by < 1 {
        return Err(invalid("approval reproduced_by must be >= 1"));
    }
    Ok(VerifiedApproval {
        approval_id: expected_id,
        repo: repo.to_owned(),
        arch: arch.to_owned(),
        mirror: mirror.to_owned(),
        channel: channel.to_owned(),
        seq,
        previous,
        issued,
        expires,
        release,
        release_signers,
        reproduced_by,
    })
}

pub(super) fn read_root_file(path: &Path) -> Result<Value> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        WrightError::context(format!("cannot inspect trust root {}", path.display()), e)
    })?;
    if !meta.is_file() {
        return Err(invalid(format!(
            "trust root must be a regular file (not a symlink): {}",
            path.display()
        )));
    }
    if meta.len() > MAX_METADATA_BYTES {
        return Err(invalid("trust root file exceeds maximum metadata size"));
    }
    let bytes = fs::read(path).map_err(|e| {
        WrightError::context(format!("cannot read trust root {}", path.display()), e)
    })?;
    parse_strict_json(&bytes)
}

fn state_file_path(root_dir: &Path, repo: &str, arch: &str) -> PathBuf {
    // Neither component permits '@', so this cannot alias a legacy repo name.
    root_dir
        .join(BINARY_STATE_SUBDIR)
        .join(format!("{repo}@{arch}.json"))
}

fn legacy_state_file(root_dir: &Path, repo: &str) -> PathBuf {
    root_dir
        .join(BINARY_STATE_SUBDIR)
        .join(format!("{repo}.json"))
}

pub(super) fn load_trust_state(
    root_dir: &Path,
    repo: &str,
    arch: &str,
) -> Result<Option<BinaryTrustState>> {
    if let Some(state) = read_state_file(&state_file_path(root_dir, repo, arch))? {
        let root = parse_root(&state.root)?;
        if root.repo != repo || root.arch != arch {
            return Err(invalid("binary state repository or architecture mismatch"));
        }
        return Ok(Some(state));
    }
    // Never discard the old channel high-water marks on upgrade. Read-only
    // callers (including dry runs) cannot migrate files themselves.
    legacy_state(root_dir, repo, arch)
}

fn legacy_state(root_dir: &Path, repo: &str, arch: &str) -> Result<Option<BinaryTrustState>> {
    let Some(state) = read_state_file(&legacy_state_file(root_dir, repo))? else {
        return Ok(None);
    };
    let root = verify_initial_root(&state.root, None)?;
    if root.repo != repo {
        return Err(invalid("legacy binary state repository mismatch"));
    }
    Ok((root.arch == arch).then_some(state))
}

fn read_state_file(path: &Path) -> Result<Option<BinaryTrustState>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_file() {
        return Err(invalid(format!(
            "binary trust state must be a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_METADATA_BYTES {
        return Err(invalid("binary trust state exceeds maximum metadata size"));
    }
    let raw = fs::read(path)?;
    // Parse strictly first to reject duplicate keys / floats.
    let _ = parse_strict_json(&raw)?;
    let state: BinaryTrustState = serde_json::from_slice(&raw)
        .map_err(|e| WrightError::context("parse binary trust state", e))?;
    if state.format != 1 {
        return Err(invalid("unsupported binary trust state format"));
    }
    Ok(Some(state))
}

/// Persist verified binary trust state atomically with file + parent directory fsync.
pub(super) fn save_trust_state(
    root_dir: &Path,
    repo: &str,
    arch: &str,
    state: &BinaryTrustState,
) -> Result<()> {
    let dir = root_dir.join(BINARY_STATE_SUBDIR);
    if let Ok(meta) = fs::symlink_metadata(&dir)
        && !meta.is_dir()
    {
        return Err(invalid(format!(
            "binary state directory is not a directory: {}",
            dir.display()
        )));
    }
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
    let dest = state_file_path(root_dir, repo, arch);
    let migrate = legacy_state(root_dir, repo, arch)?.is_some();
    if let Ok(meta) = fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        return Err(invalid(format!(
            "refusing to write through symlinked binary state: {}",
            dest.display()
        )));
    }
    let val = serde_json::to_value(state)
        .map_err(|e| WrightError::context("serialize binary trust state", e))?;
    let mut bytes = canonical_json(&val)?;
    bytes.push(b'\n');

    let mut tmp = tempfile::Builder::new()
        .prefix(".state-")
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(&dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&dest).map_err(|e| e.error)?;
    let directory = fs::File::open(&dir)?;
    directory.sync_all()?;
    if migrate {
        // Remove only this target's legacy file, after the durable rename.
        fs::remove_file(legacy_state_file(root_dir, repo))?;
        directory.sync_all()?;
    }
    Ok(())
}

pub(super) fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sign_env(kind: &str, signed: Value, signers: &[&Ed25519KeyPair]) -> Value {
        let payload = signing_payload(kind, &signed).unwrap();
        let mut sigs = Vec::new();
        for kp in signers {
            let pub_hex = hex(kp.public_key().as_ref());
            let kid = key_id_for_public(&pub_hex).unwrap();
            let sig = hex(kp.sign(&payload).as_ref());
            sigs.push(json!({"key_id": kid, "sig": sig}));
        }
        json!({"signed": signed, "signatures": sigs})
    }

    #[test]
    fn canonical_json_matches_python_rules_and_rejects_floats_and_dupes() {
        let v = parse_strict_json(br#"{"b":1,"a":"hi\n\u4e2d"}"#).unwrap();
        let canon = String::from_utf8(canonical_json(&v).unwrap()).unwrap();
        assert_eq!(canon, r#"{"a":"hi\n\u4e2d","b":1}"#);
        assert!(parse_strict_json(br#"{"a":1,"a":2}"#).is_err());
        assert!(parse_strict_json(br#"{"a":1.5}"#).is_err());
    }

    #[test]
    fn mirror_url_validation_accepts_bare_origin_and_subpath_and_rejects_slashes() {
        assert!(valid_mirror_url("https://packages.theseuslinux.org"));
        assert!(valid_mirror_url(
            "https://packages.theseuslinux.org/theseus"
        ));
        assert!(valid_mirror_url("https://127.0.0.1:8443"));
        assert!(!valid_mirror_url("https://packages.theseuslinux.org/"));
        assert!(!valid_mirror_url(
            "https://packages.theseuslinux.org/theseus/"
        ));
        assert!(!valid_mirror_url("http://packages.theseuslinux.org"));
        assert!(!valid_mirror_url(
            "https://packages.theseuslinux.org/a/../b"
        ));
    }

    #[test]
    fn root_rotation_revocation_and_channel_checks() {
        let r1 = Ed25519KeyPair::generate().unwrap();
        let r2 = Ed25519KeyPair::generate().unwrap();
        let rel = Ed25519KeyPair::generate().unwrap();
        let app = Ed25519KeyPair::generate().unwrap();
        let now = now_unix();

        let mk_key = |kp: &Ed25519KeyPair| {
            let p = hex(kp.public_key().as_ref());
            (key_id_for_public(&p).unwrap(), p)
        };
        let (r1_id, r1_pub) = mk_key(&r1);
        let (r2_id, r2_pub) = mk_key(&r2);
        let (rel_id, rel_pub) = mk_key(&rel);
        let (app_id, app_pub) = mk_key(&app);

        let v1_signed = json!({
            "format": 1, "kind": "root", "version": 1,
            "repo": "theseus-repo", "arch": "x86_64",
            "mirror": "https://mirror.example.invalid/theseus",
            "issued": now - 60, "expires": now + 86400, "max_channel_ttl": 14 * 86400,
            "keys": {
                r1_id.clone(): {"type": "ed25519", "public": r1_pub},
                rel_id.clone(): {"type": "ed25519", "public": rel_pub},
                app_id.clone(): {"type": "ed25519", "public": app_pub},
            },
            "roles": {
                "root": {"threshold": 1, "key_ids": [r1_id.clone()]},
                "release": {"threshold": 1, "key_ids": [rel_id.clone()]},
                "approval": {"threshold": 1, "key_ids": [app_id.clone()]},
            },
            "revoked_releases": [],
            "min_channel_seq": {}
        });
        let v1 = sign_env("root", v1_signed, &[&r1]);
        let root1 = verify_initial_root(&v1, Some(now)).unwrap();
        assert_eq!(root1.version, 1);

        // An existing legacy high-water mark applies only to its signed target.
        let tmp = tempfile::tempdir().unwrap();
        let legacy = legacy_state_file(tmp.path(), &root1.repo);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let state = BinaryTrustState {
            format: 1,
            root: v1.clone(),
            channels: BTreeMap::new(),
        };
        fs::write(&legacy, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(
            load_trust_state(tmp.path(), &root1.repo, "aarch64")
                .unwrap()
                .is_none()
        );
        assert!(
            load_trust_state(tmp.path(), &root1.repo, "x86_64")
                .unwrap()
                .is_some()
        );
        assert!(legacy.exists());
        save_trust_state(tmp.path(), &root1.repo, "x86_64", &state).unwrap();
        assert!(!legacy.exists());
        assert!(
            load_trust_state(tmp.path(), &root1.repo, "aarch64")
                .unwrap()
                .is_none()
        );

        // Rotate root key r1 -> r2 and revoke release "aa..aa"
        let revoked_id = "a".repeat(64);
        let v2_signed = json!({
            "format": 1, "kind": "root", "version": 2,
            "repo": "theseus-repo", "arch": "x86_64",
            "mirror": "https://mirror.example.invalid/theseus",
            "issued": now - 60, "expires": now + 86400, "max_channel_ttl": 14 * 86400,
            "keys": {
                r2_id.clone(): {"type": "ed25519", "public": r2_pub},
                rel_id.clone(): {"type": "ed25519", "public": rel_pub},
                app_id.clone(): {"type": "ed25519", "public": app_pub},
            },
            "roles": {
                "root": {"threshold": 1, "key_ids": [r2_id.clone()]},
                "release": {"threshold": 1, "key_ids": [rel_id.clone()]},
                "approval": {"threshold": 1, "key_ids": [app_id.clone()]},
            },
            "revoked_releases": [revoked_id.clone()],
            "min_channel_seq": {"stable": 2}
        });
        // Missing new root signature fails
        let v2_bad = sign_env("root", v2_signed.clone(), &[&r1]);
        assert!(verify_root_transition(&root1, &v2_bad).is_err());
        // Signed by both old & new root passes
        let v2_ok = sign_env("root", v2_signed, &[&r1, &r2]);
        let root2 = verify_root_transition(&root1, &v2_ok).unwrap();
        assert_eq!(root2.version, 2);

        // Revoked release rejected
        let rel_sig = sign_env(
            "release",
            json!({"format": 1, "kind": "release", "repo": "theseus-repo", "arch": "x86_64", "release": revoked_id}),
            &[&rel],
        );
        assert!(verify_release_envelope(&root2, &rel_sig, &revoked_id).is_err());
    }
}
