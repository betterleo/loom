//! Result signing and verification (FR-60).
//!
//! Every `CaseResult.signature` is an Ed25519 signature over
//! `CaseResult::signing_body`. The key lives outside the report at
//! `.loom/accept/key` (0600), or is supplied by `LOOM_ACCEPT_KEY` for CI.
//! Verification uses the *trusted* key, never the public key embedded in the
//! report file: otherwise an editor could replace both the payload and the
//! key and still "verify".

use std::path::{Path, PathBuf};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use loom_core::accept::CaseResult;
use loom_core::util::now_rfc3339;
use loom_core::{LoomError, LoomResult};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const KEY_ENV: &str = "LOOM_ACCEPT_KEY";
pub const KEY_REL_PATH: &str = ".loom/accept/key";
pub const ALGORITHM: &str = "ed25519";

/// On-disk key material. The public half is stored for `loom accept key`, but
/// it is never the source of truth for verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyFile {
    pub algorithm: String,
    pub key_id: String,
    /// 32-byte secret key, hex encoded.
    pub secret: String,
    /// 32-byte public key, hex encoded.
    pub public: String,
    pub created_at: String,
}

fn key_error(msg: impl Into<String>) -> LoomError {
    LoomError::Config(format!("验收签名密钥：{}", msg.into()))
}

fn parse_32(hex_str: &str, what: &str) -> LoomResult<[u8; 32]> {
    let bytes = hex::decode(hex_str.trim())
        .map_err(|e| key_error(format!("{what} 不是合法 hex：{e}")))?;
    if bytes.len() != 32 {
        return Err(key_error(format!("{what} 长度应为 32 字节，实际 {}", bytes.len())));
    }
    let mut a = [0u8; 32];
    a.copy_from_slice(&bytes);
    Ok(a)
}

pub fn key_id_of(vk: &VerifyingKey) -> String {
    hex::encode(&vk.to_bytes()[..8])
}

pub fn key_path(root: &Path) -> PathBuf {
    root.join(KEY_REL_PATH)
}

#[derive(Clone)]
pub struct ReportSigner {
    key: SigningKey,
    pub key_id: String,
}

impl ReportSigner {
    /// Load the repository key, creating one on first use.
    pub fn load_or_create(root: &Path) -> LoomResult<Self> {
        if let Ok(secret) = std::env::var(KEY_ENV) {
            if !secret.trim().is_empty() {
                return Self::from_secret_hex(&secret);
            }
        }
        let path = key_path(root);
        if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            let kf: KeyFile = serde_json::from_str(&text)
                .map_err(|e| key_error(format!("密钥文件 {} 损坏：{e}", path.display())))?;
            return Self::from_secret_hex(&kf.secret);
        }

        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let key = SigningKey::from_bytes(&bytes);
        let vk = key.verifying_key();
        let kf = KeyFile {
            algorithm: ALGORITHM.into(),
            key_id: key_id_of(&vk),
            secret: hex::encode(key.to_bytes()),
            public: hex::encode(vk.to_bytes()),
            created_at: now_rfc3339(),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, serde_json::to_string_pretty(&kf)?)?;
        restrict_permissions(&path)?;
        Ok(Self { key_id: kf.key_id, key })
    }

    pub fn from_secret_hex(secret: &str) -> LoomResult<Self> {
        let bytes = parse_32(secret, "私钥")?;
        let key = SigningKey::from_bytes(&bytes);
        let id = key_id_of(&key.verifying_key());
        Ok(Self { key, key_id: id })
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.key.verifying_key()
    }

    pub fn sign_result(&self, result: &mut CaseResult) {
        let sig = self.key.sign(result.signing_body().as_bytes());
        result.signature = hex::encode(sig.to_bytes());
    }

    pub fn sign_bytes(&self, body: &str) -> String {
        hex::encode(self.key.sign(body.as_bytes()).to_bytes())
    }
}

pub struct ReportVerifier {
    key: VerifyingKey,
    pub key_id: String,
}

impl ReportVerifier {
    pub fn load(root: &Path) -> LoomResult<Self> {
        if let Ok(secret) = std::env::var(KEY_ENV) {
            if !secret.trim().is_empty() {
                return Self::from_secret_hex(&secret);
            }
        }
        let path = key_path(root);
        if !path.exists() {
            return Err(key_error(format!(
                "找不到密钥 {}；无法校验签名。请先运行一次 loom accept run",
                path.display()
            )));
        }
        let text = std::fs::read_to_string(&path)?;
        let kf: KeyFile = serde_json::from_str(&text)
            .map_err(|e| key_error(format!("密钥文件 {} 损坏：{e}", path.display())))?;
        Self::from_secret_hex(&kf.secret)
    }

