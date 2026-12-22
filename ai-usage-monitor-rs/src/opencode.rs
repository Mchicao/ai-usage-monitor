use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde_json::Value;
use windows::core::{w, PCSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_URI: c_int = 0x0000_0040;
const SQLITE_BUSY_TIMEOUT_MS: c_int = 1000;

type Sqlite3OpenV2 =
    unsafe extern "system" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type Sqlite3BusyTimeout = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type Sqlite3PrepareV2 = unsafe extern "system" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type Sqlite3BindText = unsafe extern "system" fn(
    *mut c_void,
    c_int,
    *const c_char,
    c_int,
    *const c_void,
) -> c_int;
type Sqlite3Step = unsafe extern "system" fn(*mut c_void) -> c_int;
type Sqlite3ColumnText = unsafe extern "system" fn(*mut c_void, c_int) -> *const u8;
type Sqlite3ColumnBytes = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type Sqlite3Finalize = unsafe extern "system" fn(*mut c_void) -> c_int;
type Sqlite3CloseV2 = unsafe extern "system" fn(*mut c_void) -> c_int;

struct SqliteApi {
    _module: HMODULE,
    open_v2: Sqlite3OpenV2,
    busy_timeout: Sqlite3BusyTimeout,
    prepare_v2: Sqlite3PrepareV2,
    bind_text: Sqlite3BindText,
    step: Sqlite3Step,
    column_text: Sqlite3ColumnText,
    column_bytes: Sqlite3ColumnBytes,
    finalize: Sqlite3Finalize,
    close_v2: Sqlite3CloseV2,
}

// HMODULE and resolved function pointers from winsqlite3.dll live for the
// duration of the process and are safe to call across threads (SQLite builds
// with serialized threading mode by default).
unsafe impl Send for SqliteApi {}
unsafe impl Sync for SqliteApi {}

impl SqliteApi {
    fn load() -> Option<&'static Self> {
        static API: OnceLock<Option<SqliteApi>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let module = LoadLibraryW(w!("winsqlite3.dll")).ok()?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let ptr = GetProcAddress(module, PCSTR(concat!($name, "\0").as_ptr()))?;
                    std::mem::transmute::<_, $ty>(ptr)
                }};
            }
            Some(SqliteApi {
                _module: module,
                open_v2: sym!("sqlite3_open_v2", Sqlite3OpenV2),
                busy_timeout: sym!("sqlite3_busy_timeout", Sqlite3BusyTimeout),
                prepare_v2: sym!("sqlite3_prepare_v2", Sqlite3PrepareV2),
                bind_text: sym!("sqlite3_bind_text", Sqlite3BindText),
                step: sym!("sqlite3_step", Sqlite3Step),
                column_text: sym!("sqlite3_column_text", Sqlite3ColumnText),
                column_bytes: sym!("sqlite3_column_bytes", Sqlite3ColumnBytes),
                finalize: sym!("sqlite3_finalize", Sqlite3Finalize),
                close_v2: sym!("sqlite3_close_v2", Sqlite3CloseV2),
            })
        })
        .as_ref()
    }
}

struct DbGuard {
    api: &'static SqliteApi,
    ptr: *mut c_void,
}

impl Drop for DbGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.api.close_v2)(self.ptr);
            }
        }
    }
}

struct StmtGuard {
    api: &'static SqliteApi,
    ptr: *mut c_void,
}

impl Drop for StmtGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.api.finalize)(self.ptr);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DbStamp {
    db: Option<FileStamp>,
    wal: Option<FileStamp>,
}

impl DbStamp {
    fn of(db_path: &Path) -> Self {
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = PathBuf::from(wal_os);
        Self {
            db: FileStamp::of(db_path),
            wal: FileStamp::of(&wal_path),
        }
    }
}

#[derive(Clone)]
struct CachedEntry {
    stamp: DbStamp,
    values: Vec<Value>,
}

fn cache() -> &'static Mutex<HashMap<(PathBuf, String), CachedEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), CachedEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn default_db_path() -> Option<PathBuf> {
    let home = std::env::var("USERPROFILE").ok()?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("opencode")
            .join("opencode.db"),
    )
}

