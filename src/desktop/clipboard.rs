use std::{
    io,
    mem::size_of,
    ptr::{null_mut, write},
    slice, thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, GetLastError, GlobalFree, HGLOBAL, HWND, SetLastError},
    System::{DataExchange::*, Memory::*},
    UI::WindowsAndMessaging::{
        IsWindow, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT, SendMessageTimeoutW, WM_NULL,
    },
};

use super::Stop;

// CF_UNICODETEXT is a standard clipboard format, not an application-registered ID.
const UNICODE_TEXT: u32 = 13;
const MAX_UNITS: usize = 1024 * 1024;
const BUSY_LIMIT: Duration = Duration::from_secs(2);
const BUSY_RETRY: Duration = Duration::from_millis(20);
const OWNER_PROBE_MS: u32 = 250;

struct Clipboard;
impl Clipboard {
    fn open(owner: HWND, expected: u32, still_safe: &impl Fn() -> bool) -> Result<Option<Self>> {
        let mut deadline = None;
        while still_safe() && sequence() == expected {
            ensure!(
                !deadline.is_some_and(|end| Instant::now() >= end),
                "剪贴板持续被占用，已取消本次翻译；释放后可重新触发"
            );
            if unsafe { IsWindow(owner) } == 0 {
                break;
            }
            unsafe {
                SetLastError(0);
                if OpenClipboard(owner) != 0 {
                    return Ok(Some(Self));
                }
                let error = GetLastError();
                if error != ERROR_ACCESS_DENIED {
                    return Err(io::Error::from_raw_os_error(error as i32))
                        .context("无法打开剪贴板");
                }
            }
            let deadline = *deadline.get_or_insert_with(|| {
                app_log!(
                    debug,
                    "剪贴板暂被占用，最多等待 2 秒；若重新复制则取消当前操作。"
                );
                let deadline = Instant::now() + BUSY_LIMIT;
                #[cfg(test)]
                super::e2e::checkpoint(super::e2e::Checkpoint::ClipboardBusy);
                deadline
            });
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Only the worker waits, without holding the clipboard lock.
            thread::sleep(BUSY_RETRY.min(remaining));
        }
        Ok(None)
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

struct Memory(HGLOBAL);
impl Memory {
    fn set(&mut self) -> bool {
        if unsafe { SetClipboardData(UNICODE_TEXT, self.0) }.is_null() {
            return false;
        }
        self.0 = null_mut(); // Windows took ownership.
        true
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                GlobalFree(self.0);
            }
        }
    }
}

pub(super) struct CopyListener(HWND);

impl CopyListener {
    pub fn attach(hwnd: HWND) -> Option<Self> {
        if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
            app_log!(warn, "无法监听复制事件，无法确认选区时不会自动恢复原文。");
            return None;
        }
        Some(Self(hwnd))
    }

    pub fn text_copy_from(&self, process: Option<u32>) -> Option<bool> {
        unsafe {
            let owner = GetClipboardOwner();
            if owner == self.0 || IsClipboardFormatAvailable(UNICODE_TEXT) == 0 {
                return None;
            }
            let mut pid = 0;
            let known_owner = !owner.is_null()
                && windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                    owner, &mut pid,
                ) != 0;
            Some(known_owner && process == Some(pid))
        }
    }
}

impl Drop for CopyListener {
    fn drop(&mut self) {
        unsafe {
            RemoveClipboardFormatListener(self.0);
        }
    }
}

pub(super) fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub(super) fn owns_version(owner: HWND, version: u32) -> bool {
    unsafe { GetClipboardOwner() == owner && GetClipboardSequenceNumber() == version }
}

