use image::{Rgba, RgbaImage};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::models::{AllQuotasSnapshot, AntigravityData, QuotaGroup};

/// Ventana que gobierna la barra y el tooltip de AGY para una familia: `(restante, cuenta regresiva)`.
/// La cuota semanal tiene prioridad; la de 5h solo aplica si la familia no expone cuota semanal.
fn tray_window(group: &QuotaGroup) -> Option<(f64, Option<&str>)> {
    group
        .weekly_remaining_percent
        .map(|pct| (pct, group.reset_weekly_in.as_deref()))
        .or_else(|| group.remaining_5h_percent.map(|pct| (pct, group.reset_5h_in.as_deref())))
}

/// La ventana más baja entre las familias AGY: decide alto, color y tooltip de su barra en la bandeja.
fn tray_antigravity(data: Option<&AntigravityData>) -> Option<(f64, Option<&str>)> {
    data?.groups
        .iter()
        .filter_map(tray_window)
        .min_by(|a, b| a.0.total_cmp(&b.0))
}

pub unsafe fn create_hicon_from_rgba(rgba: &[u8], width: i32, height: i32) -> Option<HICON> {
    unsafe {
        let mut bgra = rgba.to_vec();
        for chunk in bgra.chunks_exact_mut(4) {
            chunk.swap(0, 2);
        }

        let hdc = CreateCompatibleDC(None);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..std::mem::zeroed()
            },
            ..std::mem::zeroed()
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color_bmp = match CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => {
                let _ = DeleteDC(hdc);
                return None;
            }
        };

        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        let mask_bmp = CreateBitmap(width, height, 1, 1, None);

        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };

        let hicon = CreateIconIndirect(&icon_info).ok();

        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        let _ = DeleteDC(hdc);

        hicon
    }
}

// 4 barras (AGY, Codex, Z.AI, Claude Code): 2 + 4*5 + 3*3 = 31 px de ancho.
const BAR_W: u32 = 5;
const BAR_GAP: u32 = 8;
const BAR_START_X: u32 = 2;

pub fn create_default_icon() -> Option<HICON> {
    let size = 32u32;
    let mut img = RgbaImage::new(size, size);
    for y in 4..28 {
        for i in 0..4 {
            let x_start = BAR_START_X + i * BAR_GAP;
            for x in x_start..(x_start + BAR_W) {
                img.put_pixel(x, y, Rgba([48, 54, 61, 255]));
            }
        }
    }
    unsafe { create_hicon_from_rgba(&img.into_raw(), size as i32, size as i32) }
}

/// Restante que gobierna cada barra de la bandeja: AGY, Codex, Z.AI y Claude Code.
fn tray_bars(snapshot: &AllQuotasSnapshot) -> [Option<f64>; 4] {
    // 1. Antigravity percent (lowest among groups; la semanal manda sobre la de 5h)
    let ag_pct = tray_antigravity(snapshot.antigravity.data.as_ref()).map(|(pct, _)| pct);

    // 2. Codex percent (lowest across accounts and windows)
    let mut codex_pct: Option<f64> = None;
    if let Some(ref c) = snapshot.codex.data {
        let mut pcts = Vec::new();
        for acct in &c.accounts {
            if let Some(ref p) = acct.primary {
                if let Some(rem) = p.remaining_percent {
                    pcts.push(rem);
                }
            }
            if let Some(ref s) = acct.secondary {
                if let Some(rem) = s.remaining_percent {
                    pcts.push(rem);
                }
            }
        }
        if !pcts.is_empty() {
            codex_pct = pcts.into_iter().min_by(|a, b| a.partial_cmp(b).unwrap());
        }
    }

    // 3. ZAI percent
    let mut zai_pct: Option<f64> = None;
    if let Some(ref z) = snapshot.zai.data {
        for lim in &z.limits {
            if lim.kind == "coding_5h" {
                zai_pct = lim.remaining_percent;
                break;
            }
        }
    }

    // 4. Claude Code percent (lowest window)
    let claude_pct = snapshot.claude.data.as_ref().and_then(|d| d.min_remaining());

    [ag_pct, codex_pct, zai_pct, claude_pct]
}

