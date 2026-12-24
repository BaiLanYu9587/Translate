use sha2::{Digest, Sha256};
use std::ops::Range;
use windows::{
    Win32::UI::Accessibility::{
        IUIAutomationElement, IUIAutomationTextPattern, TextPatternRangeEndpoint_End,
        TextPatternRangeEndpoint_Start, UIA_TextPatternId,
    },
    core::BSTR,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT, SendMessageTimeoutW,
};

use super::{Check, Focus};

pub(super) const UNPROVEN: &str = "未采集到可核实的原选区";
pub(super) const CONTEXT_CHANGED: &str = "原选区前后文不一致或输入框出现了其他改动";
pub(super) const SOURCE_CHANGED: &str = "复制的原文与采集到的选中文字不一致";
pub(super) const SPACES_UNCONFIRMED: &str = "原文仍在，但无法确认连续空格是本次触发产生的";
pub(super) const MULTIPLE: &str = "输入框中有多处相同原文，无法确定替换位置";
pub(super) const NO_MATCH: &str = "输入框中未找到待翻译原文，且没有可核实的原选区";
const INVALID_TEXT: &str = "输入框不是有效 Unicode 文本";

/// Compare whitespace as it is presented by clipboard and UIA providers, while
/// retaining the byte offset of every non-whitespace character in the real draft.
fn folded(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut in_space = false;
    text.char_indices().filter_map(move |(offset, ch)| {
        let space = ch.is_whitespace();
        let skip = space && in_space;
        in_space = space;
        (!skip).then_some((offset, if space { ' ' } else { ch }))
    })
}

fn normalized(text: &str) -> String {
    folded(text).map(|(_, ch)| ch).collect()
}

fn normalized_digest(
    text: impl Iterator<Item = Result<char, std::char::DecodeUtf16Error>>,
) -> Option<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 1024];
    let mut used = 0;
    let mut in_space = false;
    for ch in text {
        let ch = ch.ok()?;
        let space = ch.is_whitespace();
        if space && in_space {
            continue;
        }
        in_space = space;
        if used > buffer.len() - 4 {
            hash.update(&buffer[..used]);
            used = 0;
        }
        used += (if space { ' ' } else { ch })
            .encode_utf8(&mut buffer[used..])
            .len();
    }
    hash.update(&buffer[..used]);
    Some(hash.finalize().into())
}

fn source_fingerprint(text: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 1024];
    let mut used = 0;
    for unit in text.encode_utf16() {
        buffer[used..used + 2].copy_from_slice(&unit.to_ne_bytes());
        used += 2;
        if used == buffer.len() {
            hash.update(&buffer);
            used = 0;
        }
    }
    hash.update(&buffer[..used]);
    hash.finalize().into()
}

// For post-write confirmation only. Do not fold spaces or trim either end.
fn lines(text: &[u16]) -> impl Iterator<Item = (usize, u16)> + '_ {
    text.iter()
        .copied()
        .enumerate()
        .filter_map(|(i, ch)| match ch {
            10 if i > 0 && text[i - 1] == 13 => None,
            13 => Some((i, 10)),
            _ => Some((i, ch)),
        })
}

pub(super) fn same_lines(a: &[u16], b: &[u16]) -> bool {
    lines(a).map(|(_, ch)| ch).eq(lines(b).map(|(_, ch)| ch))
}

fn document_units(text: &[u16]) -> impl Iterator<Item = (usize, u16)> + '_ {
    lines(text).map(|(offset, ch)| {
        (
            offset,
            match ch {
                0x2028 | 0x2029 => 10,
                ch if space(ch) => 32,
                _ => ch,
            },
        )
    })
}

fn boundary(text: &[u16], i: usize) -> bool {
    i <= text.len()
        && (i == 0
            || i == text.len()
            || !matches!(
                (text[i - 1], text[i]),
                (13, 10) | (0xd800..=0xdbff, 0xdc00..=0xdfff)
            ))
}

