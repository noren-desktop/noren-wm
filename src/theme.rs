//! Native Windows 11-style theme and drawing primitives (Fluent Design / WinUI 3):
//!  - Read dark/light mode (`AppsUseLightTheme`) and accent color (`AccentColor`)
//!    directly from the Windows registry.
//!  - Enable rounded corners (`DWMWCP_ROUND`), DWM dark mode, a subtle 1px border,
//!    and native dark right-click menus (`uxtheme.dll`).
//!  - Double-buffered + anti-aliased GDI+ canvas for rounded rectangles, pills, and
//!    smooth lines without flicker, plus `Segoe UI Variable` (fallback to `Segoe UI`).
//!  - Fluent Decelerate animation curve (`cubic-bezier(0.1, 0.9, 0.2, 1.0)`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::RwLock;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_BORDER_COLOR,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
    EnumFontFamiliesExW, GetDC, ReleaseDC, SelectObject, SetBkMode, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DEFAULT_CHARSET, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS,
    DT_RIGHT, DT_VCENTER, ENUMLOGFONTEXW, HBITMAP, HDC, HGDIOBJ, LOGFONTW, SRCCOPY, TEXTMETRICW,
    TRANSPARENT,
};
use windows::Win32::Graphics::GdiPlus::{
    GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath, GdipCreatePen1,
    GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath, GdipDeletePen,
    GdipDrawPath, GdipFillPath, GdipFillRectangle, GdipSetPixelOffsetMode, GdipSetSmoothingMode,
    GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GpBrush, GpGraphics, GpPath, GpPen,
    GpSolidFill, PixelOffsetModeHalf, SmoothingModeAntiAlias, UnitPixel, FillModeAlternate,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::{DrawIconEx, DI_NORMAL, HICON};

use crate::config::{rgb, BorderColor, OverviewColors, ACCENT_COLOR};

static GDIPLUS_TOKEN: AtomicUsize = AtomicUsize::new(0);
static HAS_SEGOE_VAR: AtomicBool = AtomicBool::new(false);
static HAS_SEGOE_VAR_SEMIBOLD: AtomicBool = AtomicBool::new(false);
static HAS_SEGOE_VAR_SMALL: AtomicBool = AtomicBool::new(false);
static NOREN_THEME: RwLock<Option<noren_sdk::ThemeConfig>> = RwLock::new(None);

/// Load shared Noren theme from `%APPDATA%\Noren\general.toml`.
pub fn init_noren_theme() {
    set_noren_theme(noren_sdk::theme::load_theme());
}

/// Update active Noren theme (e.g. upon receiving `theme.changed` over NIP).
pub fn set_noren_theme(cfg: noren_sdk::ThemeConfig) {
    if let Ok(mut guard) = NOREN_THEME.write() {
        *guard = Some(cfg);
    }
}

#[cfg(test)]
pub(crate) fn clear_noren_theme() {
    if let Ok(mut guard) = NOREN_THEME.write() {
        *guard = None;
    }
}

/// Resolve the active Windows / Noren accent color as COLORREF (`0x00BBGGRR`).
pub fn resolved_accent_color() -> u32 {
    let active = NOREN_THEME.read().ok().and_then(|g| g.clone());
    match active {
        Some(cfg) => {
            let (r, g, b) = cfg.resolve().accent_rgb;
            rgb(r as u32, g as u32, b as u32)
        }
        None => system_accent().unwrap_or_else(|| {
            if is_dark_mode() {
                rgb(96, 205, 255)
            } else {
                rgb(0, 95, 184)
            }
        }),
    }
}

/// Resolve a `BorderColor` (`Custom` or `Accent`) into a Win32 COLORREF (`0x00BBGGRR`).
pub fn resolve_border_color(color: BorderColor) -> u32 {
    match color {
        BorderColor::Custom(c) => c,
        BorderColor::Accent => resolved_accent_color(),
    }
}

/// Initialize GDI+, check for the `Segoe UI Variable` font, and enable automatic
/// dark/light theming for Win32 popup menus (`TrackPopupMenu`). Call once from `main`.
pub unsafe fn init() {
    let input = GdiplusStartupInput {
        GdiplusVersion: 1,
        ..Default::default()
    };
    let mut token: usize = 0;
    if GdiplusStartup(&mut token, &input, std::ptr::null_mut()).0 == 0 {
        GDIPLUS_TOKEN.store(token, Ordering::Relaxed);
    }
    HAS_SEGOE_VAR.store(font_exists("Segoe UI Variable Text"), Ordering::Relaxed);
    HAS_SEGOE_VAR_SEMIBOLD.store(
        font_exists("Segoe UI Variable Text Semibold"),
        Ordering::Relaxed,
    );
    HAS_SEGOE_VAR_SMALL.store(font_exists("Segoe UI Variable Small"), Ordering::Relaxed);
    enable_native_dark_menus();
}

/// Clean up Direct2D/DirectWrite resources and GDI+ when the application exits.
pub unsafe fn shutdown() {
    D2D_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.targets.clear();
        st.formats.clear();
        st.dwrite = None;
        st.d2d = None;
    });
    let token = GDIPLUS_TOKEN.swap(0, Ordering::Relaxed);
    if token != 0 {
        GdiplusShutdown(token);
    }
}

