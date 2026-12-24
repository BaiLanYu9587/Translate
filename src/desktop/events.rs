use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
};

use anyhow::{Result, ensure};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_FAILED},
    System::Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent},
    UI::WindowsAndMessaging::{
        MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_QS_SENDMESSAGE,
        PeekMessageW, QS_ALLINPUT, QS_SENDMESSAGE, WM_APP,
    },
};

pub(super) const TRIGGER: u32 = WM_APP + 1;
pub(super) const INVALIDATED: u32 = WM_APP + 2;
pub(super) const PREVIEW: u32 = WM_APP + 3;
pub(super) const BLOCKED: u32 = WM_APP + 4;
pub(super) const DRAFT_PREVIEW: u32 = WM_APP + 5;

const STOP_REQUESTED: u8 = 1;
const CLIPBOARD_COMMIT: u8 = 2;

struct Wake(HANDLE);

// The event is shared only for signalling; its last owner closes it after every wait ends.
unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}

impl Drop for Wake {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub(crate) struct Stop {
    state: AtomicU8,
    pub(super) changes: tokio::sync::watch::Sender<()>,
    wake: Mutex<Option<Arc<Wake>>>,
}

impl Stop {
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicU8::new(0),
            changes: tokio::sync::watch::channel(()).0,
            wake: Mutex::new(None),
        }
    }

    pub(crate) fn request(&self) {
        self.state.fetch_or(STOP_REQUESTED, Ordering::AcqRel);
        self.changes.send_replace(());
        self.notify();
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.state.load(Ordering::Acquire) & STOP_REQUESTED != 0
    }

    pub(super) fn begin_clipboard_commit(&self) -> Option<ClipboardCommit<'_>> {
        // No interval in which shutdown can miss a commit and still let it start.
        self.state
            .compare_exchange(0, CLIPBOARD_COMMIT, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ClipboardCommit(self))
    }

    fn clipboard_commit_in_progress(&self) -> bool {
        self.state.load(Ordering::Acquire) & CLIPBOARD_COMMIT != 0
    }

    pub(super) fn notify(&self) {
        // Keep the registration alive while signalling, including during concurrent teardown.
        let wake = self.wake.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(wake) = wake.as_ref() {
            assert_ne!(unsafe { SetEvent(wake.0) }, 0, "无法唤醒桌面事件循环");
        }
    }

    pub(super) fn attach(self: &Arc<Self>) -> Result<Registration> {
        // Hooks still post trigger/invalidation messages to this thread's queue.
        unsafe {
            PeekMessageW(&mut MSG::default(), std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        }
        let mut slot = self.wake.lock().unwrap_or_else(|error| error.into_inner());
        ensure!(slot.is_none(), "桌面事件循环已启动");
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        ensure!(!handle.is_null(), "无法创建桌面唤醒事件");
        let wake = Arc::new(Wake(handle));
        *slot = Some(Arc::clone(&wake));
        Ok(Registration {
            stop: Arc::clone(self),
            wake,
        })
    }

    #[cfg(test)]
    pub(super) fn is_attached(&self) -> bool {
        self.wake.lock().unwrap().is_some()
    }
}

pub(super) struct ClipboardCommit<'a>(&'a Stop);
impl Drop for ClipboardCommit<'_> {
    fn drop(&mut self) {
        if self.0.state.fetch_and(!CLIPBOARD_COMMIT, Ordering::AcqRel) & STOP_REQUESTED != 0 {
            self.0.notify();
        }
    }
}

pub(super) struct Registration {
    stop: Arc<Stop>,
    wake: Arc<Wake>,
}

impl Registration {
    pub(super) fn reset(&self) -> Result<()> {
        // Reset BEFORE draining the result channel, so a concurrent send cannot lose its wake.
        ensure!(
            unsafe { ResetEvent(self.wake.0) } != 0,
            "无法重置桌面唤醒事件"
        );
        Ok(())
    }

    pub(super) fn wait(&self) -> Result<()> {
        self.wait_for_messages(QS_ALLINPUT)
    }

