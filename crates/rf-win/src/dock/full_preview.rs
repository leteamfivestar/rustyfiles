//! A window of an app shown at its full size, where it stands, while the pointer rests on its card in the dock's hover preview (as
//! Windows' taskbar does). The window itself is not touched: it is not raised, restored or activated. What is shown is one pop-up of
//! ours over the window's place with DWM's live picture of it, drawn 1:1.
//!
//! NOT WINDOWS' OWN PEEK: the taskbar uses an entry of dwmapi.dll without a name or documentation, which may change with any update.
//! `DwmRegisterThumbnail` is documented and already draws the pictures on the cards.
//!
//! THE POP-UP is never activated, lets every click and move through to what is under it, has no taskbar button, and stands directly
//! UNDER the dock's islands and the preview (all of them topmost), so it covers the other programs' windows and nothing of the dock.
//! A minimised window is shown where it would come back to, with the last picture DWM has of it.
//!
//! THE HIGHLIGHT (`dock_preview_full_border`): the pop-up is a little larger than the window and filled with the colour, and the
//! picture stands inside it; around a maximised window there is no room, so its frame lies over the window's own edge.
//!
//! THE OTHER WINDOWS SEE-THROUGH (`dock_preview_full_fade`): no window of another program is changed, a crash of ours could leave
//! it see-through for good. A second pop-up over all monitors, under the first, shows DWM's live picture of the desktop at that
//! strength: what is seen is the windows with the desktop behind them.
//!
//! WHERE IT RUNS: on the UI thread, whose message loop serves the pop-up. None of the calls waits for the other program.

use std::sync::Once;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_VISIBLE, DwmUpdateThumbnailProperties,
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, GetMonitorInfoW, HDC, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect, UpdateWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDNEXT, GWL_EXSTYLE, GWLP_USERDATA, GetClientRect, GetShellWindow, GetSystemMetrics, GetTopWindow, GetWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, HWND_TOPMOST, IsIconic, IsZoomed, LWA_ALPHA,
    RegisterClassExW, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, WINDOWPLACEMENT, WM_ERASEBKGND, WNDCLASSEXW, WPF_RESTORETOMAXIMIZED, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::layout::Rect;
use crate::switcher::thumbs::{Dwm, ThumbApi, usable_size};

const CLASS: PCWSTR = w!("rustyfiles.FullPreview");

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}

fn rect_of(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right, r.bottom)
}

/// Where a window stands, device px on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stand {
    /// What is seen of it.
    visible: Rect,
    /// The same with the invisible resize border around it.
    outer: Rect,
    maximized: bool,
}

/// Where the pop-up goes (screen) and where DWM draws the picture in it (from the pop-up's corner). DWM's picture may be of the
/// window with its invisible border: the border is then left outside the pop-up, where nothing is drawn. A picture of any other size
/// (a program that Windows scales itself) keeps its proportions in the middle of the window's place.
fn fit(visible: Rect, outer: Rect, source: Option<(i32, i32)>) -> (Rect, Rect) {
    let whole = |r: Rect| (r, Rect::new(0, 0, r.width(), r.height()));
    let Some((w, h)) = source else { return whole(visible) };
    let is = |r: Rect| (r.width() - w).abs() <= 2 && (r.height() - h).abs() <= 2;
    if is(visible) {
        return whole(visible);
    }
    if is(outer) {
        let (x, y) = (outer.left - visible.left, outer.top - visible.top);
        return (visible, Rect::from_xywh(x, y, outer.width(), outer.height()));
    }
    let k = (visible.width() as f32 / w as f32).min(visible.height() as f32 / h as f32);
    let (pw, ph) = (((w as f32 * k).round() as i32).max(1), ((h as f32 * k).round() as i32).max(1));
    whole(Rect::from_xywh(visible.left + (visible.width() - pw) / 2, visible.top + (visible.height() - ph) / 2, pw, ph))
}

/// How wide the highlight around the window is, at 100 %.
const FRAME: f32 = 3.0;

