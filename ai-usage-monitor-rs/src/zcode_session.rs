use std::{
    env, fs,
    path::{Component, Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use windows::{
    Win32::{
        Security::{
            Credentials::{CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW},
            Cryptography::*,
        },
        System::WindowsProgramming::GetUserNameW,
    },
    core::{PCWSTR, PWSTR},
};

const CREDENTIAL_SERVICE_NAME: &str = "ZCode Credential Encryption";

// Sin Debug: los tokens permanecen en memoria y no se incluyen en diagnósticos.
pub struct ZCodeSession {
    pub platform_token: String,
    pub zcode_token: Option<String>,
    pub email: Option<String>,
    pub identity: String,
}

fn sha256_digest(data: &[u8]) -> Result<[u8; 32], String> {
    let mut digest = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut digest) }
        .ok()
        .map_err(|_| "No se pudo derivar la clave ZCode.".to_owned())?;
    Ok(digest)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn key_fingerprint(key: &[u8; 32]) -> Result<String, String> {
    Ok(hex_lower(&sha256_digest(key)?[..12]))
}

fn aes_gcm_decrypt(payload: &str, material: &[u8; 32]) -> Result<String, String> {
    let parts: Vec<_> = payload.split('.').collect();
    if parts.len() != 3 {
        return Err("Credencial ZCode cifrada no válida.".into());
    }
    let decode = |part| {
        URL_SAFE_NO_PAD
            .decode(part)
            .map_err(|_| "Credencial ZCode cifrada no válida.".to_owned())
    };
    let (mut nonce, mut tag, ciphertext) =
        (decode(parts[0])?, decode(parts[1])?, decode(parts[2])?);
    if nonce.len() != 12 || tag.len() != 16 {
        return Err("Credencial ZCode cifrada no válida.".into());
    }
    let mut algorithm = BCRYPT_ALG_HANDLE::default();
    let mut key = BCRYPT_KEY_HANDLE::default();
    let result = unsafe {
        (|| -> windows::core::Result<String> {
            BCryptOpenAlgorithmProvider(
                &mut algorithm,
                BCRYPT_AES_ALGORITHM,
                PCWSTR::null(),
                BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
            )
            .ok()?;
            let mode: Vec<u8> = "ChainingModeGCM\0"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            BCryptSetProperty(BCRYPT_HANDLE(algorithm.0), BCRYPT_CHAINING_MODE, &mode, 0).ok()?;
            BCryptGenerateSymmetricKey(algorithm, &mut key, None, material, 0).ok()?;
            let info = BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
                cbSize: std::mem::size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
                dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
                pbNonce: nonce.as_mut_ptr(),
                cbNonce: nonce.len() as u32,
                pbTag: tag.as_mut_ptr(),
                cbTag: tag.len() as u32,
                ..Default::default()
            };
            let mut plaintext = vec![0u8; ciphertext.len().max(1)];
            let mut written = 0;
            BCryptDecrypt(
                key,
                Some(&ciphertext),
                Some(&info as *const _ as _),
                None,
                Some(&mut plaintext),
                &mut written,
                BCRYPT_FLAGS(0),
            )
            .ok()?;
            plaintext.truncate(written as usize);
            String::from_utf8(plaintext).map_err(|_| {
                windows::core::Error::from_hresult(windows::core::HRESULT(0x8007000D_u32 as i32))
            })
        })()
    };
    unsafe {
        if !key.0.is_null() {
            let _ = BCryptDestroyKey(key);
        }
        if !algorithm.0.is_null() {
            let _ = BCryptCloseAlgorithmProvider(algorithm, 0);
        }
    }
    result.map_err(|_| "No se pudo autenticar la credencial ZCode.".into())
}

fn decrypt_v1(value: &str, legacy_secret: &str) -> Result<String, String> {
    let payload = value
        .strip_prefix("enc:v1:")
        .ok_or("Formato de credencial ZCode no compatible.")?;
    let mut material = sha256_digest(legacy_secret.as_bytes())?;
    let res = aes_gcm_decrypt(payload, &material);
    material.fill(0);
    res
}