fn sqlite_readonly_uri(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let normalized = raw.replace('\\', "/");
    let mut encoded = String::with_capacity(normalized.len() + 24);
    if let Some(unc) = normalized.strip_prefix("//") {
        encoded.push_str("file://");
        percent_encode_uri_path(unc, &mut encoded);
    } else if normalized.starts_with('/') {
        encoded.push_str("file://");
        percent_encode_uri_path(&normalized, &mut encoded);
    } else {
        encoded.push_str("file:///");
        percent_encode_uri_path(&normalized, &mut encoded);
    }
    encoded.push_str("?mode=ro");
    Some(encoded)
}

fn percent_encode_uri_path(input: &str, out: &mut String) {
    for ch in input.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            _ => out.push(ch),
        }
    }
}

fn query_credentials_readonly(db_path: &Path, integration_id: &str) -> Vec<Value> {
    if !db_path.is_file() {
        return Vec::new();
    }
    let Some(api) = SqliteApi::load() else {
        return Vec::new();
    };
    let Some(uri) = sqlite_readonly_uri(db_path) else {
        return Vec::new();
    };
    let Ok(uri_c) = CString::new(uri) else {
        return Vec::new();
    };

    let mut db_ptr: *mut c_void = std::ptr::null_mut();
    let rc = unsafe {
        (api.open_v2)(
            uri_c.as_ptr(),
            &mut db_ptr,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            std::ptr::null(),
        )
    };
    let db = DbGuard { api, ptr: db_ptr };
    if rc != SQLITE_OK || db.ptr.is_null() {
        return Vec::new();
    }

    unsafe {
        (api.busy_timeout)(db.ptr, SQLITE_BUSY_TIMEOUT_MS);
    }

    const SQL: &[u8] = b"SELECT value FROM credential WHERE integration_id = ?1 ORDER BY COALESCE(active, 0) DESC, time_updated DESC\0";
    let mut stmt_ptr: *mut c_void = std::ptr::null_mut();
    let rc = unsafe {
        (api.prepare_v2)(
            db.ptr,
            SQL.as_ptr().cast::<c_char>(),
            -1,
            &mut stmt_ptr,
            std::ptr::null_mut(),
        )
    };
    let stmt = StmtGuard { api, ptr: stmt_ptr };
    if rc != SQLITE_OK || stmt.ptr.is_null() {
        return Vec::new();
    }

    let transient = (-1isize) as *const c_void;
    let bind_rc = unsafe {
        (api.bind_text)(
            stmt.ptr,
            1,
            integration_id.as_ptr().cast::<c_char>(),
            integration_id.len() as c_int,
            transient,
        )
    };
    if bind_rc != SQLITE_OK {
        return Vec::new();
    }

    let mut results = Vec::new();
    loop {
        let step_rc = unsafe { (api.step)(stmt.ptr) };
        if step_rc != SQLITE_ROW {
            break;
        }
        let text_ptr = unsafe { (api.column_text)(stmt.ptr, 0) };
        let text_len = unsafe { (api.column_bytes)(stmt.ptr, 0) };
        if text_ptr.is_null() || text_len <= 0 {
            continue;
        }
        let bytes = unsafe { std::slice::from_raw_parts(text_ptr, text_len as usize) };
        if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            results.push(value);
        }
    }
    results
}

/// Reads credential JSON payloads for `integration_id` from a specific OpenCode v2
/// SQLite database in read-only mode, cached in memory by `(db, wal)` file metadata.
pub fn credentials_from_db(db_path: &Path, integration_id: &str) -> Vec<Value> {
    let stamp = DbStamp::of(db_path);
    let key = (db_path.to_path_buf(), integration_id.to_string());

    if let Ok(guard) = cache().lock() {
        if let Some(entry) = guard.get(&key) {
            if entry.stamp == stamp {
                return entry.values.clone();
            }
        }
    }

    let values = query_credentials_readonly(db_path, integration_id);
    if let Ok(mut guard) = cache().lock() {
        guard.insert(
            key,
            CachedEntry {
                stamp,
                values: values.clone(),
            },
        );
    }
    values
}