/// The pop-up with a frame of `b` px around the picture, from what [`fit`] answered: the pop-up (screen) and the picture's place in
/// it. `inside`: the frame takes the window's own edge instead of the room around it, and the picture is made smaller by it (a few
/// pixels in a whole screen). Not cut off with DWM's source rectangle: that is counted from the window's invisible border while the
/// size DWM tells is without it, and the picture came out 7 px to the right (seen live).
fn framed(at: Rect, picture: Rect, b: i32, inside: bool) -> (Rect, Rect) {
    let grow = |r: Rect, by: i32| Rect::new(r.left - by, r.top - by, r.right + by, r.bottom + by);
    let (outer, inner) = if inside { (at, grow(at, -b)) } else { (grow(at, b), at) };
    let x = |v: i32| b + (v as f32 * inner.width() as f32 / at.width().max(1) as f32).round() as i32;
    let y = |v: i32| b + (v as f32 * inner.height() as f32 / at.height().max(1) as f32).round() as i32;
    (outer, Rect::new(x(picture.left), y(picture.top), x(picture.right), y(picture.bottom)))
}

/// The frame's width on the monitor `at` is on.
fn frame_width(at: Rect) -> i32 {
    let r = RECT { left: at.left, top: at.top, right: at.right, bottom: at.bottom };
    let (mut x, mut y) = (96u32, 96u32);
    // SAFETY: writes the two numbers; they stay at 100 % when it fails
    unsafe {
        let _ = GetDpiForMonitor(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut x, &mut y);
    }
    ((FRAME * x as f32 / 96.0).round() as i32).max(1)
}

/// Where a minimised window comes back to. `normal` is its restored place in WORKSPACE coordinates (Windows counts them from the work
/// area's corner, not the monitor's), `border` the width of the invisible resize border.
fn restored(normal: Rect, to_maximized: bool, monitor: Rect, work: Rect, border: i32) -> Stand {
    if to_maximized {
        // (a maximised window hangs over the work area by its whole frame, the visible pixel included)
        let b = border + 1;
        return Stand { visible: work, outer: Rect::new(work.left - b, work.top - b, work.right + b, work.bottom + b), maximized: true };
    }
    let (dx, dy) = (work.left - monitor.left, work.top - monitor.top);
    let outer = Rect::new(normal.left + dx, normal.top + dy, normal.right + dx, normal.bottom + dy);
    Stand { visible: Rect::new(outer.left + border, outer.top, outer.right - border, outer.bottom - border), outer, maximized: false }
}

fn stand_of(source: isize) -> Option<Stand> {
    let h = hwnd_of(source);
    // SAFETY: plain reads into locals of the right size
    unsafe {
        if IsIconic(h).as_bool() {
            let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            GetWindowPlacement(h, &mut p).ok()?;
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(MonitorFromRect(&p.rcNormalPosition, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
                return None;
            }
            let dpi = GetDpiForWindow(h).max(96);
            let border = (GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) - 1).max(0);
            let to_maximized = p.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0;
            return Some(restored(rect_of(p.rcNormalPosition), to_maximized, rect_of(mi.rcMonitor), rect_of(mi.rcWork), border));
        }
        let mut outer = RECT::default();
        GetWindowRect(h, &mut outer).ok()?;
        let mut seen = RECT::default();
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut seen as *mut RECT as *mut _, size_of::<RECT>() as u32).is_err() {
            seen = outer;
        }
        Some(Stand { visible: rect_of(seen), outer: rect_of(outer), maximized: IsZoomed(h).as_bool() })
    }
}

/// The lowest of `windows` in the z order that is topmost: the pop-up goes directly under it.
fn lowest_topmost(windows: &[isize]) -> Option<HWND> {
    let mut found = None;
    // SAFETY: read-only calls. The walk is bounded, in case the list changes under it.
    unsafe {
        let mut cur = GetTopWindow(None).ok();
        for _ in 0..4096 {
            let Some(h) = cur.filter(|h| !h.is_invalid()) else { break };
            if windows.contains(&(h.0 as isize)) && GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 {
                found = Some(h);
            }
            cur = GetWindow(h, GW_HWNDNEXT).ok();
        }
    }
    found
}

