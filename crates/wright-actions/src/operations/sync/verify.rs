//! Pure-Rust OpenSSH `SSHSIG` (Ed25519) verification for Git commits (ADR-0087).
//!
//! Verifies `gpgsig` headers created by `git -c gpg.format=ssh commit -S` directly
//! against authorized Ed25519 keys using `aws-lc-rs` and `sha2`, with zero external
//! binary dependencies (`gpg` or `ssh-keygen`).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::{Digest, Sha256, Sha512};
use wright_config::RepoSyncConfig;

use crate::error::{Result, WrightError};

const SSHSIG_MAGIC: &[u8] = b"SSHSIG";
const SSHSIG_BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const SSHSIG_END: &str = "-----END SSH SIGNATURE-----";
const SSH_ED25519_TYPE: &[u8] = b"ssh-ed25519";

fn invalid(msg: impl Into<String>) -> WrightError {
    WrightError::ValidationError(msg.into())
}

/// Parse an authorized Ed25519 public key into its raw 32-byte value.
///
/// Accepts:
/// - `ed25519:<64 lowercase/uppercase hex>`
/// - `ssh-ed25519 <base64> [comment]`
/// - OpenSSH `allowed_signers` line: `<principals> [options] ssh-ed25519 <base64> [comment]`
pub(crate) fn parse_ed25519_signer(line: &str) -> Result<[u8; 32]> {
    let trimmed = line.trim();
    if let Some(hex_str) = trimmed.strip_prefix("ed25519:") {
        return decode_hex32(hex_str.trim());
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let Some(pos) = tokens.iter().position(|t| *t == "ssh-ed25519") else {
        return Err(invalid(format!(
            "unsupported signer entry (expected `ssh-ed25519 <base64>` or `ed25519:<64-hex>`): {trimmed}"
        )));
    };
    let b64 = tokens
        .get(pos + 1)
        .ok_or_else(|| invalid("missing base64 public key after `ssh-ed25519`"))?;
    let blob = BASE64
        .decode(b64)
        .map_err(|e| WrightError::context("invalid base64 in ssh-ed25519 signer", e))?;
    parse_ssh_ed25519_pubkey_blob(&blob)
}

fn decode_hex32(hex_str: &str) -> Result<[u8; 32]> {
    if hex_str.len() != 64 {
        return Err(invalid("ed25519 public key must be 64 hex characters"));
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in hex_str.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(invalid("invalid hex character in Ed25519 key")),
    }
}

/// Load all authorized 32-byte Ed25519 public keys from config.
pub(super) fn load_allowed_signers(sync: &RepoSyncConfig) -> Result<BTreeSet<[u8; 32]>> {
    let mut signers = BTreeSet::new();
    for entry in &sync.allowed_signers {
        signers.insert(parse_ed25519_signer(entry)?);
    }
    if let Some(path) = &sync.allowed_signers_file {
        load_signers_file(path, &mut signers)?;
    }
    if signers.is_empty() {
        return Err(invalid(
            "signature verification enabled, but no authorized Ed25519 signers were configured",
        ));
    }
    Ok(signers)
}

fn load_signers_file(path: &Path, out: &mut BTreeSet<[u8; 32]>) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        WrightError::context(
            format!("cannot inspect allowed_signers_file {}", path.display()),
            e,
        )
    })?;
    if !meta.is_file() {
        return Err(invalid(format!(
            "allowed_signers_file must be a regular file (not a symlink): {}",
            path.display()
        )));
    }
    let text = fs::read_to_string(path).map_err(|e| {
        WrightError::context(
            format!("cannot read allowed_signers_file {}", path.display()),
            e,
        )
    })?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        out.insert(parse_ed25519_signer(trimmed)?);
    }
    Ok(())
}

/// Verify the raw Git commit object identified by `commit_id` against `allowed_signers`.
pub(super) fn verify_commit_signature(
    repo: &gix::Repository,
    commit_id: gix::ObjectId,
    allowed_signers: &BTreeSet<[u8; 32]>,
) -> Result<[u8; 32]> {
    let obj = repo.find_object(commit_id).map_err(|e| {
        WrightError::context("cannot read commit object for signature verification", e)
    })?;
    if obj.kind != gix::object::Kind::Commit {
        return Err(invalid("target git object is not a commit"));
    }
    verify_raw_commit_bytes(&obj.data, allowed_signers)
}