/// Enable automatic Windows 11 dark/light mode for context menus (`uxtheme.dll`
/// ordinal 135 = `SetPreferredAppMode(AllowDark = 1)`, ordinal 136 = `FlushMenuThemes`).
unsafe fn enable_native_dark_menus() {
    let Ok(ux) = LoadLibraryW(w!("uxtheme.dll")) else {
        return;
    };
    type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemesFn = unsafe extern "system" fn();
    if let Some(f) = GetProcAddress(ux, windows::core::PCSTR(135usize as *const u8)) {
        let set_mode: SetPreferredAppModeFn = std::mem::transmute(f);
        let _ = set_mode(1); // AllowDark: follow the Windows system theme.
    }
    if let Some(f) = GetProcAddress(ux, windows::core::PCSTR(136usize as *const u8)) {
        let flush: FlushMenuThemesFn = std::mem::transmute(f);
        flush();
    }
}

unsafe extern "system" fn enum_font_cb(
    _elf: *const LOGFONTW,
    _ntm: *const TEXTMETRICW,
    _font_type: u32,
    lparam: windows::Win32::Foundation::LPARAM,
) -> i32 {
    *(lparam.0 as *mut bool) = true;
    0 // Only need to know that at least one exists.
}

unsafe fn font_exists(name: &str) -> bool {
    let hdc = GetDC(None);
    if hdc.is_invalid() {
        return false;
    }
    let mut lf: LOGFONTW = std::mem::zeroed();
    lf.lfCharSet = DEFAULT_CHARSET;
    for (i, ch) in name.encode_utf16().take(31).enumerate() {
        lf.lfFaceName[i] = ch;
    }
    let mut found = false;
    let _ = EnumFontFamiliesExW(
        hdc,
        &lf,
        Some(enum_font_cb),
        windows::Win32::Foundation::LPARAM(&mut found as *mut bool as isize),
        0,
    );
    let _ = ReleaseDC(None, hdc);
    let _ = std::mem::size_of::<ENUMLOGFONTEXW>();
    found
}

// ---------------------------------------------------------------- colors & theme

fn channels(c: u32) -> (u32, u32, u32) {
    (c & 0xFF, (c >> 8) & 0xFF, (c >> 16) & 0xFF)
}

/// Blend color `c` toward `toward` by `pct` percent (0..=100).
pub fn mix(c: u32, toward: u32, pct: u32) -> u32 {
    let p = pct.min(100);
    let (r, g, b) = channels(c);
    let (tr, tg, tb) = channels(toward);
    let f = |a: u32, t: u32| (a * (100 - p) + t * p) / 100;
    rgb(f(r, tr), f(g, tg), f(b, tb))
}

/// Color brightness for a COLORREF (0-255).
pub fn luminance(c: u32) -> u32 {
    let (r, g, b) = channels(c);
    (r * 299 + g * 587 + b * 114) / 1000
}

/// Convert `COLORREF` (0x00BBGGRR) + alpha to GDI+ `ARGB` format (0xAARRGGBB).
pub fn argb(c: u32, alpha: u8) -> u32 {
    let (r, g, b) = channels(c);
    ((alpha as u32) << 24) | (r << 16) | (g << 8) | b
}

unsafe fn read_reg_dword(subkey: PCWSTR, value: PCWSTR) -> Option<u32> {
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = RegGetValueW(
        HKEY_CURRENT_USER,
        subkey,
        value,
        RRF_RT_REG_DWORD,
        None,
        Some(&mut data as *mut u32 as *mut c_void),
        Some(&mut size),
    );
    if status.is_ok() {
        Some(data)
    } else {
        None
    }
}

/// True if Windows is currently using Dark Mode for the application.
pub fn is_dark_mode() -> bool {
    unsafe {
        read_reg_dword(
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
        )
        .map_or(true, |v| v == 0)
    }
}

/// Windows accent color (COLORREF 0x00BBGGRR) from Personalization -> Colors settings.
pub fn system_accent() -> Option<u32> {
    unsafe {
        read_reg_dword(w!(r"Software\Microsoft\Windows\DWM"), w!("AccentColor"))
            .map(|abgr| abgr & 0x00FF_FFFF)
    }
}

/// Complete Windows 11 Fluent Design color palette.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// Main flyout / panel surface.
    pub surface: u32,
    /// Background layer over the surface (e.g. workspace columns).
    pub layer: u32,
    /// Window card / box fill.
    pub card: u32,
    /// Card fill when hovered.
    pub card_hover: u32,
    /// Small control fill (keycaps, inactive dots, idle snap zones).
    pub control: u32,
    /// Subtle 1px Fluent Design border.
    pub stroke: u32,
    /// Stronger border for active controls / keycaps.
    pub stroke_strong: u32,
    /// Thin outer DWM border for standard panels.
    pub border: u32,
    /// Ultra-thin hairline DWM border for compact flyouts like Workspace OSD.
    pub border_subtle: u32,
    /// Thin divider.
    pub divider: u32,
    /// Primary text.
    pub text: u32,
    /// Secondary text.
    pub text_secondary: u32,
    /// Hint / caption text.
    pub text_muted: u32,
    /// Windows accent color (contrast-adjusted for dark/light mode).
    pub accent: u32,
    /// Selection highlight color (defaults to the Windows accent).
    pub selected: u32,
    /// Viewport frame color (defaults to a subtle accent).
    pub view: u32,
}

