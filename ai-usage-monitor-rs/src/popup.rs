use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::models::{AllQuotasSnapshot, ClaudeAccount, ClaudeWindow, QuotaGroup};

fn reset_lines(credits: &crate::models::ResetCredits) -> Vec<String> {
    let mut lines = credits.display_lines();
    lines.push(crate::auto_reset::display_status().to_owned());
    lines
}

fn zai_lines(result: &crate::models::ServiceResult<crate::models::ZaiData>) -> Vec<String> {
    let mut lines = result.data.as_ref().map(|data| data.display_lines()).unwrap_or_default();
    if let Some(error) = result.error.as_ref() { lines.insert(0, error.clone()); }
    if lines.is_empty() { lines.push("Cuota Z.AI no disponible".into()); }
    if crate::auto_reset::ENABLED.load(Ordering::Relaxed) { lines.push(crate::zai::auto_reset_status().into()); }
    lines
}

fn zai_height(result: &crate::models::ServiceResult<crate::models::ZaiData>) -> i32 {
    (44 + zai_lines(result).len() as i32 * 18).max(100)
}

fn claude_reset_lines(account: &ClaudeAccount) -> Vec<String> {
    let Some(credits) = account.usage.data.as_ref().and_then(|d| d.reset_credits.as_ref()) else {
        return Vec::new();
    };
    let mut lines = credits.display_lines();
    lines.push(crate::claude::auto_reset_status(account).to_owned());
    lines
}

/// Cuenta regresiva de las ventanas en curso. Sin fecha de reinicio no hay nada que contar:
/// la ventana de 5h de Claude empieza con el primer mensaje.
fn claude_countdowns(windows: &[ClaudeWindow]) -> String {
    windows
        .iter()
        .filter(|w| (w.label == "5h" || w.label == "7d") && w.resets_at.is_some())
        .map(|w| format!("Reset {}: {}", w.label, w.resets_in.as_deref().unwrap_or("N/A")))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Alto de la línea con el correo, bajo el título.
fn claude_email_height(account: &ClaudeAccount) -> i32 {
    if account.email.is_some() { 18 } else { 0 }
}

fn claude_height(account: &ClaudeAccount) -> i32 {
    let result = &account.usage;
    let windows = result.data.as_ref().map(|d| d.windows.len() as i32).unwrap_or(0);
    let error_line = if result.data.is_some() && result.error.is_some() { 18 } else { 0 };
    let credits_extra = claude_reset_lines(account).len() as i32 * 18;
    44 + claude_email_height(account) + windows * 30 + 20 + error_line + credits_extra
}

/// Ventanas disponibles de una familia AGY, de menor a mayor duración: (etiqueta, restante, reset).
fn antigravity_rows(group: &QuotaGroup) -> Vec<(&'static str, f64, &str)> {
    let mut rows = Vec::with_capacity(2);
    if let Some(pct) = group.remaining_5h_percent {
        rows.push(("5h", pct, group.reset_5h_in.as_deref().unwrap_or("N/A")));
    }
    if let Some(pct) = group.weekly_remaining_percent {
        rows.push(("7d", pct, group.reset_weekly_in.as_deref().unwrap_or("N/A")));
    }
    rows
}

/// Alto de la tarjeta AGY: una fila por ventana disponible, con la misma estructura que las tarjetas Codex.
fn antigravity_height(group: &QuotaGroup) -> i32 {
    44 + antigravity_rows(group).len() as i32 * 30 + 20
}

static POPUP_HWND: AtomicUsize = AtomicUsize::new(0);
static POPUP_SNAPSHOT: Mutex<Option<AllQuotasSnapshot>> = Mutex::new(None);

// Colors in BGR format for Win32 COLORREF
const COLOR_BG: u32 = 0x1A1A1A;       // #1a1a1a
const COLOR_CARD: u32 = 0x2B2B2B;     // #2b2b2b
const COLOR_BAR_BG: u32 = 0x3D3D3D;   // #3d3d3d
const COLOR_TEXT: u32 = 0xFFFFFF;     // #ffffff
const COLOR_MUTED: u32 = 0x808080;    // #808080
const COLOR_GREEN: u32 = 0x43A02E;    // #2ea043 -> BGR: 0x43A02E
const COLOR_YELLOW: u32 = 0x2299D2;   // #d29922 -> BGR: 0x2299D2
const COLOR_RED: u32 = 0x4951F8;      // #f85149 -> BGR: 0x4951F8
const COLOR_ACCENT: u32 = 0xFFA658;   // #58a6ff -> BGR: 0xFFA658

/// Color propio de cada cuenta Claude (franja y correo), en el orden del snapshot.
const CLAUDE_ACCENTS: [u32; 4] = [
    0x5777D9, // #d97757 naranja
    0xF771A3, // #a371f7 violeta
    0xC5D339, // #39d3c5 turquesa
    0xBA61DB, // #db61ba rosa
];

fn pct_color(pct: Option<f64>) -> u32 {
    match pct {
        Some(p) if p > 50.0 => COLOR_GREEN,
        Some(p) if p > 20.0 => COLOR_YELLOW,
        Some(_) => COLOR_RED,
        None => COLOR_MUTED,
    }
}

pub fn get_popup_hwnd() -> Option<HWND> {
    let raw = POPUP_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        Some(HWND(raw as *mut _))
    } else {
        None
    }
}