pub(crate) fn verify_raw_commit_bytes(
    raw_commit: &[u8],
    allowed_signers: &BTreeSet<[u8; 32]>,
) -> Result<[u8; 32]> {
    let (payload, armor) = split_commit_gpgsig(raw_commit)?;
    let sig_blob = decode_ssh_signature_armor(&armor)?;
    let parsed = parse_sshsig_blob(&sig_blob)?;
    if parsed.namespace != b"git" {
        return Err(invalid("SSH signature namespace must be `git`"));
    }
    if !parsed.reserved.is_empty() {
        return Err(invalid("SSH signature reserved field must be empty"));
    }
    if !allowed_signers.contains(&parsed.pubkey) {
        return Err(invalid(
            "commit signature is not from an authorized Ed25519 signer",
        ));
    }
    let digest: Vec<u8> = match parsed.hash_algorithm.as_slice() {
        b"sha512" => Sha512::digest(&payload).to_vec(),
        b"sha256" => Sha256::digest(&payload).to_vec(),
        other => {
            return Err(invalid(format!(
                "unsupported SSH signature hash algorithm `{}` (expected sha256 or sha512)",
                String::from_utf8_lossy(other)
            )));
        }
    };
    let mut message = Vec::with_capacity(64 + digest.len());
    message.extend_from_slice(SSHSIG_MAGIC);
    write_ssh_string(&mut message, b"git");
    write_ssh_string(&mut message, b"");
    write_ssh_string(&mut message, &parsed.hash_algorithm);
    write_ssh_string(&mut message, &digest);

    UnparsedPublicKey::new(&ED25519, &parsed.pubkey)
        .verify(&message, &parsed.signature)
        .map_err(|_| invalid("commit Ed25519 SSH signature verification failed"))?;
    Ok(parsed.pubkey)
}

/// Extract `gpgsig` header and return `(unsigned_commit_bytes, signature_armor)`.
fn split_commit_gpgsig(raw: &[u8]) -> Result<(Vec<u8>, String)> {
    let split = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| invalid("malformed git commit object"))?;
    let headers = &raw[..split];
    let body = &raw[split..]; // includes "\n\n"

    let mut unsigned_headers: Vec<&[u8]> = Vec::new();
    let mut armor_lines: Vec<String> = Vec::new();
    let mut in_gpgsig = false;
    let mut found_gpgsig = false;

    for line in headers.split(|&b| b == b'\n') {
        if in_gpgsig {
            if let Some(rest) = line.strip_prefix(b" ") {
                let text = std::str::from_utf8(rest)
                    .map_err(|_| invalid("non-UTF-8 byte in commit gpgsig header"))?;
                armor_lines.push(text.to_string());
                continue;
            }
            in_gpgsig = false;
        }
        if let Some(rest) = line.strip_prefix(b"gpgsig ") {
            if found_gpgsig {
                return Err(invalid("commit contains multiple gpgsig headers"));
            }
            found_gpgsig = true;
            in_gpgsig = true;
            let text = std::str::from_utf8(rest)
                .map_err(|_| invalid("non-UTF-8 byte in commit gpgsig header"))?;
            armor_lines.push(text.to_string());
            continue;
        }
        if line.starts_with(b"gpgsig-sha256 ") {
            return Err(invalid("unexpected gpgsig-sha256 header in commit"));
        }
        unsigned_headers.push(line);
    }

    if !found_gpgsig {
        return Err(invalid(
            "target git commit is unsigned (missing gpgsig header)",
        ));
    }

    let mut payload = Vec::with_capacity(raw.len());
    for (idx, line) in unsigned_headers.iter().enumerate() {
        if idx > 0 {
            payload.push(b'\n');
        }
        payload.extend_from_slice(line);
    }
    payload.extend_from_slice(body);
    Ok((payload, armor_lines.join("\n")))
}