/// The pop-ups' procedure. A pop-up is filled with the COLORREF in its user data: the frame's colour, black without one.
unsafe extern "system" fn full_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_ERASEBKGND {
        // SAFETY: for this message `wParam` is the device context to fill; the brush is ours and given back
        unsafe {
            let mut r = RECT::default();
            let _ = GetClientRect(hwnd, &mut r);
            let brush = CreateSolidBrush(COLORREF(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32));
            FillRect(HDC(wp.0 as *mut _), &r, brush);
            let _ = DeleteObject(brush.into());
        }
        return LRESULT(1);
    }
    // SAFETY: the default procedure, with the message as it arrived
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn create() -> Option<isize> {
    static CLASS_ONCE: Once = Once::new();
    // SAFETY: standard window-class registration and window creation, on the UI thread
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        CLASS_ONCE.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(full_proc),
                hInstance: hinst.into(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        });
        let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let h = match CreateWindowExW(ex, CLASS, w!(""), WS_POPUP, 0, 0, 1, 1, None, None, Some(hinst.into()), None) {
            Ok(h) => h,
            Err(e) => {
                log::warn!("dock: the full-size preview's window could not be made: {e}");
                return None;
            }
        };
        // (a layered window that was never given its attributes is not shown at all)
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA);
        Some(h.0 as isize)
    }
}

/// Shows a placed pop-up. In a call of its own: placed and shown in one, such a pop-up was seen to stay hidden (see
/// `desktop::cornerpatch`). The fill is painted now, not when the message loop comes to it: the last one would be seen first.
fn reveal(h: HWND) {
    // SAFETY: our own window, on its thread
    unsafe {
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW);
        let _ = InvalidateRect(Some(h), None, true);
        let _ = UpdateWindow(h);
    }
}

/// A layered window's opacity for a strength in percent.
fn alpha(percent: u8) -> u8 {
    ((u32::from(percent.min(100)) * 255 + 50) / 100) as u8
}

/// Places a picture of the WHOLE window in `at`, a rectangle of the window's own size. Without being asked for a part, DWM gives only
/// the primary monitor's part of the desktop window, which spans every monitor: drawn over all of them it was stretched, icons and all.
fn place_whole(thumb: isize, at: Rect) -> bool {
    let props = DWM_THUMBNAIL_PROPERTIES {
        dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_OPACITY | DWM_TNP_VISIBLE,
        rcDestination: RECT { left: at.left, top: at.top, right: at.right, bottom: at.bottom },
        rcSource: RECT { left: 0, top: 0, right: at.width(), bottom: at.height() },
        opacity: 255,
        fVisible: true.into(),
        fSourceClientAreaOnly: false.into(),
    };
    // SAFETY: a thumbnail registered by the caller, and a struct that outlives the call
    unsafe { DwmUpdateThumbnailProperties(thumb, &props) }.is_ok()
}

/// The picture of the desktop over every other window.
#[derive(Default)]
struct Fade {
    hwnd: Option<isize>,
    /// DWM's handle of the desktop's picture (`None`: there is no desktop window, the pop-up is plain black) while it is shown.
    shown: Option<Option<isize>>,
}