// UIA may format a prefix or selected fragment differently from DocumentRange.
fn document_span(doc: &[u16], prefix: &[u16], selected: &[u16]) -> Option<Range<usize>> {
    let end = prefix.len().checked_add(selected.len())?;
    if doc.starts_with(prefix) && doc.get(prefix.len()..end) == Some(selected) {
        return Some(prefix.len()..end);
    }
    let mut units = document_units(doc).peekable();
    let mut consume = |fragment: &[u16]| {
        for (_, ch) in document_units(fragment) {
            if units.next()?.1 != ch {
                return None;
            }
        }
        Some(units.peek().map_or(doc.len(), |&(offset, _)| offset))
    };
    Some(consume(prefix)?..consume(selected)?)
}

// Compare the entire document. Some providers expose one synthetic final
// paragraph in TextPattern only. Never remove a character from ValuePattern.
fn value_range(doc: &[u16], value: &[u16], span: Range<usize>) -> Option<Range<usize>> {
    if span.start > span.end || !boundary(doc, span.start) || !boundary(doc, span.end) {
        return None;
    }
    if doc == value {
        return Some(span);
    }
    let mut start = None;
    let mut end = None;
    let mut target = document_units(value);
    let mut doc_units = document_units(doc).peekable();
    while let Some((offset, ch)) = doc_units.next() {
        let position = match target.next() {
            Some((position, other)) if ch == other => position,
            None if ch == 10 && doc_units.peek().is_none() => value.len(),
            _ => return None,
        };
        if offset == span.start {
            start = Some(position);
        }
        if offset == span.end {
            end = Some(position);
        }
    }
    if target.next().is_some() {
        return None;
    }
    if span.start == doc.len() {
        start = Some(value.len());
    }
    if span.end == doc.len() {
        end = Some(value.len());
    }
    let mapped = start?..end?;
    (span.is_empty() || !mapped.is_empty()).then_some(mapped)
}