impl Palette {
    /// Build a Fluent Design palette from the shared Noren theme (which defaults to
    /// Windows dark/light mode and accent), preserving any custom colors set in `noren-wm.conf`.
    pub fn resolve(overrides: OverviewColors) -> Self {
        let active = NOREN_THEME
            .read()
            .ok()
            .and_then(|g| g.clone());
        let (dark, raw_accent) = match active {
            Some(cfg) => {
                let resolved = cfg.resolve();
                let (r, g, b) = resolved.accent_rgb;
                (resolved.is_dark, Some(rgb(r as u32, g as u32, b as u32)))
            }
            None => (is_dark_mode(), system_accent()),
        };
        Self::build(dark, raw_accent, overrides)
    }

    /// Pure version (does not read the registry) for tests.
    pub fn build(dark: bool, raw_accent: Option<u32>, overrides: OverviewColors) -> Self {
        let def = OverviewColors::default();
        let sys_accent = match raw_accent {
            Some(c) if dark => {
                // WinUI 3 dark mode: lighten the accent if it is too dark to read.
                if luminance(c) < 125 {
                    mix(c, rgb(255, 255, 255), 32)
                } else {
                    mix(c, rgb(255, 255, 255), 14)
                }
            }
            Some(c) => {
                // WinUI 3 light mode: darken the accent if it is too bright for contrast.
                if luminance(c) > 165 {
                    mix(c, rgb(0, 0, 0), 28)
                } else {
                    mix(c, rgb(0, 0, 0), 10)
                }
            }
            None if dark => rgb(96, 205, 255), // #60CDFF (Fluent Dark Blue)
            None => rgb(0, 95, 184),           // #005FB8 (Fluent Light Blue)
        };

        let base_surface = if dark {
            rgb(32, 32, 32) // #202020 (SolidBackgroundFillColorBase / Acrylic Dark)
        } else {
            rgb(243, 243, 243) // #F3F3F3 (SolidBackgroundFillColorBase Light)
        };
        let base_card = if dark {
            rgb(46, 46, 46) // #2E2E2E (CardBackgroundFillColorDefault Dark)
        } else {
            rgb(252, 252, 252) // #FCFCFC (CardBackgroundFillColorDefault Light)
        };
        let base_view = if dark {
            mix(sys_accent, rgb(255, 255, 255), 25)
        } else {
            mix(sys_accent, rgb(0, 0, 0), 10)
        };

        let pick_override = |val: u32, def_val: u32, base: u32| -> u32 {
            if val == ACCENT_COLOR {
                sys_accent
            } else if val != def_val {
                val
            } else {
                base
            }
        };

        // Respect explicit overrides (and `accent`) from noren-wm.conf.
        let surface = pick_override(overrides.background, def.background, base_surface);
        let card = pick_override(overrides.box_fill, def.box_fill, base_card);
        let accent = pick_override(overrides.active, def.active, sys_accent);
        let selected = pick_override(overrides.selected, def.selected, sys_accent);
        let view = pick_override(overrides.view, def.view, base_view);

        let eff_dark = luminance(surface) <= 145;
        let layer = if eff_dark {
            mix(surface, rgb(255, 255, 255), 5)
        } else {
            mix(surface, rgb(0, 0, 0), 4)
        };
        let card_hover = if eff_dark {
            mix(card, rgb(255, 255, 255), 8)
        } else {
            mix(card, rgb(0, 0, 0), 5)
        };
        let control = if eff_dark {
            mix(surface, rgb(255, 255, 255), 11)
        } else {
            mix(surface, rgb(0, 0, 0), 7)
        };
        let stroke = if eff_dark {
            mix(surface, rgb(255, 255, 255), 10)
        } else {
            mix(surface, rgb(0, 0, 0), 9)
        };
        let stroke_strong = if eff_dark {
            mix(surface, rgb(255, 255, 255), 26)
        } else {
            mix(surface, rgb(0, 0, 0), 22)
        };
        let border = if eff_dark {
            mix(surface, rgb(255, 255, 255), 8)
        } else {
            mix(surface, rgb(0, 0, 0), 8)
        };
        let border_subtle = if eff_dark {
            mix(surface, rgb(255, 255, 255), 5)
        } else {
            mix(surface, rgb(0, 0, 0), 5)
        };
        let divider = if eff_dark {
            mix(surface, rgb(255, 255, 255), 8)
        } else {
            mix(surface, rgb(0, 0, 0), 8)
        };
        let text = if eff_dark {
            rgb(255, 255, 255)
        } else {
            rgb(26, 26, 26)
        };
        let text_secondary = if eff_dark {
            rgb(207, 207, 207)
        } else {
            rgb(92, 92, 92)
        };
        let text_muted = if eff_dark {
            rgb(156, 156, 156)
        } else {
            rgb(122, 122, 122)
        };

        Self {
            dark: eff_dark,
            surface,
            layer,
            card,
            card_hover,
            control,
            stroke,
            stroke_strong,
            border,
            border_subtle,
            divider,
            text,
            text_secondary,
            text_muted,
            accent,
            selected,
            view,
        }
    }
}

