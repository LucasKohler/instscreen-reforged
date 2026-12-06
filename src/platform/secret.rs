//! Local secret protection for values stored on disk (the server room token).

/// Encrypts `data` for the current user. Windows: DPAPI (key bound to the Windows account).
///
/// Linux (Wave 0): identity transform. The caller stores the result in a file created with
/// mode 0600 inside the config directory, so only the owning user can read it. Wave 1 upgrades
/// this to the Secret Service (libsecret / KWallet) so the token never touches the disk in clear.
pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
    imp(data, true)
}

/// Inverse of [`protect`].
pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    imp(data, false)
}

#[cfg(target_os = "linux")]
fn imp(data: &[u8], _protect: bool) -> Option<Vec<u8>> {
    Some(data.to_vec())
}

#[cfg(windows)]
fn imp(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let r = if protect {
            CryptProtectData(&input, None, None, None, None, 0, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, 0, &mut out)
        };
        r.ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn protect_roundtrip() {
        let p = super::protect(b"segredo").unwrap();
        assert_eq!(super::unprotect(&p).unwrap(), b"segredo");
    }
}