/// Dibuja las 4 barras sobre el icono 32x32. Una cuota conocida deja siempre 2 px de relleno,
/// para que una ventana agotada se vea roja y no desaparezca como una barra sin datos.
fn render_bars(bars: [Option<f64>; 4]) -> RgbaImage {
    let size = 32u32;
    let mut img = RgbaImage::new(size, size);
    let bar_w = BAR_W;
    let bar_h = 24u32;
    let start_x = BAR_START_X;
    let gap = BAR_GAP;
    let start_y = 4u32;

    for (i, pct_opt) in bars.iter().enumerate() {
        let x_pos = start_x + (i as u32) * gap;

        // Draw background bar
        for y in start_y..(start_y + bar_h) {
            for x in x_pos..(x_pos + bar_w) {
                img.put_pixel(x, y, Rgba([48, 54, 61, 255]));
            }
        }

        // Draw filled bar from bottom
        if let Some(pct) = pct_opt {
            let color = if *pct > 50.0 {
                Rgba([63, 185, 80, 255]) // Green
            } else if *pct > 20.0 {
                Rgba([210, 153, 34, 255]) // Yellow
            } else {
                Rgba([248, 81, 73, 255]) // Red
            };

            let fill_h = ((bar_h as f64) * (pct.clamp(0.0, 100.0) / 100.0)).round().max(2.0) as u32;
            let fill_start_y = start_y + bar_h - fill_h;
            for y in fill_start_y..(start_y + bar_h) {
                for x in x_pos..(x_pos + bar_w) {
                    img.put_pixel(x, y, color);
                }
            }
        }
    }

    img
}

pub fn create_tray_hicon(snapshot: &AllQuotasSnapshot) -> Option<HICON> {
    unsafe { create_hicon_from_rgba(&render_bars(tray_bars(snapshot)).into_raw(), 32, 32) }
}