fn decrypt_v2_with_key(value: &str, expected_source: &str, key: &[u8; 32]) -> Result<String, String> {
    let rest = value
        .strip_prefix("enc:v2:")
        .ok_or("Formato de credencial ZCode no compatible.")?;
    let mut parts = rest.splitn(3, ':');
    let (Some(source), Some(fp), Some(payload)) = (parts.next(), parts.next(), parts.next()) else {
        return Err("Credencial ZCode cifrada no válida.".into());
    };
    if source != expected_source
        || fp.len() != 24
        || !fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("Credencial ZCode cifrada no válida.".into());
    }
    if key_fingerprint(key)? != fp {
        return Err("No se pudo autenticar la credencial ZCode.".into());
    }
    aes_gcm_decrypt(payload, key)
}

fn decode_keyring_secret(blob: &[u8]) -> Result<[u8; 32], String> {
    let is_valid_token = |s: &str| {
        s.len() == 43
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let mut secret_str = if blob.len() % 2 == 0 {
        let units: Vec<u16> = blob
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&units)
            .ok()
            .map(|s| s.trim_end_matches('\0').to_owned())
            .filter(|s| is_valid_token(s))
    } else {
        None
    };
    if secret_str.is_none() {
        secret_str = std::str::from_utf8(blob)
            .ok()
            .map(|s| s.trim_end_matches('\0').to_owned())
            .filter(|s| is_valid_token(s));
    }
    let token = secret_str.ok_or("La clave ZCode en el almacén de Windows no es válida.")?;
    let decoded = URL_SAFE_NO_PAD
        .decode(token.as_bytes())
        .map_err(|_| "La clave ZCode en el almacén de Windows no es válida.")?;
    decoded
        .try_into()
        .map_err(|_| "La clave ZCode en el almacén de Windows no es válida.".to_owned())
}

fn normalize_resolved_path(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|_| "No se pudo resolver la ruta de credenciales ZCode.")?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn read_windows_os_key(cred_path: &Path) -> Result<[u8; 32], String> {
    let resolved = normalize_resolved_path(cred_path)?;
    let path_str = resolved.to_string_lossy();
    let account = hex_lower(&sha256_digest(path_str.as_bytes())?);
    let target = format!("{account}.{CREDENTIAL_SERVICE_NAME}");
    let target_wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();

    let mut cred_ptr: *mut CREDENTIALW = std::ptr::null_mut();
    unsafe {
        CredReadW(
            PCWSTR(target_wide.as_ptr()),
            CRED_TYPE_GENERIC,
            0,
            &mut cred_ptr,
        )
    }
    .map_err(|_| "No se encontró la clave ZCode en el almacén de credenciales de Windows.")?;

    let blob = unsafe {
        let cred = &*cred_ptr;
        let slice = if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize)
        };
        let copy = slice.to_vec();
        CredFree(cred_ptr as *const _);
        copy
    };
    decode_keyring_secret(&blob)
}

fn resolve_managed_secret(cred_path: &Path) -> Result<Option<String>, String> {
    let env_secret = env::var("ZCODE_CREDENTIAL_SECRET")
        .ok()
        .filter(|v| !v.is_empty());
    let env_file = env::var("ZCODE_CREDENTIAL_SECRET_FILE")
        .ok()
        .filter(|v| !v.is_empty());
    if env_secret.is_some() && env_file.is_some() {
        return Err("Configuración de secreto ZCode ambigua.".into());
    }
    if let Some(secret) = env_secret {
        return Ok(Some(secret));
    }
    let secret_path = match env_file {
        Some(path) => PathBuf::from(path),
        None => match cred_path.parent() {
            Some(dir) => {
                let candidate = dir.join("credential-secret");
                if !candidate.exists() {
                    return Ok(None);
                }
                candidate
            }
            None => return Ok(None),
        },
    };
    let secret = fs::read_to_string(secret_path)
        .map_err(|_| "No se pudo leer el secreto gestionado de ZCode.")?;
    if !(32..=4096).contains(&secret.len()) {
        return Err("El secreto gestionado de ZCode no es válido.".into());
    }
    Ok(Some(secret))
}