    pub(super) fn wait_for_clipboard_commit(&self) -> Result<()> {
        if self.stop.clipboard_commit_in_progress() {
            app_log!(info, "正在等待剪贴板提交或原文恢复完成；完成后自动退出。");
        }
        while self.stop.clipboard_commit_in_progress() {
            #[cfg(test)]
            super::e2e::checkpoint(super::e2e::Checkpoint::WaitingForCommit);
            self.reset()?;
            // EmptyClipboard may synchronously message a window on this thread. Service sent
            // messages only; never accept another posted translation trigger during shutdown.
            unsafe {
                PeekMessageW(
                    &mut MSG::default(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    PM_NOREMOVE | PM_QS_SENDMESSAGE,
                );
            }
            if self.stop.clipboard_commit_in_progress() {
                self.wait_for_messages(QS_SENDMESSAGE)?;
            }
        }
        Ok(())
    }

    fn wait_for_messages(&self, mask: u32) -> Result<()> {
        let status = unsafe {
            MsgWaitForMultipleObjectsEx(1, &self.wake.0, INFINITE, mask, MWMO_INPUTAVAILABLE)
        };
        ensure!(status != WAIT_FAILED, "等待桌面事件失败");
        Ok(())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        *self
            .stop
            .wake
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{GetCurrentThreadId, WaitForSingleObject},
        UI::WindowsAndMessaging::{PM_REMOVE, PostThreadMessageW},
    };

    #[test]
    fn request_wakes_a_blocked_loop_and_late_notifications_are_detached() {
        let stop = Arc::new(Stop::new());
        let (ready, started) = mpsc::sync_channel(0);
        let (done, ended) = mpsc::sync_channel(0);
        let loop_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let registration = loop_stop.attach().unwrap();
            registration.reset().unwrap();
            let weak = Arc::downgrade(&registration.wake);
            ready.send(()).unwrap();
            registration.wait().unwrap();
            assert!(loop_stop.is_requested());
            drop(registration);
            assert!(weak.upgrade().is_none(), "退出后必须释放内核事件");
            done.send(()).unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        stop.request();
        ended.recv_timeout(Duration::from_secs(2)).unwrap();
        stop.notify();
        assert!(!stop.is_attached());
        worker.join().unwrap();
    }

    #[test]
    fn stop_rejects_new_commits_even_after_an_earlier_commit_finishes() {
        let stop = Stop::new();
        let commit = stop.begin_clipboard_commit().unwrap();
        stop.request();
        assert!(stop.begin_clipboard_commit().is_none());
        drop(commit);
        assert!(stop.is_requested());
        assert!(stop.begin_clipboard_commit().is_none());
    }

    #[test]
    fn startup_cannot_lose_an_earlier_stop_request() {
        let stop = Arc::new(Stop::new());
        stop.request();
        let thread = thread::spawn(move || {
            let _registration = stop.attach().unwrap();
            assert!(stop.is_requested());
        });
        thread.join().unwrap();
    }

    #[test]
    fn saturated_and_already_seen_messages_cannot_hide_kernel_notifications() {
        thread::spawn(|| {
            let stop = Arc::new(Stop::new());
            let registration = stop.attach().unwrap();
            let thread = unsafe { GetCurrentThreadId() };
            let mut count = 0;
            while count < 20_000 && unsafe { PostThreadMessageW(thread, WM_APP + 99, 0, 0) } != 0 {
                count += 1;
            }
            assert!(count > 0 && count < 20_000, "测试必须填满线程消息队列");
            let mut message = MSG::default();
            assert_ne!(
                unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) },
                0
            );
            registration.reset().unwrap();
            assert_eq!(
                unsafe {
                    MsgWaitForMultipleObjectsEx(
                        1,
                        &registration.wake.0,
                        0,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    )
                },
                WAIT_OBJECT_0 + 1,
                "已查看但未取出的消息仍需唤醒循环"
            );
            for request_stop in [false, true] {
                registration.reset().unwrap();
                if request_stop {
                    stop.request();
                } else {
                    stop.notify();
                }
                // Windows may report the pending message first; the loop drains results on either wake.
                assert_eq!(stop.is_requested(), request_stop);
                assert_eq!(
                    unsafe { WaitForSingleObject(registration.wake.0, 0) },
                    WAIT_OBJECT_0,
                    "消息队列已满时，内核结果/退出事件仍须处于有信号状态"
                );
            }
            while unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0
            {
            }
        })
        .join()
        .unwrap();
    }
}
