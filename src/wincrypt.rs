//! Hashing, random numbers, signature checks and encryption at rest, all done by Windows itself.
use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::*;
use windows::core::PCWSTR;

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    let rc = unsafe { BCryptGenRandom(None, &mut b, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    assert!(rc.is_ok(), "Windows gave no random numbers");
    b
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    let rc = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) };
    assert!(rc.is_ok(), "SHA-256 failed");
    out
}

/// Whether `sig` is an RS256 signature of `data` by the owner of the public key (modulus, exponent).
pub fn rs256(modulus: &[u8], exponent: &[u8], data: &[u8], sig: &[u8]) -> bool {
    if modulus.len() < 256 || exponent.is_empty() || exponent.len() > 8 {
        return false;
    }
    let mut blob = vec![];
    for n in [BCRYPT_RSAPUBLIC_MAGIC.0, modulus.len() as u32 * 8, exponent.len() as u32, modulus.len() as u32, 0, 0] {
        blob.extend(n.to_le_bytes());
    }
    blob.extend_from_slice(exponent);
    blob.extend_from_slice(modulus);
    let pad = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM };
    let mut key = BCRYPT_KEY_HANDLE::default();
    unsafe {
        if BCryptImportKeyPair(BCRYPT_RSA_ALG_HANDLE, None, BCRYPT_RSAPUBLIC_BLOB, &mut key, &blob, 0).is_err() {
            return false;
        }
        let ok = BCryptVerifySignature(key, Some((&raw const pad).cast()), &sha256(data), sig, BCRYPT_PAD_PKCS1).is_ok();
        let _ = BCryptDestroyKey(key);
        ok
    }
}

/// Encrypt so that only this Windows user on this machine can read it.
pub fn seal(plain: &[u8]) -> Result<Vec<u8>> {
    dpapi(plain, |i, o| unsafe { CryptProtectData(i, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, o) }).context("加密失败")
}

pub fn unseal(sealed: &[u8]) -> Result<Vec<u8>> {
    dpapi(sealed, |i, o| unsafe { CryptUnprotectData(i, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, o) }).context("解密失败")
}

fn dpapi(data: &[u8], f: impl Fn(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> windows::core::Result<()>) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr().cast_mut() };
    let mut out = CRYPT_INTEGER_BLOB::default();
    f(&input, &mut out)?;
    if out.pbData.is_null() {
        bail!("结果为空");
    }
    unsafe {
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        std::ptr::write_bytes(out.pbData, 0, out.cbData as usize);
        LocalFree(Some(HLOCAL(out.pbData.cast())));
        Ok(v)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn known_hash_and_random_numbers_differ() {
        let hex: String = sha256(b"abc").iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_ne!(random::<16>(), random::<16>());
    }

    #[test]
    fn what_is_sealed_can_be_read_again_but_not_in_the_file() {
        let s = seal(b"a secret token").unwrap();
        assert!(!s.windows(6).any(|w| w == b"secret"));
        assert_eq!(unseal(&s).unwrap(), b"a secret token");
        let mut broken = s.clone();
        let n = broken.len();
        broken[n / 2] ^= 1;
        assert!(unseal(&broken).is_err());
    }
}