/// Active Noren backdrop setting `(transparency_enabled, material)`.
pub fn resolved_backdrop() -> (bool, noren_sdk::ThemeMaterial) {
    let active = NOREN_THEME.read().ok().and_then(|g| g.clone());
    match active {
        Some(cfg) => {
            let r = cfg.resolve();
            (r.transparency_enabled, r.material)
        }
        None => (true, noren_sdk::ThemeMaterial::Acrylic),
    }
}

/// True if DWM Mica/Acrylic system backdrop is enabled by the active Noren theme.
pub fn backdrop_active() -> bool {
    resolved_backdrop().0
}

unsafe fn apply_dwm_chrome(
    hwnd: HWND,
    pal: &Palette,
    corner: u32,
    border: u32,
    allow_backdrop: bool,
) {
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &corner as *const u32 as *const c_void,
        4,
    );
    let dark: u32 = if pal.dark { 1 } else { 0 };
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_USE_IMMERSIVE_DARK_MODE,
        &dark as *const u32 as *const c_void,
        4,
    );
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &border as *const u32 as *const c_void,
        4,
    );
    let (transparent, material) = resolved_backdrop();
    let use_backdrop = allow_backdrop && transparent;
    let margins = if use_backdrop {
        MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        }
    } else {
        MARGINS::default()
    };
    let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    let backdrop: u32 = if !use_backdrop {
        1 // DWMSBT_NONE
    } else {
        match material {
            noren_sdk::ThemeMaterial::Mica => 2,    // DWMSBT_MAINWINDOW
            noren_sdk::ThemeMaterial::Acrylic => 3, // DWMSBT_TRANSIENTWINDOW
        }
    };
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_SYSTEMBACKDROP_TYPE,
        &backdrop as *const u32 as *const c_void,
        4,
    );
}

/// Apply native Windows 11 DWM chrome: rounded corners (`DWMWCP_ROUND`), DWM dark
/// mode, subtle 1px border, and native Mica/Acrylic backdrop (following Noren theme).
pub unsafe fn apply_window_chrome(hwnd: HWND, pal: &Palette, small_corners: bool) {
    let corner: u32 = if small_corners { 3 } else { 2 }; // DWMWCP_ROUNDSMALL / DWMWCP_ROUND
    apply_dwm_chrome(hwnd, pal, corner, pal.border, true);
}

/// Apply compact Windows 11 flyout chrome with rounded corners, dark mode,
/// ultra-thin hairline DWM border, and native Mica/Acrylic backdrop.
pub unsafe fn apply_flyout_chrome(hwnd: HWND, pal: &Palette) {
    apply_dwm_chrome(hwnd, pal, 2, pal.border_subtle, true);
}

/// Apply rounded DWM chrome without Mica/Acrylic backdrop (for `WS_EX_LAYERED`
/// translucent windows such as `pick_overlay`).
pub unsafe fn apply_layered_chrome(hwnd: HWND, pal: &Palette, small_corners: bool) {
    let corner: u32 = if small_corners { 3 } else { 2 };
    apply_dwm_chrome(hwnd, pal, corner, pal.border, false);
}

// ---------------------------------------------------------------- Fluent animation

/// Fluent Decelerate easing curve (`cubic-bezier(0.1, 0.9, 0.2, 1.0`):
/// responsive and fast at first, then settles smoothly without a jolt (typical of WinUI 3).
pub fn ease_fluent_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 || t >= 1.0 {
        return t;
    }
    // Solve x(u) = t for a cubic Bezier with P1=(0.1, 0.9), P2=(0.2, 1.0).
    const X1: f32 = 0.1;
    const Y1: f32 = 0.9;
    const X2: f32 = 0.2;
    const Y2: f32 = 1.0;
    let mut u = t;
    for _ in 0..5 {
        let inv = 1.0 - u;
        let x = 3.0 * inv * inv * u * X1 + 3.0 * inv * u * u * X2 + u * u * u;
        let dx = 3.0 * inv * inv * X1
            + 6.0 * inv * u * (X2 - X1)
            + 3.0 * u * u * (1.0 - X2);
        if dx.abs() < 1e-5 {
            break;
        }
        u = (u - (x - t) / dx).clamp(0.0, 1.0);
    }
    let inv = 1.0 - u;
    (3.0 * inv * inv * u * Y1 + 3.0 * inv * u * u * Y2 + u * u * u).clamp(0.0, 1.0)
}

/// Fluent Accelerate easing curve for exit animations (fade/slide out).
pub fn ease_fluent_in(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * t
}

// ---------------------------------------------------------------- GDI+ canvas

/// Double-buffered in-memory canvas + anti-aliased GDI+ context.
/// When `present()` is called (or on `Drop`), copy the result to the screen in one flicker-free operation.
pub struct Canvas {
    dst: HDC,
    mem: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    w: i32,
    h: i32,
    presented: bool,
}

