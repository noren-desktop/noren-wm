//! Snap layouts: drag a window to the top edge of the screen to show the preset menu;
//! release over a zone to place the window there. Other zones in the same preset show
//! a list of open windows (Snap Assist); click a window to place it in a zone.
//!
//! Flow:
//!  1. EVENT_SYSTEM_MOVESIZESTART -> `snap_drag_start`: start tracking the cursor
//!     with a timer (`tick_snap_drag`). Edge drags (resize) are detected by the
//!     size change and ignored.
//!  2. Cursor enters the trigger band at the top edge -> show the menu (snap_menu.rs);
//!     highlight the zone under the cursor. Hide the menu again when the cursor moves away.
//!  3. EVENT_SYSTEM_MOVESIZEEND -> `snap_drag_end`: if the menu is visible and the
//!     cursor is over a zone, apply the preset (`Workspaces::apply_snap`); otherwise
//!     process the drag as usual (swap positions / move divider, mouse.rs).
//!  4. Empty zones become slots in the strip. If `snap_assist` is enabled, show a
//!     window list (snap_slots.rs) above each slot. Selecting a window calls
//!     `snap_assist_pick`. The session ends when all slots are filled, or is canceled
//!     (Esc, close button, outside click, keyboard shortcut, overview, new drag);
//!     remaining slots are removed so those zones stay empty.

use std::sync::atomic::Ordering;

use layout::{EmptySlot, Rect, WindowId};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
#[allow(unused_imports)]
use windows::Win32::UI::Input::KeyboardAndMouse::*;
#[allow(unused_imports)]
use windows::Win32::UI::WindowsAndMessaging::*;

use super::App;
use crate::consts::{DIRS, EVENT_DEBOUNCE_MS, SNAP_TICK_MS};
use crate::hook::{SNAP_MENU_OPEN, SNAP_OPEN};
use crate::winutil::{bounds, ext_bounds, title, wid, Bounds};
use crate::{config, pick_overlay, rules, safety, snap_menu, snap_slots, tray};

/// Distance (pixels) from the menu panel still considered "inside" so it does not
/// disappear when the cursor strays slightly outside.
const MENU_MARGIN: i32 = 24;
/// Minimum movement (pixels) before a drag is considered to move a window, and
/// maximum size difference before it is treated as an edge drag (resize).
const MOVE_TOL: i32 = 6;

/// Window drag currently tracked for the snap layouts menu (and empty-slot drop for floating windows).
pub(crate) struct SnapDrag {
    id: WindowId,
    hwnd: HWND,
    is_float: bool,
    icon: isize,
    /// Frame bounds when the drag started.
    start: Bounds,
    /// Menu layout, if currently visible.
    menu: Option<snap_menu::MenuLayout>,
    /// Zone (preset, zone) under the cursor.
    hover: Option<(usize, usize)>,
    /// Empty slot in the active Space currently hovered by a dragged floating window.
    hover_empty: Option<EmptySlot>,
    /// Esc pressed during the drag: drag was canceled; do not apply anything.
    cancelled: bool,
}

/// Window-list session for empty zones.
pub(crate) struct SnapAssist {
    /// Windows already occupying zones in this preset (for focus tracking).
    members: Vec<WindowId>,
    /// Unfilled slots.
    slots: Vec<WindowId>,
}

/// Keyboard-driven Snap Layouts menu (`Win+Z`).
pub(crate) struct SnapMenuKb {
    target: WindowId,
    menu: snap_menu::MenuLayout,
    selected: (usize, usize),
}

