use crate::model::{Config, Credentials, OutputFormat};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preferences {
    pub theme: String,
    pub include_shipping: bool,
    pub retry_unmatched: bool,
    pub output_format: OutputFormat,
    pub quota_reserve: u64,
    pub input_file: PathBuf,
}
fn app_directory() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_owned))
        .unwrap_or_else(|| PathBuf::from("."))
}
fn preferences_dir() -> PathBuf {
    if cfg!(windows) {
        env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .map(|home| PathBuf::from(home).join("AppData").join("Roaming"))
            })
            .unwrap_or_else(app_directory)
            .join("Book Resale Finder")
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .unwrap_or_else(app_directory)
            .join("book-resale-finder")
    }
}
pub fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        if let Some(home) = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            return PathBuf::from(home).join(rest);
        }
    }
    app_directory().join(path)
}
pub fn load_config() -> Config {
    fs::read_to_string(app_directory().join("config.yaml"))
        .ok()
        .and_then(|text| serde_yaml::from_str(&text).ok())
        .unwrap_or_default()
}
fn parse_preferences(text: &str, config: &Config) -> Preferences {
    let values = serde_json::from_str::<Value>(text).unwrap_or_default();
    let file = values["input_file"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config.input_csv.clone());
    Preferences {
        theme: values["theme"]
            .as_str()
            .filter(|value| matches!(*value, "auto" | "dark" | "light"))
            .unwrap_or("auto")
            .into(),
        include_shipping: values["include_shipping"]
            .as_bool()
            .unwrap_or(config.include_shipping),
        retry_unmatched: values["retry_unmatched"]
            .as_bool()
            .unwrap_or(config.fallback_to_search),
        output_format: values["output_format"]
            .as_str()
            .and_then(|v| match v.to_ascii_lowercase().as_str() {
                "csv" => Some(OutputFormat::Csv),
                "xlsx" => Some(OutputFormat::Xlsx),
                "both" => Some(OutputFormat::Both),
                _ => None,
            })
            .unwrap_or(config.output_format),
        quota_reserve: values["quota_reserve"]
            .as_u64()
            .unwrap_or(config.quota_reserve),
        input_file: file,
    }
}
pub fn load_preferences(config: &Config) -> Preferences {
    let dir = preferences_dir();
    let text = fs::read_to_string(dir.join("settings-rust.json"))
        .or_else(|_| fs::read_to_string(dir.join("settings.json")))
        .unwrap_or_default();
    parse_preferences(&text, config)
}
pub fn save_preferences(prefs: &Preferences) -> Result<()> {
    let dir = preferences_dir();
    fs::create_dir_all(&dir).context("Could not create the preferences folder")?;
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer_pretty(&mut file, prefs)?;
    file.flush()?;
    file.persist(dir.join("settings-rust.json"))
        .context("Could not save preferences")?;
    Ok(())
}
fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}
pub fn load_credentials() -> Option<Credentials> {
    if let Some(keys) = vault::load() {
        return Some(keys);
    }
    let yaml = fs::read_to_string(app_directory().join("config.yaml"))
        .ok()
        .and_then(|value| serde_yaml::from_str::<serde_yaml::Value>(&value).ok())
        .unwrap_or_default();
    let dotenv = fs::read_to_string(app_directory().join(".env")).unwrap_or_default();
    let read = |key: &str, field: &str| {
        yaml.get(field)
            .and_then(serde_yaml::Value::as_str)
            .and_then(nonempty)
            .or_else(|| env::var(key).ok().as_deref().and_then(nonempty))
            .or_else(|| vault::legacy(field))
            .or_else(|| {
                dotenv.lines().find_map(|line| {
                    let (name, value) = line.split_once('=')?;
                    (name.trim() == key)
                        .then(|| nonempty(value.trim().trim_matches(['"', '\''])))
                        .flatten()
                })
            })
    };
    Some(Credentials {
        client_id: read("EBAY_CLIENT_ID", "client_id")?,
        client_secret: read("EBAY_CLIENT_SECRET", "client_secret")?,
    })
}
pub fn save_credentials(keys: &Credentials) -> Result<()> {
    let Some(client_id) = nonempty(&keys.client_id) else {
        bail!("Enter an eBay Client ID")
    };
    let Some(client_secret) = nonempty(&keys.client_secret) else {
        bail!("Enter an eBay Client Secret")
    };
    vault::save(&Credentials {
        client_id,
        client_secret,
    })
}
#[cfg(any(windows, test))]
fn decode_vault_blob(bytes: &[u8]) -> Option<String> {
    let (bytes, big_endian) = match bytes {
        [0xff, 0xfe, rest @ ..] => (rest, false),
        [0xfe, 0xff, rest @ ..] => (rest, true),
        _ => (bytes, false),
    };
    if bytes.len().is_multiple_of(2) && (big_endian || bytes.chunks_exact(2).any(|n| n[1] == 0)) {
        return String::from_utf16(
            &bytes
                .chunks_exact(2)
                .map(|n| {
                    if big_endian {
                        u16::from_be_bytes([n[0], n[1]])
                    } else {
                        u16::from_le_bytes([n[0], n[1]])
                    }
                })
                .collect::<Vec<_>>(),
        )
        .ok()
        .and_then(|v| nonempty(v.trim_end_matches('\0')));
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|v| nonempty(v.trim_end_matches('\0')))
}
#[cfg(windows)]
mod vault {
    use super::*;
    use std::{ffi::c_void, ptr, slice};
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW, CredWriteW,
    };
    const RUST_SERVICE: &str = "Book Resale Finder Rust eBay API";
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }
    fn read(target: &str, expected_user: Option<&str>) -> Option<Vec<u8>> {
        let target = wide(target);
        let mut credential: *mut CREDENTIALW = ptr::null_mut();
        // The successful allocation belongs to Windows and is released once below.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0
            || credential.is_null()
        {
            return None;
        }
        let value = unsafe {
            let data = &*credential;
            let matches = expected_user.is_none_or(|user| {
                if data.UserName.is_null() {
                    return false;
                }
                wide(user)
                    .iter()
                    .enumerate()
                    .all(|(i, c)| *data.UserName.add(i) == *c)
            });
            if matches
                && !data.CredentialBlob.is_null()
                && data.CredentialBlobSize > 0
                && data.CredentialBlobSize <= 2560
            {
                Some(
                    slice::from_raw_parts(data.CredentialBlob, data.CredentialBlobSize as usize)
                        .to_vec(),
                )
            } else {
                None
            }
        };
        unsafe { CredFree(credential.cast::<c_void>()) };
        value
    }
    pub fn load() -> Option<Credentials> {
        let bytes = read(RUST_SERVICE, None)?;
        let (client_id, client_secret) = serde_json::from_slice::<(String, String)>(&bytes).ok()?;
        Some(Credentials {
            client_id: nonempty(&client_id)?,
            client_secret: nonempty(&client_secret)?,
        })
    }
    pub fn legacy(field: &str) -> Option<String> {
        ["Book Resale Finder eBay API", "ebay_api_credentials"]
            .into_iter()
            .find_map(|service| {
                read(service, Some(field))
                    .or_else(|| read(&format!("{field}@{service}"), Some(field)))
                    .and_then(|bytes| decode_vault_blob(&bytes))
            })
    }
    pub fn save(keys: &Credentials) -> Result<()> {
        let mut bytes = serde_json::to_vec(&(&keys.client_id, &keys.client_secret))?;
        if bytes.len() > 2560 {
            bail!("eBay credentials exceed the Windows credential size limit")
        }
        let mut target = wide(RUST_SERVICE);
        let mut user = wide("ebay_application");
        // Zero-initialized optional pointers/counts are required absent fields.
        let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
        credential.Type = CRED_TYPE_GENERIC;
        credential.TargetName = target.as_mut_ptr();
        credential.UserName = user.as_mut_ptr();
        credential.CredentialBlob = bytes.as_mut_ptr();
        credential.CredentialBlobSize = bytes.len() as u32;
        credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(std::io::Error::last_os_error())
                .context("Windows Credential Manager could not save the eBay keys");
        }
        Ok(())
    }
}
#[cfg(not(windows))]
mod vault {
    use super::*;
    pub fn load() -> Option<Credentials> {
        None
    }
    pub fn legacy(_: &str) -> Option<String> {
        None
    }
    pub fn save(_: &Credentials) -> Result<()> {
        bail!("Credential storage is only supported on Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_preferences_keep_types_and_nonsecret_fields() {
        let config = Config {
            quota_reserve: 145,
            ..Config::default()
        };
        let prefs = parse_preferences(
            r#"{"theme":"dark","output_format":"both","input_file":"mylist.csv","client_secret":"ignored"}"#,
            &config,
        );
        assert_eq!(prefs.output_format, OutputFormat::Both);
        assert_eq!(prefs.quota_reserve, 145);
        assert_eq!(prefs.input_file, PathBuf::from("mylist.csv"));
        assert_eq!(prefs.theme, "dark");
        assert!(!serde_json::to_string(&prefs).unwrap().contains("secret"));
    }
    #[test]
    fn python_windows_vault_blob_decodes_utf16_le_with_or_without_bom() {
        let bytes: Vec<_> = "demo-key"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode_vault_blob(&bytes).as_deref(), Some("demo-key"));
        let mut marked = vec![0xff, 0xfe];
        marked.extend(bytes);
        assert_eq!(decode_vault_blob(&marked).as_deref(), Some("demo-key"));
    }
}
