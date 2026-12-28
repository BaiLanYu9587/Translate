use crate::config::ProgressStyle;
use std::{
    f32::consts::{PI, TAU},
    mem::size_of,
    ptr::{null, null_mut},
    slice,
};

use anyhow::{Result, ensure};
use windows_sys::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
                GetProcessDpiAwareness, MDT_EFFECTIVE_DPI, PROCESS_PER_MONITOR_DPI_AWARE,
                SetProcessDpiAwareness,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{s, w},
};

const CLASS: windows_sys::core::PCWSTR = w!("SpaceTranslate.CursorProgress");
const BASE_DPI: u32 = 96;
pub(super) const ANIMATION_TIMER: usize = 1;

type SetThreadDpi = unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> DPI_AWARENESS_CONTEXT;
type WindowDpi = unsafe extern "system" fn(HWND) -> u32;

// Windows 10 before 1607 has per-monitor DPI but lacks the thread/window APIs.
// Importing either one statically prevents even the CLI from starting there.
static THREAD_DPI: std::sync::LazyLock<Option<(SetThreadDpi, WindowDpi)>> =
    std::sync::LazyLock::new(|| unsafe {
        // user32 is already a static dependency; these exports live for the process.
        let module = GetModuleHandleW(w!("user32.dll"));
        let set = GetProcAddress(module, s!("SetThreadDpiAwarenessContext"))?;
        let get = GetProcAddress(module, s!("GetDpiForWindow"))?;
        Some((
            std::mem::transmute::<_, SetThreadDpi>(set),
            std::mem::transmute::<_, WindowDpi>(get),
        ))
    });

pub(super) struct DpiScope {
    thread: Option<(SetThreadDpi, WindowDpi, DPI_AWARENESS_CONTEXT)>,
}

impl DpiScope {
    pub(super) fn enter() -> Result<Self> {
        Self::enter_with(*THREAD_DPI)
    }

    fn enter_with(api: Option<(SetThreadDpi, WindowDpi)>) -> Result<Self> {
        if let Some((set, get)) = api {
            let mut previous = unsafe { set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            if previous.is_null() {
                previous = unsafe { set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE) };
            }
            ensure!(!previous.is_null(), "无法为进度提示启用按显示器 DPI 缩放");
            return Ok(Self {
                thread: Some((set, get, previous)),
            });
        }
        let mut awareness = 0;
        unsafe {
            ensure!(
                SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE) >= 0
                    || (GetProcessDpiAwareness(null_mut(), &mut awareness) >= 0
                        && awareness == PROCESS_PER_MONITOR_DPI_AWARE),
                "无法启用按显示器 DPI 缩放"
            );
        }
        Ok(Self { thread: None })
    }

    fn dpi(&self, window: HWND, monitor: HMONITOR) -> Result<u32> {
        let dpi = if let Some((_, get, _)) = self.thread {
            unsafe { get(window) }
        } else {
            let (mut x, mut y) = (0, 0);
            ensure!(
                unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) } >= 0,
                "无法查询显示器 DPI"
            );
            x
        };
        ensure!(dpi != 0, "无法读取显示器 DPI");
        Ok(dpi)
    }
}