    pub fn from_secret_hex(secret: &str) -> LoomResult<Self> {
        let bytes = parse_32(secret, "私钥")?;
        let key = SigningKey::from_bytes(&bytes);
        let key_id = key_id_of(&key.verifying_key());
        Ok(Self { key: key.verifying_key(), key_id })
    }

    pub fn from_public_hex(public: &str) -> LoomResult<Self> {
        let bytes = parse_32(public, "公钥")?;
        let key = VerifyingKey::from_bytes(&bytes)
            .map_err(|e| key_error(format!("公钥不合法：{e}")))?;
        Ok(Self { key_id: key_id_of(&key), key })
    }

    pub fn verify_result(&self, result: &CaseResult) -> Result<(), String> {
        if result.signature.is_empty() {
            return Err(format!("用例 {} 缺少签名", result.case_id));
        }
        let raw = hex::decode(&result.signature)
            .map_err(|e| format!("用例 {} 签名不是 hex：{e}", result.case_id))?;
        let arr: [u8; 64] = raw
            .try_into()
            .map_err(|_| format!("用例 {} 签名长度不是 64 字节", result.case_id))?;
        let sig = Signature::from_bytes(&arr);
        self.key
            .verify(result.signing_body().as_bytes(), &sig)
            .map_err(|_| {
                format!(
                    "用例 {} 的签名与实际内容不符（结果文件被改动或来自其他密钥）",
                    result.case_id
                )
            })
    }

    pub fn verify_body(&self, body: &str, signature_hex: &str) -> Result<(), String> {
        let raw = hex::decode(signature_hex).map_err(|e| format!("签名不是 hex：{e}"))?;
        let arr: [u8; 64] = raw.try_into().map_err(|_| "签名长度不是 64 字节".to_string())?;
        self.key
            .verify(body.as_bytes(), &Signature::from_bytes(&arr))
            .map_err(|_| "报告摘要签名不符".to_string())
    }
}

/// SHA-256 of arbitrary bytes, used for report digests and key fingerprints.
pub fn digest_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> LoomResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o600);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> LoomResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::accept::CaseStatus;
    use loom_core::ids::{CaseId, RunId};

    fn result() -> CaseResult {
        CaseResult {
            run_id: RunId::from("run-1"),
            case_id: CaseId::from("case-1"),
            requirement_ids: vec!["FR-60".into()],
            status: CaseStatus::Pass,
            duration_ms: 12,
            exit_code: Some(0),
            evidence: vec!["run: true".into()],
            commit_ref: "deadbeef".into(),
            session_id: None,
            signature: String::new(),
        }
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let signer = ReportSigner::from_secret_hex(&"11".repeat(32)).unwrap();
        let verifier = ReportVerifier::from_secret_hex(&"11".repeat(32)).unwrap();
        let mut r = result();
        signer.sign_result(&mut r);
        assert!(verifier.verify_result(&r).is_ok());
        assert_eq!(signer.key_id, verifier.key_id);
    }

    #[test]
    fn editing_any_signed_field_fails_verification() {
        let signer = ReportSigner::from_secret_hex(&"22".repeat(32)).unwrap();
        let verifier = ReportVerifier::from_secret_hex(&"22".repeat(32)).unwrap();
        let mut r = result();
        signer.sign_result(&mut r);
        r.status = CaseStatus::Fail;
        assert!(verifier.verify_result(&r).unwrap_err().contains("签名"));
    }

    #[test]
    fn another_key_cannot_verify() {
        let signer = ReportSigner::from_secret_hex(&"33".repeat(32)).unwrap();
        let verifier = ReportVerifier::from_secret_hex(&"44".repeat(32)).unwrap();
        let mut r = result();
        signer.sign_result(&mut r);
        assert!(verifier.verify_result(&r).is_err());
    }

    #[test]
    fn missing_signature_is_an_error_not_a_pass() {
        let verifier = ReportVerifier::from_secret_hex(&"55".repeat(32)).unwrap();
        assert!(verifier.verify_result(&result()).is_err());
    }

    #[test]
    fn key_file_is_created_once_and_reused() {
        let d = tempfile::tempdir().unwrap();
        let a = ReportSigner::load_or_create(d.path()).unwrap();
        let b = ReportSigner::load_or_create(d.path()).unwrap();
        assert_eq!(a.key_id, b.key_id);
        assert!(key_path(d.path()).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(key_path(d.path())).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o600);
        }
    }

    #[test]
    fn empty_secret_is_rejected() {
        let err = match ReportSigner::from_secret_hex("xy") {
            Ok(_) => panic!("非法私钥不应被接受"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("验收签名密钥"));
    }
}
