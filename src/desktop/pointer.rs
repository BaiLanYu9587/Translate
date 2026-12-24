use super::{CHANGED, Check, Focus, Probe, edit_target::Automation};
use std::{
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU8, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{POINT, RECT},
    UI::WindowsAndMessaging::*,
};

const RELEASE_LIMIT: Duration = Duration::from_secs(1);
const OUTSIDE: &str = "鼠标操作不在原输入框内，或无法确认点击位置";
const CHANGING: &str = "鼠标或焦点持续变化，未能安全完成回填复查";

// Only simple Win32 checks run in the hook. The independent MTA resolves hosted
// controls while the translation worker may be blocked on a network request.
pub(super) struct Observer(mpsc::Sender<Observation>);
struct Observation {
    permit: Weak<Permit>,
    point: Option<RelativePoint>,
    at: Instant,
}

// Save the point relative to the hit window, not a screen coordinate that may
// belong to another widget by the time the MTA receives the event.
struct RelativePoint {
    hwnd: usize,
    offset: POINT,
}

impl RelativePoint {
    fn new(hwnd: windows_sys::Win32::Foundation::HWND, point: POINT) -> Option<Self> {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return None;
        }
        Some(Self {
            hwnd: hwnd as usize,
            offset: POINT {
                x: point.x.checked_sub(rect.left)?,
                y: point.y.checked_sub(rect.top)?,
            },
        })
    }

    fn resolve(&self) -> Option<POINT> {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(self.hwnd as _, &mut rect) } == 0 {
            return None;
        }
        Some(POINT {
            x: rect.left.checked_add(self.offset.x)?,
            y: rect.top.checked_add(self.offset.y)?,
        })
    }
}

impl Observer {
    pub fn start() -> std::io::Result<Self> {
        let (send, receive) = mpsc::channel::<Observation>();
        thread::Builder::new()
            .name("input-observer".into())
            .spawn(move || {
                #[cfg(test)]
                super::e2e::join_fixture_desktop();
                let automation = std::cell::OnceCell::new();
                let _dpi = super::ring::DpiScope::enter();
                for event in receive {
                    let Some(permit) = event.permit.upgrade() else {
                        continue;
                    };
                    if permit.error.get().is_some() {
                        continue;
                    }
                    let _task = permit.task.enter();
                    let verified = event.at.elapsed() < RELEASE_LIMIT
                        && _dpi.is_ok()
                        && automation
                            .get_or_init(Automation::new)
                            .as_ref()
                            .is_some_and(|uia| {
                                permit
                                    .hosted
                                    .as_ref()
                                    .and_then(|probe| probe.identity.get())
                                    .is_some_and(|id| {
                                        if let Some(point) = &event.point {
                                            point.resolve().is_some_and(|point| {
                                                uia.hit_target(permit.focus, id, point)
                                            })
                                        } else {
                                            uia.focus_matches(id)
                                        }
                                    })
                            });
                    if !verified {
                        permit.reject(if event.point.is_some() {
                            OUTSIDE
                        } else {
                            "焦点已切换到其他输入控件，或无法确认原控件"
                        });
                    }
                    permit.pending.fetch_sub(1, Ordering::Release);
                    permit.wake();
                    if !verified {
                        app_log!(
                            debug,
                            "原控件复核失败：{}。",
                            permit.error.get().copied().unwrap_or(CHANGED)
                        );
                    } else if log::max_level() >= log::LevelFilter::Trace
                        && !permit.verified_once.swap(true, Ordering::Relaxed)
                    {
                        app_log!(trace, "首次鼠标或焦点复核通过，仍为原输入框。");
                    }
                    #[cfg(test)]
                    super::e2e::checkpoint(super::e2e::Checkpoint::Observed);
                }
            })?;
        Ok(Self(send))
    }
}

pub(super) struct Permit {
    task: crate::logging::Task,
    verified_once: std::sync::atomic::AtomicBool,
    pub focus: Focus,
    hosted: Option<Arc<Probe>>,
    error: OnceLock<&'static str>,
    buttons: AtomicU8,
    pending: AtomicUsize,
    revision: AtomicUsize,
    notify: mpsc::SyncSender<()>,
}

pub(super) struct Guard {
    pub permit: Arc<Permit>,
    wake: mpsc::Receiver<()>,
}

