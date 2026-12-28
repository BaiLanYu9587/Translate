use std::{
    io::Error,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS},
        System::{
            StationsAndDesktops::*,
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::WindowsAndMessaging::{
            CWF_CREATE_ONLY, WINSTA_ACCESSCLIPBOARD, WINSTA_ACCESSGLOBALATOMS, WINSTA_CREATEDESKTOP,
            WINSTA_READATTRIBUTES,
        },
    },
    core::w,
};

const STATION_ACCESS: u32 = (WINSTA_ACCESSCLIPBOARD
    | WINSTA_ACCESSGLOBALATOMS
    | WINSTA_CREATEDESKTOP
    | WINSTA_READATTRIBUTES) as u32;

fn create_station() -> HWINSTA {
    let name: Vec<_> = format!("SpaceTranslate.E2E.{}", unsafe { GetCurrentProcessId() })
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let station = unsafe { CreateWindowStationW(name.as_ptr(), CWF_CREATE_ONLY, STATION_ACCESS, null()) };
    if !station.is_null() {
        return station;
    }
    let named = Error::last_os_error();
    if named.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
        panic!("CreateWindowStationW 创建命名测试窗口站失败: {named}");
    }

    // A system-assigned name can refer to an existing service station. Never reopen it.
    let station = unsafe { CreateWindowStationW(null(), CWF_CREATE_ONLY, STATION_ACCESS, null()) };
    if station.is_null() {
        let assigned = Error::last_os_error();
        let reason = if assigned.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
            "系统分配的服务窗口站已存在，拒绝共享"
        } else {
            "无法创建独立窗口站"
        };
        panic!(
            "CreateWindowStationW 命名窗口站: {named}; 系统分配窗口站: {assigned}。{reason}，请在允许创建新命名窗口站的独立测试会话中运行"
        );
    }
    station
}

pub(super) fn join_desktop(desktop: HDESK) {
    if unsafe { SetThreadDesktop(desktop) } == 0 {
        panic!("SetThreadDesktop 加入测试桌面失败: {}", Error::last_os_error());
    }
}

pub(super) struct PrivateStation {
    previous_station: HWINSTA,
    previous_desktop: HDESK,
    station: HWINSTA,
    pub(super) desktop: HDESK,
}

impl PrivateStation {
    pub(super) fn new() -> Self {
        unsafe {
            let previous_station = GetProcessWindowStation();
            if previous_station.is_null() {
                panic!("GetProcessWindowStation 失败: {}", Error::last_os_error());
            }
            let previous_desktop = GetThreadDesktop(GetCurrentThreadId());
            if previous_desktop.is_null() {
                panic!("GetThreadDesktop 失败: {}", Error::last_os_error());
            }
            let station = create_station();
            if SetProcessWindowStation(station) == 0 {
                let error = Error::last_os_error();
                if CloseWindowStation(station) == 0 {
                    eprintln!("CloseWindowStation 失败: {}", Error::last_os_error());
                }
                panic!("SetProcessWindowStation 设置测试窗口站失败: {error}");
            }
            let mut fixture = Self {
                previous_station,
                previous_desktop,
                station,
                desktop: null_mut(),
            };
            fixture.desktop = CreateDesktopW(
                w!("Workflow"),
                null(),
                null(),
                0,
                DESKTOP_CREATEWINDOW
                    | DESKTOP_HOOKCONTROL
                    | DESKTOP_READOBJECTS
                    | DESKTOP_WRITEOBJECTS
                    | DESKTOP_ENUMERATE
                    | DESKTOP_CREATEMENU,
                null(),
            );
            if fixture.desktop.is_null() {
                panic!("CreateDesktopW 创建测试桌面失败: {}", Error::last_os_error());
            }
            join_desktop(fixture.desktop);
            fixture
        }
    }
}

impl Drop for PrivateStation {
    fn drop(&mut self) {
        let mut failed = false;
        let mut check = |result: i32, operation: &str| {
            if result == 0 {
                eprintln!("{operation} 失败: {}", Error::last_os_error());
                failed = true;
            }
        };
        unsafe {
            // The original desktop belongs to the original process window station.
            check(SetProcessWindowStation(self.previous_station), "SetProcessWindowStation");
            if !self.desktop.is_null() {
                check(SetThreadDesktop(self.previous_desktop), "SetThreadDesktop");
                check(CloseDesktop(self.desktop), "CloseDesktop");
            }
            check(CloseWindowStation(self.station), "CloseWindowStation");
        }
        assert!(!failed || std::thread::panicking(), "测试窗口站清理失败");
    }
}
