use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, IsTerminal, Write},
};
use unicode_width::UnicodeWidthStr;
use windows_sys::Win32::{
    Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    System::Console::*,
};

fn info() -> Option<CONSOLE_SCREEN_BUFFER_INFO> {
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    unsafe {
        (GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) != 0)
            .then_some(info)
    }
}

// A Chinese code page does not mean that ambiguous characters are wide in
// ConPTY. Measure a separator once in a private, never-activated console buffer.
static WIDE_AMBIGUOUS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| unsafe {
    let handle = CreateConsoleScreenBuffer(
        GENERIC_READ | GENERIC_WRITE,
        0,
        std::ptr::null(),
        CONSOLE_TEXTMODE_BUFFER,
        std::ptr::null(),
    );
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut probe = CONSOLE_SCREEN_BUFFER_INFO::default();
    let mut written = 0;
    let wide = WriteConsoleW(handle, &('·' as u16), 1, &mut written, std::ptr::null()) != 0
        && written == 1
        && GetConsoleScreenBufferInfo(handle, &mut probe) != 0
        && probe.dwCursorPosition.X == 2;
    CloseHandle(handle);
    wide
});

#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub width: usize,
    pub cjk: bool,
    pub menu_rows: usize,
}

impl Layout {
    pub fn current() -> Self {
        let Some(screen) = info() else {
            return Self {
                width: 80,
                cjk: false,
                menu_rows: usize::MAX,
            };
        };
        Self {
            width: (screen.srWindow.Right - screen.srWindow.Left + 1) as usize,
            cjk: *WIDE_AMBIGUOUS,
            menu_rows: if io::stdin().is_terminal() {
                (screen.srWindow.Bottom - screen.srWindow.Top - 1).max(0) as usize
            } else {
                usize::MAX
            },
        }
    }

    // Only a density hint. Repainting always uses the observed console rows.
    pub fn needs_compact(self, menu: &str) -> bool {
        self.menu_rows != usize::MAX
            && menu
                .lines()
                .map(|line| 1 + self.cells(line) / self.width)
                .sum::<usize>()
                > self.menu_rows
    }

    pub fn cells(self, text: &str) -> usize {
        if self.cjk {
            text.width_cjk()
        } else {
            text.width()
        }
    }
}

const MAX_CELLS: usize = 32_768;

// All coordinates below describe one full-width, visible console rectangle.
// Do not reuse a position across a resize, a horizontal pan or cursor movement.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Screen {
    width: i16,
    height: i16,
    buffer_height: i16,
    top: i16,
    cursor: i16,
    attributes: u16,
}

impl Screen {
    fn current() -> Option<Self> {
        let info = info()?;
        let window = info.srWindow;
        let cursor = info.dwCursorPosition;
        if cursor.X != 0
            || window.Left != 0
            || window.Right + 1 != info.dwSize.X
            || !(window.Top..=window.Bottom).contains(&cursor.Y)
        {
            return None;
        }
        Some(Self {
            width: info.dwSize.X,
            height: window.Bottom - window.Top + 1,
            buffer_height: info.dwSize.Y,
            top: window.Top,
            cursor: cursor.Y,
            attributes: info.wAttributes,
        })
    }

    fn same_size(self, other: Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.buffer_height == other.buffer_height
    }

    fn region(self, rows: i16) -> Option<SMALL_RECT> {
        if rows <= 0
            || rows > self.cursor - self.top
            || self.width as usize * rows as usize > MAX_CELLS
        {
            return None;
        }
        Some(SMALL_RECT {
            Left: 0,
            Right: self.width - 1,
            Top: self.cursor - rows,
            Bottom: self.cursor - 1,
        })
    }

    fn read(self, rows: i16) -> Option<Vec<CHAR_INFO>> {
        let expected = self.region(rows)?;
        let mut rect = expected;
        let mut cells = vec![CHAR_INFO::default(); self.width as usize * rows as usize];
        let ok = unsafe {
            ReadConsoleOutputW(
                GetStdHandle(STD_OUTPUT_HANDLE),
                cells.as_mut_ptr(),
                COORD {
                    X: self.width,
                    Y: rows,
                },
                COORD::default(),
                &mut rect,
            )
        };
        (ok != 0 && same_rect(rect, expected)).then_some(cells)
    }
}

