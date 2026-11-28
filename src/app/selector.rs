//! Controller for the in-slot Stacked Card Deck Selector:
//! - `Win+Alt+Tab` (`slot_select`): replace the focused slot (displaced window moves to a new Space).
//! - `Win+Alt+Shift+Tab` (`slot_fill`): fill an empty region in the active Space without displacing.

use std::sync::atomic::Ordering;

use layout::{EmptySlot, Rect, WindowId};
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
};

use super::App;
use crate::hook::{SEL_MOVED, SEL_OPEN};
use crate::slot_selector::{self, SelectorCard};
use crate::winutil::{title, wid};
use crate::{config, rules, safety};

pub(crate) struct SelectorSession {
    pub(crate) slot_rect: Rect,
    /// `Some(slot)` = fill empty slot mode; `None` = replace focused slot mode.
    pub(crate) fill_slot: Option<EmptySlot>,
    pub(crate) candidates: Vec<WindowId>,
    pub(crate) index: usize,
}

impl App {
    /// Open the in-slot Stacked Card Deck selector over the focused window's slot.
    pub(crate) unsafe fn selector_open(&mut self) {
        if self.selector.is_some() {
            self.selector_step(true);
            return;
        }
        self.sync();
        let Some(fid) = self.ws.cur().focused() else {
            SEL_OPEN.store(false, Ordering::Relaxed);
            return;
        };
        let Some(slot_rect) = self
            .ws
            .cur()
            .layout()
            .into_iter()
            .find(|p| p.id == fid)
            .map(|p| p.rect)
        else {
            SEL_OPEN.store(false, Ordering::Relaxed);
            return;
        };
        self.open_selector_session(slot_rect, None);
    }

    /// Open the in-slot Stacked Card Deck selector over the largest empty slot in the
    /// active Space (fills that empty region without displacing existing windows).
    pub(crate) unsafe fn selector_open_fill(&mut self) {
        if self.selector.is_some() {
            self.selector_step(true);
            return;
        }
        self.sync();
        let slots = self.ws.cur().empty_slots_in_active_space();
        let Some(slot) = slots.into_iter().next() else {
            SEL_OPEN.store(false, Ordering::Relaxed);
            return;
        };
        self.open_selector_session(slot.rect, Some(slot));
    }

    unsafe fn open_selector_session(&mut self, slot_rect: Rect, fill_slot: Option<EmptySlot>) {
        let candidates: Vec<WindowId> = self
            .ws
            .cur()
            .selector_candidates()
            .into_iter()
            .filter(|id| self.map.get(id).is_some_and(|&h| safety::alive(h)))
            .collect();
        self.selector = Some(SelectorSession {
            slot_rect,
            fill_slot,
            candidates,
            index: 0,
        });
        SEL_MOVED.store(false, Ordering::Relaxed);
        SEL_OPEN.store(true, Ordering::Relaxed);
        self.render_selector();
    }

    /// Cycle through the stacked card deck (`forward = true` next, `false` previous).
    pub(crate) unsafe fn selector_step(&mut self, forward: bool) {
        let Some(sess) = self.selector.as_mut() else {
            return;
        };
        let n = sess.candidates.len();
        if n == 0 {
            return;
        }
        sess.index = if forward {
            (sess.index + 1) % n
        } else {
            (sess.index + n - 1) % n
        };
        self.render_selector();
    }

    unsafe fn render_selector(&self) {
        let Some(sess) = self.selector.as_ref() else {
            return;
        };
        let fill_mode = sess.fill_slot.is_some();
        let total = sess.candidates.len();
        if total == 0 {
            slot_selector::show(
                sess.slot_rect,
                None,
                0,
                0,
                self.cfg.overview_colors,
                self.cfg.overview_thumbnails,
                fill_mode,
            );
            return;
        }
        let target = sess.candidates[sess.index];
        let hwnd = self.map.get(&target).copied();
        let (raw, label, minimized) = match hwnd {
            Some(h) => {
                let t = title(h);
                let mode = self.cfg.overview_label;
                let exe = if mode == config::LabelMode::App {
                    rules::exe_name(h)
                } else {
                    None
                };
                let lbl = config::label(mode, &t, exe.as_deref(), &self.cfg.aliases);
                let min = self.hidden.contains(&target) || IsIconic(h).as_bool();
                (h.0 as isize, lbl, min)
            }
            None => (0, String::new(), false),
        };
        slot_selector::show(
            sess.slot_rect,
            Some(SelectorCard {
                hwnd: raw,
                label,
                minimized,
            }),
            sess.index,
            total,
            self.cfg.overview_colors,
            self.cfg.overview_thumbnails,
            fill_mode,
        );
    }

    /// Commit: steal the selected candidate window into the active or empty slot.
    pub(crate) unsafe fn selector_commit(&mut self) {
        SEL_OPEN.store(false, Ordering::Relaxed);
        SEL_MOVED.store(false, Ordering::Relaxed);
        slot_selector::hide();
        let Some(sess) = self.selector.take() else {
            return;
        };
        let Some(&target) = sess.candidates.get(sess.index) else {
            return;
        };
        if let Some(&h) = self.map.get(&target) {
            if self.hidden.remove(&target) || IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
                self.ws.set_hidden(target, false);
            }
        }
        let changed = match sess.fill_slot {
            Some(slot) => self.ws.cur_mut().fill_empty_slot(target, slot),
            None => self.ws.cur_mut().steal_into_slot(target),
        };
        if changed {
            self.apply();
            if let Some(&h) = self.map.get(&target) {
                let prev = self.last_fg;
                let _ = SetForegroundWindow(h);
                let next = wid(h);
                self.last_fg = Some(next);
                if let Some(p) = prev {
                    self.auto_minimize_float(p, next);
                }
            }
        }
    }

    /// Cancel without changing the layout.
    pub(crate) unsafe fn selector_cancel(&mut self) {
        SEL_OPEN.store(false, Ordering::Relaxed);
        SEL_MOVED.store(false, Ordering::Relaxed);
        slot_selector::hide();
        self.selector = None;
    }
}