pub(super) fn read(
    owner: HWND,
    expected_version: u32,
    still_safe: impl Fn() -> bool,
) -> Result<Option<(String, u32)>> {
    let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
    let mut stage = "打开剪贴板";
    let result = (|| {
        let Some(_clipboard) = Clipboard::open(owner, expected_version, &still_safe)? else {
            return Ok(None);
        };
        if !still_safe() {
            return Ok(None);
        }
        stage = "检查复制版本";
        read_version(expected_version, sequence, || read_text(&mut stage))
    })();
    // The clipboard guard must be gone before diagnostics can enqueue anything.
    match &result {
        Ok(Some((text, _))) => app_log!(
            debug,
            "剪贴板读取完成：字节数={}，耗时={} ms",
            text.len(),
            started.map_or(0, |s| s.elapsed().as_millis())
        ),
        Ok(None) => app_log!(
            debug,
            "剪贴板读取取消：版本、安全条件或所有者已变化，耗时={} ms",
            started.map_or(0, |s| s.elapsed().as_millis())
        ),
        Err(_) => app_log!(
            debug,
            "剪贴板读取失败：阶段={stage}，耗时={} ms",
            started.map_or(0, |s| s.elapsed().as_millis())
        ),
    }
    result
}

fn read_version(
    expected_version: u32,
    sequence: impl Fn() -> u32,
    read_text: impl FnOnce() -> Result<String>,
) -> Result<Option<(String, u32)>> {
    // Validate under the clipboard lock, before delayed rendering can change the version.
    if sequence() != expected_version {
        return Ok(None);
    }
    let text = read_text()?;
    Ok(Some((text, sequence())))
}

fn read_text(stage: &mut &'static str) -> Result<String> {
    // Clipboard handles are borrowed until CloseClipboard; they must never be freed here.
    *stage = "取得 Unicode 纯文本句柄";
    let memory = unsafe { GetClipboardData(UNICODE_TEXT) };
    ensure!(!memory.is_null(), "请先复制需要翻译的文本");
    *stage = "校验文本内存大小及对齐";
    let bytes = unsafe { GlobalSize(memory) };
    ensure!(
        bytes >= size_of::<u16>() && bytes <= MAX_UNITS * size_of::<u16>() && bytes % 2 == 0,
        "剪贴板文本过长或格式不正确（上限为 100 万个 UTF-16 代码单元）"
    );
    *stage = "锁定文本内存";
    let pointer = unsafe { GlobalLock(memory) }.cast::<u16>();
    ensure!(!pointer.is_null(), "无法读取剪贴板文本");
    // GlobalSize bounds the slice, GlobalLock pins it, and conversion finishes before unlock.
    *stage = "校验 Unicode、结束标记及非空文本";
    let result = decode(unsafe { slice::from_raw_parts(pointer, bytes / 2) });
    unsafe {
        GlobalUnlock(memory);
    }
    result
}

fn decode(units: &[u16]) -> Result<String> {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .ok_or_else(|| anyhow::anyhow!("剪贴板文本缺少结束标记"))?;
    let text = String::from_utf16(&units[..end])
        .map_err(|_| anyhow::anyhow!("剪贴板包含无效的 Unicode 文本"))?;
    ensure!(!text.trim().is_empty(), "剪贴板没有可翻译的文本");
    Ok(text)
}

fn allocate(text: &str) -> Result<Memory> {
    ensure!(!text.trim().is_empty(), "翻译结果为空，未修改输入");
    ensure!(!text.contains('\0'), "翻译结果包含无效的空字符，未修改输入");
    let units = text.encode_utf16().count();
    ensure!(units < MAX_UNITS, "翻译结果过长，未修改输入");
    let memory = Memory(unsafe { GlobalAlloc(GMEM_MOVEABLE, (units + 1) * size_of::<u16>()) });
    ensure!(!memory.0.is_null(), "无法为剪贴板分配内存");
    let pointer = unsafe { GlobalLock(memory.0) }.cast::<u16>();
    ensure!(!pointer.is_null(), "无法写入剪贴板内存");
    // The exact UTF-16 length was counted above; no intermediate allocation is needed.
    unsafe {
        for (index, unit) in text.encode_utf16().enumerate() {
            write(pointer.add(index), unit);
        }
        write(pointer.add(units), 0);
        GlobalUnlock(memory.0);
    }
    Ok(memory)
}

fn owner_responsive() -> bool {
    unsafe {
        let owner = GetClipboardOwner();
        // Probe without triggering cleanup in the old owner. This cannot guarantee that
        // its later WM_DESTROYCLIPBOARD handler will also return promptly.
        owner.is_null()
            || SendMessageTimeoutW(
                owner,
                WM_NULL,
                0,
                0,
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                OWNER_PROBE_MS,
                null_mut(),
            ) != 0
    }
}