pub fn create_tooltip(snapshot: &AllQuotasSnapshot) -> String {
    // AG
    let ag_t = match tray_antigravity(snapshot.antigravity.data.as_ref()) {
        None => "🛸AG:N/A".to_string(),
        Some((min_val, rst)) => match rst {
            Some(r) if r != "N/A" && r != "Ya reseteado" => format!("🛸AG:{:.0}%({})", min_val, r),
            _ => format!("🛸AG:{:.0}%", min_val),
        },
    };

    // CX
    let mut cx_t = "CX:N/A".to_string();
    if let Some(ref c) = snapshot.codex.data {
        let mut parts = Vec::new();
        for acct in &c.accounts {
            let mut pcts = Vec::new();
            if let Some(ref p) = acct.primary {
                if let Some(rem) = p.remaining_percent { pcts.push(rem); }
            }
            if let Some(ref s) = acct.secondary {
                if let Some(rem) = s.remaining_percent { pcts.push(rem); }
            }
            if let Some(min_p) = pcts.into_iter().min_by(|a, b| a.partial_cmp(b).unwrap()) {
                let lbl = if acct.label.len() >= 2 { &acct.label[..2] } else { &acct.label };
                parts.push(format!("{}:{:.0}%", lbl, min_p));
            }
        }
        if !parts.is_empty() {
            cx_t = parts.join(" ");
        }
    }

    // ZI
    let mut zi_t = "ZI:N/A".to_string();
    if let Some(ref z) = snapshot.zai.data {
        for lim in &z.limits {
            if lim.kind == "coding_5h" {
                if let Some(remaining) = lim.remaining_percent {
                    zi_t = format!("🧠ZI:{:.0}%", remaining);
                }
                break;
            }
        }
    }

    // CC
    let cc_t = snapshot
        .claude
        .data
        .as_ref()
        .and_then(|d| d.min_remaining())
        .map(|p| format!("CC:{:.0}%", p))
        .unwrap_or_else(|| "CC:N/A".to_string());

    let raw = format!("{} | {} | {} | {}\n(Click para detalles)", ag_t, cx_t, zi_t, cc_t);
    let mut out = String::new();
    let mut units = 0;
    for ch in raw.chars() {
        units += ch.len_utf16();
        if units > 125 {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ServiceResult;

    fn group(label: &str, five: Option<f64>, weekly: Option<f64>) -> QuotaGroup {
        QuotaGroup {
            label: label.into(),
            remaining_5h_percent: five,
            reset_5h_at: None,
            reset_5h_in: five.map(|_| "N/A".to_string()),
            weekly_remaining_percent: weekly,
            reset_weekly_at: None,
            reset_weekly_in: weekly.map(|_| "3d 16h".to_string()),
            model_count: 0,
        }
    }

    fn snapshot(groups: Vec<QuotaGroup>) -> AllQuotasSnapshot {
        AllQuotasSnapshot {
            antigravity: ServiceResult {
                status: "ok".into(),
                data: Some(AntigravityData {
                    timestamp: String::new(),
                    method: "agy".into(),
                    groups,
                    stale: false,
                }),
                source: None,
                error: None,
            },
            codex: ServiceResult::default(),
            zai: ServiceResult::default(),
            claude: ServiceResult::default(),
            timestamp: String::new(),
        }
    }

    #[test]
    fn weekly_quota_decides_tray_value_over_5h_window() {
        // Semanal agotada con la ventana de 5h sana: la barra y el tooltip reflejan la semanal.
        let snap = snapshot(vec![
            group("Claude y GPT", Some(100.0), Some(100.0)),
            group("Gemini", Some(68.9), Some(0.0)),
        ]);

        assert_eq!(tray_antigravity(snap.antigravity.data.as_ref()), Some((0.0, Some("3d 16h"))));
        // La barra pasa de verde (5h al 69 %) a roja (semanal agotada).
        assert_eq!(tray_bars(&snap)[0], Some(0.0));
        assert_eq!(render_bars(tray_bars(&snap)).get_pixel(4, 26), &Rgba([248, 81, 73, 255]));
        assert!(create_tooltip(&snap).starts_with("🛸AG:0%(3d 16h)"), "{}", create_tooltip(&snap));
    }

    #[test]
    fn exhausted_quota_keeps_a_visible_line_unlike_missing_data() {
        let img = render_bars([Some(0.0), None, Some(100.0), Some(55.0)]);
        let track = Rgba([48, 54, 61, 255]);
        let green = Rgba([63, 185, 80, 255]);

        // Agotada: línea roja al fondo. Sin datos: solo la pista gris, sin relleno.
        assert_eq!(img.get_pixel(4, 26), &Rgba([248, 81, 73, 255]));
        assert_eq!(img.get_pixel(4, 25), &track);
        assert_eq!(img.get_pixel(12, 27), &track);
        // 100 %: verde hasta arriba. 55 %: 13 px de relleno.
        assert_eq!(img.get_pixel(20, 4), &green);
        assert_eq!(img.get_pixel(28, 14), &track);
        assert_eq!(img.get_pixel(28, 15), &green);
    }

    #[test]
    fn lowest_weekly_quota_across_families_decides_tray_value() {
        let snap = snapshot(vec![
            group("Gemini", Some(10.0), Some(80.0)),
            group("Gemini 4 Argon", None, Some(35.0)),
        ]);

        assert_eq!(tray_antigravity(snap.antigravity.data.as_ref()), Some((35.0, Some("3d 16h"))));
    }

    #[test]
    fn tray_falls_back_to_5h_window_without_weekly_quota() {
        let snap = snapshot(vec![group("Gemini", Some(68.9), None)]);

        assert_eq!(tray_antigravity(snap.antigravity.data.as_ref()), Some((68.9, Some("N/A"))));
        assert!(create_tooltip(&snap).starts_with("🛸AG:69% | "), "{}", create_tooltip(&snap));
    }
}
