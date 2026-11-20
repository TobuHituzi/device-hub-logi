//! Windows 起動時の自動起動 (HKCU の Run キーへ exe を登録する)。
//! 個人用アプリなので管理者権限の要らない HKCU 側だけを触る。

/// 自動起動の登録 ON/OFF。失敗したら理由を返す。
#[cfg(windows)]
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    imp::set_enabled(enabled)
}

#[cfg(not(windows))]
pub fn set_enabled(_enabled: bool) -> Result<(), String> {
    Err("自動起動は Windows でのみ使えます".to_string())
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const VALUE_NAME: &str = "DeviceHub";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn set_enabled(enabled: bool) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let subkey = wide(RUN_KEY);
        let name = wide(VALUE_NAME);
        unsafe {
            let mut hkey: HKEY = std::ptr::null_mut();
            let rc = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            );
            if rc != ERROR_SUCCESS {
                return Err(format!("レジストリを開けませんでした (コード {rc})"));
            }
            let result = if enabled {
                // パスに空白があっても壊れないよう引用符で囲む。
                let value = wide(&format!("\"{}\"", exe.display()));
                let rc = RegSetValueExW(
                    hkey,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    value.as_ptr() as *const u8,
                    (value.len() * 2) as u32,
                );
                if rc == ERROR_SUCCESS {
                    Ok(())
                } else {
                    Err(format!("自動起動の登録に失敗しました (コード {rc})"))
                }
            } else {
                let rc = RegDeleteValueW(hkey, name.as_ptr());
                // 値が無い = 既に無効なので成功扱い。
                if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
                    Ok(())
                } else {
                    Err(format!("自動起動の解除に失敗しました (コード {rc})"))
                }
            };
            let _ = RegCloseKey(hkey);
            result
        }
    }
}