impl Fade {
    /// Shows it directly under `after`; at 0 % it goes.
    fn show(&mut self, percent: u8, after: HWND) {
        if percent == 0 {
            return self.hide();
        }
        let hwnd = match self.hwnd {
            Some(h) => h,
            None => match create() {
                Some(h) => *self.hwnd.insert(h),
                None => return,
            },
        };
        let h = hwnd_of(hwnd);
        // SAFETY: our own window, on its thread; the rest only reads
        unsafe {
            let _ = SetLayeredWindowAttributes(h, COLORREF(0), alpha(percent), LWA_ALPHA);
            if self.shown.is_some() {
                return;
            }
            let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
            let (w, tall) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
            let desktop = GetShellWindow();
            let mut r = RECT::default();
            let thumb = (!desktop.is_invalid() && GetWindowRect(desktop, &mut r).is_ok())
                .then(|| Dwm.register(hwnd, desktop.0 as isize).map_err(|e| log::debug!("dock: no picture of the desktop: {e:#}")).ok())
                .flatten()
                .filter(|&t| {
                    let placed = place_whole(t, Rect::new(r.left - x, r.top - y, r.right - x, r.bottom - y));
                    if !placed {
                        Dwm.unregister(t);
                    }
                    placed
                });
            self.shown = Some(thumb);
            let _ = SetWindowPos(h, Some(after), x, y, w, tall, SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
        reveal(h);
    }

    fn hide(&mut self) {
        let Some(thumb) = self.shown.take() else { return };
        if let Some(h) = self.hwnd {
            // SAFETY: our own window, on its thread
            unsafe {
                let _ = ShowWindow(hwnd_of(h), SW_HIDE);
            }
        }
        if let Some(t) = thumb {
            Dwm.unregister(t);
        }
    }
}

/// How a window is shown at full size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Look {
    /// The colour (0xRRGGBB) of a frame around the window.
    pub frame: Option<u32>,
    /// How see-through the other windows are meanwhile, percent.
    pub fade: u8,
}

/// The pop-up. Made at the first picture, kept hidden between pictures, destroyed when dropped.
#[derive(Default)]
pub struct FullPreview {
    hwnd: Option<isize>,
    fade: Fade,
    /// The window shown now, and DWM's handle of its picture.
    shown: Option<(isize, isize)>,
}

impl FullPreview {
    /// The window whose picture is on the screen.
    pub fn showing(&self) -> Option<isize> {
        self.shown.map(|(source, _)| source)
    }

    /// Shows `source` at its full size where it stands, under every one of `under` (the dock's own windows). False when
    /// there is no picture of it: nothing is shown then, not even the window shown before.
    pub fn show(&mut self, source: isize, under: &[isize], look: Look) -> bool {
        let shown = self.try_show(source, under, look).is_some();
        if !shown {
            self.hide();
        }
        shown
    }