pub fn init_popup() -> HWND {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap();
        let class_name: Vec<u16> = "ai_usage_monitor_fluent_popup\0".encode_utf16().collect();

        let wnd_class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(popup_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance.into(),
            hIcon: HICON::default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
        };

        let _ = RegisterClassW(&wnd_class);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            w!("AIUsageMonitorPopup"),
            WS_POPUP,
            0,
            0,
            350,
            500,
            None,
            None,
            hinstance,
            None,
        ).expect("Failed to create popup window");

        // Windows 11 rounded corners
        let corner_pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner_pref as *const _ as *const _,
            std::mem::size_of_val(&corner_pref) as u32,
        );

        POPUP_HWND.store(hwnd.0 as usize, Ordering::SeqCst);
        hwnd
    }
}

pub fn toggle_popup() {
    if let Some(hwnd) = get_popup_hwnd() {
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_HIDE);
                return;
            }
        }
    }
    show_popup();
}

pub fn hide_popup() {
    if let Some(hwnd) = get_popup_hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub fn show_popup() {
    let Some(hwnd) = get_popup_hwnd() else { return; };
    let content_h = calculate_content_height();

    unsafe {
        let mut wa = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut wa as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );

        let max_h = (wa.bottom - wa.top - 24).max(320);
        let h = content_h.min(max_h);
        let width = 350;
        let x = wa.right - width - 16;
        let y = wa.bottom - h - 12;

        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            width,
            h,
            SWP_SHOWWINDOW,
        );

        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(hwnd, None, true);
    }
}

pub fn update_popup_data(snapshot: &AllQuotasSnapshot) {
    if let Ok(mut lock) = POPUP_SNAPSHOT.lock() {
        *lock = Some(snapshot.clone());
    }

    if let Some(hwnd) = get_popup_hwnd() {
        let is_vis = unsafe { IsWindowVisible(hwnd).as_bool() };
        if is_vis {
            show_popup();
        }
    }
}

fn calculate_content_height() -> i32 {
    let mut h = 56; // Header height + margins

    let lock = POPUP_SNAPSHOT.lock().unwrap();
    let Some(ref snap) = *lock else {
        return 200;
    };

    // Antigravity cards
    if let Some(ref a) = snap.antigravity.data {
        for g in &a.groups {
            h += antigravity_height(g) + 8;
        }
    }

    // Codex cards
    if let Some(ref c) = snap.codex.data {
        for acct in &c.accounts {
            let mut num_windows = 0;
            if let Some(ref p) = acct.primary {
                if p.remaining_percent.is_some() { num_windows += 1; }
            }
            if let Some(ref s) = acct.secondary {
                if s.remaining_percent.is_some() { num_windows += 1; }
            }
            let credits_extra = acct.reset_credits.as_ref()
                .map(|credits| reset_lines(credits).len() as i32 * 18).unwrap_or(0);
            h += 44 + num_windows * 30 + 20 + credits_extra + 8;
        }
    }

    // ZAI card
    h += zai_height(&snap.zai) + 8;

    // Claude cards, una por cuenta
    for account in &snap.claude_accounts {
        h += claude_height(account) + 8;
    }

    h += 16;
    h.max(320)
}