fn decode_ssh_signature_armor(armor: &str) -> Result<Vec<u8>> {
    let lines: Vec<&str> = armor.lines().map(|l| l.trim_end_matches('\r')).collect();
    if lines.len() < 3 || lines[0] != SSHSIG_BEGIN || lines[lines.len() - 1] != SSHSIG_END {
        return Err(invalid(
            "expected an OpenSSH `-----BEGIN SSH SIGNATURE-----` block (PGP signatures are not supported natively)",
        ));
    }
    let body: String = lines[1..lines.len() - 1].concat();
    BASE64
        .decode(body.as_bytes())
        .map_err(|e| WrightError::context("invalid base64 in SSH signature block", e))
}

struct ParsedSshSig {
    pubkey: [u8; 32],
    namespace: Vec<u8>,
    reserved: Vec<u8>,
    hash_algorithm: Vec<u8>,
    signature: [u8; 64],
}

fn read_u32(slice: &mut &[u8]) -> Result<u32> {
    if slice.len() < 4 {
        return Err(invalid("truncated SSH wire integer"));
    }
    let val = u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]);
    *slice = &slice[4..];
    Ok(val)
}

fn read_ssh_string<'a>(slice: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = read_u32(slice)? as usize;
    if slice.len() < len {
        return Err(invalid("truncated SSH wire string"));
    }
    let out = &slice[..len];
    *slice = &slice[len..];
    Ok(out)
}

fn write_ssh_string(buf: &mut Vec<u8>, data: &[u8]) {
    buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
    buf.extend_from_slice(data);
}