    fn try_show(&mut self, source: isize, under: &[isize], look: Look) -> Option<()> {
        let stand = stand_of(source)?;
        let hwnd = match self.hwnd {
            Some(h) => h,
            None => *self.hwnd.insert(create()?),
        };
        let thumb = Dwm.register(hwnd, source).map_err(|e| log::debug!("dock: no full-size picture of {source:#x}: {e:#}")).ok()?;
        let minimized = super::winops::is_minimized(source);
        let size = usable_size(Dwm.source_size(thumb), minimized);
        let (at, picture) = fit(stand.visible, stand.outer, size);
        if (minimized && size.is_none()) || at.width() <= 0 || at.height() <= 0 {
            Dwm.unregister(thumb);
            return None;
        }
        let (at, picture) = match look.frame {
            Some(_) => framed(at, picture, frame_width(at), stand.maximized),
            None => (at, picture),
        };
        // (0xRRGGBB to Windows' 0x00BBGGRR)
        let fill = look.frame.map_or(0, |c| (c & 0xFF) << 16 | (c & 0xFF00) | (c >> 16) & 0xFF);
        // the picture before the window's place, so that the black under it is never seen alone
        if let Err(e) = Dwm.place(thumb, picture) {
            log::debug!("dock: cannot place the full-size picture of {source:#x}: {e:#}");
            Dwm.unregister(thumb);
            return None;
        }
        if let Some((_, old)) = self.shown.replace((source, thumb)) {
            Dwm.unregister(old);
        }
        let corners: DWM_WINDOW_CORNER_PREFERENCE = if stand.maximized { DWMWCP_DONOTROUND } else { DWMWCP_ROUND };
        let h = hwnd_of(hwnd);
        // SAFETY: our own window, on its thread
        unsafe {
            // (Windows 10 has no such attribute and no round corners)
            let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &corners as *const _ as *const _, size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
            SetWindowLongPtrW(h, GWLP_USERDATA, fill as isize);
            let after = lowest_topmost(under).unwrap_or(HWND_TOPMOST);
            // (both go directly under the dock, so the window, placed last, stands over the desktop's picture)
            self.fade.show(look.fade, after);
            let _ = SetWindowPos(h, Some(after), at.left, at.top, at.width(), at.height(), SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
        reveal(h);
        Some(())
    }

    /// Takes the picture off the screen. Cheap when nothing is shown.
    pub fn hide(&mut self) {
        self.fade.hide();
        let Some((_, thumb)) = self.shown.take() else { return };
        if let Some(h) = self.hwnd {
            // SAFETY: our own window, on its thread
            unsafe {
                let _ = ShowWindow(hwnd_of(h), SW_HIDE);
            }
        }
        Dwm.unregister(thumb);
    }
}

impl Drop for FullPreview {
    fn drop(&mut self) {
        self.hide();
        for h in [self.hwnd.take(), self.fade.hwnd.take()].into_iter().flatten() {
            // SAFETY: our own window, on its thread
            unsafe {
                let _ = DestroyWindow(hwnd_of(h));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEEN: Rect = Rect::new(107, 50, 907, 650);
    const OUTER: Rect = Rect::new(100, 50, 914, 657);

    #[test]
    fn a_picture_of_what_is_seen_fills_the_window_s_place() {
        assert_eq!(fit(SEEN, OUTER, Some((800, 600))), (SEEN, Rect::new(0, 0, 800, 600)));
        assert_eq!(fit(SEEN, OUTER, None), (SEEN, Rect::new(0, 0, 800, 600)), "size not known");
    }

    #[test]
    fn a_picture_with_the_invisible_border_keeps_the_border_outside() {
        let (at, picture) = fit(SEEN, OUTER, Some((814, 607)));
        assert_eq!(at, SEEN);
        assert_eq!(picture, Rect::new(-7, 0, 807, 607), "1:1, moved by the border");
    }

    #[test]
    fn a_picture_of_another_size_keeps_its_shape() {
        // a program Windows scales itself: half the size, the same shape
        assert_eq!(fit(SEEN, OUTER, Some((400, 300))), (SEEN, Rect::new(0, 0, 800, 600)));
        // another shape: in the middle, not stretched
        let (at, picture) = fit(SEEN, OUTER, Some((600, 600)));
        assert_eq!(at, Rect::new(207, 50, 807, 650));
        assert_eq!(picture, Rect::new(0, 0, 600, 600));
    }

    #[test]
    fn a_frame_stands_around_the_window_and_the_picture_stays_where_it_was() {
        let (at, picture) = fit(SEEN, OUTER, Some((800, 600)));
        let (popup, place) = framed(at, picture, 3, false);
        assert_eq!(popup, Rect::new(104, 47, 910, 653));
        assert_eq!(place, Rect::new(3, 3, 803, 603), "the window's own place on the screen, 1:1");
        // a picture with the invisible border: still 1:1, the border (which is see-through) lies on the frame
        let (at, picture) = fit(SEEN, OUTER, Some((814, 607)));
        assert_eq!(framed(at, picture, 3, false).1, Rect::new(-4, 3, 810, 610));
    }

    #[test]
    fn the_frame_of_a_maximised_window_lies_over_its_edge() {
        let work = Rect::new(0, 0, 1920, 1040);
        let (popup, place) = framed(work, Rect::new(0, 0, 1920, 1040), 3, true);
        assert_eq!(popup, work, "nothing on the next monitor");
        assert_eq!(place, Rect::new(3, 3, 1917, 1037));
    }

    #[test]
    fn a_minimised_window_is_shown_where_it_comes_back_to() {
        let (monitor, work) = (Rect::new(0, 0, 1920, 1080), Rect::new(0, 48, 1920, 1080));
        // a bar at the top: the restored place is counted from under it
        let s = restored(Rect::new(100, 2, 914, 609), false, monitor, work, 7);
        assert_eq!((s.visible, s.outer, s.maximized), (SEEN, OUTER, false));
        let m = restored(Rect::new(100, 2, 914, 609), true, monitor, work, 7);
        assert_eq!((m.visible, m.maximized), (work, true));
        assert_eq!((m.outer.width(), m.outer.height()), (1936, 1048));
    }

    #[test]
    fn a_strength_in_percent_is_the_whole_range_of_a_window_s_opacity() {
        assert_eq!([alpha(0), alpha(50), alpha(100), alpha(255)], [0, 128, 255, 255]);
    }

    #[test]
    fn nothing_is_shown_for_a_window_that_is_not_there() {
        let mut p = FullPreview::default();
        assert!(!p.show(0, &[], Look::default()));
        assert_eq!(p.showing(), None);
        p.hide();
    }
}