impl Canvas {
    pub unsafe fn new(dst: HDC, client: RECT) -> Self {
        let w = (client.right - client.left).max(1);
        let h = (client.bottom - client.top).max(1);
        let mem = CreateCompatibleDC(Some(dst));
        let bmp = CreateCompatibleBitmap(dst, w, h);
        let old_bmp = SelectObject(mem, HGDIOBJ(bmp.0));
        SetBkMode(mem, TRANSPARENT);
        Self {
            dst,
            mem,
            bmp,
            old_bmp,
            w,
            h,
            presented: false,
        }
    }

    pub fn hdc(&self) -> HDC {
        self.mem
    }

    unsafe fn with_graphics<F: FnOnce(*mut GpGraphics)>(&self, f: F) {
        let mut g: *mut GpGraphics = std::ptr::null_mut();
        if GdipCreateFromHDC(self.mem, &mut g).0 == 0 && !g.is_null() {
            let _ = GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
            let _ = GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
            f(g);
            let _ = GdipDeleteGraphics(g);
        }
    }

    unsafe fn make_round_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> *mut GpPath {
        let mut path: *mut GpPath = std::ptr::null_mut();
        if GdipCreatePath(FillModeAlternate, &mut path).0 != 0 || path.is_null() {
            return std::ptr::null_mut();
        }
        let r = radius.min(w * 0.5).min(h * 0.5).max(0.5);
        let d = r * 2.0;
        let _ = GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
        let _ = GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
        let _ = GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        let _ = GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
        let _ = GdipClosePathFigure(path);
        path
    }

    pub unsafe fn fill_rect(&self, r: RECT, color: u32, alpha: u8) {
        let w = (r.right - r.left) as f32;
        let h = (r.bottom - r.top) as f32;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.with_graphics(|g| {
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb(color, alpha), &mut brush).0 == 0 && !brush.is_null() {
                let _ = GdipFillRectangle(g, brush as *mut GpBrush, r.left as f32, r.top as f32, w, h);
                let _ = GdipDeleteBrush(brush as *mut GpBrush);
            }
        });
    }

    pub unsafe fn fill_round_rect(&self, r: RECT, radius: f32, color: u32, alpha: u8) {
        let w = (r.right - r.left) as f32;
        let h = (r.bottom - r.top) as f32;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.with_graphics(|g| {
            let path = Self::make_round_path(r.left as f32, r.top as f32, w, h, radius);
            if path.is_null() {
                return;
            }
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb(color, alpha), &mut brush).0 == 0 && !brush.is_null() {
                let _ = GdipFillPath(g, brush as *mut GpBrush, path);
                let _ = GdipDeleteBrush(brush as *mut GpBrush);
            }
            let _ = GdipDeletePath(path);
        });
    }

    pub unsafe fn stroke_round_rect(
        &self,
        r: RECT,
        radius: f32,
        color: u32,
        alpha: u8,
        width: f32,
    ) {
        let inset = width * 0.5;
        let w = (r.right - r.left) as f32 - width;
        let h = (r.bottom - r.top) as f32 - width;
        if w <= 0.5 || h <= 0.5 {
            return;
        }
        self.with_graphics(|g| {
            let path = Self::make_round_path(
                r.left as f32 + inset,
                r.top as f32 + inset,
                w,
                h,
                (radius - inset).max(0.5),
            );
            if path.is_null() {
                return;
            }
            let mut pen: *mut GpPen = std::ptr::null_mut();
            if GdipCreatePen1(argb(color, alpha), width, UnitPixel, &mut pen).0 == 0
                && !pen.is_null()
            {
                let _ = GdipDrawPath(g, pen, path);
                let _ = GdipDeletePen(pen);
            }
            let _ = GdipDeletePath(path);
        });
    }

    pub unsafe fn present(&mut self) {
        if !self.presented {
            let _ = BitBlt(self.dst, 0, 0, self.w, self.h, Some(self.mem), 0, 0, SRCCOPY);
            self.presented = true;
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            self.present();
            SelectObject(self.mem, self.old_bmp);
            let _ = DeleteObject(HGDIOBJ(self.bmp.0));
            let _ = DeleteDC(self.mem);
        }
    }
}

// ---------------------------------------------------------------- Direct2D + DirectWrite canvas

struct D2DState {
    d2d: Option<ID2D1Factory>,
    dwrite: Option<IDWriteFactory>,
    targets: HashMap<isize, (ID2D1HwndRenderTarget, u32, u32)>,
    formats: HashMap<(i32, i32, u32), IDWriteTextFormat>,
}

impl D2DState {
    fn new() -> Self {
        Self {
            d2d: None,
            dwrite: None,
            targets: HashMap::new(),
            formats: HashMap::new(),
        }
    }