impl Drop for DpiScope {
    fn drop(&mut self) {
        if let Some((set, _, previous)) = self.thread {
            unsafe { set(previous) };
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Geometry {
    width: i32,
    height: i32,
    radius: f32,
    half_stroke: f32,
    clearance: i32,
}

impl Geometry {
    fn new(style: ProgressStyle, dpi: u32) -> Self {
        let factor = dpi as f32 / BASE_DPI as f32;
        let px = |dip: i32| (dip as f32 * factor).round() as i32;
        Self {
            width: px(style.width),
            height: px(style.height),
            radius: f32::from(style.radius) * factor,
            half_stroke: f32::from(style.stroke) * factor / 2.0,
            clearance: px(5),
        }
    }

    fn origin(self, cursor: POINT, work: RECT) -> POINT {
        // Anchor the visible arc, not the transparent margin of its layered window.
        let outer = self.radius + self.half_stroke;
        let inset = (self.width as f32 / 2.0 - outer).round() as i32;
        let gap = self.clearance - inset;
        let centered = cursor.y - self.height / 2;
        let y = centered.clamp(work.top, (work.bottom - self.height).max(work.top));
        // When the top edge pushes the circle down, give the arrow tail extra room.
        let right = cursor.x + gap + (y - centered).clamp(0, outer.ceil() as i32);
        let left = cursor.x - self.width - gap;
        let x = if right + self.width > work.right && left >= work.left {
            left
        } else {
            right
        };
        POINT {
            x: x.clamp(work.left, (work.right - self.width).max(work.left)),
            y,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Sample {
    coverage: f32,
    angle: f32,
}

pub(super) struct Ring {
    pub(super) hwnd: HWND,
    instance: HINSTANCE,
    dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u32,
    samples: Vec<Sample>,
    geometry: Option<Geometry>,
    timer_interval: Option<u32>,
    visible: bool,
    dpi: DpiScope,
}

impl Ring {
    pub(super) fn new() -> Result<Self> {
        // All HWND/GDI objects stay on their creating message-loop thread.
        let dpi = DpiScope::enter()?;
        let instance = unsafe { GetModuleHandleW(null()) };
        ensure!(!instance.is_null(), "无法获取程序模块");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        ensure!(
            unsafe { RegisterClassW(&class) } != 0,
            "无法注册光标提示窗口"
        );
        let mut ring = Self {
            hwnd: null_mut(),
            instance,
            dc: null_mut(),
            bitmap: null_mut(),
            old_bitmap: null_mut(),
            bits: null_mut(),
            samples: Vec::new(),
            geometry: None,
            timer_interval: None,
            visible: false,
            dpi,
        };
        ring.hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_LAYERED,
                CLASS,
                w!("正在翻译"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        ensure!(!ring.hwnd.is_null(), "无法创建光标提示窗口");
        ring.dc = unsafe { CreateCompatibleDC(null_mut()) };
        ensure!(!ring.dc.is_null(), "无法创建光标绘图上下文");
        app_log!(
            debug,
            "进度环初始化完成，线程级 DPI={}。",
            ring.dpi.thread.is_some()
        );
        Ok(ring)
    }

    fn prepare(&mut self, geometry: Geometry) -> Result<()> {
        if self.geometry == Some(geometry) {
            return Ok(());
        }
        if self
            .geometry
            .is_none_or(|old| old.width != geometry.width || old.height != geometry.height)
        {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: geometry.width,
                    biHeight: -geometry.height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = null_mut();
            let bitmap = unsafe {
                CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
            };
            ensure!(!bitmap.is_null() && !bits.is_null(), "无法创建光标提示位图");
            let previous = unsafe { SelectObject(self.dc, bitmap) };
            if previous.is_null() || previous as isize == -1 {
                unsafe {
                    DeleteObject(bitmap);
                }
                anyhow::bail!("无法选择光标提示位图");
            }
            if self.bitmap.is_null() {
                self.old_bitmap = previous;
            } else {
                unsafe {
                    DeleteObject(self.bitmap);
                }
            }
            self.bitmap = bitmap;
            self.bits = bits.cast();
            self.samples.resize(
                (geometry.width * geometry.height) as usize,
                Sample::default(),
            );
        }
        for (index, sample) in self.samples.iter_mut().enumerate() {
            let x = (index as i32 % geometry.width) as f32 + 0.5 - geometry.width as f32 / 2.0;
            let y = (index as i32 / geometry.width) as f32 + 0.5 - geometry.height as f32 / 2.0;
            let distance = (x.hypot(y) - geometry.radius).abs();
            *sample = Sample {
                coverage: (geometry.half_stroke + 0.5 - distance).clamp(0.0, 1.0),
                angle: y.atan2(x),
            };
        }
        self.geometry = Some(geometry);
        Ok(())
    }

    pub(super) fn hide(&mut self) {
        if self.timer_interval.take().is_some() {
            unsafe {
                KillTimer(self.hwnd, ANIMATION_TIMER);
            }
        }
        if self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
            app_log!(trace, "进度环已隐藏。");
        }
    }

    pub(super) fn update(&mut self, elapsed_ms: u64, style: ProgressStyle) -> Result<()> {
        let outcome = self.update_frame(elapsed_ms, style).and_then(|()| {
            let interval = style
                .interval_ms
                .clamp(u64::from(USER_TIMER_MINIMUM), u64::from(USER_TIMER_MAXIMUM))
                as u32;
            if self.timer_interval != Some(interval) {
                ensure!(
                    unsafe { SetTimer(self.hwnd, ANIMATION_TIMER, interval, None) } != 0,
                    "无法启动进度动画计时器"
                );
                self.timer_interval = Some(interval);
            }
            Ok(())
        });
        if outcome.is_err() {
            self.hide();
        }
        outcome
    }

    #[cfg(test)]
    pub(super) fn timer_interval(&self) -> Option<u32> {
        self.timer_interval
    }

    fn update_frame(&mut self, elapsed_ms: u64, style: ProgressStyle) -> Result<()> {
        let mut cursor = POINT::default();
        ensure!(
            unsafe { GetPhysicalCursorPos(&mut cursor) } != 0,
            "无法读取光标位置"
        );
        let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            unsafe { GetMonitorInfoW(monitor, &mut info) } != 0,
            "无法读取显示器范围"
        );
        if unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) } != monitor {
            // Query the target monitor through our own HWND, never through another app's DPI context.
            self.hide();
            ensure!(
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        null_mut(),
                        info.rcWork.left,
                        info.rcWork.top,
                        1,
                        1,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                } != 0,
                "无法将进度提示移到光标所在显示器"
            );
        }
        let dpi = self.dpi.dpi(self.hwnd, monitor)?;
        let geometry = Geometry::new(style, dpi);
        if self.geometry != Some(geometry) {
            app_log!(
                trace,
                "进度环缩放：DPI={dpi}，画布 {}×{}。",
                geometry.width,
                geometry.height
            );
        }
        self.present(elapsed_ms, style, geometry, cursor, info.rcWork)
    }

    fn present(
        &mut self,
        elapsed_ms: u64,
        style: ProgressStyle,
        geometry: Geometry,
        cursor: POINT,
        work: RECT,
    ) -> Result<()> {
        self.prepare(geometry)?;
        let origin = geometry.origin(cursor, work);
        let phase = (elapsed_ms % 1000) as f32 / 1000.0 * TAU;
        let rgb = if let Some(color) = style.accent {
            rgb_components(color)
        } else {
            let color = unsafe { GetSysColor(COLOR_HIGHLIGHT) };
            rgb_components(color.swap_bytes() >> 8)
        };
        let border = rgb_components(style.border);
        // The DIB is exclusively owned and selected in this DC until Drop; pixels are premultiplied BGRA.
        let pixels = unsafe { slice::from_raw_parts_mut(self.bits, self.samples.len()) };
        for (pixel, sample) in pixels.iter_mut().zip(&self.samples) {
            if sample.coverage == 0.0 {
                *pixel = 0;
                continue;
            }
            let tail = (phase - sample.angle).rem_euclid(TAU);
            // Keep the leading arc solid; antialias only its one-pixel edges at the current DPI.
            let span = PI * 0.8;
            let signed_distance = if tail < span {
                tail.min(span - tail)
            } else {
                -(tail - span).min(TAU - tail)
            };
            let weight = (signed_distance * geometry.radius + 0.5).clamp(0.0, 1.0);
            let accent_alpha = sample.coverage * weight;
            let border_alpha = sample.coverage * (1.0 - weight) * 0.64;
            let channel =
                |i: usize| (rgb[i] * accent_alpha + border[i] * border_alpha).round() as u32;
            let a = ((accent_alpha + border_alpha) * 255.0).round() as u32;
            *pixel = (a << 24) | (channel(0) << 16) | (channel(1) << 8) | channel(2);
        }
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let size = SIZE {
            cx: geometry.width,
            cy: geometry.height,
        };
        let source = POINT::default();
        ensure!(
            unsafe {
                UpdateLayeredWindow(
                    self.hwnd,
                    null_mut(),
                    &origin,
                    &size,
                    self.dc,
                    &source,
                    0,
                    &blend,
                    ULW_ALPHA,
                )
            } != 0,
            "无法更新光标提示窗口"
        );
        if !self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
            app_log!(trace, "进度环已显示。");
        }
        Ok(())
    }
}

fn rgb_components(color: u32) -> [f32; 3] {
    [
        ((color >> 16) & 255) as f32,
        ((color >> 8) & 255) as f32,
        (color & 255) as f32,
    ]
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.hide();
        unsafe {
            if !self.old_bitmap.is_null() && self.old_bitmap as isize != -1 {
                SelectObject(self.dc, self.old_bitmap);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
            }
            UnregisterClassW(CLASS, self.instance);
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        // The follow loop lays the popup out from the physical cursor, not the suggested drag rectangle.
        WM_DPICHANGED => 0,
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> ProgressStyle {
        ProgressStyle {
            width: 25,
            height: 25,
            radius: 5,
            stroke: 3,
            accent: Some(0x4a86e8),
            border: 0xdddddd,
            ..Default::default()
        }
    }

    fn large_style() -> ProgressStyle {
        ProgressStyle {
            width: 32,
            height: 32,
            radius: 10,
            stroke: 4,
            ..style()
        }
    }

    #[test]
    fn dpi_scales_dimensions_and_offset_without_scaling_the_cursor_origin() {
        let work = RECT {
            left: -2560,
            top: -1200,
            right: 0,
            bottom: 200,
        };
        let cursor = POINT { x: -2000, y: -800 };
        for (dpi, width, clearance, radius, half_stroke) in [
            (96, 25, 5, 5.0, 1.5),
            (192, 50, 10, 10.0, 3.0),
            (120, 31, 6, 6.25, 1.875),
        ] {
            let geometry = Geometry::new(style(), dpi);
            let origin = geometry.origin(cursor, work);
            assert_eq!((geometry.width, geometry.height), (width, width));
            let edge = (origin.x - cursor.x) as f32 + width as f32 / 2.0 - radius - half_stroke;
            assert!((edge - clearance as f32).abs() <= 0.5);
            assert_eq!(origin.y + geometry.height / 2, cursor.y);
            assert_eq!(
                (geometry.radius, geometry.half_stroke),
                (radius, half_stroke)
            );
        }
    }

    #[test]
    fn visible_ring_stays_right_of_the_tip_regardless_of_transparent_padding() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let cursor = POINT { x: 600, y: 400 };
        for (width, height) in [(24, 24), (32, 32), (64, 48)] {
            let style = ProgressStyle {
                width,
                height,
                radius: 10,
                stroke: 4,
                ..Default::default()
            };
            for (dpi, dx) in [(96, 17), (144, 26), (192, 34)] {
                let ring = Geometry::new(style, dpi);
                let origin = ring.origin(cursor, work);
                assert_eq!(origin.x + ring.width / 2, cursor.x + dx);
                assert_eq!(origin.y + ring.height / 2, cursor.y);
            }
        }
    }

    #[test]
    fn top_edge_avoids_arrow_tail_and_keeps_popup_inside_work_area() {
        let work = RECT {
            left: -1920,
            top: 40,
            right: 0,
            bottom: 1080,
        };
        let ring = Geometry::new(large_style(), 96);
        for x in [-1920, -960, -1] {
            let origin = ring.origin(POINT { x, y: 40 }, work);
            assert_eq!(origin.y, work.top);
            assert!(origin.x >= work.left && origin.x + ring.width <= work.right);
            let center = origin.x + ring.width / 2;
            if x == work.right - 1 {
                assert!(center + 12 < x);
            } else {
                assert!(center - 12 >= x + 16);
            }
        }
    }

    #[test]
    fn high_dpi_popup_flips_before_the_monitor_boundary() {
        let work = RECT {
            left: 1920,
            top: 0,
            right: 4480,
            bottom: 1360,
        };
        let geometry = Geometry::new(style(), 192);
        // At the last pixel the window's 12px transparent inset takes priority
        // over the requested 10px clearance, keeping the whole canvas on-screen.
        for (x, expected_edge) in [(4460, 4450), (4479, 4468)] {
            let origin = geometry.origin(POINT { x, y: 1359 }, work);
            assert_eq!(origin.x + geometry.width / 2 + 13, expected_edge);
            assert_eq!(origin.y + geometry.height, work.bottom);
            assert!(origin.x >= work.left && origin.x + geometry.width <= work.right);
        }
    }

    #[test]
    fn early_windows_10_monitor_dpi_works_without_thread_exports() -> Result<()> {
        // SetProcessDpiAwareness cannot be undone. Keep this path in a fresh process.
        const CHILD: &str = "SPACE_TRANSLATE_DPI_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "desktop::ring::tests::early_windows_10_monitor_dpi_works_without_thread_exports"])
                .env(CHILD, "1").status()?;
            ensure!(status.success(), "旧版 Windows DPI 兼容测试失败");
            return Ok(());
        }
        let scope = DpiScope::enter_with(None)?;
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTONEAREST) };
        let dpi = scope.dpi(null_mut(), monitor)?;
        assert!(dpi >= 96);
        let observer = DpiScope::enter_with(None)?;
        assert_eq!(observer.dpi(null_mut(), monitor)?, dpi);
        Ok(())
    }

    #[test]
    #[ignore = "使用原生交互桌面，短暂绘制两种 DPI 的进度圈；不操作剪贴板或焦点"]
    fn native_layered_ring_paints_exact_pixels_at_100_and_200_percent() {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_PER_MONITOR_AWARE, GetAwarenessFromDpiAwarenessContext,
            GetWindowDpiAwarenessContext,
        };
        let _desktop = super::super::NATIVE_TEST_LOCK.lock().unwrap();
        let mut ring = Ring::new().unwrap();
        assert_eq!(
            unsafe { GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(ring.hwnd)) },
            DPI_AWARENESS_PER_MONITOR_AWARE,
        );
        let mut cursor = POINT::default();
        assert_ne!(unsafe { GetPhysicalCursorPos(&mut cursor) }, 0);
        let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert_ne!(unsafe { GetMonitorInfoW(monitor, &mut info) }, 0);
        let foreground = unsafe { GetForegroundWindow() };
        let preset = ProgressStyle::default();
        let large = large_style();
        for (style, dpi, side) in [
            (style(), 96, 25),
            (style(), 192, 50),
            (preset, 96, 25),
            (preset, 192, 50),
            (large, 96, 32),
            (large, 192, 64),
        ] {
            let geometry = Geometry::new(style, dpi);
            assert_eq!((geometry.width, geometry.height), (side, side));
            ring.present(250, style, geometry, cursor, info.rcWork)
                .unwrap();
            let pixels = unsafe { slice::from_raw_parts(ring.bits, (side * side) as usize) };
            assert!(pixels.contains(&0));
            assert!(
                pixels.contains(&(0xff000000 | style.accent.unwrap())),
                "前景圆弧没有清晰的实心像素"
            );
            let mut bounds = RECT::default();
            assert_ne!(unsafe { GetWindowRect(ring.hwnd, &mut bounds) }, 0);
            let expected = geometry.origin(cursor, info.rcWork);
            assert_eq!(
                (bounds.left, bounds.top, bounds.right, bounds.bottom),
                (expected.x, expected.y, expected.x + side, expected.y + side)
            );
            assert_eq!(unsafe { GetForegroundWindow() }, foreground);
        }
    }
}