fn same_rect(a: SMALL_RECT, b: SMALL_RECT) -> bool {
    a.Left == b.Left && a.Top == b.Top && a.Right == b.Right && a.Bottom == b.Bottom
}

fn fingerprint(cells: &[CHAR_INFO]) -> u64 {
    let mut hash = DefaultHasher::new();
    for cell in cells {
        // ReadConsoleOutputW supplies the Unicode member, including both wide cells.
        unsafe { cell.Char.UnicodeChar }.hash(&mut hash);
        cell.Attributes.hash(&mut hash);
    }
    hash.finish()
}

fn text_units(cells: &[CHAR_INFO]) -> impl Iterator<Item = u16> + '_ {
    cells
        .iter()
        .filter(|cell| cell.Attributes & COMMON_LVB_TRAILING_BYTE == 0)
        .map(|cell| unsafe { cell.Char.UnicodeChar })
}

fn matches_echo(cells: &[CHAR_INFO], expected: &str) -> bool {
    let mut actual = text_units(cells);
    expected.encode_utf16().all(|ch| actual.next() == Some(ch))
        && actual.all(|ch| ch == b' ' as u16)
}

pub(super) struct Frame {
    screen: Screen,
    rows: i16,
    fingerprint: u64,
    echo: Option<String>,
}

impl Frame {
    fn capture(start: Screen, menu: &str) -> Option<Self> {
        let end = Screen::current()?;
        if !start.same_size(end) {
            return None;
        }
        // Read actual rendered rows, not a quotient of Unicode widths. At the
        // bottom of the buffer the cursor stops advancing and the text scrolls.
        let visible = end.cursor - end.top;
        let rows = if end.cursor < end.buffer_height - 1 {
            visible.min(end.cursor - start.cursor)
        } else {
            visible.min((MAX_CELLS / end.width as usize).min(i16::MAX as usize) as i16)
        };
        let cells = end.read(rows)?;
        let width = end.width as usize;
        let title = "空格翻译";
        let logical = menu.lines().count();
        let owned = if end.cursor < end.buffer_height - 1 {
            // No scroll at the end of the buffer: the cursor delta is exact.
            rows
        } else {
            let first = cells
                .chunks_exact(width)
                .take((rows as usize + 1).saturating_sub(logical))
                .rposition(|line| {
                    text_units(line)
                        .take(title.chars().count())
                        .eq(title.encode_utf16())
                });
            // If the heading scrolled away, only claim the suffix guaranteed by
            // the printed newlines, even for a single name wrapped over many rows.
            first.map_or(logical.min(rows as usize) as i16, |index| {
                rows - index as i16
            })
        };
        // Leave room for the prompt and for Enter scrolling the window one row.
        let rows = owned.min(end.height - 2);
        if rows <= 0 || Screen::current() != Some(end) {
            return None;
        }
        let start = cells.len() - rows as usize * width;
        Some(Self {
            screen: end,
            rows,
            fingerprint: fingerprint(&cells[start..]),
            echo: None,
        })
    }

    pub fn command(&mut self, prompt: &str, line: &str) {
        let command = line.trim_end_matches(['\r', '\n']);
        self.echo = (command.len() <= self.screen.width as usize
            && command.bytes().all(|b| (32..=126).contains(&b)))
        .then(|| format!("{prompt}{command}"));
    }