fn parse_ssh_ed25519_pubkey_blob(mut blob: &[u8]) -> Result<[u8; 32]> {
    let key_type = read_ssh_string(&mut blob)?;
    if key_type != SSH_ED25519_TYPE {
        return Err(invalid(format!(
            "unsupported SSH key type `{}` (only ssh-ed25519 is accepted)",
            String::from_utf8_lossy(key_type)
        )));
    }
    let key_bytes = read_ssh_string(&mut blob)?;
    if !blob.is_empty() || key_bytes.len() != 32 {
        return Err(invalid("malformed ssh-ed25519 public key blob"));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(key_bytes);
    Ok(out)
}

fn parse_ssh_ed25519_sig_blob(mut blob: &[u8]) -> Result<[u8; 64]> {
    let sig_type = read_ssh_string(&mut blob)?;
    if sig_type != SSH_ED25519_TYPE {
        return Err(invalid("SSH signature algorithm must be ssh-ed25519"));
    }
    let sig_bytes = read_ssh_string(&mut blob)?;
    if !blob.is_empty() || sig_bytes.len() != 64 {
        return Err(invalid("malformed ssh-ed25519 signature blob"));
    }
    let mut out = [0u8; 64];
    out.copy_from_slice(sig_bytes);
    Ok(out)
}

fn parse_sshsig_blob(mut blob: &[u8]) -> Result<ParsedSshSig> {
    if blob.len() < SSHSIG_MAGIC.len() || &blob[..SSHSIG_MAGIC.len()] != SSHSIG_MAGIC {
        return Err(invalid("invalid SSHSIG magic header"));
    }
    blob = &blob[SSHSIG_MAGIC.len()..];
    let version = read_u32(&mut blob)?;
    if version != 1 {
        return Err(invalid(format!("unsupported SSHSIG version {version}")));
    }
    let pubkey_blob = read_ssh_string(&mut blob)?;
    let pubkey = parse_ssh_ed25519_pubkey_blob(pubkey_blob)?;
    let namespace = read_ssh_string(&mut blob)?.to_vec();
    let reserved = read_ssh_string(&mut blob)?.to_vec();
    let hash_algorithm = read_ssh_string(&mut blob)?.to_vec();
    let sig_blob = read_ssh_string(&mut blob)?;
    let signature = parse_ssh_ed25519_sig_blob(sig_blob)?;
    if !blob.is_empty() {
        return Err(invalid("trailing bytes in SSHSIG blob"));
    }
    Ok(ParsedSshSig {
        pubkey,
        namespace,
        reserved,
        hash_algorithm,
        signature,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};

    fn make_signed_commit(kp: &Ed25519KeyPair, namespace: &[u8], hash_alg: &[u8]) -> Vec<u8> {
        let header = "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor Test <t@example.invalid> 1700000000 +0000\ncommitter Test <t@example.invalid> 1700000000 +0000";
        let body = "\n\nSigned commit message\n";
        let unsigned = format!("{header}{body}");

        let digest = match hash_alg {
            b"sha512" => Sha512::digest(unsigned.as_bytes()).to_vec(),
            b"sha256" => Sha256::digest(unsigned.as_bytes()).to_vec(),
            _ => vec![0u8; 20],
        };
        let mut msg = Vec::new();
        msg.extend_from_slice(SSHSIG_MAGIC);
        write_ssh_string(&mut msg, namespace);
        write_ssh_string(&mut msg, b"");
        write_ssh_string(&mut msg, hash_alg);
        write_ssh_string(&mut msg, &digest);
        let sig = kp.sign(&msg);

        let mut pk_blob = Vec::new();
        write_ssh_string(&mut pk_blob, SSH_ED25519_TYPE);
        write_ssh_string(&mut pk_blob, kp.public_key().as_ref());

        let mut sig_blob = Vec::new();
        write_ssh_string(&mut sig_blob, SSH_ED25519_TYPE);
        write_ssh_string(&mut sig_blob, sig.as_ref());

        let mut sshsig = Vec::new();
        sshsig.extend_from_slice(SSHSIG_MAGIC);
        sshsig.extend_from_slice(&1u32.to_be_bytes());
        write_ssh_string(&mut sshsig, &pk_blob);
        write_ssh_string(&mut sshsig, namespace);
        write_ssh_string(&mut sshsig, b"");
        write_ssh_string(&mut sshsig, hash_alg);
        write_ssh_string(&mut sshsig, &sig_blob);

        let b64 = BASE64.encode(&sshsig);
        let mut armor = format!("{SSHSIG_BEGIN}\n");
        for chunk in b64.as_bytes().chunks(70) {
            armor.push_str(std::str::from_utf8(chunk).unwrap());
            armor.push('\n');
        }
        armor.push_str(SSHSIG_END);

        let mut commit = format!("{header}\ngpgsig ");
        for (idx, line) in armor.lines().enumerate() {
            if idx > 0 {
                commit.push_str("\n ");
            }
            commit.push_str(line);
        }
        commit.push_str(body);
        commit.into_bytes()
    }

    #[test]
    fn verifies_ed25519_sshsig_and_rejects_wrong_signer_namespace_or_tamper() {
        let kp = Ed25519KeyPair::generate().unwrap();
        let other = Ed25519KeyPair::generate().unwrap();
        let mut pk = [0u8; 32];
        pk.copy_from_slice(kp.public_key().as_ref());
        let allowed = BTreeSet::from([pk]);

        let mut pk_blob = Vec::new();
        write_ssh_string(&mut pk_blob, SSH_ED25519_TYPE);
        write_ssh_string(&mut pk_blob, &pk);
        let ssh_line = format!(
            "maintainer@example.invalid ssh-ed25519 {} comment",
            BASE64.encode(&pk_blob)
        );
        assert_eq!(parse_ed25519_signer(&ssh_line).unwrap(), pk);

        for alg in [b"sha512".as_slice(), b"sha256".as_slice()] {
            let commit = make_signed_commit(&kp, b"git", alg);
            assert_eq!(verify_raw_commit_bytes(&commit, &allowed).unwrap(), pk);

            let mut tampered = commit.clone();
            let last = tampered.len() - 2;
            tampered[last] ^= 0x01;
            assert!(verify_raw_commit_bytes(&tampered, &allowed).is_err());
        }

        // Wrong namespace rejected
        let bad_ns = make_signed_commit(&kp, b"file", b"sha512");
        assert!(verify_raw_commit_bytes(&bad_ns, &allowed).is_err());

        // Weak/unknown hash algorithm rejected
        let bad_alg = make_signed_commit(&kp, b"git", b"sha1");
        assert!(verify_raw_commit_bytes(&bad_alg, &allowed).is_err());

        // Unauthorized signer rejected
        let wrong_signer = make_signed_commit(&other, b"git", b"sha512");
        assert!(verify_raw_commit_bytes(&wrong_signer, &allowed).is_err());
    }
}