    unsafe fn ensure_factories(&mut self) -> Option<(ID2D1Factory, IDWriteFactory)> {
        if self.d2d.is_none() {
            self.d2d = D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok();
        }
        if self.dwrite.is_none() {
            self.dwrite = DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).ok();
        }
        Some((self.d2d.clone()?, self.dwrite.clone()?))
    }

    unsafe fn get_or_create_target(
        &mut self,
        hwnd: HWND,
        w: u32,
        h: u32,
    ) -> Option<ID2D1HwndRenderTarget> {
        let (d2d, _) = self.ensure_factories()?;
        let key = hwnd.0 as isize;
        if let Some((rt, cw, ch)) = self.targets.get_mut(&key) {
            if *cw != w || *ch != h {
                if rt.Resize(&D2D_SIZE_U { width: w, height: h }).is_ok() {
                    *cw = w;
                    *ch = h;
                    return Some(rt.clone());
                }
                self.targets.remove(&key);
            } else {
                return Some(rt.clone());
            }
        }
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U { width: w, height: h },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        let rt = d2d.CreateHwndRenderTarget(&props, &hwnd_props).ok()?;
        rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        self.targets.insert(key, (rt.clone(), w, h));
        Some(rt)
    }

    unsafe fn get_or_create_format(
        &mut self,
        font_px: f32,
        weight: i32,
        flags: DRAW_TEXT_FORMAT,
    ) -> Option<IDWriteTextFormat> {
        let (_, dwrite) = self.ensure_factories()?;
        let px_key = (font_px.abs().max(8.0) * 10.0).round() as i32;
        let align_bits = (flags.0 & (DT_CENTER.0 | DT_RIGHT.0 | DT_VCENTER.0 | DT_END_ELLIPSIS.0)) as u32;
        let key = (px_key, weight, align_bits);
        if let Some(fmt) = self.formats.get(&key) {
            return Some(fmt.clone());
        }
        let face = if HAS_SEGOE_VAR.load(Ordering::Relaxed) {
            if font_px.abs() >= 24.0 {
                "Segoe UI Variable Display"
            } else if (600..700).contains(&weight) && HAS_SEGOE_VAR_SEMIBOLD.load(Ordering::Relaxed)
            {
                "Segoe UI Variable Text Semibold"
            } else if font_px.abs() <= 12.5 && weight < 600 && HAS_SEGOE_VAR_SMALL.load(Ordering::Relaxed)
            {
                "Segoe UI Variable Small"
            } else {
                "Segoe UI Variable Text"
            }
        } else {
            "Segoe UI"
        };
        let face_w: Vec<u16> = face.encode_utf16().chain(Some(0)).collect();
        let fmt = dwrite
            .CreateTextFormat(
                PCWSTR(face_w.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT(weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_px.abs().max(8.0),
                w!("en-US"),
            )
            .ok()?;
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let h_align = if (flags.0 & DT_CENTER.0) != 0 {
            DWRITE_TEXT_ALIGNMENT_CENTER
        } else if (flags.0 & DT_RIGHT.0) != 0 {
            DWRITE_TEXT_ALIGNMENT_TRAILING
        } else {
            DWRITE_TEXT_ALIGNMENT_LEADING
        };
        let _ = fmt.SetTextAlignment(h_align);
        let v_align = if (flags.0 & DT_VCENTER.0) != 0 {
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER
        } else {
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR
        };
        let _ = fmt.SetParagraphAlignment(v_align);
        if (flags.0 & DT_END_ELLIPSIS.0) != 0 {
            if let Ok(sign) = dwrite.CreateEllipsisTrimmingSign(&fmt) {
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = fmt.SetTrimming(&trimming, Some(&sign));
            }
        }
        self.formats.insert(key, fmt.clone());
        Some(fmt)
    }
}

thread_local! {
    static D2D_STATE: RefCell<D2DState> = RefCell::new(D2DState::new());
}

fn d2d_color(c: u32, alpha: u8) -> D2D1_COLOR_F {
    let (r, g, b) = channels(c);
    D2D1_COLOR_F {
        r: (r as f32) / 255.0,
        g: (g as f32) / 255.0,
        b: (b as f32) / 255.0,
        a: (alpha as f32) / 255.0,
    }
}

fn d2d_rect(r: RECT) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.left as f32,
        top: r.top as f32,
        right: r.right as f32,
        bottom: r.bottom as f32,
    }
}

/// Hardware-accelerated Direct2D + DirectWrite canvas with premultiplied alpha
/// so Windows 11 Mica / Acrylic backdrops render cleanly beneath UI surfaces.
pub struct D2DCanvas {
    hwnd: isize,
    rt: ID2D1HwndRenderTarget,
    clipped: bool,
    presented: bool,
}

impl D2DCanvas {
    pub unsafe fn begin(hwnd: HWND, client: RECT) -> Option<Self> {
        let w = (client.right - client.left).max(1) as u32;
        let h = (client.bottom - client.top).max(1) as u32;
        let rt = D2D_STATE.with(|cell| cell.borrow_mut().get_or_create_target(hwnd, w, h))?;
        rt.BeginDraw();
        Some(Self {
            hwnd: hwnd.0 as isize,
            rt,
            clipped: false,
            presented: false,
        })
    }

