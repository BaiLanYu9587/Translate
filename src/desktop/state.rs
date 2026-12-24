use super::Hotkey;

pub(super) fn cursor_allowed(exclusion: i32, y: Option<i32>) -> bool {
    // An unavailable cursor cancels this tap only when exclusion is enabled.
    exclusion <= 0 || y.is_some_and(|y| y < 0 || y >= exclusion)
}

#[derive(Default)]
pub(super) struct Taps {
    space_down: bool,
    count: u8,
    last_down: Option<u64>,
    last_fire: Option<u64>,
    armed: bool,
}

impl Taps {
    pub(super) fn reset(&mut self) {
        self.count = 0;
        self.last_down = None;
        self.armed = false;
    }

    pub(super) fn idle(&self) -> bool {
        self.count == 0 && !self.space_down
    }

    pub(super) fn cooling_down(&self, now: u64, settings: Hotkey) -> bool {
        self.last_fire
            .is_some_and(|last| now.saturating_sub(last) < settings.cooldown_ms)
    }

    pub(super) fn starts_sequence(&self, now: u64, settings: Hotkey) -> bool {
        !self.space_down
            && !self.cooling_down(now, settings)
            && self
                .last_down
                .is_none_or(|last| now.saturating_sub(last) > settings.interval_ms)
    }

    pub(super) fn cancel_space(&mut self, down: bool) {
        self.space_down = down;
        self.reset();
    }

    pub(super) fn space(&mut self, down: bool, allowed: bool, now: u64, settings: Hotkey) -> bool {
        let was_down = self.space_down;
        self.space_down = down;
        if !allowed || settings.taps == 0 || self.cooling_down(now, settings) {
            self.reset();
            return false;
        }
        if down {
            if was_down {
                return false;
            }
            if self
                .last_down
                .is_none_or(|last| now.saturating_sub(last) > settings.interval_ms)
            {
                self.count = 0;
            }
            self.last_down = Some(now);
            self.count = self.count.saturating_add(1);
            self.armed = self.count >= settings.taps;
            false
        } else if was_down && self.armed {
            self.last_fire = Some(now);
            self.reset();
            true
        } else {
            false
        }
    }
}

// Only a complete rejected gesture warrants a diagnostic. The hook does no
// formatting or I/O; deliver a static reason to the desktop loop.
#[derive(Default)]
pub(super) struct Blocked {
    last: Option<(u64, &'static str)>,
    count: u8,
    pending: Option<&'static str>,
}

impl Blocked {
    pub fn reset(&mut self) {
        self.last = None;
    }

    pub fn observe(
        &mut self,
        reason: Option<&'static str>,
        now: u64,
        settings: Hotkey,
        taps: &Taps,
        thread: u32,
    ) {
        if taps.space_down {
            return;
        }
        let Some(reason) = reason else {
            self.last = None;
            return;
        };
        if self
            .last
            .is_none_or(|(at, old)| old != reason || now.saturating_sub(at) > settings.interval_ms)
        {
            self.count = 0;
        }
        self.last = Some((now, reason));
        self.count = self.count.saturating_add(1);
        if self.count == settings.taps && self.pending.is_none() {
            self.last = None;
            if unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                    thread,
                    super::events::BLOCKED,
                    0,
                    0,
                )
            } != 0
            {
                self.pending = Some(reason);
            }
        }
    }

    pub fn take(&mut self) -> Option<&'static str> {
        self.pending.take()
    }
}

pub(super) fn report_blocked(reason: &'static str) {
    app_log!(debug, "空格连按未触发：{reason}。");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Hotkey {
        Hotkey {
            taps: 3,
            interval_ms: 100,
            cooldown_ms: 500,
            mouse_top_exclusion_px: 0,
            show_progress: false,
            progress: Default::default(),
        }
    }

    fn tap(state: &mut Taps, time: u64) -> bool {
        assert!(!state.space(true, true, time, settings()));
        state.space(false, true, time + 1, settings())
    }

    #[test]
    fn preview_starts_once_on_the_first_physical_press_and_restarts_after_timeout() {
        let mut taps = Taps::default();
        let hotkey = settings();
        assert!(taps.starts_sequence(0, hotkey));
        assert!(!taps.space(true, true, 0, hotkey));
        assert!(!taps.starts_sequence(1, hotkey));
        assert!(!taps.space(false, true, 2, hotkey));
        assert!(!taps.starts_sequence(100, hotkey));
        assert!(taps.starts_sequence(101, hotkey));
        assert!(!tap(&mut taps, 101));
        assert!(!tap(&mut taps, 102));
        assert!(tap(&mut taps, 103));
    }

    #[test]
    fn holding_space_never_becomes_multiple_taps() {
        let mut state = Taps::default();
        for time in 0..20 {
            assert!(!state.space(true, true, time, settings()));
        }
        assert!(!state.space(false, true, 20, settings()));
        assert!(!tap(&mut state, 40));
        assert!(tap(&mut state, 60));
    }

    #[test]
    fn reload_during_a_tap_does_not_lose_the_next_press_or_count_auto_repeat() {
        let mut state = Taps::default();
        assert!(!state.space(true, true, 0, settings()));
        state.cancel_space(false);
        assert!(!tap(&mut state, 10));
        assert!(!tap(&mut state, 20));
        assert!(tap(&mut state, 30));
        state.cancel_space(true);
        assert!(!tap(&mut state, 600));
        assert!(!tap(&mut state, 610));
        assert!(!tap(&mut state, 620));
        assert!(tap(&mut state, 630));
    }

    #[test]
    fn unrelated_key_modifiers_and_exclusion_break_the_sequence() {
        for other_key in [true, false] {
            let mut state = Taps::default();
            assert!(!tap(&mut state, 0));
            assert!(!tap(&mut state, 10));
            if other_key {
                state.reset();
            } else {
                assert!(!state.space(true, false, 15, settings()));
                assert!(!state.space(false, false, 16, settings()));
            }
            assert!(!tap(&mut state, 20));
            assert!(!tap(&mut state, 30));
            assert!(tap(&mut state, 40));
        }
    }

    #[test]
    fn interval_boundary_and_cooldown_are_exact() {
        let mut state = Taps::default();
        assert!(!tap(&mut state, 0));
        assert!(!tap(&mut state, 100));
        assert!(tap(&mut state, 200));
        for time in [300, 400, 500, 600] {
            assert!(!state.starts_sequence(time, settings()));
            assert!(!tap(&mut state, time));
        }
        assert!(!tap(&mut state, 701));
        assert!(!tap(&mut state, 801));
        assert!(tap(&mut state, 901));
    }

    #[test]
    fn timed_out_or_busy_sequences_do_not_leak_into_next_attempt() {
        let mut state = Taps::default();
        assert!(!tap(&mut state, 0));
        assert!(!tap(&mut state, 101));
        assert!(!state.space(true, false, 110, settings()));
        assert!(!state.space(false, false, 111, settings()));
        assert!(!tap(&mut state, 120));
        assert!(!tap(&mut state, 130));
        assert!(tap(&mut state, 140));
    }

    #[test]
    fn exclusion_can_be_disabled_and_preserves_upper_monitors() {
        assert!(cursor_allowed(0, None));
        assert!(cursor_allowed(0, Some(-100)));
        assert!(cursor_allowed(100, Some(-1)));
        assert!(!cursor_allowed(100, Some(0)));
        assert!(!cursor_allowed(100, Some(99)));
        assert!(cursor_allowed(100, Some(100)));
        assert!(!cursor_allowed(100, None));
    }
}