unsafe extern "system" fn popup_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);

                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;

                // Double buffer
                let mem_dc = CreateCompatibleDC(hdc);
                let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem_dc, mem_bmp);

                render_popup_ui(mem_dc, w, h);

                let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);

                let _ = SelectObject(mem_dc, old_bmp);
                let _ = DeleteObject(mem_bmp);
                let _ = DeleteDC(mem_dc);

                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }

            WM_ACTIVATE => {
                let active = (wparam.0 & 0xFFFF) as u32;
                if active == WA_INACTIVE {
                    hide_popup();
                }
                LRESULT(0)
            }

            WM_KILLFOCUS => {
                hide_popup();
                LRESULT(0)
            }

            WM_KEYDOWN => {
                if wparam.0 == 0x1B { // VK_ESCAPE
                    hide_popup();
                }
                LRESULT(0)
            }

            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;

                // Close button [X] at (w - 38, 14, 24, 24)
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let close_x = rect.right - 38;
                let close_y = 14;

                if x >= close_x && x <= close_x + 24 && y >= close_y && y <= close_y + 24 {
                    hide_popup();
                }
                LRESULT(0)
            }

            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn create_font(name: &str, size_pt: i32, bold: bool) -> HFONT {
    let name_utf16: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        CreateFontW(
            -size_pt,
            0,
            0,
            0,
            if bold { 700 } else { 400 },
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(name_utf16.as_ptr()),
        )
    }
}

unsafe fn draw_text_helper(hdc: HDC, text: &str, mut rect: RECT, format: DRAW_TEXT_FORMAT) {
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let _ = DrawTextW(hdc, &mut utf16, &mut rect, format);
    }
}

unsafe fn draw_rounded_card(hdc: HDC, x: i32, y: i32, w: i32, h: i32, bg_color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(bg_color));
        let pen = CreatePen(PS_NULL, 0, COLORREF(bg_color));
        let old_brush = SelectObject(hdc, brush);
        let old_pen = SelectObject(hdc, pen);

        let _ = RoundRect(hdc, x, y, x + w, y + h, 14, 14);

        let _ = SelectObject(hdc, old_brush);
        let _ = SelectObject(hdc, old_pen);
        let _ = DeleteObject(brush);
        let _ = DeleteObject(pen);
    }
}

unsafe fn draw_progress_bar(hdc: HDC, x: i32, y: i32, w: i32, h: i32, pct: Option<f64>) {
    unsafe {
        // Background
        let bg_brush = CreateSolidBrush(COLORREF(COLOR_BAR_BG));
        let bg_pen = CreatePen(PS_NULL, 0, COLORREF(COLOR_BAR_BG));
        let old_brush = SelectObject(hdc, bg_brush);
        let old_pen = SelectObject(hdc, bg_pen);
        let _ = RoundRect(hdc, x, y, x + w, y + h, h, h);

        // Filled portion
        if let Some(p) = pct {
            let fill_w = ((w as f64) * (p.clamp(0.0, 100.0) / 100.0)).round() as i32;
            if fill_w > 0 {
                let fg_color = pct_color(Some(p));
                let fg_brush = CreateSolidBrush(COLORREF(fg_color));
                let fg_pen = CreatePen(PS_NULL, 0, COLORREF(fg_color));
                let _ = SelectObject(hdc, fg_brush);
                let _ = SelectObject(hdc, fg_pen);

                let fill_radius = h.min(fill_w);
                let _ = RoundRect(hdc, x, y, x + fill_w, y + h, fill_radius, fill_radius);

                let _ = SelectObject(hdc, old_brush);
                let _ = SelectObject(hdc, old_pen);
                let _ = DeleteObject(fg_brush);
                let _ = DeleteObject(fg_pen);
            }
        }

        let _ = SelectObject(hdc, old_brush);
        let _ = SelectObject(hdc, old_pen);
        let _ = DeleteObject(bg_brush);
        let _ = DeleteObject(bg_pen);
    }
}