impl App {
    /// A window drag started.
    pub(crate) unsafe fn snap_drag_start(&mut self, hwnd: HWND) {
        if !self.cfg.snap_layouts_enabled
            || self.cfg.snap_layouts.is_empty()
            || self.overview.is_some()
            || tray::PAUSED.load(Ordering::Relaxed)
        {
            return;
        }
        let id = wid(hwnd);
        let is_float = self.floating.contains_key(&id);
        let tiled_here = self.ws.workspace_of(id) == Some(self.ws.active())
            && !self.hidden.contains(&id)
            && !self.parked.contains(&id);
        if !is_float && !tiled_here {
            return;
        }
        // A new drag cancels the previous session; do not call apply(): the
        // dragged window must not be pulled back to its original position.
        self.snap_reset(false);
        self.snap_drag = Some(SnapDrag {
            id,
            hwnd,
            is_float,
            icon: if is_float {
                pick_overlay::window_icon(hwnd)
            } else {
                0
            },
            start: bounds(ext_bounds(hwnd)),
            menu: None,
            hover: None,
            hover_empty: None,
            cancelled: false,
        });
        if self.snap_timer == 0 {
            self.snap_timer = SetTimer(None, 0, SNAP_TICK_MS, None);
        }
    }

    /// Stop tracking the drag: hide the menu / empty-slot highlight and stop the timer.
    unsafe fn snap_stop_drag(&mut self) {
        let had_empty = self
            .snap_drag
            .as_ref()
            .is_some_and(|d| d.hover_empty.is_some());
        self.snap_drag = None;
        snap_menu::hide();
        if had_empty && self.pick.is_none() {
            pick_overlay::hide();
        }
        if self.snap_timer != 0 {
            let _ = KillTimer(None, self.snap_timer);
            self.snap_timer = 0;
        }
    }

    /// Stop the drag, keyboard menu, and window-list session (pause, config reload, new drag).
    pub(crate) unsafe fn snap_reset(&mut self, apply: bool) {
        self.snap_menu_kb_cancel();
        self.snap_stop_drag();
        if self.snap_assist.is_some() {
            self.snap_assist_end(apply);
        }
    }

    unsafe fn snap_show_menu(&mut self, work: Rect) {
        let scale = GetDpiForSystem() as f32 / 96.0;
        let menu = snap_menu::layout_menu(work, &self.cfg.snap_layouts, scale);
        let names: Vec<String> = self
            .cfg
            .snap_layouts
            .iter()
            .map(|p| p.name.clone())
            .collect();
        snap_menu::show(menu.clone(), names, self.cfg.overview_colors);
        if let Some(d) = self.snap_drag.as_mut() {
            d.menu = Some(menu);
            d.hover = None;
        }
    }

    unsafe fn snap_hide_menu(&mut self) {
        snap_menu::hide();
        if let Some(d) = self.snap_drag.as_mut() {
            d.menu = None;
            d.hover = None;
        }
    }

    /// Called by the timer during a drag: show / hide the menu and highlight the zone.
    pub(crate) unsafe fn tick_snap_drag(&mut self) {
        let Some(d) = self.snap_drag.as_ref() else {
            self.snap_stop_drag();
            return;
        };
        let (hwnd, start, cancelled) = (d.hwnd, d.start, d.cancelled);
        if tray::PAUSED.load(Ordering::Relaxed)
            || self.overview.is_some()
            || !safety::alive(hwnd)
        {
            self.snap_stop_drag();
            return;
        }
        if cancelled {
            return;
        }
        if GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 {
            // Esc cancels the drag in Windows: do not apply a preset on release.
            self.snap_hide_menu();
            if let Some(d) = self.snap_drag.as_mut() {
                d.cancelled = true;
            }
            return;
        }
        let now = bounds(ext_bounds(hwnd));
        let size_changed = ((now.2 - now.0) - (start.2 - start.0)).abs() > MOVE_TOL
            || ((now.3 - now.1) - (start.3 - start.1)).abs() > MOVE_TOL;
        if size_changed {
            // A window edge was dragged (resize), not moved: this menu does not handle it.
            self.snap_stop_drag();
            return;
        }
        if GetAsyncKeyState(VK_LBUTTON.0 as i32) >= 0 {
            return; // Left mouse button is not pressed (e.g. keyboard navigation).
        }
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return;
        }
        let work = self.effective_work_area();
        let in_band = pt.y < work.y + self.cfg.snap_trigger
            && pt.x >= work.x
            && pt.x < work.x + work.w;
        let moved = (now.0 - start.0).abs() > MOVE_TOL || (now.1 - start.1).abs() > MOVE_TOL;