fn legacy_secret(home: &Path) -> Result<String, String> {
    if let Some(secret) = env::var("ZCODE_CREDENTIAL_SECRET")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        return Ok(secret.trim().to_owned());
    }
    let mut username = [0u16; 256];
    let mut length = username.len() as u32;
    unsafe { GetUserNameW(PWSTR(username.as_mut_ptr()), &mut length) }
        .map_err(|_| "No se pudo resolver el usuario Windows.")?;
    let username = String::from_utf16_lossy(&username[..length.saturating_sub(1) as usize]);
    Ok(format!(
        "zcode-credential-fallback:win32:{}:{}",
        home.display(),
        username
    ))
}

struct ZCodeCipher {
    cred_path: PathBuf,
    home: PathBuf,
    os_key: Option<[u8; 32]>,
    env_key: Option<[u8; 32]>,
    legacy: Option<String>,
}

impl ZCodeCipher {
    fn new(cred_path: PathBuf, home: PathBuf) -> Self {
        Self {
            cred_path,
            home,
            os_key: None,
            env_key: None,
            legacy: None,
        }
    }

    fn os_key(&mut self) -> Result<[u8; 32], String> {
        if let Some(key) = self.os_key {
            return Ok(key);
        }
        let key = read_windows_os_key(&self.cred_path)?;
        self.os_key = Some(key);
        Ok(key)
    }

    fn env_key(&mut self) -> Result<[u8; 32], String> {
        if let Some(key) = self.env_key {
            return Ok(key);
        }
        let mut secret = resolve_managed_secret(&self.cred_path)?
            .ok_or("Falta la clave de entorno para credenciales ZCode.")?;
        let key = sha256_digest(secret.as_bytes())?;
        unsafe { secret.as_bytes_mut().fill(0) };
        self.env_key = Some(key);
        Ok(key)
    }

    fn decrypt(&mut self, value: &str) -> Result<String, String> {
        if !value.starts_with("enc:") {
            return Ok(value.to_owned());
        }
        if value.starts_with("enc:v1:") {
            let secret = match &self.legacy {
                Some(s) => s.clone(),
                None => {
                    let s = legacy_secret(&self.home)?;
                    self.legacy = Some(s.clone());
                    s
                }
            };
            return decrypt_v1(value, &secret);
        }
        if let Some(rest) = value.strip_prefix("enc:v2:") {
            let source = rest.split(':').next().unwrap_or("");
            return match source {
                "os" => {
                    let key = self.os_key()?;
                    decrypt_v2_with_key(value, "os", &key)
                }
                "env" => {
                    let key = self.env_key()?;
                    decrypt_v2_with_key(value, "env", &key)
                }
                _ => Err("Formato de credencial ZCode no compatible.".into()),
            };
        }
        Err("Formato de credencial ZCode no compatible.".into())
    }
}

impl Drop for ZCodeCipher {
    fn drop(&mut self) {
        if let Some(ref mut key) = self.os_key {
            key.fill(0);
        }
        if let Some(ref mut key) = self.env_key {
            key.fill(0);
        }
    }
}