    fn rewind(&self) -> bool {
        let (Some(screen), Some(echo)) = (Screen::current(), self.echo.as_deref()) else {
            return false;
        };
        if !screen.same_size(self.screen) {
            return false;
        }
        let rows = self.rows + 1;
        let Some(expected) = screen.region(rows) else {
            return false;
        };
        let Some(mut cells) = screen.read(rows) else {
            return false;
        };
        let (menu, input) = cells.split_at(self.rows as usize * screen.width as usize);
        if fingerprint(menu) != self.fingerprint || !matches_echo(input, echo) {
            return false;
        }

        cells.fill(CHAR_INFO {
            Char: CHAR_INFO_0 {
                UnicodeChar: b' ' as u16,
            },
            Attributes: screen.attributes,
        });
        let mut rect = expected;
        let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        // A rectangular write clips instead of spilling into the next rows if
        // a resize races the final check. Never move to a clipped rectangle.
        if Screen::current() != Some(screen) {
            return false;
        }
        unsafe {
            WriteConsoleOutputW(
                handle,
                cells.as_ptr(),
                COORD {
                    X: screen.width,
                    Y: rows,
                },
                COORD::default(),
                &mut rect,
            ) != 0
                && same_rect(rect, expected)
                && Screen::current() == Some(screen)
                && SetConsoleCursorPosition(handle, COORD { X: 0, Y: rect.Top }) != 0
        }
    }
}

pub(super) fn show(previous: &mut Option<Frame>, menu: &str, layout: Layout) -> io::Result<()> {
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let mut out = io::stdout().lock();
    // Serialize the comparison and redraw against background console diagnostics.
    let _stderr = io::stderr().lock();
    let old = previous.take();
    let (rewound, refresh) = if !interactive {
        (false, "重定向输出")
    } else if let Some(frame) = old {
        if frame.screen.width as usize != layout.width {
            (false, "宽度变化，保留旧菜单")
        } else if frame.rewind() {
            (true, "原位更新")
        } else {
            (false, "未能核实旧菜单或回显，保留原输出")
        }
    } else {
        (false, "首次显示或没有可复用画面")
    };
    if !rewound {
        writeln!(out)?;
    }
    let start = if interactive { Screen::current() } else { None };
    out.write_all(menu.as_bytes())?;
    out.flush()?;
    *previous = start.and_then(|start| Frame::capture(start, menu));
    drop(_stderr);
    drop(out);
    app_log!(
        trace,
        "菜单刷新：{refresh}，宽度 {}，已记录画面={}。",
        layout.width,
        previous.is_some()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_echo_is_eligible_for_erasure() {
        let line = "模式 9 | 输入编号或命令 > MoDe 8";
        let mut cells = Vec::new();
        for ch in line.encode_utf16() {
            let mut cell = CHAR_INFO {
                Char: CHAR_INFO_0 { UnicodeChar: ch },
                Attributes: 7,
            };
            if ch > 127 {
                cell.Attributes |= COMMON_LVB_LEADING_BYTE;
                cells.push(cell);
                cell.Attributes = 7 | COMMON_LVB_TRAILING_BYTE;
            }
            cells.push(cell);
        }
        let mut space = CHAR_INFO {
            Char: CHAR_INFO_0 { UnicodeChar: 32 },
            Attributes: 7,
        };
        cells.push(space);
        assert!(matches_echo(&cells, line));
        assert!(!matches_echo(&cells, "模式 9 | 输入编号或命令 > MoDe 9"));
        assert!(!matches_echo(&cells, "模式 9 | 输入编号或命令 > "));
        space.Char.UnicodeChar = '新' as u16;
        cells.push(space);
        assert!(!matches_echo(&cells, line));
    }

    #[test]
    fn resize_and_scroll_cannot_extend_a_verified_rectangle() {
        let original = Screen {
            width: 80,
            height: 25,
            buffer_height: 100,
            top: 20,
            cursor: 40,
            attributes: 7,
        };
        let rect = original.region(14).unwrap();
        assert_eq!(
            (rect.Left, rect.Right, rect.Top, rect.Bottom),
            (0, 79, 26, 39)
        );
        assert!(!original.same_size(Screen {
            width: 72,
            ..original
        }));
        assert!(!original.same_size(Screen {
            height: 18,
            ..original
        }));
        assert!(
            Screen {
                top: 27,
                ..original
            }
            .region(14)
            .is_none()
        );
        assert!(!same_rect(rect, SMALL_RECT { Right: 70, ..rect }));
    }
}
