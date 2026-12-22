#![windows_subsystem = "windows"]

mod antigravity;
mod auto_reset;
mod claude;
mod cliproxy;
mod codex;
mod game_mode;
mod models;
mod opencode;
mod popup;
mod tray;
mod zai;
mod zcode_session;

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use models::AllQuotasSnapshot;
use tokio::sync::RwLock;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_USER + 20;
const WM_APPLY_SNAPSHOT: u32 = WM_USER + 21;
const WM_AUTO_RESET_SNAPSHOT: u32 = WM_USER + 22;
const ID_TRAY: u32 = 1001;

const IDM_SHOW_POPUP: usize = 2001;
const IDM_SYNC_NOW: usize = 2002;
const IDM_EXIT: usize = 2003;

static IS_UPDATING: AtomicBool = AtomicBool::new(false);

fn log_debug(msg: &str) {
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open("C:\\Proyectos\\ai-usage-monitor\\debug.log") {
        let _ = writeln!(f, "[{}] [PID={}] {}", Utc::now().to_rfc3339(), std::process::id(), msg);
    }
}

fn snapshot_path() -> PathBuf {
    if let Ok(p) = env::var("AI_QUOTA_SNAPSHOT_FILE") {
        return PathBuf::from(p);
    }
    if PathBuf::from("quota_snapshot.json").exists() {
        return PathBuf::from("quota_snapshot.json");
    }
    if PathBuf::from("../quota_snapshot.json").exists() {
        return PathBuf::from("../quota_snapshot.json");
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate1 = parent.join("quota_snapshot.json");
            if candidate1.exists() {
                return candidate1;
            }
            let candidate2 = parent.join("../../../quota_snapshot.json");
            if candidate2.exists() {
                return candidate2;
            }
        }
    }
    PathBuf::from("quota_snapshot.json")
}

pub async fn collect_all_quotas(client: &reqwest::Client) -> AllQuotasSnapshot {
    log_debug("collect_all_quotas: starting futures");
    let ag_fut = async {
        log_debug("collect_all_quotas: fetching antigravity");
        let r = antigravity::fetch_antigravity_quota(client).await;
        log_debug("collect_all_quotas: antigravity done");
        r
    };

    let codex_fut = async {
        log_debug("collect_all_quotas: fetching codex");
        let r = codex::fetch_codex_quota(client).await;
        log_debug("collect_all_quotas: codex done");
        r
    };

    let zai_fut = async {
        log_debug("collect_all_quotas: fetching zai");
        let r = zai::fetch_zai_quota(client).await;
        log_debug("collect_all_quotas: zai done");
        r
    };

    let claude_fut = async {
        log_debug("collect_all_quotas: fetching claude");
        let r = claude::fetch_claude_accounts(client).await;
        log_debug("collect_all_quotas: claude done");
        r
    };

    let (antigravity, codex, zai, claude) = tokio::join!(ag_fut, codex_fut, zai_fut, claude_fut);
    log_debug("collect_all_quotas: all 4 done!");

    let mut snapshot = AllQuotasSnapshot {
        antigravity,
        codex,
        zai,
        claude: Default::default(),
        claude_accounts: Vec::new(),
        timestamp: Utc::now().to_rfc3339(),
    };
    snapshot.set_claude_accounts(claude);
    snapshot
}

fn write_snapshot(snapshot: &AllQuotasSnapshot) {
    let path = snapshot_path();
    if let Ok(content) = serde_json::to_string_pretty(snapshot) {
        let temp = format!("{}.tmp", path.display());
        if fs::write(&temp, content).is_ok() {
            let _ = fs::rename(temp, path);
        }
    }
}