    /// Clear the render target: transparent when native Mica/Acrylic is active (and
    /// the user has not set a custom opaque background override), or solid `surface` otherwise.
    pub unsafe fn clear_backdrop(&self, surface: u32, overrides: OverviewColors) {
        let custom_bg = overrides.background != OverviewColors::default().background;
        if backdrop_active() && !custom_bg {
            let transparent = D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            };
            self.rt.Clear(Some(&transparent));
        } else {
            let solid = d2d_color(surface, 255);
            self.rt.Clear(Some(&solid));
        }
    }

    pub unsafe fn set_clip(&mut self, r: RECT) {
        if self.clipped {
            self.rt.PopAxisAlignedClip();
        }
        self.rt
            .PushAxisAlignedClip(&d2d_rect(r), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        self.clipped = true;
    }

    pub unsafe fn reset_clip(&mut self) {
        if self.clipped {
            self.rt.PopAxisAlignedClip();
            self.clipped = false;
        }
    }

    pub unsafe fn fill_rect(&self, r: RECT, color: u32, alpha: u8) {
        if r.right <= r.left || r.bottom <= r.top {
            return;
        }
        if let Ok(brush) = self.rt.CreateSolidColorBrush(&d2d_color(color, alpha), None) {
            self.rt.FillRectangle(&d2d_rect(r), &brush);
        }
    }

    pub unsafe fn fill_round_rect(&self, r: RECT, radius: f32, color: u32, alpha: u8) {
        if r.right <= r.left || r.bottom <= r.top {
            return;
        }
        if let Ok(brush) = self.rt.CreateSolidColorBrush(&d2d_color(color, alpha), None) {
            let rr = D2D1_ROUNDED_RECT {
                rect: d2d_rect(r),
                radiusX: radius,
                radiusY: radius,
            };
            self.rt.FillRoundedRectangle(&rr, &brush);
        }
    }

    pub unsafe fn stroke_round_rect(
        &self,
        r: RECT,
        radius: f32,
        color: u32,
        alpha: u8,
        width: f32,
    ) {
        let inset = width * 0.5;
        let w = (r.right - r.left) as f32 - width;
        let h = (r.bottom - r.top) as f32 - width;
        if w <= 0.5 || h <= 0.5 {
            return;
        }
        if let Ok(brush) = self.rt.CreateSolidColorBrush(&d2d_color(color, alpha), None) {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: r.left as f32 + inset,
                    top: r.top as f32 + inset,
                    right: r.right as f32 - inset,
                    bottom: r.bottom as f32 - inset,
                },
                radiusX: (radius - inset).max(0.5),
                radiusY: (radius - inset).max(0.5),
            };
            self.rt.DrawRoundedRectangle(&rr, &brush, width, None);
        }
    }

    pub unsafe fn fill_ellipse(&self, r: RECT, color: u32, alpha: u8) {
        let w = (r.right - r.left) as f32;
        let h = (r.bottom - r.top) as f32;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        if let Ok(brush) = self.rt.CreateSolidColorBrush(&d2d_color(color, alpha), None) {
            let rr = D2D1_ROUNDED_RECT {
                rect: d2d_rect(r),
                radiusX: w * 0.5,
                radiusY: h * 0.5,
            };
            self.rt.FillRoundedRectangle(&rr, &brush);
        }
    }

    pub unsafe fn draw_text(
        &self,
        text: &str,
        r: RECT,
        font_px: f32,
        weight: i32,
        color: u32,
        flags: DRAW_TEXT_FORMAT,
    ) {
        if text.is_empty() || r.right <= r.left || r.bottom <= r.top {
            return;
        }
        let Some(fmt) = D2D_STATE.with(|cell| {
            cell.borrow_mut()
                .get_or_create_format(font_px, weight, flags)
        }) else {
            return;
        };
        let Ok(brush) = self.rt.CreateSolidColorBrush(&d2d_color(color, 255), None) else {
            return;
        };
        let wide: Vec<u16> = text.encode_utf16().collect();
        self.rt.DrawText(
            &wide,
            &fmt,
            &d2d_rect(r),
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    pub unsafe fn measure_text_width(&self, text: &str, font_px: f32, weight: i32) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let (dwrite, fmt) = D2D_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            let fmt = st.get_or_create_format(font_px, weight, DRAW_TEXT_FORMAT(0));
            (st.dwrite.clone(), fmt)
        });
        let (Some(dwrite), Some(fmt)) = (dwrite, fmt) else {
            return 0;
        };
        let wide: Vec<u16> = text.encode_utf16().collect();
        let Ok(layout) = dwrite.CreateTextLayout(&wide, &fmt, 4096.0, 256.0) else {
            return 0;
        };
        let mut metrics = std::mem::zeroed();
        if layout.GetMetrics(&mut metrics).is_ok() {
            metrics.widthIncludingTrailingWhitespace.ceil() as i32
        } else {
            0
        }
    }

    /// Render a Win32 `HICON` into Direct2D with clean premultiplied alpha.
    pub unsafe fn draw_hicon(&self, hicon: isize, x: i32, y: i32, size: i32) {
        if hicon == 0 || size <= 0 {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hdc_screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(hdc_screen));
        let _ = ReleaseDC(None, hdc_screen);
        let Ok(dib) = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem);
            return;
        }
        let old = SelectObject(mem, HGDIOBJ(dib.0));
        let byte_len = (size as usize) * (size as usize) * 4;
        std::ptr::write_bytes(bits as *mut u8, 0, byte_len);
        let _ = DrawIconEx(
            mem,
            0,
            0,
            HICON(hicon as *mut _),
            size,
            size,
            0,
            None,
            DI_NORMAL,
        );
        // Premultiply RGB by alpha for Direct2D `D2D1_ALPHA_MODE_PREMULTIPLIED`.
        let slice = std::slice::from_raw_parts_mut(bits as *mut u8, byte_len);
        for px in slice.chunks_exact_mut(4) {
            let a = px[3] as u16;
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                px[0] = ((px[0] as u16 * a) / 255) as u8;
                px[1] = ((px[1] as u16 * a) / 255) as u8;
                px[2] = ((px[2] as u16 * a) / 255) as u8;
            }
        }
        let bmp_props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        if let Ok(bmp) = self.rt.CreateBitmap(
            D2D_SIZE_U {
                width: size as u32,
                height: size as u32,
            },
            Some(bits as *const c_void),
            (size as u32) * 4,
            &bmp_props,
        ) {
            let dst = D2D_RECT_F {
                left: x as f32,
                top: y as f32,
                right: (x + size) as f32,
                bottom: (y + size) as f32,
            };
            self.rt.DrawBitmap(
                &bmp,
                Some(&dst),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem);
    }

    pub unsafe fn present(&mut self) {
        if !self.presented {
            if self.clipped {
                self.rt.PopAxisAlignedClip();
                self.clipped = false;
            }
            if self.rt.EndDraw(None, None).is_err() {
                let key = self.hwnd;
                D2D_STATE.with(|cell| {
                    cell.borrow_mut().targets.remove(&key);
                });
            }
            self.presented = true;
        }
    }
}