pub(super) fn publish(
    owner: HWND,
    text: &str,
    original: Option<&str>,
    original_sequence: u32,
    stop: &Stop,
) -> Result<Option<u32>> {
    let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
    let mut stage = "准备译文内存";
    let mut restore_attempted = false;
    let mut restored = false;
    let result = (|| {
        let mut memory = allocate(text)?;
        stage = "准备原文备份";
        let mut backup = original.map(allocate).transpose()?;
        stage = "打开剪贴板";
        let Some(open_clipboard) =
            Clipboard::open(owner, original_sequence, &|| !stop.is_requested())?
        else {
            return Ok(None);
        };
        // Opening first prevents another clipboard owner from changing it between this check and set.
        if sequence() != original_sequence || stop.is_requested() {
            return Ok(None);
        }
        stage = "检查旧剪贴板所有者响应";
        ensure!(
            owner_responsive(),
            "旧剪贴板所有者无响应，已保留原文，未修改输入框"
        );
        if sequence() != original_sequence {
            return Ok(None);
        }
        let Some(_commit) = stop.begin_clipboard_commit() else {
            return Ok(None);
        };
        let clipboard = open_clipboard; // Close on every path before releasing the commit guard.
        stage = "清空剪贴板";
        ensure!(
            unsafe { EmptyClipboard() } != 0,
            "无法清空剪贴板，未替换输入"
        );
        #[cfg(test)]
        super::e2e::checkpoint(super::e2e::Checkpoint::AfterEmptyClipboard);
        // EmptyClipboard can call into the old owner; honour cancellation after it returns.
        let safe = !stop.is_requested();
        #[cfg(test)]
        let safe = safe && !super::e2e::fail_next_clipboard_write();
        stage = "发布译文";
        if !safe || !memory.set() {
            restore_attempted = backup.is_some();
            restored = backup.as_mut().is_some_and(Memory::set);
            if restored {
                bail!("未能发布译文，已恢复剪贴板原文（纯文本），未修改输入框");
            }
            bail!("未能发布译文，且无法恢复剪贴板原文；未修改输入框");
        }
        // CloseClipboard can synthesize text formats and advance the sequence itself.
        drop(clipboard);
        Ok(Some(sequence()))
    })();
    // Also release the commit guard on errors before emitting diagnostics.
    match &result {
        Ok(Some(_)) => app_log!(
            debug,
            "剪贴板发布完成：保留纯文本备份={}，耗时={} ms",
            original.is_some(),
            started.map_or(0, |s| s.elapsed().as_millis())
        ),
        Ok(None) => app_log!(
            debug,
            "剪贴板发布取消：版本、安全条件或所有者已变化，耗时={} ms",
            started.map_or(0, |s| s.elapsed().as_millis())
        ),
        Err(_) => app_log!(
            debug,
            "剪贴板发布失败：阶段={stage}，尝试恢复原文={}，纯文本恢复成功={}，耗时={} ms",
            restore_attempted,
            restored,
            started.map_or(0, |s| s.elapsed().as_millis())
        ),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_render_uses_the_version_after_reading() {
        let version = std::cell::Cell::new(41);
        let source = read_version(
            41,
            || version.get(),
            || {
                version.set(42);
                Ok("rendered text".to_owned())
            },
        )
        .unwrap();
        assert_eq!(source, Some(("rendered text".to_owned(), 42)));
    }

    #[test]
    fn newer_copy_is_rejected_before_requesting_its_text() {
        let source = read_version(41, || 42, || panic!("a newer copy must not be read")).unwrap();
        assert_eq!(source, None);
    }

    #[test]
    fn clipboard_decoding_preserves_surrogates_and_stops_at_terminator() {
        let units: Vec<u16> = "中文🦀\r\n\0unused".encode_utf16().collect();
        assert_eq!(decode(&units).unwrap(), "中文🦀\r\n");
    }

    #[test]
    fn malformed_and_empty_clipboards_are_rejected() {
        for units in [
            &[][..],
            &[0][..],
            &[0xd800, 0][..],
            &[65][..],
            &[32, 9, 0][..],
        ] {
            assert!(decode(units).is_err());
        }
    }
}