async fn run_api_server(shared_snapshot: Arc<RwLock<Option<AllQuotasSnapshot>>>) {
    let listener = match tokio::net::TcpListener::bind("127.0.0.1:8420").await {
        Ok(l) => l,
        Err(_) => return,
    };

    loop {
        if let Ok((mut stream, _)) = listener.accept().await {
            let snap_ref = shared_snapshot.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                if let Some((req, body)) = read_http_request(&mut stream).await {
                    if let Some(response) = cliproxy_response(&req, &body, &snap_ref).await {
                        let _ = stream.write_all(response.as_bytes()).await;
                    } else if req.starts_with("GET /api/quota") {
                        let lock = snap_ref.read().await;
                        let body = if let Some(ref s) = *lock {
                            serde_json::to_string(s).unwrap_or_else(|_| "{}".into())
                        } else {
                            "{}".into()
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    } else if req.starts_with("GET /api/show") || req.starts_with("GET /popup") {
                        popup::show_popup();
                        let response = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";
                        let _ = stream.write_all(response.as_bytes()).await;
                    } else {
                        let not_found = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(not_found.as_bytes()).await;
                    }
                }
            });
        }
    }
}

/// Reads the request head and, when `Content-Length` is present, its body (capped at 64 KiB).
async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    const MAX: usize = 64 * 1024;
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await.ok()?.ok()?;
        if n == 0 || buf.len() + n > MAX {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let content_length = head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if head_end + content_length > MAX {
        return None;
    }
    while buf.len() < head_end + content_length {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await.ok()?.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[head_end..head_end + content_length].to_vec();
    Some((head, body))
}

/// CLIProxyAPI-compatible routes for T3 Code's usage-limit sources. `None` = not a hub route.
async fn cliproxy_response(
    req: &str,
    body: &[u8],
    snapshot: &Arc<RwLock<Option<AllQuotasSnapshot>>>,
) -> Option<String> {
    let mut request_line = req.lines().next()?.split_whitespace();
    let (method, path) = (request_line.next()?, request_line.next()?);
    let route = path.split('?').next()?.strip_prefix("/v0/management/")?;
    let authorized = req.lines().any(|line| line.split_once(':').is_some_and(|(name, value)| {
        name.trim().eq_ignore_ascii_case("authorization")
            && value.trim().strip_prefix("Bearer ").is_some_and(|key| !key.trim().is_empty())
    }));
    let lock = snapshot.read().await;
    let (status, payload) = match (method, route, authorized, lock.as_ref()) {
        (_, _, false, _) => ("401 Unauthorized", serde_json::json!({ "error": "missing management key" })),
        (_, _, true, None) => ("503 Service Unavailable", serde_json::json!({ "error": "no snapshot yet" })),
        ("GET", "auth-files", true, Some(snap)) => ("200 OK", cliproxy::auth_files(snap)),
        ("POST", "api-call", true, Some(snap)) => match serde_json::from_slice(body) {
            Ok(request) => ("200 OK", cliproxy::api_call(snap, &request)),
            Err(_) => ("400 Bad Request", serde_json::json!({ "error": "invalid JSON" })),
        },
        _ => ("404 Not Found", serde_json::json!({ "error": "unsupported route" })),
    };
    let payload = payload.to_string();
    Some(format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    ))
}

struct AppState {
    hwnd_usize: usize,
    current_hicon: Option<HICON>,
    client: reqwest::Client,
    rt_handle: tokio::runtime::Handle,
    shared_snapshot: Arc<RwLock<Option<AllQuotasSnapshot>>>,
}

static mut APP_STATE: Option<AppState> = None;

