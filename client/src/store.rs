use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub server: String,
    pub room: String,
    pub password: String,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    /// Device identity: determines the IP pinned to us
    device_key: [u8; 32],
    /// Last ID in each room. Helps reclaim the IP if the server loses its list
    #[serde(default)]
    ids: HashMap<String, u16>,
    #[serde(default)]
    connection: Option<Connection>,
    /// Whether to connect on startup
    #[serde(default)]
    enabled: bool,
}

/// Client settings on disk. While this object is alive, a second instance
/// with the same directory cannot start.
pub struct Store {
    path: PathBuf,
    saved: Saved,
    _lock: File,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self, String> {
        let fail = |e: &dyn std::fmt::Display| format!("{}: {e}", dir.display());

        fs::create_dir_all(dir).map_err(|e| fail(&e))?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("lock"))
            .map_err(|e| fail(&e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err("LANcelot is already running".into()),
            Err(TryLockError::Error(e)) => return Err(fail(&e)),
        }

        let path = dir.join("state.json");
        let (mut saved, is_new) = match fs::read(&path) {
            Ok(bytes) => (serde_json::from_slice(&bytes).map_err(|e| fail(&e))?, false),
            Err(e) if e.kind() == ErrorKind::NotFound => (
                Saved {
                    device_key: rand::random(),
                    ids: HashMap::new(),
                    connection: None,
                    enabled: false,
                },
                true,
            ),
            Err(e) => return Err(fail(&e)),
        };
        if let Some(conn) = &mut saved.connection {
            conn.password = unprotect_password(&conn.password).map_err(|e| fail(&e))?;
        }
        let store = Self {
            path,
            saved,
            _lock: lock,
        };
        if is_new {
            store.save().map_err(|e| fail(&e))?;
        }
        Ok(store)
    }

    pub fn device_key(&self) -> [u8; 32] {
        self.saved.device_key
    }

    pub fn last_id(&self, room_hash: &[u8; 32]) -> Option<u16> {
        self.saved.ids.get(&room_key(room_hash)).copied()
    }

    pub fn set_last_id(&mut self, room_hash: &[u8; 32], id: u16) -> io::Result<()> {
        if self.saved.ids.insert(room_key(room_hash), id) == Some(id) {
            return Ok(());
        }
        self.save()
    }

    pub fn connection(&self) -> Option<&Connection> {
        self.saved.connection.as_ref()
    }

    pub fn enabled(&self) -> bool {
        self.saved.enabled
    }

    pub fn enable(&mut self, connection: Connection) -> io::Result<()> {
        self.saved.connection = Some(connection);
        self.saved.enabled = true;
        self.save()
    }

    pub fn disable(&mut self) -> io::Result<()> {
        self.saved.enabled = false;
        self.save()
    }

    fn save(&self) -> io::Result<()> {
        let tmp = self.path.with_extension("tmp");
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        // The file stores the room password (encrypted via DPAPI on Windows)
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        let mut to_save = Saved {
            device_key: self.saved.device_key,
            ids: self.saved.ids.clone(),
            connection: self.saved.connection.clone(),
            enabled: self.saved.enabled,
        };
        if let Some(conn) = &mut to_save.connection {
            conn.password = protect_password(&conn.password)?;
        }
        file.write_all(&serde_json::to_vec_pretty(&to_save)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, &self.path)
    }
}

#[cfg(not(target_os = "windows"))]
fn protect_password(password: &str) -> io::Result<String> {
    Ok(password.to_owned())
}

#[cfg(not(target_os = "windows"))]
fn unprotect_password(stored: &str) -> io::Result<String> {
    Ok(stored.to_owned())
}

#[cfg(target_os = "windows")]
fn protect_password(password: &str) -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    if password.is_empty() {
        return Ok(String::new());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: password.len() as u32,
        pbData: password.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let mut encoded = String::with_capacity(6 + bytes.len() * 2);
    encoded.push_str("dpapi:");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(encoded, "{b:02x}");
    }
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(encoded)
}

#[cfg(target_os = "windows")]
fn unprotect_password(stored: &str) -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let Some(hex) = stored.strip_prefix("dpapi:") else {
        // Backward compatibility with the old plaintext format
        return Ok(stored.to_owned());
    };
    if !hex.len().is_multiple_of(2) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "corrupted encrypted password",
        ));
    }
    let mut raw = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid hex"))?;
        let b = u8::from_str_radix(s, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid hex"))?;
        raw.push(b);
    }

    let input = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let plain = String::from_utf8(bytes.to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "password is not valid UTF-8"))?;
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(plain)
}

fn room_key(room_hash: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*room_hash).to_hex().to_string()
}