impl Drop for D2DCanvas {
    fn drop(&mut self) {
        unsafe {
            self.present();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fluent_easing_is_monotonic_and_snappy() {
        assert_eq!(ease_fluent_out(0.0), 0.0);
        assert_eq!(ease_fluent_out(1.0), 1.0);
        // Fluent decelerate starts quickly: more than halfway through by t=0.25.
        let q = ease_fluent_out(0.25);
        let h = ease_fluent_out(0.5);
        assert!(q > 0.55 && q < 1.0, "q = {q}");
        assert!(h > q && h < 1.0, "h = {h}");
    }

    #[test]
    fn palette_respects_dark_light_mode_and_config_overrides() {
        let dark = Palette::build(true, Some(rgb(0, 120, 212)), OverviewColors::default());
        let light = Palette::build(false, Some(rgb(0, 120, 212)), OverviewColors::default());
        assert!(dark.dark);
        assert!(!light.dark);
        assert!(luminance(dark.surface) < 60);
        assert!(luminance(light.surface) > 220);

        let mut custom = OverviewColors::default();
        custom.background = rgb(10, 20, 30);
        custom.selected = rgb(255, 0, 0);
        let p = Palette::build(false, Some(rgb(0, 120, 212)), custom);
        assert_eq!(p.surface, rgb(10, 20, 30));
        assert_eq!(p.selected, rgb(255, 0, 0));
    }

    #[test]
    fn palette_resolve_honors_noren_theme_override() {
        set_noren_theme(noren_sdk::ThemeConfig {
            mode: noren_sdk::ThemeMode::Light,
            material: noren_sdk::ThemeMaterial::Acrylic,
            accent_mode: noren_sdk::AccentMode::Custom,
            custom_accent: Some("#E06C75".to_string()),
        });
        let light = Palette::resolve(OverviewColors::default());
        assert!(!light.dark);
        assert_ne!(light.accent, 0);

        set_noren_theme(noren_sdk::ThemeConfig {
            mode: noren_sdk::ThemeMode::Dark,
            material: noren_sdk::ThemeMaterial::Mica,
            accent_mode: noren_sdk::AccentMode::Custom,
            custom_accent: Some("#60CDFF".to_string()),
        });
        let dark = Palette::resolve(OverviewColors::default());
        assert!(dark.dark);

        clear_noren_theme();
    }

    #[test]
    fn resolve_border_color_and_palette_support_accent() {
        set_noren_theme(noren_sdk::ThemeConfig {
            mode: noren_sdk::ThemeMode::Dark,
            material: noren_sdk::ThemeMaterial::Mica,
            accent_mode: noren_sdk::AccentMode::Custom,
            custom_accent: Some("#E06C75".to_string()),
        });
        assert_eq!(
            resolve_border_color(BorderColor::Accent),
            rgb(0xE0, 0x6C, 0x75)
        );
        assert_eq!(
            resolve_border_color(BorderColor::Custom(rgb(1, 2, 3))),
            rgb(1, 2, 3)
        );

        let mut ov = OverviewColors::default();
        ov.selected = ACCENT_COLOR;
        let pal = Palette::build(true, Some(rgb(0xE0, 0x6C, 0x75)), ov);
        assert_eq!(pal.selected, pal.accent);

        clear_noren_theme();
    }
}
