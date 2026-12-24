use super::{Check, Focus};
use windows::core::BSTR;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsWindowUnicode, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT, SendMessageTimeoutW,
    WM_GETTEXT, WM_GETTEXTLENGTH,
};

const EM_GETSEL: u32 = 0x00b0;
const EM_SETSEL: u32 = 0x00b1;
const EM_REPLACESEL: u32 = 0x00c2;
const EM_GETLIMITTEXT: u32 = 0x00d5;

fn message(focus: Focus, msg: u32, wparam: usize, lparam: isize) -> Check<usize> {
    let mut result = 0;
    if unsafe {
        SendMessageTimeoutW(
            focus.focused as _,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
            150,
            &mut result,
        )
    } == 0
    {
        return Err("原生编辑框未响应，未重试写入");
    }
    Ok(result)
}

// If the clipboard event has not been dispatched yet, the first physical space
// is the last opportunity to prove a native full selection. Never wait for COM
// in the hook or infer the original text from the clipboard owner alone.
pub(super) fn before_space(focus: Focus, version: u32) -> Option<super::selection::Snapshot> {
    let hwnd = focus.focused as _;
    if unsafe { IsWindowUnicode(hwnd) } == 0 {
        return None;
    }
    let quick = |msg, wparam, lparam| {
        let mut result = 0usize;
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                msg,
                wparam,
                lparam,
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                5,
                &mut result,
            )
        };
        (ok != 0).then_some(result)
    };
    // Most first spaces do not replace a full selection. Reject them before
    // asking the editor for its length or transferring any text.
    let selected = quick(EM_GETSEL, 0, 0)?;
    if selected as u32 == u32::MAX || selected & 0xffff != 0 {
        return None;
    }
    let end = (selected >> 16) & 0xffff;
    if end == 0 || !super::clipboard::owns_version(hwnd, version) {
        return None;
    }
    let len = quick(WM_GETTEXTLENGTH, 0, 0)?;
    if len > 40_000 || end != len {
        return None;
    }
    let mut units = vec![0u16; len + 1];
    if quick(WM_GETTEXT, units.len(), units.as_mut_ptr() as isize)? != len
        || quick(EM_GETSEL, 0, 0)? != selected
        || !super::clipboard::owns_version(hwnd, version)
        || Focus::capture() != Some(focus)
    {
        return None;
    }
    super::selection::Snapshot::full(&units[..len])
}

// False means the native route was unsuitable *before* any mutation. A failed
// message is not permission to try a second writer against an indeterminate value.
pub(super) fn replace(
    focus: Focus,
    old: &BSTR,
    new: &BSTR,
    confirm: impl Fn() -> Check<()>,
) -> Check<bool> {
    if old.len() >= u16::MAX as usize || unsafe { IsWindowUnicode(focus.focused as _) } == 0 {
        return Ok(false);
    }
    let result = (|| {
        if new.len() > message(focus, EM_GETLIMITTEXT, 0, 0)? {
            return Err("译文超过原生编辑框的文本上限");
        }
        let (start, end, inserted) = changed_span(old, new);
        let replacement = BSTR::from_wide(inserted);
        let empty = [0u16];
        let ptr = if replacement.is_empty() {
            empty.as_ptr()
        } else {
            replacement.as_ptr()
        };
        confirm()?;
        message(focus, EM_SETSEL, start, end as isize)?;
        confirm()?;
        if message(focus, EM_GETSEL, 0, 0)? != (start | (end << 16)) {
            return Err("原生编辑框选区已改变");
        }
        // Recheck immediately before the non-atomic replace to close the normal
        // input-event window; the target still has no atomic multi-message API.
        confirm()?;
        // System edit messages (below WM_USER) marshal this NUL-terminated string.
        message(focus, EM_REPLACESEL, 1, ptr as isize)?;
        Ok(true)
    })();
    match &result {
        Ok(true) => app_log!(
            trace,
            "原生差量写入已发送：选区二次授权及位置核实通过，保留控件撤销记录"
        ),
        Err(reason) => app_log!(debug, "原生差量写入中止且不重试：原因={reason}"),
        _ => {}
    }
    result
}

fn changed_span<'a>(old: &[u16], new: &'a [u16]) -> (usize, usize, &'a [u16]) {
    let mut start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if matches!(old.get(start), Some(0xdc00..=0xdfff)) {
        start = start.saturating_sub(1);
    }
    let mut suffix = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if matches!(old.get(old.len() - suffix), Some(0xdc00..=0xdfff)) {
        suffix = suffix.saturating_sub(1);
    }
    (start, old.len() - suffix, &new[start..new.len() - suffix])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edits_never_split_a_utf16_pair() {
        let old = BSTR::from("前😀后");
        let new = BSTR::from("前😁后");
        let (start, end, text) = changed_span(&old, &new);
        assert_eq!((start, end), (1, 3));
        assert_eq!(String::from_utf16(text).unwrap(), "😁");
        assert_eq!(changed_span(&old, &[]), (0, 4, &[][..]));
        assert_eq!(changed_span(&[], &new), (0, 0, &new[..]));
    }
}