/// Fila de ventana compartida por las tarjetas AGY y Codex: etiqueta "5h"/"7d", barra y porcentaje grande.
unsafe fn draw_window_row(
    hdc: HDC,
    card_x: i32,
    card_w: i32,
    win_y: i32,
    label: &str,
    pct: f64,
    label_font: HFONT,
    pct_font: HFONT,
) {
    unsafe {
        let _ = SelectObject(hdc, label_font);
        let _ = SetTextColor(hdc, COLORREF(COLOR_MUTED));
        draw_text_helper(
            hdc,
            label,
            RECT { left: card_x + 12, top: win_y + 2, right: card_x + 36, bottom: win_y + 22 },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        draw_progress_bar(hdc, card_x + 40, win_y + 7, card_w - 110, 10, Some(pct));

        let _ = SelectObject(hdc, pct_font);
        let _ = SetTextColor(hdc, COLORREF(pct_color(Some(pct))));
        draw_text_helper(
            hdc,
            &format!("{:.0}%", pct),
            RECT { left: card_x + card_w - 65, top: win_y - 2, right: card_x + card_w - 12, bottom: win_y + 22 },
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

unsafe fn render_popup_ui(hdc: HDC, total_w: i32, total_h: i32) {
    unsafe {
        // Fill window background
        let bg_brush = CreateSolidBrush(COLORREF(COLOR_BG));
        let full_rect = RECT { left: 0, top: 0, right: total_w, bottom: total_h };
        let _ = FillRect(hdc, &full_rect, bg_brush);
        let _ = DeleteObject(bg_brush);

        let _ = SetBkMode(hdc, TRANSPARENT);

        // Fonts
        let font_title = create_font("Segoe UI", 20, true);
        let font_card_title = create_font("Segoe UI", 15, true);
        let font_pct = create_font("Segoe UI", 16, true);
        let font_pct_big = create_font("Segoe UI", 20, true);
        let font_sub = create_font("Segoe UI", 13, false);
        let font_win_label = create_font("Segoe UI", 13, true);

        // 1. Header: "⚡ Cuotas IA" + [✕]
        let old_font = SelectObject(hdc, font_title);
        let _ = SetTextColor(hdc, COLORREF(COLOR_TEXT));
        draw_text_helper(
            hdc,
            "⚡ Cuotas IA",
            RECT { left: 18, top: 14, right: total_w - 50, bottom: 42 },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // Close button
        let _ = SelectObject(hdc, font_card_title);
        let _ = SetTextColor(hdc, COLORREF(COLOR_MUTED));
        draw_text_helper(
            hdc,
            "✕",
            RECT { left: total_w - 38, top: 14, right: total_w - 14, bottom: 38 },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        let lock = POPUP_SNAPSHOT.lock().unwrap();
        let Some(ref snap) = *lock else {
            let _ = SelectObject(hdc, font_sub);
            let _ = SetTextColor(hdc, COLORREF(COLOR_MUTED));
            draw_text_helper(
                hdc,
                "Cargando cuotas...",
                RECT { left: 18, top: 60, right: total_w - 18, bottom: 90 },
                DT_LEFT | DT_SINGLELINE,
            );
            let _ = SelectObject(hdc, old_font);
            return;
        };

        let card_x = 14;
        let card_w = total_w - 28;
        let mut cur_y = 52;

        // 1b. Claude Cards, una por cuenta
        for (index, account) in snap.claude_accounts.iter().enumerate() {
            let cl = &account.usage;
            let accent = CLAUDE_ACCENTS[index % CLAUDE_ACCENTS.len()];
            let card_h = claude_height(account);
            draw_rounded_card(hdc, card_x, cur_y, card_w, card_h, COLOR_CARD);
            draw_rounded_card(hdc, card_x, cur_y + 10, 5, card_h - 20, accent);

            let plan = cl.data.as_ref().and_then(|d| d.plan.as_deref()).unwrap_or("").to_uppercase();
            let mut title = format!("🟠 Claude · {}", account.label);
            if !plan.is_empty() { title.push_str(&format!(" · {}", plan)); }
            let _ = SelectObject(hdc, font_card_title);
            let _ = SetTextColor(hdc, COLORREF(COLOR_TEXT));
            draw_text_helper(
                hdc,
                &title,
                RECT { left: card_x + 12, top: cur_y + 8, right: card_x + card_w - 12, bottom: cur_y + 26 },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            if let Some(ref email) = account.email {
                let _ = SelectObject(hdc, font_sub);
                let _ = SetTextColor(hdc, COLORREF(accent));
                draw_text_helper(
                    hdc,
                    email,
                    RECT { left: card_x + 12, top: cur_y + 27, right: card_x + card_w - 12, bottom: cur_y + 43 },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }

            let mut win_y = cur_y + 30 + claude_email_height(account);
            let windows = cl.data.as_ref().map(|d| d.windows.as_slice()).unwrap_or(&[]);
            for w in windows {
                let _ = SelectObject(hdc, font_win_label);
                let _ = SetTextColor(hdc, COLORREF(COLOR_MUTED));
                // "7d Opus" no cabe en 24px: se abrevia a la inicial del modelo.
                let short = match w.label.as_str() { "7d Opus" => "7dO", "7d Sonnet" => "7dS", other => other };
                draw_text_helper(
                    hdc,
                    short,
                    RECT { left: card_x + 12, top: win_y + 2, right: card_x + 40, bottom: win_y + 22 },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_progress_bar(hdc, card_x + 42, win_y + 7, card_w - 112, 10, w.remaining_percent);
                let _ = SelectObject(hdc, font_pct_big);
                let _ = SetTextColor(hdc, COLORREF(pct_color(w.remaining_percent)));
                let pct_text = w.remaining_percent.map(|p| format!("{:.0}%", p)).unwrap_or_else(|| "N/A".into());
                draw_text_helper(
                    hdc,
                    &pct_text,
                    RECT { left: card_x + card_w - 65, top: win_y - 2, right: card_x + card_w - 12, bottom: win_y + 22 },
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                );
                win_y += 30;
            }

            let _ = SelectObject(hdc, font_sub);
            let (sub_text, sub_color) = if windows.is_empty() {
                (cl.error.clone().unwrap_or_else(|| "Cuota Claude no disponible".into()), COLOR_YELLOW)
            } else {
                (claude_countdowns(windows), COLOR_MUTED)
            };
            let _ = SetTextColor(hdc, COLORREF(sub_color));
            draw_text_helper(
                hdc,
                &sub_text,
                RECT { left: card_x + 12, top: win_y + 2, right: card_x + card_w - 12, bottom: win_y + 18 },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            let mut extra_y = win_y + 18;
            if !windows.is_empty() {
                if let Some(ref err) = cl.error {
                    let _ = SetTextColor(hdc, COLORREF(COLOR_YELLOW));
                    draw_text_helper(
                        hdc,
                        err,
                        RECT { left: card_x + 12, top: extra_y, right: card_x + card_w - 12, bottom: extra_y + 16 },
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                    extra_y += 18;
                }
            }
            let _ = SetTextColor(hdc, COLORREF(COLOR_MUTED));
            for line in claude_reset_lines(account) {
                draw_text_helper(
                    hdc,
                    &line,
                    RECT { left: card_x + 12, top: extra_y, right: card_x + card_w - 12, bottom: extra_y + 16 },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                extra_y += 18;
            }

            cur_y += card_h + 8;
        }

        // 2. Antigravity Cards (Claude, Gemini, Argon): una fila por ventana, como las tarjetas Codex
        if let Some(ref a) = snap.antigravity.data {
            for g in &a.groups {
                let rows = antigravity_rows(g);
                let card_h = antigravity_height(g);
                draw_rounded_card(hdc, card_x, cur_y, card_w, card_h, COLOR_CARD);

                // Title: "🛸 AGY · {label}"
                let _ = SelectObject(hdc, font_card_title);
                let _ = SetTextColor(hdc, COLORREF(COLOR_TEXT));
                draw_text_helper(
                    hdc,
                    &format!("🛸 AGY · {}", g.label),
                    RECT { left: card_x + 12, top: cur_y + 8, right: card_x + card_w - 12, bottom: cur_y + 26 },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                let mut win_y = cur_y + 30;
                for (name, pct, _) in &rows {
                    draw_window_row(hdc, card_x, card_w, win_y, name, *pct, font_win_label, font_pct_big);
                    win_y += 30;
                }

                // Subtitle: reset de cada ventana disponible
                let (sub_text, sub_color) = if rows.is_empty() {
                    ("Cuota no disponible".to_string(), COLOR_YELLOW)
                } else {
                    (
                        rows.iter().map(|(w, _, r)| format!("Reset {}: {}", w, r)).collect::<Vec<_>>().join(" · "),
                        COLOR_MUTED,
                    )
                };
                let _ = SelectObject(hdc, font_sub);
                let _ = SetTextColor(hdc, COLORREF(sub_color));
                draw_text_helper(
                    hdc,
                    &sub_text,
                    RECT { left: card_x + 12, top: win_y + 2, right: card_x + card_w - 12, bottom: win_y + 18 },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                cur_y += card_h + 8;
            }
        }

        // 3. Codex Cards (Codex, OpenCode)
        if let Some(ref c) = snap.codex.data {
            for acct in &c.accounts {
                let mut windows = Vec::new();
                if let Some(ref p) = acct.primary {
                    if let Some(rem) = p.remaining_percent {
                        let rst = p.resets_in.as_deref().unwrap_or("N/A");
                        windows.push(("5h", rem, rst));
                    }
                }
                if let Some(ref s) = acct.secondary {
                    if let Some(rem) = s.remaining_percent {
                        let rst = s.resets_in.as_deref().unwrap_or("N/A");
                        windows.push(("7d", rem, rst));
                    }
                }

                let credits_extra = acct.reset_credits.as_ref()
                    .map(|credits| reset_lines(credits).len() as i32 * 18).unwrap_or(0);
                let card_h = 44 + (windows.len() as i32) * 30 + 20 + credits_extra;
                draw_rounded_card(hdc, card_x, cur_y, card_w, card_h, COLOR_CARD);

                // Title: "🔵 Codex · {label}"
                let _ = SelectObject(hdc, font_card_title);
                let _ = SetTextColor(hdc, COLORREF(COLOR_TEXT));
                draw_text_helper(
                    hdc,
                    &format!("🔵 Codex · {}", acct.label),
                    RECT { left: card_x + 12, top: cur_y + 8, right: card_x + card_w - 12, bottom: cur_y + 26 },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                let mut win_y = cur_y + 30;
                for (name, pct, _) in &windows {
                    draw_window_row(hdc, card_x, card_w, win_y, name, *pct, font_win_label, font_pct_big);
                    win_y += 30;
                }

                // Subtitle
                let sub_text = if let Some(ref err) = acct.error {
                    format!("Cuota no disponible · {}", err)
                } else {
                    let plan = acct.plan_type.as_deref().unwrap_or("?").to_uppercase();
                    let resets = windows.iter().map(|(w, _, r)| format!("Reset {}: {}", w, r)).collect::<Vec<_>>().join(" · ");
                    format!("{} · {}", plan, resets)
                };

                let _ = SelectObject(hdc, font_sub);
                let _ = SetTextColor(hdc, COLORREF(COLOR_MUTED));
                draw_text_helper(
                    hdc,
                    &sub_text,
                    RECT { left: card_x + 12, top: win_y + 2, right: card_x + card_w - 12, bottom: win_y + 18 },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                // Reset credits
                if let Some(ref rc) = acct.reset_credits {
                    let avail = rc.available_count.unwrap_or(0);
                    let _ = SetTextColor(hdc, COLORREF(if avail > 0 { COLOR_ACCENT } else { COLOR_MUTED }));
                    for (index, line) in reset_lines(rc).iter().enumerate() {
                        let line_y = win_y + 18 + index as i32 * 18;
                        draw_text_helper(hdc, line,
                            RECT { left: card_x + 12, top: line_y, right: card_x + card_w - 12, bottom: line_y + 16 },
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                    }
                }

                cur_y += card_h + 8;
            }
        }

        // 4. Z.AI Card
        {
            let z = snap.zai.data.as_ref();
            let card_h = zai_height(&snap.zai);
            draw_rounded_card(hdc, card_x, cur_y, card_w, card_h, COLOR_CARD);

            // Title: "🧠 Z.AI Coding Plan"
            let _ = SelectObject(hdc, font_card_title);
            let _ = SetTextColor(hdc, COLORREF(COLOR_TEXT));
            draw_text_helper(
                hdc,
                "🧠 Z.AI Coding Plan",
                RECT { left: card_x + 12, top: cur_y + 8, right: card_x + card_w - 70, bottom: cur_y + 26 },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            let coding_lim = z.and_then(|z| z.limits.iter().find(|l| l.kind == "coding_5h"));
            let pct = coding_lim.and_then(|l| l.remaining_percent);

            // Pct
            let _ = SelectObject(hdc, font_pct);
            let _ = SetTextColor(hdc, COLORREF(pct_color(pct)));
            let pct_text = pct.map(|p| format!("{:.0}%", p)).unwrap_or_else(|| "N/A".to_string());
            draw_text_helper(
                hdc,
                &pct_text,
                RECT { left: card_x + card_w - 65, top: cur_y + 8, right: card_x + card_w - 12, bottom: cur_y + 26 },
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );

            // Progress bar
            draw_progress_bar(hdc, card_x + 12, cur_y + 30, card_w - 24, 6, pct);

            let sub_text = zai_lines(&snap.zai).join("\n");
            let _ = SelectObject(hdc, font_sub);
            let _ = SetTextColor(hdc, COLORREF(COLOR_MUTED));
            draw_text_helper(
                hdc,
                &sub_text,
                RECT { left: card_x + 12, top: cur_y + 40, right: card_x + card_w - 12, bottom: cur_y + card_h - 6 },
                DT_LEFT | DT_WORDBREAK,
            );
        }

        // Clean up GDI objects
        let _ = SelectObject(hdc, old_font);
        let _ = DeleteObject(font_title);
        let _ = DeleteObject(font_card_title);
        let _ = DeleteObject(font_pct);
        let _ = DeleteObject(font_pct_big);
        let _ = DeleteObject(font_sub);
        let _ = DeleteObject(font_win_label);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(five: Option<f64>, weekly: Option<f64>) -> QuotaGroup {
        QuotaGroup {
            label: "Gemini".into(),
            remaining_5h_percent: five,
            reset_5h_at: None,
            reset_5h_in: five.map(|_| "N/A".to_string()),
            weekly_remaining_percent: weekly,
            reset_weekly_at: None,
            reset_weekly_in: weekly.map(|_| "3d 16h".to_string()),
            model_count: 0,
        }
    }

    #[test]
    fn card_shows_one_row_per_window() {
        // La semanal agotada ya no queda oculta tras una barra única gobernada por la de 5h.
        let gemini = group(Some(68.9), Some(0.0));

        assert_eq!(antigravity_rows(&gemini), vec![("5h", 68.9, "N/A"), ("7d", 0.0, "3d 16h")]);
        assert_eq!(antigravity_height(&gemini), 124);
    }

    #[test]
    fn card_height_follows_available_windows() {
        // Una familia que solo expone semanal (Argon) conserva una fila, sin inventar la ventana de 5h.
        assert_eq!(antigravity_rows(&group(None, Some(35.0))), vec![("7d", 35.0, "3d 16h")]);
        assert_eq!(antigravity_height(&group(None, Some(35.0))), 94);
        assert_eq!(antigravity_height(&group(Some(10.0), None)), 94);
        assert!(antigravity_rows(&group(None, None)).is_empty());
    }

    fn colorref_to_rgba(c: u32) -> image::Rgba<u8> {
        image::Rgba([c as u8, (c >> 8) as u8, (c >> 16) as u8, 255])
    }

    /// Renderiza el popup con el código de dibujo real sobre un bitmap de 32 bpp.
    fn render_popup_pixels(snapshot: &AllQuotasSnapshot) -> image::RgbaImage {
        *POPUP_SNAPSHOT.lock().unwrap() = Some(snapshot.clone());
        let (w, h) = (350, calculate_content_height());
        unsafe {
            let hdc = CreateCompatibleDC(None);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..std::mem::zeroed()
                },
                ..std::mem::zeroed()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(hdc, bmp);
            render_popup_ui(hdc, w, h);
            let mut bgra = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
            let _ = SelectObject(hdc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(hdc);
            for chunk in bgra.chunks_exact_mut(4) {
                chunk.swap(0, 2);
                chunk[3] = 255;
            }
            image::RgbaImage::from_raw(w as u32, h as u32, bgra).unwrap()
        }
    }

    fn count_exact(img: &image::RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32, want: u32) -> usize {
        let want = colorref_to_rgba(want);
        (y0..y1).map(|y| (x0..x1).filter(|&x| *img.get_pixel(x, y) == want).count()).sum()
    }

    #[test]
    fn renders_one_bar_per_window_with_its_own_color() {
        // Semanal agotada con la de 5h sana: cada ventana conserva su barra y su color.
        let families = [
            ("Claude y GPT", group(Some(100.0), Some(100.0))),
            ("Gemini", group(Some(68.9), Some(0.0))),
            ("Gemini 4 Argon", group(None, Some(35.0))),
        ];
        let snapshot = AllQuotasSnapshot {
            antigravity: crate::models::ServiceResult {
                status: "ok".into(),
                data: Some(crate::models::AntigravityData {
                    timestamp: String::new(),
                    method: "agy".into(),
                    groups: families
                        .iter()
                        .map(|(label, g)| QuotaGroup { label: label.to_string(), ..g.clone() })
                        .collect(),
                    stale: false,
                }),
                source: None,
                error: None,
            },
            codex: crate::models::ServiceResult::default(),
            zai: crate::models::ServiceResult::default(),
            claude: crate::models::ServiceResult::default(),
            claude_accounts: vec![claude_account("Ana", None)],
            timestamp: String::new(),
        };
        let img = render_popup_pixels(&snapshot);

        // Claude sin datos ni correo (64 px) arranca en y=52 y "Claude y GPT" (124 px) en y=124: Gemini arranca en y=256,
        // con la fila 5h en y=286 y la 7d en y=316. Argon (94 px) arranca en y=388, fila en y=418.
        assert_eq!(*img.get_pixel(60, 297), colorref_to_rgba(COLOR_GREEN)); // 5h al 69 %: relleno verde
        assert_eq!(*img.get_pixel(60, 327), colorref_to_rgba(COLOR_BAR_BG)); // 7d al 0 %: sin relleno
        assert_eq!(*img.get_pixel(60, 429), colorref_to_rgba(COLOR_YELLOW)); // Argon 7d al 35 %: amarillo
        // El porcentaje de cada ventana se imprime con su propio color.
        assert!(count_exact(&img, 271, 284, 324, 308, COLOR_GREEN) > 0);
        assert!(count_exact(&img, 271, 314, 324, 338, COLOR_RED) > 0);
    }

    #[test]
    fn claude_countdowns_skip_windows_that_are_not_running() {
        let window = |label: &str, resets_at: Option<&str>, resets_in: &str| ClaudeWindow {
            label: label.into(),
            used_percent: None,
            remaining_percent: None,
            resets_at: resets_at.map(str::to_owned),
            resets_in: Some(resets_in.into()),
        };
        let week = window("7d", Some("2099-11-09T04:00:00+00:00"), "4d 10h");
        let running = window("5h", Some("2099-11-03T05:00:00+00:00"), "2h 5m");
        assert_eq!(claude_countdowns(&[running, week.clone()]), "Reset 5h: 2h 5m · Reset 7d: 4d 10h");
        assert_eq!(claude_countdowns(&[window("5h", None, "N/A"), week]), "Reset 7d: 4d 10h");
    }

    fn claude_account(label: &str, email: Option<&str>) -> ClaudeAccount {
        ClaudeAccount {
            label: label.into(),
            email: email.map(str::to_owned),
            auto_redeem: false,
            key: String::new(),
            usage: crate::models::ServiceResult::default(),
        }
    }

    /// Vista previa manual del popup a partir de un snapshot guardado:
    /// `AI_POPUP_PREVIEW_SNAPSHOT=quota_snapshot.json AI_POPUP_PREVIEW_OUT=x.png cargo test --release render_preview -- --ignored`
    #[test]
    #[ignore]
    fn render_preview() {
        let path = std::env::var("AI_POPUP_PREVIEW_SNAPSHOT").expect("AI_POPUP_PREVIEW_SNAPSHOT");
        let out = std::env::var("AI_POPUP_PREVIEW_OUT").expect("AI_POPUP_PREVIEW_OUT");
        let snapshot: AllQuotasSnapshot = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        render_popup_pixels(&snapshot).save(out).unwrap();
    }
}
