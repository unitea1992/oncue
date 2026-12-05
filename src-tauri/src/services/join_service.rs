use crate::domain::models::AppError;
#[cfg(target_os = "windows")]
use std::ffi::OsString;
#[cfg(target_os = "windows")]
use std::os::windows::ffi::OsStringExt;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "windows")]
use std::path::PathBuf;
#[cfg(target_os = "windows")]
use std::process::Command;
#[cfg(target_os = "windows")]
use windows::core::{w, PCWSTR};
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
#[cfg(target_os = "windows")]
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
#[cfg(target_os = "windows")]
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ,
};
#[cfg(target_os = "windows")]
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[cfg(target_os = "windows")]
struct RegKeyGuard(HKEY);

#[cfg(target_os = "windows")]
impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        // SAFETY: RegOpenKeyExW で取得した有効な HKEY を閉じる。
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

#[cfg(target_os = "windows")]
struct HandleGuard(HANDLE);

#[cfg(target_os = "windows")]
impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: CreateToolhelp32Snapshot で取得した有効な HANDLE を閉じる。
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(target_os = "windows")]
fn resolve_system_rundll32() -> Result<PathBuf, AppError> {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: GetSystemDirectoryW は buf 長上限内に System32 パスを書き込む。
        let len = unsafe { GetSystemDirectoryW(Some(buf.as_mut_slice())) } as usize;
        if len == 0 {
            return Err(AppError::Operation(
                "システムディレクトリの取得に失敗しました".to_string(),
            ));
        }
        if len < buf.len() {
            let dir = OsString::from_wide(&buf[..len]);
            return Ok(PathBuf::from(dir).join("rundll32.exe"));
        }
        buf.resize(len + 1, 0);
    }
}

pub struct JoinService;

impl Default for JoinService {
    fn default() -> Self {
        Self::new()
    }
}

impl JoinService {
    pub fn new() -> Self {
        Self
    }

    /// vrchat:// 起動リンクを組み立てる。余計なプロセスを招かないよう
    /// URLハンドラへ直接渡す形式に固定する。
    /// 起動リンクへ埋め込むlocationの検査。`wrld_...:...` 形式で、
    /// `&` `?` `#` や空白など起動リンクの引数を増やせる文字を含まないものだけ許可する。
    pub fn is_launchable_location(location: &str) -> bool {
        location.starts_with("wrld_")
            && location.contains(':')
            && location
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-:~().".contains(c))
    }

    pub fn build_launch_url(location: &str) -> String {
        format!("vrchat://launch?ref=vrchat.com&id={}&attach=1", location)
    }

    pub async fn dispatch_launch_protocol(&self, location: &str) -> Result<(), AppError> {
        #[cfg(not(target_os = "windows"))]
        let _ = location;

        #[cfg(target_os = "windows")]
        let url = Self::build_launch_url(location);

        #[cfg(target_os = "windows")]
        {
            let rundll32 = resolve_system_rundll32()?;
            let result = Command::new(rundll32)
                .args(["url.dll,FileProtocolHandler", &url])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();

            match result {
                Ok(_) => Ok(()),
                Err(e) => Err(AppError::Operation(format!(
                    "VRChatを起動できませんでした: {}",
                    e
                ))),
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            Err(AppError::Operation(
                "VRChatの起動はWindowsでのみ対応しています".to_string(),
            ))
        }
    }

    /// 起動前の確認を共通化した起動要求の送出処理。手動テストと監視で同一判定にする。
    /// プロトコル未登録は即エラー（`LaunchFailed` へ変換される）。
    pub async fn dispatch_launch_checked(&self, location: &str) -> Result<(), AppError> {
        if !Self::is_launchable_location(location) {
            return Err(AppError::InvalidInput(
                "起動先のインスタンス指定が想定外の形式のため、起動を中止しました。".to_string(),
            ));
        }
        if !Self::check_protocol_handler() {
            return Err(AppError::Operation(
                "VRChatの起動プロトコル(vrchat://)が登録されていません。VRChatをインストールし、vrchat://リンクが開ける状態にしてください。"
                    .to_string(),
            ));
        }
        self.dispatch_launch_protocol(location).await
    }

    pub fn check_protocol_handler() -> bool {
        #[cfg(target_os = "windows")]
        {
            let mut hkey = HKEY::default();
            // SAFETY: HKEY_CLASSES_ROOT\vrchat を読み取り専用で開き、RegKeyGuard で確実に閉じる。
            let open_err = unsafe {
                RegOpenKeyExW(HKEY_CLASSES_ROOT, w!("vrchat"), None, KEY_READ, &mut hkey)
            };
            if open_err != ERROR_SUCCESS {
                return false;
            }
            let _guard = RegKeyGuard(hkey);

            let mut data_len: u32 = 0;
            // SAFETY: 既定値（lpValueName=NULL）の存在のみ照会する。
            let query_err = unsafe {
                RegQueryValueExW(
                    hkey,
                    PCWSTR::null(),
                    None,
                    None,
                    None,
                    Some(std::ptr::from_mut(&mut data_len)),
                )
            };
            query_err == ERROR_SUCCESS
        }

        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    pub fn check_vrchat_process() -> bool {
        #[cfg(target_os = "windows")]
        {
            // SAFETY: プロセス一覧スナップショットを作成し、HandleGuard で確実に閉じる。
            let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
                return false;
            };
            let _guard = HandleGuard(snapshot);

            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };

            // SAFETY: dwSize を初期化した PROCESSENTRY32W で先頭プロセスを取得する。
            if unsafe { Process32FirstW(snapshot, &mut entry) }.is_err() {
                return false;
            }

            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if name.eq_ignore_ascii_case("VRChat.exe") {
                    return true;
                }
                // SAFETY: 同一スナップショットから次プロセスを列挙する。
                if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                    break;
                }
            }

            false
        }

        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn launchable_location_accepts_vrchat_format_only() {
        assert!(JoinService::is_launchable_location(
            "wrld_4432ea9b-729c-46e3-8eaf-846aa0a37fdd:12345~group(grp_12345678-1234-1234-1234-123456789012)~groupAccessType(public)~region(jp)"
        ));
        for bad in [
            "",
            "12345~region(jp)",
            "wrld_x:1&attach=0",
            "wrld_x:1?x=1",
            "wrld_x:1#f",
            "wrld_x:1 2",
            "wrld_x:1%26",
        ] {
            assert!(!JoinService::is_launchable_location(bad), "{bad}");
        }
    }

    use super::*;

    #[test]
    fn test_build_launch_url_format() {
        assert_eq!(
            JoinService::build_launch_url("wrld_abc:12345~group(grp_test)"),
            "vrchat://launch?ref=vrchat.com&id=wrld_abc:12345~group(grp_test)&attach=1"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn system_rundll32_resolves_to_existing_absolute_path() {
        let path = resolve_system_rundll32().expect("resolve rundll32");
        assert!(path.is_absolute());
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("rundll32.exe")
        );
        assert!(path.exists());
    }
}