fn trigger_async_quota_collection() {
    log_debug("trigger_async_quota_collection called");
    if IS_UPDATING.swap(true, Ordering::SeqCst) {
        log_debug("Already updating, returning");
        return;
    }

    if game_mode::is_game_or_fullscreen_active() {
        log_debug("Game or fullscreen active, skipping update");
        IS_UPDATING.store(false, Ordering::SeqCst);
        return;
    }

    unsafe {
        let Some(ref state) = APP_STATE else {
            log_debug("APP_STATE is None, returning");
            IS_UPDATING.store(false, Ordering::SeqCst);
            return;
        };

        let client = state.client.clone();
        let hwnd_raw = state.hwnd_usize;

        log_debug("Spawning async quota collection task...");
        state.rt_handle.spawn(async move {
            log_debug("async task started, calling collect_all_quotas...");
            let snapshot = collect_all_quotas(&client).await;
            log_debug("collect_all_quotas finished, posting WM_APPLY_SNAPSHOT...");
            let boxed = Box::new(snapshot);
            let raw_ptr = Box::into_raw(boxed) as usize;
            let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APPLY_SNAPSHOT, WPARAM(raw_ptr), LPARAM(0));
        });
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_APPLY_SNAPSHOT | WM_AUTO_RESET_SNAPSHOT => {
                log_debug("WM_APPLY_SNAPSHOT received");
                let raw_ptr = wparam.0 as *mut AllQuotasSnapshot;
                if !raw_ptr.is_null() {
                    let snapshot = *Box::from_raw(raw_ptr);
                    if msg == WM_APPLY_SNAPSHOT {
                        IS_UPDATING.store(false, Ordering::SeqCst);
                    }

                    write_snapshot(&snapshot);
                    log_debug("Snapshot written to disk");

                    popup::update_popup_data(&snapshot);

                    if let Some(ref mut state) = APP_STATE {
                        let shared = state.shared_snapshot.clone();
                        let snap_copy = snapshot.clone();
                        state.rt_handle.spawn(async move {
                            let mut lock = shared.write().await;
                            *lock = Some(snap_copy);
                        });

                        if let Some(new_icon) = tray::create_tray_hicon(&snapshot) {
                            if let Some(old) = state.current_hicon.take() {
                                let _ = DestroyIcon(old);
                            }
                            state.current_hicon = Some(new_icon);

                            let tooltip = tray::create_tooltip(&snapshot);
                            let mut sz_tip: [u16; 128] = [0; 128];
                            let tip_utf16: Vec<u16> = tooltip.encode_utf16().collect();
                            for (i, c) in tip_utf16.iter().enumerate() {
                                if i < 127 {
                                    sz_tip[i] = *c;
                                }
                            }

                            let mut nid = NOTIFYICONDATAW {
                                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                                hWnd: hwnd,
                                uID: ID_TRAY,
                                uFlags: NIF_ICON | NIF_TIP,
                                hIcon: new_icon,
                                szTip: sz_tip,
                                ..std::mem::zeroed()
                            };
                            let _ = Shell_NotifyIconW(NIM_MODIFY, &mut nid);
                            log_debug("Shell_NotifyIconW NIM_MODIFY called successfully");
                        }
                    }
                }
                LRESULT(0)
            }

            WM_TRAY => {
                let event = lparam.0 as u32;
                if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                    log_debug("WM_TRAY: toggle popup");
                    popup::toggle_popup();
                } else if event == WM_RBUTTONUP {
                    log_debug("WM_TRAY WM_RBUTTONUP: displaying context menu");
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);

                    let hmenu = CreatePopupMenu().unwrap();
                    let _ = AppendMenuW(hmenu, MF_STRING, IDM_SHOW_POPUP, w!("📊 Ver Detalle de Cuotas"));
                    let _ = AppendMenuW(hmenu, MF_STRING, IDM_SYNC_NOW, w!("🔄 Sincronizar Ahora"));
                    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
                    let _ = AppendMenuW(hmenu, MF_STRING, IDM_EXIT, w!("❌ Salir"));

                    let _ = SetForegroundWindow(hwnd);
                    let _ = TrackPopupMenuEx(
                        hmenu,
                        0,
                        cursor.x,
                        cursor.y,
                        hwnd,
                        None,
                    );
                    let _ = DestroyMenu(hmenu);
                }
                LRESULT(0)
            }

            WM_COMMAND => {
                let cmd = wparam.0 as usize;
                match cmd {
                    IDM_SHOW_POPUP => {
                        popup::show_popup();
                    }
                    IDM_SYNC_NOW => {
                        trigger_async_quota_collection();
                    }
                    IDM_EXIT => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }

            WM_TIMER => {
                log_debug("WM_TIMER fired, triggering collection");
                trigger_async_quota_collection();
                LRESULT(0)
            }

            WM_DESTROY => {
                log_debug("WM_DESTROY received, cleaning up");
                popup::hide_popup();
                let mut nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: ID_TRAY,
                    ..std::mem::zeroed()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);

                if let Some(ref mut state) = APP_STATE {
                    if let Some(icon) = state.current_hicon.take() {
                        let _ = DestroyIcon(icon);
                    }
                }

                PostQuitMessage(0);
                LRESULT(0)
            }

            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn attach_parent_console() {
    use std::fs::OpenOptions;
    use std::os::windows::io::IntoRawHandle;
    use windows::Win32::System::Console::{
        AttachConsole, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };

    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_ok() {
            if let Ok(conout) = OpenOptions::new().write(true).open("CONOUT$") {
                let raw = conout.into_raw_handle();
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, windows::Win32::Foundation::HANDLE(raw as _));
                let _ = SetStdHandle(STD_ERROR_HANDLE, windows::Win32::Foundation::HANDLE(raw as _));
            }
        }
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        log_debug(&format!("PANIC: {:?}", info));
    }));

    log_debug("main() entry");
    let args: Vec<String> = env::args().collect();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create tokio runtime");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("Failed to build HTTP client");

    if args.iter().any(|arg| arg == "--check-reset-access") {
        attach_parent_console();
        match rt.block_on(auto_reset::check_access()) {
            Ok(count) => {
                log_debug(&format!("Acceso Codex verificado: {} resets disponibles; comprobación de solo lectura", count));
                println!("Acceso Codex verificado: {} resets disponibles. No se canjeó ninguno.", count);
            }
            Err(error) => { log_debug(&format!("Error verificando acceso Codex: {}", error)); eprintln!("{}", error); std::process::exit(1); }
        }
        return;
    }
    auto_reset::ENABLED.store(
        !args.iter().any(|arg| arg == "--no-auto-redeem-resets"),
        Ordering::Relaxed,
    );

    // CLI mode: --json
    if args.iter().any(|a| a == "--json") {
        attach_parent_console();
        let snapshot = rt.block_on(async {
            collect_all_quotas(&client).await
        });
        println!("{}", serde_json::to_string_pretty(&snapshot).unwrap());
        return;
    }

    // CLI mode: --print (Human-readable verification)
    if args.iter().any(|a| a == "--print") {
        attach_parent_console();
        let snapshot = rt.block_on(async {
            collect_all_quotas(&client).await
        });
        println!("=== ANTIGRAVITY ===");
        println!("Status: {}", snapshot.antigravity.status);
        if let Some(ref d) = snapshot.antigravity.data {
            for g in &d.groups {
                println!(" - {}: 5h={:?}% (reset: {:?})", g.label, g.remaining_5h_percent, g.reset_5h_in);
            }
        }
        println!("\n=== CODEX ===");
        println!("Status: {}", snapshot.codex.status);
        if let Some(ref d) = snapshot.codex.data {
            for a in &d.accounts {
                println!(" - Account {}: primary={:?}", a.label, a.primary.as_ref().and_then(|p| p.remaining_percent));
            }
        }
        println!("\n=== Z.AI ===");
        println!("Status: {}", snapshot.zai.status);
        if let Some(ref d) = snapshot.zai.data {
            for l in &d.limits {
                println!(" - {}: rem={:?}% (reset: {:?})", l.kind, l.remaining_percent, l.reset_in);
            }
        }
        for account in &snapshot.claude_accounts {
            println!("\n=== CLAUDE · {} ({}) ===", account.label, account.email.as_deref().unwrap_or("sin correo"));
            println!("Status: {}", account.usage.status);
            if let Some(ref e) = account.usage.error {
                println!("Error: {}", e);
            }
            if let Some(ref d) = account.usage.data {
                println!("Plan: {}", d.plan.as_deref().unwrap_or("?"));
                for w in &d.windows {
                    println!(" - {}: rem={:?}% (reset: {:?})", w.label, w.remaining_percent, w.resets_in);
                }
            }
        }
        return;
    }

    log_debug("Checking single-instance named mutex");
    let _mutex = unsafe {
        use windows::Win32::System::Threading::CreateMutexW;

        let m = CreateMutexW(None, true, w!("Local\\AIUsageMonitorRustMutex"));
        if GetLastError() == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
            log_debug("Another instance is already running according to mutex. Exiting.");
            if args.iter().any(|a| a == "--popup" || a == "--show") {
                let _ = rt.block_on(
                    client
                        .get("http://127.0.0.1:8420/popup")
                        .timeout(Duration::from_secs(1))
                        .send(),
                );
            }
            return;
        }
        m
    };

    let shared_snapshot = Arc::new(RwLock::new(None));

    // Spawn internal HTTP server on 127.0.0.1:8420 for /api/quota and /popup
    rt.spawn(run_api_server(shared_snapshot.clone()));
    log_debug("API server task spawned");

    // Initialize native popup window
    let _popup_hwnd = popup::init_popup();

    // Create native hidden window for tray icon
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap();

        let class_name: Vec<u16> = "ai_usage_monitor_tray_wnd\0".encode_utf16().collect();
        let wnd_class = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance.into(),
            hIcon: HICON::default(),
            hCursor: HCURSOR::default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
        };

        let reg = RegisterClassW(&wnd_class);
        log_debug(&format!("RegisterClassW result: {}", reg));

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            w!("AIUsageMonitorWindow"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                log_debug(&format!("CreateWindowExW failed: {:?}", e));
                return;
            }
        };
        log_debug(&format!("CreateWindowExW succeeded: {:?}", hwnd));

        let initial_hicon = tray::create_default_icon();
        log_debug(&format!("initial_hicon: is_some={}", initial_hicon.is_some()));

        let auto_client = client.clone();
        let auto_shared = shared_snapshot.clone();
        APP_STATE = Some(AppState {
            hwnd_usize: hwnd.0 as usize,
            current_hicon: initial_hicon,
            client,
            rt_handle: rt.handle().clone(),
            shared_snapshot,
        });

        let mut sz_tip: [u16; 128] = [0; 128];
        let tip: Vec<u16> = "AI Usage Monitor (Rust)\n(Click para detalles)\0".encode_utf16().collect();
        for (i, c) in tip.iter().enumerate() {
            if i < 127 {
                sz_tip[i] = *c;
            }
        }

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ID_TRAY,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: initial_hicon.unwrap_or_default(),
            szTip: sz_tip,
            ..std::mem::zeroed()
        };

        let res = Shell_NotifyIconW(NIM_ADD, &mut nid);
        log_debug(&format!("Shell_NotifyIconW NIM_ADD result: {:?}", res));

        if auto_reset::ENABLED.load(Ordering::Relaxed) {
            let shared = auto_shared;
            let client = auto_client;
            let hwnd_raw = hwnd.0 as usize;
            rt.spawn(async move {
                let mut timer = tokio::time::interval(Duration::from_secs(60));
                timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    timer.tick().await;
                    let snapshot = shared.read().await.clone();
                    let Some(mut snapshot) = snapshot else { continue; };
                    let codex = auto_reset::redeem_due(&snapshot).await;
                    let zai = zai::redeem_due(&client, &snapshot.zai).await;
                    let (claude_changed, claude_errors) = claude::redeem_due(&client, &snapshot.claude_accounts).await;
                    if let Err(error) = &codex { log_debug(&format!("Canje automático Codex pendiente: {}", error)); }
                    if let Err(error) = &zai { log_debug(&format!("Canje automático Z.AI pendiente: {}", error)); }
                    for error in &claude_errors { log_debug(&format!("Canje automático Claude pendiente: {}", error)); }
                    let codex_changed = matches!(codex, Ok(true));
                    let zai_changed = matches!(zai, Ok(true));
                    if codex_changed { snapshot.codex = codex::fetch_codex_quota(&client).await; }
                    if zai_changed { snapshot.zai = zai::fetch_zai_quota(&client).await; }
                    if claude_changed { snapshot.set_claude_accounts(claude::fetch_claude_accounts(&client).await); }
                    if codex_changed || zai_changed || claude_changed {
                        log_debug("Canje automático confirmado; cuotas actualizadas");
                        snapshot.timestamp = Utc::now().to_rfc3339();
                        let raw = Box::into_raw(Box::new(snapshot)) as usize;
                        let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_AUTO_RESET_SNAPSHOT, WPARAM(raw), LPARAM(0));
                    }
                }
            });
        }

        // Periodic timer: update quotas every 120 seconds
        SetTimer(hwnd, 1, 120_000, None);

        // Immediate first quota collection
        trigger_async_quota_collection();

        if args.iter().any(|a| a == "--popup" || a == "--show") {
            popup::show_popup();
        }

        log_debug("Entering native GetMessageW loop");
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        log_debug("Exited GetMessageW loop");
    }
}
