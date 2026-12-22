use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect, IsIconic, IsWindowVisible,
    IsZoomed, GWL_EXSTYLE, GWL_STYLE, WS_CAPTION, WS_EX_TOOLWINDOW,
};

const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "XamlExplorerHostIslandWindow",
    "ForegroundStaging",
];

fn is_borderless_fullscreen_rect(
    rect: RECT,
    monitor: RECT,
    is_zoomed: bool,
    has_caption: bool,
) -> bool {
    let covers_monitor = rect.left <= monitor.left
        && rect.top <= monitor.top
        && rect.right >= monitor.right
        && rect.bottom >= monitor.bottom;
    if !covers_monitor {
        return false;
    }
    !(is_zoomed && has_caption)
}

fn is_foreground_borderless_fullscreen() -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }

        let mut class_buf = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut class_buf);
        if len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
            if SHELL_CLASSES.iter().any(|&c| c.eq_ignore_ascii_case(&class_name)) {
                return false;
            }
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return false;
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }

        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return false;
        }

        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return false;
        }

        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
        let is_zoomed = IsZoomed(hwnd).as_bool();

        is_borderless_fullscreen_rect(rect, info.rcMonitor, is_zoomed, has_caption)
    }
}

pub fn is_game_or_fullscreen_active() -> bool {
    let exclusive = unsafe {
        SHQueryUserNotificationState().is_ok_and(|state| {
            // 3 = D3D fullscreen (DirectX exclusive), 4 = presentation/exclusive
            state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE
        })
    };
    exclusive || is_foreground_borderless_fullscreen()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT { left: l, top: t, right: r, bottom: b }
    }

    #[test]
    fn detects_borderless_fullscreen_game_covering_monitor() {
        let mon = rect(0, 0, 2560, 1440);
        // BF6 borderless fullscreen: exact monitor bounds, not zoomed
        assert!(is_borderless_fullscreen_rect(mon, mon, false, false));
        assert!(is_borderless_fullscreen_rect(mon, mon, false, true));
    }

    #[test]
    fn ignores_maximized_desktop_app_and_partial_windows() {
        let mon = rect(0, 0, 2560, 1440);
        // Maximized browser/IDE leaves taskbar uncovered (2576x1408)
        assert!(!is_borderless_fullscreen_rect(rect(-8, -8, 2568, 1400), mon, true, true));
        // Maximized normal app even with auto-hide taskbar
        assert!(!is_borderless_fullscreen_rect(mon, mon, true, true));
    }
}
