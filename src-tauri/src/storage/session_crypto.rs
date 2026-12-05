use thiserror::Error;

#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{LocalFree, HLOCAL};
#[cfg(target_os = "windows")]
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
#[cfg(target_os = "windows")]
use zeroize::Zeroize;

#[cfg(target_os = "windows")]
struct DpapiBlobGuard {
    blob: CRYPT_INTEGER_BLOB,
    zeroize_on_drop: bool,
}

#[cfg(target_os = "windows")]
impl DpapiBlobGuard {
    fn new(zeroize_on_drop: bool) -> Self {
        Self {
            blob: CRYPT_INTEGER_BLOB::default(),
            zeroize_on_drop,
        }
    }

    fn as_slice(&self) -> &[u8] {
        if self.blob.pbData.is_null() || self.blob.cbData == 0 {
            &[]
        } else {
            // SAFETY: DPAPIが割り当てた有効なcbDataバイト領域を参照する。
            unsafe { std::slice::from_raw_parts(self.blob.pbData, self.blob.cbData as usize) }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for DpapiBlobGuard {
    fn drop(&mut self) {
        if !self.blob.pbData.is_null() {
            if self.zeroize_on_drop && self.blob.cbData > 0 {
                // SAFETY: 解放前にDPAPIが割り当てた復号後平文バッファをゼロ消去する。
                unsafe {
                    let slice =
                        std::slice::from_raw_parts_mut(self.blob.pbData, self.blob.cbData as usize);
                    slice.zeroize();
                }
            }
            // SAFETY: DPAPIが割り当てたメモリをLocalFreeで確実に解放する。
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.blob.pbData as _)));
            }
            self.blob.pbData = std::ptr::null_mut();
            self.blob.cbData = 0;
        }
    }
}

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("ログイン状態の暗号化に失敗しました")]
    EncryptionFailed,
    #[error("保存済みのログイン状態を復号できませんでした（別のWindowsユーザーやPCで保存された可能性があります）")]
    DecryptionFailed,
    #[error("保存済みのログイン状態の形式が正しくありません")]
    InvalidFormat,
    #[cfg(target_os = "windows")]
    #[error("Windowsの暗号化機能でエラーが発生しました: {0}")]
    WindowsError(#[from] windows::core::Error),
    #[cfg(not(target_os = "windows"))]
    #[error("この環境ではログイン状態を暗号化できません")]
    PlatformNotSupported,
}

pub struct SessionCrypto;

impl Default for SessionCrypto {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionCrypto {
    pub fn new() -> Self {
        Self
    }

    pub fn encrypt(&self, _plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = _plaintext;
            Err(CryptoError::PlatformNotSupported)
        }

        #[cfg(target_os = "windows")]
        {
            let plaintext = _plaintext;
            if plaintext.is_empty() {
                return Ok(Vec::new());
            }

            let cb_data = u32::try_from(plaintext.len()).map_err(|_| CryptoError::InvalidFormat)?;
            let data_blob_in = CRYPT_INTEGER_BLOB {
                cbData: cb_data,
                pbData: plaintext.as_ptr() as *mut u8,
            };

            let mut out_guard = DpapiBlobGuard::new(false);

            // SAFETY: CryptProtectDataはWindows DPAPIの標準API。
            // 出力バッファはDpapiBlobGuardにより全経路でLocalFreeされる。
            // 既存セッションとの復号互換性維持のためoptional entropyは使用しない。
            unsafe {
                let result = CryptProtectData(
                    &data_blob_in,
                    None,
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out_guard.blob,
                );
                if result.is_err() || out_guard.blob.pbData.is_null() {
                    return Err(CryptoError::EncryptionFailed);
                }
            }

            Ok(out_guard.as_slice().to_vec())
        }
    }

    pub fn decrypt(&self, _ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = _ciphertext;
            Err(CryptoError::PlatformNotSupported)
        }

        #[cfg(target_os = "windows")]
        {
            let ciphertext = _ciphertext;
            if ciphertext.is_empty() {
                return Ok(Vec::new());
            }

            let cb_data =
                u32::try_from(ciphertext.len()).map_err(|_| CryptoError::InvalidFormat)?;
            let data_blob_in = CRYPT_INTEGER_BLOB {
                cbData: cb_data,
                pbData: ciphertext.as_ptr() as *mut u8,
            };

            let mut out_guard = DpapiBlobGuard::new(true);

            // SAFETY: CryptUnprotectDataはWindows DPAPIの標準API。
            // 出力平文バッファはDpapiBlobGuardによりzeroize後にLocalFreeされる。
            // 既存セッションとの互換性維持のためoptional entropyは使用しない。
            unsafe {
                let result = CryptUnprotectData(
                    &data_blob_in,
                    None,
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out_guard.blob,
                );
                if result.is_err() || out_guard.blob.pbData.is_null() {
                    return Err(CryptoError::DecryptionFailed);
                }
            }

            Ok(out_guard.as_slice().to_vec())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "windows")]
    fn test_empty_data() {
        let crypto = SessionCrypto::new();
        let encrypted = crypto.encrypt(b"").unwrap();
        let decrypted = crypto.decrypt(&encrypted).unwrap();
        assert!(decrypted.is_empty());
    }

    // test_empty_data_non_windows は test_platform_not_supported と重複するため削除。

    #[test]
    #[cfg(target_os = "windows")]
    fn test_round_trip() {
        let crypto = SessionCrypto::new();
        let plaintext = b"Hello, VRChat!";

        let encrypted = crypto.encrypt(plaintext).unwrap();
        assert!(!encrypted.is_empty());
        assert_ne!(encrypted, plaintext.to_vec());

        let decrypted = crypto.decrypt(&encrypted).unwrap();
        assert_eq!(decrypted, plaintext.to_vec());
    }

    // test_unicode_data は通常 round-trip と別経路を通らないため削除。APIはbyte slice。

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn test_platform_not_supported() {
        let crypto = SessionCrypto::new();
        let result = crypto.encrypt(b"test");
        assert!(matches!(result, Err(CryptoError::PlatformNotSupported)));
    }
}