impl Permit {
    pub fn check(&self) -> Check<()> {
        match self.error.get() {
            Some(reason) => Err(*reason),
            None => Ok(()),
        }
    }

    fn wake(&self) {
        let _ = self.notify.try_send(());
    }

    fn reject(&self, reason: &'static str) {
        let _ = self.error.set(reason);
        self.wake();
    }

    pub fn revoke(&self) {
        self.reject(CHANGED);
    }

    fn observe(self: &Arc<Self>, observer: &Observer, point: Option<RelativePoint>) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        if observer
            .0
            .send(Observation {
                permit: Arc::downgrade(self),
                point,
                at: Instant::now(),
            })
            .is_err()
        {
            self.reject("无法核对输入控件身份");
        }
    }

    pub fn refocus(self: &Arc<Self>, observer: &Observer) {
        if self.hosted.is_some() {
            self.observe(observer, None);
        }
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn record(self: &Arc<Self>, observer: &Observer, message: u32, point: POINT) {
        if self.error.get().is_some() {
            return;
        }
        // Count an event before checking it so the worker cannot commit mid-hook.
        self.pending.fetch_add(1, Ordering::AcqRel);
        self.revision.fetch_add(1, Ordering::Release);
        match message {
            WM_LBUTTONDOWN => {
                self.buttons.fetch_or(1, Ordering::Release);
            }
            WM_LBUTTONUP => {
                self.buttons.fetch_and(!1, Ordering::Release);
            }
            WM_RBUTTONDOWN => {
                self.buttons.fetch_or(2, Ordering::Release);
            }
            WM_RBUTTONUP => {
                self.buttons.fetch_and(!2, Ordering::Release);
            }
            WM_MBUTTONDOWN => {
                self.buttons.fetch_or(4, Ordering::Release);
            }
            WM_MBUTTONUP => {
                self.buttons.fetch_and(!4, Ordering::Release);
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => (),
            _ => self.revoke(),
        }
        let hwnd = window_at(point);
        if self.hosted.is_none() {
            if hwnd as usize != self.focus.focused {
                self.reject(OUTSIDE);
            }
        } else if hwnd as usize != self.focus.foreground
            && unsafe { IsChild(self.focus.foreground as _, hwnd) } == 0
        {
            self.reject(OUTSIDE);
        } else if let Some(relative) = RelativePoint::new(hwnd, point) {
            self.observe(observer, Some(relative));
        } else {
            self.reject(OUTSIDE);
        }
        self.pending.fetch_sub(1, Ordering::Release);
        self.wake();
    }
}

fn window_at(point: POINT) -> windows_sys::Win32::Foundation::HWND {
    #[cfg(test)]
    if let Some(hwnd) = super::e2e::child_at(point.x, point.y) {
        return hwnd as _;
    }
    unsafe { WindowFromPhysicalPoint(point) }
}

impl Guard {
    pub fn new(focus: Focus, hosted: Option<Arc<Probe>>, task: crate::logging::Task) -> Self {
        let (notify, wake) = mpsc::sync_channel(1);
        Self {
            wake,
            permit: Arc::new(Permit {
                task,
                verified_once: std::sync::atomic::AtomicBool::new(false),
                focus,
                hosted,
                notify,
                error: OnceLock::new(),
                buttons: AtomicU8::new(0),
                pending: AtomicUsize::new(0),
                revision: AtomicUsize::new(0),
            }),
        }
    }

    pub fn settled_revision(&self, started: Instant) -> Check<usize> {
        loop {
            self.permit.check()?;
            let revision = self.permit.revision.load(Ordering::Acquire);
            let held = self.permit.buttons.load(Ordering::Acquire) != 0;
            if !held
                && self.permit.pending.load(Ordering::Acquire) == 0
                && revision == self.permit.revision.load(Ordering::Acquire)
            {
                self.permit.check()?;
                return Ok(revision);
            }
            #[cfg(test)]
            if held {
                super::e2e::checkpoint(super::e2e::Checkpoint::WaitingForMouse);
            }
            let Some(remaining) = RELEASE_LIMIT.checked_sub(started.elapsed()) else {
                return Err(if held {
                    "鼠标按键持续按住，未在拖动期间写入"
                } else {
                    CHANGING
                });
            };
            let _ = self.wake.recv_timeout(remaining);
        }
    }
}