        let shown = self
            .snap_drag
            .as_ref()
            .map_or(false, |d| d.menu.is_some());
        if !shown {
            if moved && in_band {
                if self
                    .snap_drag
                    .as_mut()
                    .and_then(|d| d.hover_empty.take())
                    .is_some()
                    && self.pick.is_none()
                {
                    pick_overlay::hide();
                }
                self.snap_show_menu(work);
                return;
            }
            // Floating window dragged over an empty region in the active Space: show a
            // translucent drop-target preview so releasing snaps it into that empty slot.
            let (is_float, icon, prev_empty) = self
                .snap_drag
                .as_ref()
                .map_or((false, 0, None), |d| (d.is_float, d.icon, d.hover_empty));
            if is_float && moved && self.pick.is_none() {
                let hit_slot = self
                    .ws
                    .cur()
                    .empty_slots_in_active_space()
                    .into_iter()
                    .find(|s| {
                        pt.x >= s.rect.x
                            && pt.x < s.rect.x + s.rect.w
                            && pt.y >= s.rect.y
                            && pt.y < s.rect.y + s.rect.h
                    });
                if hit_slot != prev_empty {
                    if let Some(d) = self.snap_drag.as_mut() {
                        d.hover_empty = hit_slot;
                    }
                    if let Some(slot) = hit_slot {
                        let color = self
                            .cfg
                            .join_border
                            .or(self.focus_border)
                            .map(crate::theme::resolve_border_color)
                            .unwrap_or_else(|| {
                                crate::theme::Palette::resolve(self.cfg.overview_colors).accent
                            });
                        pick_overlay::show(slot.rect, color, icon);
                    } else {
                        pick_overlay::hide();
                    }
                }
            }
            return;
        }
        // Menu is visible: keep it open while the cursor is over the menu or trigger band.
        let (hover, keep) = {
            let Some(m) = self.snap_drag.as_ref().and_then(|d| d.menu.as_ref()) else {
                return;
            };
            let hover = snap_menu::hit(m, pt.x, pt.y);
            let keep = hover.is_some()
                || snap_menu::inside(m, pt.x, pt.y, MENU_MARGIN)
                || pt.y < work.y + self.cfg.snap_trigger;
            (hover, keep)
        };
        if !keep {
            self.snap_hide_menu();
            return;
        }
        if let Some(d) = self.snap_drag.as_mut() {
            if d.hover != hover {
                d.hover = hover;
                snap_menu::set_hover(hover);
            }
        }
    }

    /// Drag ended. True if it was used to apply a preset or drop a floating window
    /// into an empty slot (caller need not process it as a swap / divider move).
    pub(crate) unsafe fn snap_drag_end(&mut self, hwnd: HWND) -> bool {
        let Some(d) = self.snap_drag.take() else {
            return false;
        };
        if d.hover_empty.is_some() && self.pick.is_none() {
            pick_overlay::hide();
        }
        self.snap_stop_drag(); // Hide the menu and stop the timer.
        if d.id != wid(hwnd) || d.cancelled {
            return false;
        }
        if let Some(menu) = d.menu {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() {
                return false;
            }
            if let Some((pi, zi)) = snap_menu::hit(&menu, pt.x, pt.y) {
                self.snap_apply(d.id, pi, zi);
                return true;
            }
            return false;
        }
        if let Some(slot) = d.hover_empty {
            if self.floating.contains_key(&d.id) {
                self.drop_float_into_empty_slot(d.id, slot);
                return true;
            }
        }
        false
    }

    /// Re-tile a floating (or sticky) window directly into an empty slot of the active Space.
    unsafe fn drop_float_into_empty_slot(&mut self, id: WindowId, slot: EmptySlot) {
        let Some(h) = self.floating.remove(&id) else {
            return;
        };
        if self.sticky.remove(&id).is_some() {
            let _ = SetWindowPos(
                h,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        let work = self.effective_work_area();
        safety::remember(h, work);
        self.map.insert(id, h);
        if !self.ws.cur_mut().add_window_in_empty_slot(id, slot) {
            self.ws.add_window(id);
        }
        self.apply();
        let _ = SetForegroundWindow(h);
        self.last_fg = Some(id);
        self.refresh_border();
        self.schedule_sync(EVENT_DEBOUNCE_MS);
    }

    /// Apply preset `pi` with `id` to zone `zi`.
    /// If `id` is currently floating (or sticky), automatically re-tile it into the active
    /// workspace first so it lands directly inside the chosen Snap Layout Space.
    unsafe fn snap_apply(&mut self, id: WindowId, pi: usize, zi: usize) {
        let Some(preset) = self.cfg.snap_layouts.get(pi).cloned() else {
            return;
        };
        if let Some(h) = self.floating.remove(&id) {
            if self.sticky.remove(&id).is_some() {
                let _ = SetWindowPos(
                    h,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let work = self.effective_work_area();
            safety::remember(h, work);
            self.map.insert(id, h);
            self.ws.add_window(id);
        }
        let slots = self.ws.apply_snap(id, &preset, zi);
        if !self.cfg.snap_assist {
            self.ws.clear_slots(); // Leave the other zones empty.
        }
        self.apply();
        if let Some(&h) = self.map.get(&id) {
            let _ = SetForegroundWindow(h);
            self.last_fg = Some(id);
        }
        if self.cfg.snap_assist && !slots.is_empty() {
            self.snap_assist = Some(SnapAssist {
                members: vec![id],
                slots,
            });
            if !self.snap_assist_show() {
                self.snap_assist_end(true); // No other windows to select.
            }
        }
        self.schedule_sync(EVENT_DEBOUNCE_MS);
    }

    /// Windows that can fill a slot: only open windows tiled in the active workspace
    /// (in strip order), excluding `members` and currently hidden windows.
    unsafe fn snap_candidates(&self, members: &[WindowId]) -> Vec<snap_slots::Candidate> {
        let mode = self.cfg.overview_label;
        let mut out = Vec::new();
        for id in self.ws.window_ids(self.ws.active()) {
            if id.is_slot() || members.contains(&id) || self.hidden.contains(&id) {
                continue;
            }
            let Some(&h) = self.map.get(&id) else {
                continue;
            };
            let t = title(h);
            let exe = if mode == config::LabelMode::App {
                rules::exe_name(h)
            } else {
                None
            };
            out.push(snap_slots::Candidate {
                id: id.0,
                label: config::label(mode, &t, exe.as_deref(), &self.cfg.aliases),
                source: h.0 as isize,
            });
        }
        out
    }

    /// Show / refresh window lists above empty slots. False if nothing can be shown
    /// (no visible slots or no windows).
    unsafe fn snap_assist_show(&mut self) -> bool {
        let Some(a) = self.snap_assist.as_ref() else {
            return false;
        };
        let places = self.ws.cur().layout();
        let views: Vec<snap_slots::SlotView> = a
            .slots
            .iter()
            .filter_map(|s| {
                places
                    .iter()
                    .find(|p| p.id == *s && p.visible) // Off-screen zones cannot be clicked.
                    .map(|p| snap_slots::SlotView {
                        slot: s.0,
                        rect: p.rect,
                    })
            })
            .collect();
        if views.is_empty() {
            return false;
        }
        let cands = self.snap_candidates(&a.members);
        if cands.is_empty() {
            return false;
        }
        snap_slots::show(
            &views,
            &cands,
            self.cfg.overview_colors,
            self.cfg.overview_thumbnails,
        );
        SNAP_OPEN.store(true, Ordering::Relaxed);
        true
    }

    /// A window was selected to fill a slot (WM_SNAP_PICK message).
    pub(crate) unsafe fn snap_assist_pick(&mut self, win: u64, slot: u64) {
        if self.snap_assist.is_none() {
            return;
        }
        let (id, slot_id) = (WindowId(win), WindowId(slot));
        if self.ws.fill_slot(slot_id, id) {
            if let Some(a) = self.snap_assist.as_mut() {
                a.slots.retain(|s| *s != slot_id);
                a.members.push(id);
            }
            self.apply();
            if let Some(&h) = self.map.get(&id) {
                let _ = SetForegroundWindow(h);
                self.last_fg = Some(id);
            }
            self.schedule_sync(EVENT_DEBOUNCE_MS);
        }
        // Failed (window already closed): just refresh the list.
        let more = self
            .snap_assist
            .as_ref()
            .map_or(false, |a| !a.slots.is_empty());
        if !more || !self.snap_assist_show() {
            self.snap_assist_end(true);
        }
    }

    /// End the session: hide the window list and remove remaining slots (those zones
    /// stay empty). `apply` = rearrange windows after removing the slots.
    pub(crate) unsafe fn snap_assist_end(&mut self, apply: bool) {
        self.snap_assist = None;
        snap_slots::hide();
        SNAP_OPEN.store(false, Ordering::Relaxed);
        if self.ws.clear_slots() && apply {
            self.apply();
        }
    }

    /// Move keyboard selection inside the active Snap Assist panel.
    pub(crate) unsafe fn snap_assist_move(&mut self, dir_idx: usize) {
        if self.snap_assist.is_none() {
            return;
        }
        if let Some(&(_, dir)) = DIRS.get(dir_idx) {
            snap_slots::move_selection(dir);
        }
    }

    /// Switch empty-slot panel (or cycle cards if only one panel) in Snap Assist.
    pub(crate) unsafe fn snap_assist_tab(&mut self, forward: bool) {
        if self.snap_assist.is_none() {
            return;
        }
        snap_slots::tab_selection(forward);
    }

    /// Pick the currently keyboard-selected card in Snap Assist.
    pub(crate) unsafe fn snap_assist_accept(&mut self) {
        if self.snap_assist.is_none() {
            return;
        }
        if let Some((win, slot)) = snap_slots::current_selection() {
            self.snap_assist_pick(win, slot);
        }
    }

    /// Called by sync(): end the session if focus moves to a window outside this
    /// preset (click another window, Alt+Tab).
    pub(crate) unsafe fn snap_assist_follow_focus(&mut self, fg: HWND) {
        let Some(a) = self.snap_assist.as_ref() else {
            return;
        };
        if fg.0.is_null() || snap_slots::is_ours(fg) || a.members.contains(&wid(fg)) {
            return; // Foreground is transitioning / owned by us / part of the preset.
        }
        self.snap_assist_end(true);
    }

    // --------------------------------------------------------- keyboard menu (`Win+Z`)

    /// Toggle the keyboard-driven Snap Layouts menu for the focused window (tiled or floating).
    pub(crate) unsafe fn toggle_snap_menu_kb(&mut self) {
        if self.snap_kb.is_some() {
            self.snap_menu_kb_cancel();
            return;
        }
        if !self.cfg.snap_layouts_enabled
            || self.cfg.snap_layouts.is_empty()
            || self.overview.is_some()
            || tray::PAUSED.load(Ordering::Relaxed)
        {
            return;
        }
        if self.selector.is_some() {
            self.selector_cancel();
        }
        if self.pick.is_some() {
            self.pick_cancel();
        }
        if self.space_selected {
            self.cancel_space_select();
        }
        self.snap_reset(false);
        self.sync();

        let target = self.snap_kb_target();
        let Some(target) = target else {
            return;
        };
        let work = self.effective_work_area();
        let scale = GetDpiForSystem() as f32 / 96.0;
        let menu = snap_menu::layout_menu(work, &self.cfg.snap_layouts, scale);
        let Some(initial) = snap_menu::first_zone(&menu) else {
            return;
        };
        let names: Vec<String> = self
            .cfg
            .snap_layouts
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if i < 9 {
                    format!("{}  {}", i + 1, p.name)
                } else {
                    p.name.clone()
                }
            })
            .collect();
        snap_menu::show(menu.clone(), names, self.cfg.overview_colors);
        snap_menu::set_hover(Some(initial));
        SNAP_MENU_OPEN.store(true, Ordering::Relaxed);
        self.snap_kb = Some(SnapMenuKb {
            target,
            menu,
            selected: initial,
        });
    }

    unsafe fn snap_kb_target(&self) -> Option<WindowId> {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let fg_id = wid(fg);
            if self.floating.contains_key(&fg_id) {
                return Some(fg_id);
            }
            if self.ws.workspace_of(fg_id) == Some(self.ws.active())
                && !self.hidden.contains(&fg_id)
                && !self.parked.contains(&fg_id)
            {
                return Some(fg_id);
            }
        }
        self.ws.cur().focused().filter(|id| {
            self.map.contains_key(id) && !self.hidden.contains(id) && !self.parked.contains(id)
        })
    }

    /// Move selection in the keyboard Snap Layouts menu with arrow keys.
    pub(crate) unsafe fn snap_menu_kb_move(&mut self, dir_idx: usize) {
        let Some(&(_, dir)) = DIRS.get(dir_idx) else {
            return;
        };
        let Some(kb) = self.snap_kb.as_mut() else {
            return;
        };
        let next = snap_menu::step_zone(&kb.menu, kb.selected, dir);
        if next != kb.selected {
            kb.selected = next;
            snap_menu::set_hover(Some(next));
        }
    }

    /// Cycle through all zones in the keyboard Snap Layouts menu (Tab / Shift+Tab).
    pub(crate) unsafe fn snap_menu_kb_cycle(&mut self, forward: bool) {
        let Some(kb) = self.snap_kb.as_mut() else {
            return;
        };
        let next = snap_menu::cycle_zone(&kb.menu, kb.selected, forward);
        if next != kb.selected {
            kb.selected = next;
            snap_menu::set_hover(Some(next));
        }
    }

    /// Jump directly to preset `preset_idx` (`1..9`); pressing the same number cycles its zones.
    pub(crate) unsafe fn snap_menu_kb_preset(&mut self, preset_idx: usize) {
        let Some(kb) = self.snap_kb.as_mut() else {
            return;
        };
        if let Some(next) = snap_menu::preset_zone(&kb.menu, kb.selected, preset_idx) {
            if next != kb.selected {
                kb.selected = next;
                snap_menu::set_hover(Some(next));
            }
        }
    }

    /// Apply the currently highlighted zone and close the keyboard Snap Layouts menu.
    pub(crate) unsafe fn snap_menu_kb_accept(&mut self) {
        let Some(kb) = self.snap_kb.take() else {
            return;
        };
        SNAP_MENU_OPEN.store(false, Ordering::Relaxed);
        snap_menu::hide();
        self.snap_apply(kb.target, kb.selected.0, kb.selected.1);
    }

    /// Close the keyboard Snap Layouts menu without applying any preset.
    pub(crate) unsafe fn snap_menu_kb_cancel(&mut self) {
        if self.snap_kb.take().is_some() {
            SNAP_MENU_OPEN.store(false, Ordering::Relaxed);
            snap_menu::hide();
        }
    }
}
