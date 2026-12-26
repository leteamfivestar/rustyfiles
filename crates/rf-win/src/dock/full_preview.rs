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
//! WHERE IT RUNS: on the UI thread, whose message loop serves the pop-up. None of the calls waits for the other program.

use std::sync::Once;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetMonitorInfoW, GetStockObject, HBRUSH, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDNEXT, GWL_EXSTYLE, GetTopWindow, GetWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, HWND_TOPMOST, IsIconic, IsZoomed, LWA_ALPHA,
    RegisterClassExW, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowPos,
    ShowWindow, WINDOWPLACEMENT, WNDCLASSEXW, WPF_RESTORETOMAXIMIZED, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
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

unsafe extern "system" fn full_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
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
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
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

/// The pop-up. Made at the first picture, kept hidden between pictures, destroyed when dropped.
#[derive(Default)]
pub struct FullPreview {
    hwnd: Option<isize>,
    /// The window shown now, and DWM's handle of its picture.
    shown: Option<(isize, isize)>,
}

impl FullPreview {
    /// The window whose picture is on the screen.
    pub fn showing(&self) -> Option<isize> {
        self.shown.map(|(source, _)| source)
    }

    /// Shows `source` at its full size where it stands, under every one of `under` (the dock's own windows). False when there is no
    /// picture of it: nothing is shown then, not even the window shown before.
    pub fn show(&mut self, source: isize, under: &[isize]) -> bool {
        let shown = self.try_show(source, under).is_some();
        if !shown {
            self.hide();
        }
        shown
    }

    fn try_show(&mut self, source: isize, under: &[isize]) -> Option<()> {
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
            let after = lowest_topmost(under).unwrap_or(HWND_TOPMOST);
            let _ = SetWindowPos(h, Some(after), at.left, at.top, at.width(), at.height(), SWP_NOACTIVATE | SWP_NOOWNERZORDER);
            // (shown in a call of its own: placed and shown in one, such a pop-up was seen to stay hidden, see `desktop::cornerpatch`)
            let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW);
        }
        Some(())
    }

    /// Takes the picture off the screen. Cheap when nothing is shown.
    pub fn hide(&mut self) {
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
        if let Some(h) = self.hwnd.take() {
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
    fn nothing_is_shown_for_a_window_that_is_not_there() {
        let mut p = FullPreview::default();
        assert!(!p.show(0, &[]));
        assert_eq!(p.showing(), None);
        p.hide();
    }
}