/// Reads credential JSON payloads for `integration_id` from the default OpenCode v2
/// database (`%USERPROFILE%\.local\share\opencode\opencode.db`) without spawning
/// `opencode.exe`.
pub fn credentials_for(integration_id: &str) -> Vec<Value> {
    let Some(db_path) = default_db_path() else {
        return Vec::new();
    };
    credentials_from_db(&db_path, integration_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_char;

    type Sqlite3Exec = unsafe extern "system" fn(
        *mut c_void,
        *const c_char,
        *const c_void,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int;

    fn exec_sql(db_path: &Path, sql: &str) {
        let api = SqliteApi::load().expect("winsqlite3.dll must be available on Windows");
        let exec_fn: Sqlite3Exec = unsafe {
            let ptr = GetProcAddress(api._module, PCSTR(b"sqlite3_exec\0".as_ptr()))
                .expect("sqlite3_exec symbol");
            std::mem::transmute(ptr)
        };
        let path_c = CString::new(db_path.to_str().unwrap()).unwrap();
        let sql_c = CString::new(sql).unwrap();
        let mut db_ptr: *mut c_void = std::ptr::null_mut();
        // SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE = 0x2 | 0x4 = 0x6
        let rc = unsafe { (api.open_v2)(path_c.as_ptr(), &mut db_ptr, 0x6, std::ptr::null()) };
        let _db = DbGuard { api, ptr: db_ptr };
        assert_eq!(rc, SQLITE_OK, "failed to open temp sqlite db");
        let exec_rc = unsafe {
            exec_fn(
                db_ptr,
                sql_c.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(exec_rc, SQLITE_OK, "failed to exec test sql");
    }

    #[test]
    fn encodes_windows_paths_for_sqlite_uri() {
        let uri = sqlite_readonly_uri(Path::new(r"C:\Users\matia\dir #1\open%code?.db")).unwrap();
        assert_eq!(
            uri,
            "file:///C:/Users/matia/dir %231/open%25code%3F.db?mode=ro"
        );
    }

    #[test]
    fn reads_ordered_credentials_and_refreshes_cache_on_update() {
        let mut db_path = std::env::temp_dir();
        db_path.push(format!("opencode_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);

        exec_sql(
            &db_path,
            "CREATE TABLE credential (
                id TEXT PRIMARY KEY,
                integration_id TEXT NOT NULL,
                label TEXT,
                value TEXT NOT NULL,
                active INTEGER,
                time_updated INTEGER
            );
            INSERT INTO credential VALUES ('c1', 'openai', 'old', '{\"access\":\"old-tok\"}', 0, 100);
            INSERT INTO credential VALUES ('c2', 'openai', 'new', '{\"access\":\"new-tok\"}', 1, 200);
            INSERT INTO credential VALUES ('c3', 'zai-coding-plan', 'key', '{\"key\":\"zai-123\"}', NULL, 150);",
        );

        let openai = credentials_from_db(&db_path, "openai");
        assert_eq!(openai.len(), 2);
        assert_eq!(openai[0]["access"], "new-tok");
        assert_eq!(openai[1]["access"], "old-tok");

        let zai = credentials_from_db(&db_path, "zai-coding-plan");
        assert_eq!(zai.len(), 1);
        assert_eq!(zai[0]["key"], "zai-123");

        // Update the DB with a newer, longer payload so file metadata changes and invalidates cache.
        exec_sql(
            &db_path,
            "UPDATE credential SET value = '{\"access\":\"refreshed-token-value-123456\"}', time_updated = 300 WHERE id = 'c2';",
        );
        let openai_after = credentials_from_db(&db_path, "openai");
        assert_eq!(openai_after[0]["access"], "refreshed-token-value-123456");

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn missing_db_returns_empty_without_error() {
        let missing = std::env::temp_dir().join("nonexistent_opencode_99999.db");
        let _ = std::fs::remove_file(&missing);
        assert!(credentials_from_db(&missing, "openai").is_empty());
    }
}
