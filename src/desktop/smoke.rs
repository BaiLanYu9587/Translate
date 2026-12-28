use super::*;
use std::time::Duration;
use windows_sys::{
    Win32::System::DataExchange::{
        CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardOwner, OpenClipboard,
    },
    core::w,
};

#[test]
fn preview_hint_requires_a_fresh_identity_matching_editor_rules_and_copy() {
    let focus = Focus {
        foreground: 1,
        focused: 2,
        process: 3,
        thread: 4,
    };
    let rules = Arc::new(input_rules::Rules::new(&[]));
    let probe = Probe::new(focus, &rules, 9, PreviewKind::Host(100));
    let (sender, receiver) = mpsc::channel();
    let output = WorkerOutput { name: "预采集", sender, stop: Arc::new(Stop::new()) };
    assert!(!probe.reusable_host(101));
    probe.mark_ready(&output);
    assert!(!probe.defer_trigger());
    assert!(receiver.try_recv().is_err());
    assert!(!probe.reusable_host(102));
    probe.identity.set(Box::new([42])).unwrap();
    assert!(probe.reusable_host(103));
    assert!(!probe.reusable_host(2000));
    assert!(probe.matches(Some(focus), &rules, 9));
    assert!(!probe.matches(Some(focus), &rules, 10));
    assert!(!probe.matches(
        Some(Focus {
            focused: 5,
            ..focus
        }),
        &rules,
        9
    ));
    assert!(!probe.matches(Some(focus), &Arc::new(input_rules::Rules::new(&[])), 9));
    let copy = Probe::new(focus, &rules, 9, PreviewKind::Selection);
    copy.identity.set(Box::new([42])).unwrap();
    assert!(copy.defer_trigger());
    copy.mark_ready(&output);
    copy.mark_ready(&output);
    assert!(matches!(receiver.try_recv(), Ok(WorkerEvent::PreviewReady(id)) if id.ptr_eq(&Arc::downgrade(&copy))));
    assert!(receiver.try_recv().is_err());
    assert!(!copy.reusable_host(100));
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

struct OpenClipboardGuard;
impl OpenClipboardGuard {
    fn open(owner: HWND) -> Option<Self> {
        if unsafe { OpenClipboard(owner) } != 0 {
            Some(Self)
        } else {
            None
        }
    }
}
impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

struct ClipboardFixture {
    owner: HWND,
    initial_sequence: u32,
    owned_sequence: Option<u32>,
}
impl ClipboardFixture {
    fn empty(owner: HWND) -> Self {
        let _open = OpenClipboardGuard::open(owner).expect("无法锁定测试剪贴板");
        assert_eq!(
            unsafe { CountClipboardFormats() },
            0,
            "剪贴板不是空的；为保护已有数据，请仅在专用测试桌面清空剪贴板后运行"
        );
        Self {
            owner,
            initial_sequence: clipboard::sequence(),
            owned_sequence: None,
        }
    }

    fn remember_owned_sequence(&mut self) {
        if let Some(_open) = OpenClipboardGuard::open(self.owner) {
            if unsafe { GetClipboardOwner() } == self.owner {
                self.owned_sequence = Some(clipboard::sequence());
            }
        }
    }
}
impl Drop for ClipboardFixture {
    fn drop(&mut self) {
        if let Some(_open) = OpenClipboardGuard::open(self.owner) {
            if self.owned_sequence == Some(clipboard::sequence())
                && unsafe { GetClipboardOwner() } == self.owner
            {
                unsafe {
                    EmptyClipboard();
                }
            }
        }
    }
}

fn pump_messages() {
    let mut message = MSG::default();
    while unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0 {
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[test]
#[ignore = "使用系统剪贴板；只在独立窗口站或空剪贴板的专用桌面运行"]
fn native_clipboard_commit_uses_closed_version() {
    let _desktop = NATIVE_TEST_LOCK.lock().unwrap();
    let ring = Ring::new().unwrap();
    let mut fixture = ClipboardFixture::empty(ring.hwnd);
    let result = clipboard::publish(
        ring.hwnd,
        "译文 🌍",
        None,
        fixture.initial_sequence,
        &Stop::new(),
    );
    fixture.remember_owned_sequence();
    let version = result.unwrap().expect("剪贴板在测试中被更改");
    assert!(
        clipboard::owns_version(ring.hwnd, version),
        "应接受关闭剪贴板后的译文版本"
    );
    assert!(
        !clipboard::owns_version(null_mut(), version),
        "应拒绝不匹配的所有者"
    );
    assert_eq!(
        clipboard::read(ring.hwnd, version, || true)
            .unwrap()
            .unwrap()
            .0,
        "译文 🌍"
    );

    let result = clipboard::publish(
        ring.hwnd,
        "新的内容",
        None,
        clipboard::sequence(),
        &Stop::new(),
    );
    fixture.remember_owned_sequence();
    let next = result.unwrap().expect("剪贴板在测试中被更改");
    assert!(
        !clipboard::owns_version(ring.hwnd, version),
        "应拒绝被后续内容替换的版本"
    );
    assert!(clipboard::owns_version(ring.hwnd, next));
}

#[test]
#[ignore = "需要交互桌面；不读取或修改剪贴板，运行时不要操作键鼠"]
fn native_overlay_keeps_foreground_and_focus() {
    let _desktop = NATIVE_TEST_LOCK.lock().unwrap();
    let mut ring = Ring::new().unwrap();
    let config = Hotkey {
        taps: 3,
        interval_ms: 300,
        cooldown_ms: 1000,
        mouse_top_exclusion_px: 0,
        show_progress: true,
        progress: Default::default(),
    };
    let hooks = Hooks::install(Arc::new(RwLock::new(Settings::new(config, &[]))), config).unwrap();
    pump_messages();
    let before = (unsafe { GetForegroundWindow() }, Focus::capture());
    for phase in [0, 250, 500, 750] {
        ring.update(phase, config.progress).unwrap();
        pump_messages();
        assert_ne!(unsafe { IsWindowVisible(ring.hwnd) }, 0);
        assert!(
            (unsafe { GetForegroundWindow() }, Focus::capture()) == before,
            "进度环抢走了前台或输入焦点"
        );
    }
    let style = crate::config::ProgressStyle {
        width: 29,
        height: 21,
        radius: 6,
        stroke: 3,
        accent: Some(0x4a86e8),
        ..Default::default()
    };
    ring.update(900, style).unwrap();
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(ring.hwnd) };
    assert_ne!(dpi, 0);
    let scale = |dip: i32| (dip as f32 * dpi as f32 / 96.0).round() as i32;
    let mut bounds = windows_sys::Win32::Foundation::RECT::default();
    assert_ne!(unsafe { GetWindowRect(ring.hwnd, &mut bounds) }, 0);
    assert_eq!(
        (bounds.right - bounds.left, bounds.bottom - bounds.top),
        (scale(29), scale(21))
    );
    assert!((unsafe { GetForegroundWindow() }, Focus::capture()) == before);
    ring.hide();
    assert_eq!(unsafe { IsWindowVisible(ring.hwnd) }, 0);
    drop(hooks);
    pump_messages();
    assert!(
        (unsafe { GetForegroundWindow() }, Focus::capture()) == before,
        "卸载钩子后输入焦点发生变化"
    );
}

fn test_settings(show_progress: bool) -> Settings {
    Settings::new(
        Hotkey {
            taps: 3,
            interval_ms: 300,
            cooldown_ms: 1000,
            mouse_top_exclusion_px: 0,
            show_progress,
            progress: Default::default(),
        },
        &[],
    )
}

struct RequestStopOnDrop(Arc<Stop>);

impl Drop for RequestStopOnDrop {
    fn drop(&mut self) {
        self.0.request();
    }
}

#[test]
fn desktop_stop_before_startup_never_starts_a_job() {
    let stop = Arc::new(Stop::new());
    stop.request();
    run(
        Arc::new(RwLock::new(test_settings(false))),
        stop,
        |_, _, _| panic!("启动前退出不应调用翻译"),
    )
    .unwrap();
}

#[test]
#[ignore = "需要 Windows 桌面；不注入输入、不读取或修改剪贴板，运行时不要操作键鼠"]
fn native_idle_desktop_starts_and_stops_without_input_or_clipboard() {
    let _desktop = NATIVE_TEST_LOCK.lock().unwrap();
    for progress in [false, true] {
        let stop = Arc::new(Stop::new());
        let _cleanup = RequestStopOnDrop(Arc::clone(&stop));
        DESKTOP_TIMER_TICKS.store(0, std::sync::atomic::Ordering::Relaxed);
        let loop_stop = Arc::clone(&stop);
        let (done, ended) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let outcome = run(
                Arc::new(RwLock::new(test_settings(progress))),
                loop_stop,
                |_, _, _| panic!("空闲桌面不应调用翻译或读取剪贴板"),
            );
            done.send(outcome).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !stop.is_attached() {
            match ended.recv_timeout(Duration::from_millis(5)) {
                Ok(outcome) => panic!("桌面循环提前退出：{outcome:?}"),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("桌面线程已退出"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            assert!(Instant::now() < deadline, "桌面循环未完成启动");
        }
        assert!(matches!(
            ended.recv_timeout(Duration::from_millis(80)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(
            DESKTOP_TIMER_TICKS.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "空闲事件循环不应收到周期性计时器消息"
        );
        stop.request();
        ended.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        worker.join().unwrap();
        assert!(!stop.is_attached());
        stop.request();
    }
}

fn take_animation_timer(hwnd: HWND) -> bool {
    let mut message = MSG::default();
    unsafe { PeekMessageW(&mut message, hwnd, WM_TIMER, WM_TIMER, PM_REMOVE) != 0 }
}

fn assert_no_animation_timer(hwnd: HWND) {
    // KillTimer does not remove an already queued WM_TIMER.
    while take_animation_timer(hwnd) {}
    unsafe {
        MsgWaitForMultipleObjects(0, null(), 0, 100, QS_TIMER);
    }
    assert!(!take_animation_timer(hwnd), "隐藏后动画计时器仍在运行");
}

#[test]
#[ignore = "需要 Windows 桌面；短暂显示进度圈，不注入输入、不操作剪贴板或焦点"]
fn native_progress_timer_exists_only_for_visible_live_jobs() {
    let _desktop = NATIVE_TEST_LOCK.lock().unwrap();
    let mut ring = Ring::new().unwrap();
    let style = crate::config::ProgressStyle {
        interval_ms: 40,
        ..Default::default()
    };
    let mut active = Active {
        pending: Pending {
            task: Task::default(),
            revision: 0,
            clipboard_sequence: 0,
            focus: Some(Focus {
                foreground: 0,
                focused: 0,
                thread: 0,
                process: 0,
            }),
            show_progress: false,
        },
        stale: false,
        progress: false,
    };
    update_progress(&mut ring, None, 0, style);
    update_progress(&mut ring, Some(&mut active), 0, style);
    assert_eq!(ring.timer_interval(), None);
    assert_eq!(unsafe { IsWindowVisible(ring.hwnd) }, 0);
    assert_no_animation_timer(ring.hwnd);

    active.progress = true;
    update_progress(&mut ring, Some(&mut active), 0, style);
    assert_eq!(ring.timer_interval(), Some(40));
    assert_ne!(unsafe { IsWindowVisible(ring.hwnd) }, 0);
    unsafe {
        MsgWaitForMultipleObjects(0, null(), 0, 1000, QS_TIMER);
    }
    assert!(take_animation_timer(ring.hwnd), "进度动画未按配置启动");

    active.stale = true;
    update_progress(&mut ring, Some(&mut active), 100, style);
    assert_eq!(ring.timer_interval(), None);
    assert_eq!(unsafe { IsWindowVisible(ring.hwnd) }, 0);
    assert_no_animation_timer(ring.hwnd);

    active.stale = false;
    let slower = crate::config::ProgressStyle {
        interval_ms: 75,
        ..style
    };
    update_progress(&mut ring, Some(&mut active), 200, slower);
    assert_eq!(ring.timer_interval(), Some(75));
    update_progress(&mut ring, None, 250, slower);
    assert_eq!(ring.timer_interval(), None);
    assert_no_animation_timer(ring.hwnd);

    update_progress(&mut ring, Some(&mut active), 300, style);
    assert_eq!(ring.timer_interval(), Some(40));
    // Losing the native presentation target must disable progress without aborting translation.
    assert_ne!(unsafe { DestroyWindow(ring.hwnd) }, 0);
    update_progress(&mut ring, Some(&mut active), 350, style);
    assert!(!active.progress);
    assert_eq!(ring.timer_interval(), None);
    ring.hwnd = null_mut();
}

#[test]
fn history_context_uses_the_captured_window_and_omits_unreliable_identity() {
    let _desktop = NATIVE_TEST_LOCK.lock().unwrap();
    super::context::start();
    let hidden = |title| {
        let window = Window(unsafe {
            CreateWindowExW(
                0,
                w!("STATIC"),
                title,
                WS_OVERLAPPED,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        });
        assert!(!window.0.is_null());
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(window.0, &mut process) };
        let focus = Focus {
            foreground: window.0 as usize,
            focused: window.0 as usize,
            thread,
            process,
        };
        (window, focus)
    };
    let caption = w!("捕获的原标题 🦀 @ 测试账号");
    let (first, target) = hidden(caption);
    let (_second, other) = hidden(caption);
    let context = |focus: Focus| {
        super::context::capture(focus, focus.history_title()?)?
            .resolve(Some(&super::context::Evidence::native()))
    };
    let (identifier, title) = context(target).unwrap();
    assert_eq!(title, "捕获的原标题 🦀 @ 测试账号");
    for caption in [
        w!("[12] 捕获的原标题 🦀 @ 测试账号"),
        w!("【9】 捕获的原标题 🦀 @ 测试账号 [１３+]"),
    ] {
        assert_ne!(unsafe { SetWindowTextW(first.0, caption) }, 0);
        let (updated_identifier, updated_title) = context(target).unwrap();
        assert_eq!(updated_identifier, identifier);
        assert_eq!(updated_title, title);
    }
    let (other_identifier, other_title) = context(other).unwrap();
    assert_ne!(identifier, other_identifier, "同一应用的同名窗口也必须分开");
    assert_eq!(other_title, title);
    assert!(
        context(Focus {
            process: target.process.wrapping_add(1),
            ..target
        })
        .is_none()
    );
    unsafe {
        SetWindowTextW(first.0, w!(""));
    }
    assert!(context(target).is_none(), "无可靠标题时不能保存历史");
    drop(first);
    assert!(context(target).is_none(), "已销毁的目标不能替换为当前窗口");
    super::context::stop();
}

#[test]
fn worker_exit_wakes_the_loop_even_after_a_panic() {
    let stop = Arc::new(Stop::new());
    let (done, ended) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let registration = stop.attach().unwrap();
        registration.reset().unwrap();
        let (sender, receiver) = mpsc::channel();
        let worker_stop = Arc::clone(&stop);
        let translation = thread::spawn(move || {
            let _output = WorkerOutput {
                name: "翻译工作线程",
                sender,
                stop: worker_stop,
            };
            panic!("模拟翻译线程异常退出");
        });
        registration.wait().unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(WorkerEvent::Exited("翻译工作线程"))
        ));
        assert!(translation.join().is_err());
        done.send(()).unwrap();
    });
    ended.recv_timeout(Duration::from_secs(2)).unwrap();
    worker.join().unwrap();
}

#[test]
fn late_worker_result_is_dropped_after_loop_teardown() {
    let worker = thread::spawn(|| {
        let stop = Arc::new(Stop::new());
        let registration = stop.attach().unwrap();
        let (sender, receiver) = mpsc::channel();
        let output = WorkerOutput {
            name: "翻译工作线程",
            sender,
            stop: Arc::clone(&stop),
        };
        drop(registration);
        drop(receiver);
        assert!(!output.send(WorkerEvent::Complete));
        drop(output);
        stop.notify();
        assert!(!stop.is_attached());
    });
    worker.join().unwrap();
}

#[test]
fn worker_results_are_drained_after_coalesced_kernel_notifications() {
    thread::spawn(|| {
        let stop = Arc::new(Stop::new());
        let registration = stop.attach().unwrap();
        let (sender, receiver) = mpsc::channel();
        let output = WorkerOutput {
            name: "翻译工作线程",
            sender,
            stop: Arc::clone(&stop),
        };
        registration.reset().unwrap();
        assert!(output.send(WorkerEvent::Complete));
        drop(output);
        registration.wait().unwrap();
        assert!(matches!(receiver.try_recv(), Ok(WorkerEvent::Complete)));
        assert!(matches!(
            receiver.try_recv(),
            Ok(WorkerEvent::Exited("翻译工作线程"))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    })
    .join()
    .unwrap();
}
