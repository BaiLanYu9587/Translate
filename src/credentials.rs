#[cfg(not(windows))]
pub(crate) fn read(_name: &str) -> anyhow::Result<Option<String>> {
    Ok(None)
}

#[cfg(windows)]
mod windows {
    use anyhow::{Context, Result, ensure};
    use std::{io, mem::zeroed, ptr::null_mut, slice};
    use windows_sys::Win32::{Foundation::ERROR_NOT_FOUND, Security::Credentials::*};

    fn target(name: &str) -> Vec<u16> {
        "SpaceTranslate/"
            .encode_utf16()
            .chain(name.encode_utf16())
            .chain([0])
            .collect()
    }

    fn missing(err: &io::Error) -> bool {
        err.raw_os_error() == Some(ERROR_NOT_FOUND as i32)
    }

    pub(crate) fn read(name: &str) -> Result<Option<String>> {
        let name = target(name);
        let mut address = null_mut();
        // CredReadW owns the allocation until CredFree, including the blob pointer.
        unsafe {
            if CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut address) == 0 {
                let err = io::Error::last_os_error();
                return if missing(&err) {
                    app_log!(trace, "Windows 凭据管理器没有对应记录。");
                    Ok(None)
                } else {
                    app_log!(
                        warn,
                        "Windows 凭据读取失败，系统错误码 {:?}。",
                        err.raw_os_error()
                    );
                    Err(err).context("读取 Windows 凭据失败")
                };
            }
            let cred = &*address;
            let key = if cred.CredentialBlobSize == 0 {
                Ok(None)
            } else {
                std::str::from_utf8(slice::from_raw_parts(
                    cred.CredentialBlob,
                    cred.CredentialBlobSize as usize,
                ))
                .map(|key| Some(key.to_owned()))
            };
            CredFree(address.cast());
            app_log!(
                debug,
                "Windows 凭据读取结果：{}",
                match &key {
                    Ok(Some(_)) => "已找到",
                    Ok(None) => "为空",
                    Err(_) => "编码无效",
                }
            );
            key.context("凭据不是 UTF-8 文本，请重新设置 API 密钥")
        }
    }

    pub(crate) fn set(name: &str) -> Result<()> {
        let key =
            rpassword::prompt_password("API 密钥（输入不回显）：").context("无法从终端读取密钥")?;
        let key = key.trim();
        ensure!(
            !key.is_empty()
                && key.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize
                && key.bytes().all(|b| b.is_ascii_graphic()),
            "API 密钥须为非空 ASCII 文本且不能含空格"
        );
        let mut name = target(name);
        // CredWriteW copies both buffers before it returns.
        unsafe {
            let cred = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: name.as_mut_ptr(),
                CredentialBlobSize: key.len() as u32,
                CredentialBlob: key.as_ptr().cast_mut(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                ..zeroed()
            };
            if CredWriteW(&cred, 0) == 0 {
                let error = io::Error::last_os_error();
                app_log!(
                    error,
                    "Windows 凭据写入失败，系统错误码 {:?}。",
                    error.raw_os_error()
                );
                return Err(error).context("写入 Windows 凭据失败");
            }
        }
        Ok(())
    }

    pub(crate) fn remove(name: &str) -> Result<bool> {
        let name = target(name);
        // The target is a NUL-terminated UTF-16 string.
        if unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if missing(&err) {
            Ok(false)
        } else {
            app_log!(
                error,
                "Windows 凭据删除失败，系统错误码 {:?}。",
                err.raw_os_error()
            );
            Err(err).context("删除 Windows 凭据失败")
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::{read, remove, set};