pub(super) fn unique_range(draft: &str, source: &str) -> Check<Range<usize>> {
    let source = source.trim();
    if source.is_empty() {
        return Err(NO_MATCH);
    }
    if !source.contains(char::is_whitespace) {
        let start = draft.find(source).ok_or(NO_MATCH)?;
        if draft.rfind(source) != Some(start) {
            return Err(MULTIPLE);
        }
        return Ok(start..start + source.len());
    }
    // Count all equivalent occurrences, even if one happened to be an exact match.
    let needle = normalized(source);
    let haystack = normalized(draft);
    let start = haystack.find(&needle).ok_or(NO_MATCH)?;
    if haystack.rfind(&needle) != Some(start) {
        return Err(MULTIPLE);
    }
    let mut offsets = folded(draft);
    let first = offsets
        .nth(haystack[..start].chars().count())
        .ok_or(NO_MATCH)?
        .0;
    let end = offsets
        .nth(needle.chars().count() - 1)
        .map_or(draft.len(), |(i, _)| i);
    Ok(first..end)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Location {
    Covered(Range<usize>),
    Retained(Range<usize>),
    UniqueOnly,
}

// The provider can report the value before it reports the selection. The value
// fingerprint alone can prove that e.g. the only change was three appended spaces.
pub(super) struct Snapshot {
    len: usize,
    digest: [u8; 32],
    selection: Option<Selection>,
    caret: Option<usize>,
    allow_cover: bool,
}

// Keep no editor or clipboard text between Copy and the first tap. Offsets are UTF-16 units.
struct Selection {
    prefix: usize,
    suffix: usize,
    selected: [u8; 32],
    normalized: [u8; 32],
    whitespace: Vec<(usize, u16)>,
    surroundings: [u8; 32],
}

fn fingerprint(parts: &[&[u16]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        // u16 has no padding and the borrowed slice stays valid for this synchronous hash.
        hash.update(unsafe {
            std::slice::from_raw_parts(part.as_ptr().cast::<u8>(), std::mem::size_of_val(*part))
        });
    }
    hash.finalize().into()
}

pub(super) fn space(unit: u16) -> bool {
    matches!(unit, 0x20 | 0xa0 | 0x3000)
}

impl Snapshot {
    pub fn draft(value: &[u16]) -> Self {
        // A focus/caret observation can prove an intact draft, not which text
        // was copied from a selection that later vanished.
        Self {
            allow_cover: false,
            ..Self::new(value, None)
        }
    }

    pub fn empty() -> Self {
        Self::new(&[], None)
    }

    pub fn full(value: &[u16]) -> Option<Self> {
        Some(Self::new(
            value,
            Some(Selection::from_range(value, 0..value.len())?),
        ))
    }

    pub fn capture(
        element: &IUIAutomationElement,
        focus: Focus,
        native: bool,
        value: &BSTR,
    ) -> Self {
        if value.is_empty() {
            app_log!(trace, "选区采集：原值为空，仅保存空值快照");
            return Self::empty();
        }
        let selection = Selection::range(element, focus, native, value, false)
            .and_then(|range| Selection::from_range(value, range));
        app_log!(
            trace,
            "选区采集完成：通道={}，原值单元数={}，选区可核实={}",
            if native {
                "原生选区"
            } else {
                "UIA TextPattern"
            },
            value.len(),
            selection.is_some()
        );
        Self::new(value, selection)
    }

    fn new(value: &[u16], selection: Option<Selection>) -> Self {
        Self {
            len: value.len(),
            digest: selection
                .as_ref()
                .filter(|selection| selection.prefix == 0 && selection.suffix == 0)
                .map_or_else(|| fingerprint(&[value]), |selection| selection.selected),
            selection,
            caret: None,
            allow_cover: true,
        }
    }

    pub fn discard_range(&mut self) {
        app_log!(
            trace,
            "选区范围已丢弃：采集期间原值发生变化，保留值指纹供后续核实"
        );
        self.selection = None;
    }

    pub fn record_caret(
        &mut self,
        element: &IUIAutomationElement,
        focus: Focus,
        native: bool,
        value: &BSTR,
    ) {
        if self.selection.is_none() {
            self.caret = Selection::range(element, focus, native, value, true)
                .filter(|range| range.start == range.end && range.end <= value.len())
                .map(|range| range.end);
            app_log!(
                trace,
                "补充光标观察：通道={}，可用={}；光标仅作为提示，不作为恢复依据",
                if native {
                    "原生选区"
                } else {
                    "UIA TextPattern"
                },
                self.caret.is_some()
            );
        }
    }

    // A clipboard CRLF expansion must not become part of the editor's undo
    // version. Accept a converted source only with the full pre-tap fingerprint.
    pub fn fill_original(&self, source: &str) -> BSTR {
        let original = BSTR::from(source);
        if self.len > 0 && original.len() > self.len && source.contains("\r\n") {
            let candidate: Vec<_> = lines(&original).map(|(_, ch)| ch).collect();
            if candidate.len() == self.len && fingerprint(&[&candidate]) == self.digest {
                return BSTR::from_wide(&candidate);
            }
        }
        original
    }

    pub fn exact_source(&self, source: &str) -> bool {
        self.selection
            .as_ref()
            .is_none_or(|s| source_fingerprint(source) == s.selected)
    }

    pub fn reconstruct(&self, current: &[u16], gap: Range<usize>, source: &str) -> Check<BSTR> {
        let mut before = Vec::with_capacity(self.len);
        before.extend_from_slice(&current[..gap.start]);
        if self.exact_source(source) {
            before.extend(source.encode_utf16());
        } else {
            // Only whitespace can differ between the clipboard and the UIA selection.
            // Keep its original layout, not the full draft, while waiting for the hotkey.
            let selected = self.selection.as_ref().ok_or(SOURCE_CHANGED)?;
            let mut whitespace = selected.whitespace.iter().peekable();
            let mut letters = source
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .flat_map(|ch| {
                    let mut pair = [0; 2];
                    let n = ch.encode_utf16(&mut pair).len();
                    pair.into_iter().take(n)
                });
            for index in 0..self.len - selected.prefix - selected.suffix {
                if let Some(&(_, unit)) = whitespace.next_if(|&&(offset, _)| offset == index) {
                    before.push(unit);
                } else {
                    before.push(letters.next().ok_or(SOURCE_CHANGED)?);
                }
            }
        }
        before.extend_from_slice(&current[gap.end..]);
        if fingerprint(&[&before]) != self.digest {
            app_log!(debug, "恢复原选区拒绝：完整原值指纹不一致");
            return Err(CONTEXT_CHANGED);
        }
        app_log!(trace, "原选区重建通过：完整原值指纹一致");
        Ok(BSTR::from_wide(&before))
    }

    pub fn has_range(&self) -> bool {
        self.selection.is_some()
    }

    pub fn locate(&self, current: &mut Vec<u16>, source: &str, taps: u8) -> Check<Location> {
        if let Some(selection) = &self.selection {
            if source_fingerprint(source) != selection.selected
                && normalized_digest(source.chars().map(Ok)) != Some(selection.normalized)
            {
                app_log!(
                    debug,
                    "选区恢复拒绝：复制原文与选区的精确及空白归一化指纹均不一致"
                );
                return Err(SOURCE_CHANGED);
            }
            if let Some(gap) = selection.gap(current, taps) {
                app_log!(trace, "选区定位通过：原选区已被触发空格覆盖，周边指纹一致");
                return Ok(Location::Covered(gap));
            }
        }

        // Check an intact source against the exact pre-trigger draft, not a heuristic
        // based on runs of whitespace. Original indentation is never trimmed.
        if let Some(extra) = current
            .len()
            .checked_sub(self.len)
            .filter(|&n| n <= usize::from(taps))
        {
            let tail = self.len;
            let (left, right) = if let Some(s) = &self.selection {
                (s.prefix, self.len - s.suffix)
            } else if extra > 0 {
                // Without range support, try only the boundaries of a unique literal
                // and the end of the field. Each candidate still needs a full hash match.
                let draft = String::from_utf16(current).map_err(|_| CONTEXT_CHANGED)?;
                if let Ok(span) = unique_range(&draft, source) {
                    let start = draft[..span.start].encode_utf16().count();
                    let end = start + draft[span].encode_utf16().count();
                    (start.saturating_sub(extra), end.min(tail))
                } else {
                    (tail, tail)
                }
            } else {
                (tail, tail)
            };
            let caret = self
                .caret
                .and_then(|end| end.checked_sub(extra))
                .filter(|&i| i <= tail);
            let mut candidates = [tail, left, right, caret.unwrap_or(tail)];
            candidates.sort_unstable();
            for (i, &start) in candidates.iter().enumerate() {
                if i > 0 && candidates[i - 1] == start {
                    continue;
                }
                let end = start + extra;
                if current[start..end].iter().copied().all(space)
                    && fingerprint(&[&current[..start], &current[end..]]) == self.digest
                {
                    current.drain(start..end);
                    app_log!(
                        trace,
                        "选区定位通过：原值保留，已核实并移除触发空格，存在原选区={}",
                        self.selection.is_some()
                    );
                    return Ok(if self.selection.is_some() {
                        Location::Retained(left..right)
                    } else {
                        Location::UniqueOnly
                    });
                }
            }
        }
        // A collapsed caret is an offset hint, never proof. Reconstruct the entire
        // pre-key draft and require its exact fingerprint, including both neighbours.
        let original: Vec<_> = if self.allow_cover && self.selection.is_none() {
            source.encode_utf16().collect()
        } else {
            Vec::new()
        };
        if self.allow_cover
            && self.selection.is_none()
            && let Some(retained) = self.len.checked_sub(original.len())
            && let Some(width) = current.len().checked_sub(retained)
            && width <= usize::from(taps)
        {
            let verified = |end: usize| -> Option<Range<usize>> {
                let start = end.checked_sub(width)?;
                if !current.get(start..end)?.iter().copied().all(space) {
                    return None;
                }
                (fingerprint(&[&current[..start], &original, &current[end..]]) == self.digest)
                    .then_some(start..end)
            };
            let gap = self.caret.and_then(verified).or_else(|| {
                if width == 0 {
                    return None;
                }
                if let Some(suffix) = verified(current.len()) {
                    return Some(suffix);
                }
                // A ValuePattern-only provider exposes no caret. Bound hashing to
                // one unambiguous interior candidate, not every space in a long draft.
                let mut starts = current
                    .windows(width)
                    .enumerate()
                    .filter(|(_, span)| span.iter().copied().all(space));
                let (start, _) = starts.next()?;
                if starts.next().is_some() {
                    return None;
                }
                verified(start + width)
            });
            if let Some(gap) = gap {
                let draft = String::from_utf16(current).map_err(|_| INVALID_TEXT)?;
                if !matches!(unique_range(&draft, source), Err(NO_MATCH)) {
                    app_log!(
                        debug,
                        "无选区范围恢复拒绝：重建候选通过，但仍存在原文匹配歧义"
                    );
                    return Err(MULTIPLE);
                }
                app_log!(
                    trace,
                    "无选区范围恢复通过：光标或唯一空格候选的完整重建指纹一致"
                );
                return Ok(Location::Covered(gap));
            }
        }
        app_log!(
            debug,
            "选区恢复拒绝：覆盖、原值保留及完整重建均未通过，存在原选区={}，存在光标提示={}",
            self.selection.is_some(),
            self.caret.is_some()
        );
        Err(CONTEXT_CHANGED)
    }
}

impl Selection {
    fn range(
        element: &IUIAutomationElement,
        focus: Focus,
        native: bool,
        value: &BSTR,
        caret_only: bool,
    ) -> Option<Range<usize>> {
        let mut stage = if native {
            "读取原生选区"
        } else {
            "取得 UIA TextPattern"
        };
        let result = (|| {
            let range = if native {
                const EM_GETSEL: u32 = 0x00b0;
                let mut packed = 0;
                let ok = unsafe {
                    SendMessageTimeoutW(
                        focus.focused as _,
                        EM_GETSEL,
                        0,
                        0,
                        SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                        100,
                        &mut packed,
                    )
                };
                if ok == 0 || packed as u32 == u32::MAX {
                    return None;
                }
                (packed & 0xffff)..((packed >> 16) & 0xffff)
            } else {
                // A hosted editor may not have its own HWND.
                unsafe {
                    let pattern: IUIAutomationTextPattern =
                        element.GetCurrentPatternAs(UIA_TextPatternId).ok()?;
                    stage = "取得单一 UIA 选区";
                    let ranges = pattern.GetSelection().ok()?;
                    if ranges.Length().ok()? != 1 {
                        return None;
                    }
                    let range = ranges.GetElement(0).ok()?;
                    // Skip all document transfers when only a caret is needed and
                    // the provider still reports a non-collapsed selection.
                    stage = "比较选区端点";
                    let collapsed = range
                        .CompareEndpoints(
                            TextPatternRangeEndpoint_Start,
                            &range,
                            TextPatternRangeEndpoint_End,
                        )
                        .ok()
                        .map(|distance| distance == 0);
                    if caret_only && collapsed == Some(false) {
                        stage = "选区未折叠，不使用选区代替光标";
                        return None;
                    }
                    stage = "读取 UIA 文档以核对表示一致性";
                    let doc = pattern.DocumentRange().ok()?;
                    let document = doc.GetText(-1).ok()?;
                    let full = !caret_only
                        && range
                            .CompareEndpoints(
                                TextPatternRangeEndpoint_Start,
                                &doc,
                                TextPatternRangeEndpoint_Start,
                            )
                            .ok()
                            == Some(0)
                        && range
                            .CompareEndpoints(
                                TextPatternRangeEndpoint_End,
                                &doc,
                                TextPatternRangeEndpoint_End,
                            )
                            .ok()
                            == Some(0);
                    if full {
                        stage = "映射整框选区至 ValuePattern 原值";
                        return value_range(&document, value, 0..document.len());
                    }
                    // Providers without endpoint comparisons retain the text-based route.
                    stage = "读取选区及前缀";
                    let selected = if collapsed == Some(true) {
                        BSTR::new()
                    } else {
                        range.GetText(-1).ok()?
                    };
                    doc.MoveEndpointByRange(
                        TextPatternRangeEndpoint_End,
                        &range,
                        TextPatternRangeEndpoint_Start,
                    )
                    .ok()?;
                    let prefix = doc.GetText(-1).ok()?;
                    stage = "核对文档、选区及前缀的一致性";
                    let span = document_span(&document, &prefix, &selected)?;
                    stage = "映射选区至 ValuePattern 原值";
                    value_range(&document, value, span)?
                }
            };
            Some(range)
        })();
        if result.is_none() {
            app_log!(
                trace,
                "选区观察不可用：通道={}，仅取光标={}，阶段={stage}；不推断选区范围",
                if native {
                    "原生选区"
                } else {
                    "UIA TextPattern"
                },
                caret_only
            );
        }
        result
    }

    fn from_range(value: &[u16], range: Range<usize>) -> Option<Self> {
        if range.is_empty() || value.contains(&0) {
            return None;
        }
        let selected = value.get(range.clone())?;
        Some(Self {
            prefix: range.start,
            suffix: value.len() - range.end,
            selected: fingerprint(&[selected]),
            whitespace: selected
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, unit)| char::from_u32(unit.into()).is_some_and(char::is_whitespace))
                .collect(),
            normalized: normalized_digest(char::decode_utf16(selected.iter().copied()))?,
            surroundings: fingerprint(&[&value[..range.start], &value[range.end..]]),
        })
    }

    fn gap(&self, value: &[u16], taps: u8) -> Option<Range<usize>> {
        let end = value.len().checked_sub(self.suffix)?;
        let range = self.prefix..end;
        let gap = value.get(range.clone())?;
        (gap.len() <= usize::from(taps)
            && gap.iter().copied().all(space)
            && fingerprint(&[&value[..self.prefix], &value[end..]]) == self.surroundings)
            .then_some(range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn streamed_fingerprints_keep_unicode_whitespace_and_buffer_boundaries() {
        for text in [
            String::new(),
            " \r\n🦀\u{a0}\t文字　结束 ".to_owned(),
            format!("{}🦀\r\n{}😀", "a".repeat(1021), "字".repeat(600)),
        ] {
            let units: Vec<_> = text.encode_utf16().collect();
            assert_eq!(source_fingerprint(&text), fingerprint(&[&units]));
            assert_eq!(
                normalized_digest(char::decode_utf16(units)),
                Some(Sha256::digest(normalized(&text).as_bytes()).into())
            );
        }
        assert_eq!(normalized_digest(char::decode_utf16([0xd800])), None);
        assert!(Snapshot::full(&[0xd800]).is_none());
    }

    #[test]
    fn provider_ranges_are_mapped_only_across_equivalent_documents() {
        let doc = BSTR::from("🦀\r\n前\u{a0}后");
        let value = BSTR::from("🦀\n前 后");
        assert_eq!(value_range(&doc, &value, 4..7), Some(3..6));
        assert_eq!(value_range(&value, &doc, 6..6), Some(7..7));
        assert_eq!(value_range(&doc, &value, 3..4), None);
        assert_eq!(value_range(&doc, &BSTR::from("🦀\n前 错"), 4..7), None);
    }

    #[test]
    fn hosted_selection_maps_multiline_fragments_without_guessing_offsets() {
        let doc = BSTR::from("前\r\n🦀甲\u{2029}乙后\r\n");
        let value = BSTR::from("前\n🦀甲\n乙后");
        let span = document_span(&doc, &BSTR::from("前\n"), &BSTR::from("🦀甲\r\n乙")).unwrap();
        assert_eq!(value_range(&doc, &value, span), Some(2..7));
        assert_eq!(
            value_range(&doc, &value, 0..doc.len()),
            Some(0..value.len())
        );
        assert_eq!(value_range(&doc, &value, 4..5), None);
        assert_eq!(value_range(&doc, &value, 9..doc.len()), None);
        assert_eq!(
            value_range(&BSTR::from("甲\n\n"), &BSTR::from("甲"), 0..3),
            None
        );
        assert_eq!(
            value_range(&BSTR::from("甲"), &BSTR::from("甲\n"), 0..1),
            None
        );
        assert_eq!(
            document_span(&doc, &BSTR::from("前\n"), &BSTR::from("🦀甲乙")),
            None
        );
        assert_eq!(
            document_span(&doc, &BSTR::from("另\n"), &BSTR::from("🦀甲")),
            None
        );
    }

    #[test]
    fn collapsed_selection_can_be_proved_inside_the_draft_not_only_at_the_end() {
        let before = BSTR::from("🦀前文   你好   后文");
        let mut snapshot = Snapshot::new(&before, None);
        snapshot.caret = Some(10);
        let mut draft = BSTR::from("🦀前文         后文").to_vec();
        assert_eq!(
            snapshot.locate(&mut draft, "你好", 3),
            Ok(Location::Covered(7..10))
        );
        snapshot.caret = Some(9);
        assert_eq!(snapshot.locate(&mut draft, "你好", 3), Err(CONTEXT_CHANGED));
        snapshot.caret = Some(10);
        assert_eq!(snapshot.locate(&mut draft, "再见", 3), Err(CONTEXT_CHANGED));
        assert_eq!(
            snapshot.locate(&mut BSTR::from("🦀前文         改文").to_vec(), "你好", 3),
            Err(CONTEXT_CHANGED)
        );
    }

    #[test]
    fn clipboard_whitespace_can_differ_without_permitting_inexact_restoration() {
        let before = BSTR::from("前a\nb后");
        let snapshot = Snapshot::new(&before, Selection::from_range(&before, 1..4));
        let mut current = BSTR::from("前   后").to_vec();
        assert_eq!(
            snapshot.locate(&mut current, "a\r\nb", 3),
            Ok(Location::Covered(1..4))
        );
        assert!(!snapshot.exact_source("a\r\nb"));
        assert_eq!(
            snapshot.reconstruct(&current, 1..4, "a\r\nb").unwrap(),
            before
        );
        assert!(snapshot.exact_source("a\nb"));
        assert_eq!(
            snapshot.locate(&mut current, "a\r\nc", 3),
            Err(SOURCE_CHANGED)
        );
    }

    #[test]
    fn normalized_search_preserves_unicode_offsets_and_rejects_ambiguous_hits() {
        let draft = "🦀前缀  第一行\r\n  第二行　结束  后缀";
        let span = unique_range(draft, "第一行\n第二行 结束").unwrap();
        assert_eq!(&draft[span], "第一行\r\n  第二行　结束");
        assert_eq!(unique_range("前😀\u{a0}文", "😀 文"), Ok(3..12));
        assert_eq!(unique_range("甲  乙 甲\n乙", "甲 乙"), Err(MULTIPLE));
        assert_eq!(unique_range("a a a", "a a"), Err(MULTIPLE));
        assert_eq!(unique_range("甲乙", "甲 乙"), Err(NO_MATCH));
    }

    #[test]
    fn original_utf16_position_not_another_equal_occurrence() {
        let old = BSTR::from("前🦀你好，今天你好");
        let snapshot = Snapshot::new(&old, Selection::from_range(&old, 3..5));
        let locate =
            |text: &str, source: &str| snapshot.locate(&mut BSTR::from(text).to_vec(), source, 3);
        assert_eq!(
            locate("前🦀   ，今天你好", "你好"),
            Ok(Location::Covered(3..6))
        );
        assert_eq!(
            locate("前🦀，今天你好", "你好"),
            Ok(Location::Covered(3..3))
        );
        assert_eq!(
            locate("前🦀你好   ，今天你好", "你好"),
            Ok(Location::Retained(3..5))
        );
        for changed in [
            "前🦀你好，今天   ",
            "前🦀四五六，今天你好",
            "前🦀   ，昨天你好",
            "   ",
            "前🦀    ，今天你好",
        ] {
            assert_eq!(locate(changed, "你好"), Err(CONTEXT_CHANGED));
        }
        assert_eq!(locate("前🦀   ，今天你好", "再见"), Err(SOURCE_CHANGED));
        assert!(Selection::from_range(&old, 5..5).is_none());
    }

    #[test]
    fn retained_selection_only_removes_the_proven_delta() {
        let original = BSTR::from("🦀   你好  ");
        let snapshot = Snapshot::new(&original, Selection::from_range(&original, 5..7));
        for text in [
            "🦀   你好  ",
            "🦀   你好     ",
            "🦀   你好　\u{a0}   ",
            "🦀      你好  ",
            "🦀   你好   ",
        ] {
            let mut current = BSTR::from(text).to_vec();
            assert_eq!(
                snapshot.locate(&mut current, "你好", 3),
                Ok(Location::Retained(5..7))
            );
            assert_eq!(&current[..], &original[..]);
        }
        for text in [
            "🦀   你好      ",
            "🦀   你好  abc",
            "🦀   你好  \r\n",
            "🦀    你好 !",
        ] {
            assert_eq!(
                snapshot.locate(&mut BSTR::from(text).to_vec(), "你好", 3),
                Err(CONTEXT_CHANGED)
            );
        }
    }

    #[test]
    fn draft_from_focus_can_verify_spaces_but_cannot_restore_an_unproven_selection() {
        let original = BSTR::from("前   末尾");
        let snapshot = Snapshot::draft(&original);
        for value in ["前   末尾   ", "前      末尾"] {
            let mut units = BSTR::from(value).to_vec();
            assert_eq!(
                snapshot.locate(&mut units, "末尾", 3),
                Ok(Location::UniqueOnly)
            );
            assert_eq!(&units[..], &original[..]);
        }
        for value in ["前      ", "后   末尾   ", "前   末尾    "] {
            let mut units = BSTR::from(value).to_vec();
            assert_eq!(snapshot.locate(&mut units, "末尾", 3), Err(CONTEXT_CHANGED));
            assert_eq!(String::from_utf16(&units).unwrap(), value);
        }
    }

    #[test]
    fn missing_range_requires_a_proven_draft_not_a_guessed_gap() {
        let original = BSTR::from("前文   末尾");
        let snapshot = Snapshot::new(&original, None);
        let mut current = BSTR::from("前文   末尾   ").to_vec();
        assert_eq!(
            snapshot.locate(&mut current, "末尾", 3),
            Ok(Location::UniqueOnly)
        );
        assert_eq!(&current[..], &original[..]);
        assert_eq!(
            snapshot.locate(&mut BSTR::from("前文      ").to_vec(), "末尾", 3),
            Ok(Location::Covered(5..8))
        );
        assert_eq!(
            snapshot.locate(&mut BSTR::from("别处      ").to_vec(), "末尾", 3),
            Err(CONTEXT_CHANGED)
        );
        assert_eq!(
            snapshot.locate(&mut BSTR::from("前文   末尾   ").to_vec(), "末尾", 2),
            Err(CONTEXT_CHANGED)
        );
        let repeated = Snapshot::new(&BSTR::from("你好你好"), None);
        assert_eq!(
            repeated.locate(&mut BSTR::from("你好   ").to_vec(), "你好", 3),
            Err(MULTIPLE)
        );
        let middle = Snapshot::new(&BSTR::from("前🦀正文后"), None);
        assert_eq!(
            middle.locate(&mut BSTR::from("前🦀   后").to_vec(), "正文", 3),
            Ok(Location::Covered(3..6))
        );
        assert_eq!(
            middle.locate(&mut BSTR::from("前🦀   错").to_vec(), "正文", 3),
            Err(CONTEXT_CHANGED)
        );
        for changed in ["前🦀正文   后", "前🦀   正文后", "前🦀正文后   "] {
            let mut units = BSTR::from(changed).to_vec();
            assert_eq!(
                middle.locate(&mut units, "正文", 3),
                Ok(Location::UniqueOnly)
            );
            assert_eq!(String::from_utf16(&units).unwrap(), "前🦀正文后");
        }
    }
}