pub fn read_session() -> Result<Option<ZCodeSession>, String> {
    let home = env::var("USERPROFILE")
        .map(PathBuf::from)
        .map_err(|_| "No se pudo resolver el usuario Windows.")?;
    let base = env::var("ZCODE_DATA_BASE_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env::var("HOME").ok().filter(|v| !v.trim().is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| home.clone());
    let cred_path = base.join(".zcode").join("v2").join("credentials.json");
    let content = match fs::read_to_string(&cred_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("No se pudo leer la sesión ZCode.".into()),
    };
    let credentials: Value =
        serde_json::from_str(&content).map_err(|_| "El almacén ZCode no es válido.")?;
    let mut cipher = ZCodeCipher::new(cred_path.clone(), home);
    let mut read = |name: &str| -> Result<String, String> {
        credentials
            .get(name)
            .and_then(Value::as_str)
            .map(|value| cipher.decrypt(value))
            .unwrap_or_else(|| Ok(String::new()))
    };
    if read("oauth:active_provider")? != "zai" {
        return Err("La familia activa de ZCode no es Z.ai.".into());
    }
    let settings = fs::read_to_string(base.join(".zcode/v2/setting.json"))
        .map_err(|_| "No se pudo confirmar el ámbito ZCode.")?;
    let settings: Value =
        serde_json::from_str(&settings).map_err(|_| "No se pudo confirmar el ámbito ZCode.")?;
    if settings
        .pointer("/providerFamilyConnectionSelections/zai/kind")
        .and_then(Value::as_str)
        != Some("individual-coding-plan")
    {
        return Err("ZCode no tiene seleccionado el Coding Plan personal de Z.ai.".into());
    }
    let profile: Value = serde_json::from_str(&read("oauth:zai:user_info")?)
        .map_err(|_| "Falta la identidad Z.ai en ZCode.")?;
    let identity = profile
        .get("user_id")
        .or_else(|| profile.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("Falta la identidad Z.ai en ZCode.")?
        .to_owned();
    let platform_token = read("oauth:zai:access_token")?;
    if platform_token.trim().is_empty() {
        return Err("Falta la sesión de plataforma Z.ai en ZCode.".into());
    }
    let zcode_token = read("zcodejwttoken").ok().filter(|v| !v.trim().is_empty());
    Ok(Some(ZCodeSession {
        platform_token,
        zcode_token,
        email: profile
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_owned),
        identity,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypt_zcode_fixture_and_reject_wrong_key() {
        let encrypted = "enc:v1:AAECAwQFBgcICQoL.pDgAVwUYxIHJXs-yqAhSqA.dnlWI6JDR2z3DbvZRUPvvAjhiA";
        assert_eq!(
            decrypt_v1(encrypted, "monitor-test-secret").unwrap(),
            "fake-platform-token"
        );
        assert!(decrypt_v1(encrypted, "wrong-secret").is_err());
    }

    #[test]
    fn decrypt_zcode_v2_os_and_reject_wrong_fingerprint_or_key() {
        let key = sha256_digest(b"monitor-test-secret").unwrap();
        let fp = key_fingerprint(&key).unwrap();
        let encrypted = format!(
            "enc:v2:os:{fp}:AAECAwQFBgcICQoL.pDgAVwUYxIHJXs-yqAhSqA.dnlWI6JDR2z3DbvZRUPvvAjhiA"
        );
        assert_eq!(
            decrypt_v2_with_key(&encrypted, "os", &key).unwrap(),
            "fake-platform-token"
        );
        assert!(decrypt_v2_with_key(&encrypted, "env", &key).is_err());
        let wrong_key = sha256_digest(b"wrong-secret").unwrap();
        assert!(decrypt_v2_with_key(&encrypted, "os", &wrong_key).is_err());
        let wrong_fp = "enc:v2:os:000000000000000000000000:AAECAwQFBgcICQoL.pDgAVwUYxIHJXs-yqAhSqA.dnlWI6JDR2z3DbvZRUPvvAjhiA";
        assert!(decrypt_v2_with_key(wrong_fp, "os", &key).is_err());
    }

    #[test]
    fn decode_keyring_utf16_and_utf8_blobs() {
        let raw_key = [7u8; 32];
        let encoded = URL_SAFE_NO_PAD.encode(raw_key);
        let utf16: Vec<u8> = encoded.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_keyring_secret(&utf16).unwrap(), raw_key);
        assert_eq!(decode_keyring_secret(encoded.as_bytes()).unwrap(), raw_key);
        assert!(decode_keyring_secret(b"not-valid").is_err());
    }
}
