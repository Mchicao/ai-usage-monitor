use image::{Rgba, RgbaImage};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::models::{AllQuotasSnapshot, AntigravityData, ClaudeAccount, QuotaGroup};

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

const ICON_SIZE: u32 = 32;

/// (x inicial, ancho de barra, paso) para `count` barras centradas en el icono.
/// 4 barras: 5 px cada 8. 5 barras (dos cuentas Claude): 4 px cada 6.
fn bar_layout(count: u32) -> (u32, u32, u32) {
    let step = (ICON_SIZE / count.max(1)).clamp(2, 8);
    let gap = match step { 8 => 3, 4..=7 => 2, _ => 1 };
    let used = (count * step).saturating_sub(gap);
    (ICON_SIZE.saturating_sub(used).div_ceil(2), step - gap, step)
}

pub fn create_default_icon() -> Option<HICON> {
    unsafe { create_hicon_from_rgba(&render_bars(&[None; 4]).into_raw(), ICON_SIZE as i32, ICON_SIZE as i32) }
}

/// Restante que gobierna cada barra de la bandeja: AGY, Codex, Z.AI y una por cuenta Claude.
fn tray_bars(snapshot: &AllQuotasSnapshot) -> Vec<Option<f64>> {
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

    // 4+. Claude percent (lowest window), una barra por cuenta
    let mut bars = vec![ag_pct, codex_pct, zai_pct];
    bars.extend(snapshot.claude_accounts.iter().map(claude_remaining));
    if snapshot.claude_accounts.is_empty() {
        bars.push(None);
    }
    bars
}

/// Dibuja las barras sobre el icono 32x32. Una cuota conocida deja siempre 2 px de relleno,
/// para que una ventana agotada se vea roja y no desaparezca como una barra sin datos.
fn render_bars(bars: &[Option<f64>]) -> RgbaImage {
    let mut img = RgbaImage::new(ICON_SIZE, ICON_SIZE);
    let bar_h = 24u32;
    let (start_x, bar_w, step) = bar_layout(bars.len() as u32);
    let start_y = 4u32;

    for (i, pct_opt) in bars.iter().enumerate() {
        let x_pos = start_x + (i as u32) * step;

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

fn claude_remaining(account: &ClaudeAccount) -> Option<f64> {
    account.usage.data.as_ref().and_then(|d| d.min_remaining())
}

/// "CC:60%" con una cuenta; con varias, cada una con su nombre: "CC Ana:60% Lab:90%".
fn claude_tooltip(accounts: &[ClaudeAccount]) -> String {
    let pct = |a: &ClaudeAccount| claude_remaining(a).map_or("N/A".to_string(), |p| format!("{:.0}%", p));
    match accounts {
        [] => "CC:N/A".into(),
        [only] => format!("CC:{}", pct(only)),
        many => {
            let parts: Vec<String> = many
                .iter()
                .map(|a| {
                    let name: String = a.label.split_whitespace().next().unwrap_or("?").chars().take(8).collect();
                    format!("{}:{}", name, pct(a))
                })
                .collect();
            format!("CC {}", parts.join(" "))
        }
    }
}

pub fn create_tray_hicon(snapshot: &AllQuotasSnapshot) -> Option<HICON> {
    unsafe { create_hicon_from_rgba(&render_bars(&tray_bars(snapshot)).into_raw(), 32, 32) }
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
    let cc_t = claude_tooltip(&snapshot.claude_accounts);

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
            claude_accounts: Vec::new(),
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
        assert_eq!(render_bars(&tray_bars(&snap)).get_pixel(4, 26), &Rgba([248, 81, 73, 255]));
        assert!(create_tooltip(&snap).starts_with("🛸AG:0%(3d 16h)"), "{}", create_tooltip(&snap));
    }

    #[test]
    fn exhausted_quota_keeps_a_visible_line_unlike_missing_data() {
        let img = render_bars(&[Some(0.0), None, Some(100.0), Some(55.0)]);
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
    fn each_claude_account_gets_its_own_bar_and_tooltip_entry() {
        let account = |label: &str, used: f64| ClaudeAccount {
            label: label.into(),
            email: None,
            auto_redeem: false,
            key: String::new(),
            usage: ServiceResult {
                status: "ok".into(),
                data: Some(crate::claude::parse_usage(
                    &serde_json::json!({"five_hour": {"utilization": used, "resets_at": null}}), None)),
                source: None,
                error: None,
            },
        };
        let mut snap = snapshot(vec![]);
        snap.set_claude_accounts(vec![account("Ana", 40.0), account("Lab Uno", 100.0)]);

        assert_eq!(tray_bars(&snap)[3..], [Some(60.0), Some(0.0)]);
        assert!(create_tooltip(&snap).contains("CC Ana:60% Lab:0%"), "{}", create_tooltip(&snap));
        assert_eq!(snap.claude.data.as_ref().and_then(|d| d.min_remaining()), Some(60.0));
        // 5 barras de 4 px cada 6: la cuarta en x=20..24 (verde) y la quinta en x=26..30 (roja).
        assert_eq!(bar_layout(5), (2, 4, 6));
        assert_eq!(bar_layout(4), (2, 5, 8));
        let img = render_bars(&tray_bars(&snap));
        assert_eq!(img.get_pixel(23, 27), &Rgba([63, 185, 80, 255]));
        assert_eq!(img.get_pixel(24, 27), &Rgba([0, 0, 0, 0]));
        assert_eq!(img.get_pixel(29, 27), &Rgba([248, 81, 73, 255]));

        snap.claude_accounts.truncate(1);
        assert!(create_tooltip(&snap).contains("CC:60%"), "{}", create_tooltip(&snap));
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
