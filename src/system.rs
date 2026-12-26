//! Everything dualnet reads from or changes in Windows itself: the proxy
//! setting, the Wi-Fi policy, the startup entry and the theme.

use std::ffi::c_void;
use std::io::{self, Write as _};
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::{env, fs};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{CloseHandle, GlobalFree, SYSTEMTIME};
use windows_sys::Win32::Networking::WinInet::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemDirectoryW};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};

/// A null-terminated UTF-16 copy, as Windows functions want text.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// # Safety
/// `text` is null or points to null-terminated UTF-16.
pub unsafe fn from_wide(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) })
}

fn check(code: u32) -> io::Result<()> {
    match code {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

// ── Files ───────────────────────────────────────────────────────────────────

fn data_file(name: &str) -> PathBuf {
    let base = env::var_os("LOCALAPPDATA").map_or_else(env::temp_dir, PathBuf::from);
    base.join("dualnet").join(name)
}

/// Replaces the file in one step, so a crash cannot leave half of it.
fn write_file(path: &Path, text: &str) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, text)?;
    fs::rename(temporary, path)
}

fn read_json(path: &Path) -> Value {
    let text = fs::read_to_string(path).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// Whether the switch was on when dualnet last ran. On the first run it is.
pub fn was_enabled() -> bool {
    let settings = read_json(&data_file("settings.json"));
    settings["enabled"].as_bool().unwrap_or(true)
}

pub fn remember_enabled(on: bool) {
    let settings = json!({ "enabled": on }).to_string();
    if let Err(e) = write_file(&data_file("settings.json"), &settings) {
        log(&format!("cannot save settings: {e}"));
    }
}

/// Adds a line to app.log. Only problems are worth one.
pub fn log(message: &str) {
    let mut t: SYSTEMTIME = unsafe { zeroed() };
    unsafe { GetLocalTime(&mut t) };
    let path = data_file("app.log");
    let _ = path.parent().map(fs::create_dir_all);
    let file = fs::OpenOptions::new().create(true).append(true).open(path);
    if let Ok(mut file) = file {
        let _ = writeln!(
            file,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {message}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        );
    }
}

// ── Windows proxy setting ───────────────────────────────────────────────────
// Through the WinINet per-connection options, so browsers and the Settings app
// pick up changes immediately.

const BYPASS: &str = "localhost;127.*;10.*;192.168.*;*.local;*.ts.net;<local>";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProxySetting {
    flags: u32,
    server: String,
    bypass: String,
    autoconfig: String,
}

impl ProxySetting {
    fn to_json(&self) -> String {
        json!({
            "flags": self.flags,
            "server": self.server,
            "bypass": self.bypass,
            "autoconfig": self.autoconfig,
        })
        .to_string()
    }

    /// A damaged backup means a direct connection, which always works.
    fn from_json(saved: &Value) -> Self {
        let text = |key: &str| saved[key].as_str().unwrap_or_default().to_owned();
        let flags = saved["flags"].as_u64().and_then(|f| u32::try_from(f).ok());
        Self {
            flags: flags.unwrap_or(PROXY_TYPE_DIRECT),
            server: text("server"),
            bypass: text("bypass"),
            autoconfig: text("autoconfig"),
        }
    }
}

const PROXY_OPTIONS: [u32; 4] = [
    INTERNET_PER_CONN_FLAGS,
    INTERNET_PER_CONN_PROXY_SERVER,
    INTERNET_PER_CONN_PROXY_BYPASS,
    INTERNET_PER_CONN_AUTOCONFIG_URL,
];

fn proxy_options() -> [INTERNET_PER_CONN_OPTIONW; 4] {
    PROXY_OPTIONS.map(|option| {
        let mut entry: INTERNET_PER_CONN_OPTIONW = unsafe { zeroed() };
        entry.dwOption = option;
        entry
    })
}

fn option_list(options: &mut [INTERNET_PER_CONN_OPTIONW]) -> INTERNET_PER_CONN_OPTION_LISTW {
    INTERNET_PER_CONN_OPTION_LISTW {
        dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
        pszConnection: null_mut(),
        dwOptionCount: options.len() as u32,
        dwOptionError: 0,
        pOptions: options.as_mut_ptr(),
    }
}

fn read_proxy() -> io::Result<ProxySetting> {
    let mut options = proxy_options();
    let mut list = option_list(&mut options);
    let mut size = list.dwSize;
    let read = unsafe {
        InternetQueryOptionW(
            null(),
            INTERNET_OPTION_PER_CONNECTION_OPTION,
            (&raw mut list).cast(),
            &mut size,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = |i: usize| unsafe {
        let value = options[i].Value.pszValue;
        let copy = from_wide(value);
        if !value.is_null() {
            GlobalFree(value.cast());
        }
        copy
    };
    Ok(ProxySetting {
        flags: unsafe { options[0].Value.dwValue },
        server: text(1),
        bypass: text(2),
        autoconfig: text(3),
    })
}

fn write_proxy(setting: &ProxySetting) -> io::Result<()> {
    let mut texts = [&setting.server, &setting.bypass, &setting.autoconfig].map(|t| wide(t));
    let mut options = proxy_options();
    options[0].Value.dwValue = setting.flags;
    for (option, text) in options[1..].iter_mut().zip(&mut texts) {
        option.Value.pszValue = text.as_mut_ptr();
    }
    let list = option_list(&mut options);
    let written = unsafe {
        InternetSetOptionW(
            null(),
            INTERNET_OPTION_PER_CONNECTION_OPTION,
            (&raw const list).cast(),
            list.dwSize,
        )
    };
    if written == 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        InternetSetOptionW(null(), INTERNET_OPTION_SETTINGS_CHANGED, null(), 0);
        InternetSetOptionW(null(), INTERNET_OPTION_REFRESH, null(), 0);
    }
    Ok(())
}

fn proxy_backup() -> PathBuf {
    data_file("proxy-backup.json")
}

/// Points Windows at `address`. The user's own setting goes to disk first, so it
/// comes back even after a crash: the next start or `dualnet-cli off` restores it.
pub fn use_proxy(address: &str) -> io::Result<()> {
    let backup = proxy_backup();
    if !backup.exists() {
        let mut current = read_proxy()?;
        if current.server == address {
            // Left over from a run that lost its backup.
            current = ProxySetting::from_json(&Value::Null);
        }
        write_file(&backup, &current.to_json())?;
    }
    write_proxy(&ProxySetting {
        flags: PROXY_TYPE_DIRECT | PROXY_TYPE_PROXY,
        server: address.to_owned(),
        bypass: BYPASS.to_owned(),
        autoconfig: String::new(),
    })
}

/// Puts the user's own proxy setting back, if it was changed.
pub fn restore_proxy() -> io::Result<()> {
    let backup = proxy_backup();
    if !backup.exists() {
        return Ok(());
    }
    write_proxy(&ProxySetting::from_json(&read_json(&backup)))?;
    fs::remove_file(backup)
}

// ── Registry ────────────────────────────────────────────────────────────────

fn read_number(root: HKEY, key: &str, name: &str) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let code = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut value).cast(),
            &mut size,
        )
    };
    (code == 0).then_some(value)
}

fn read_text(root: HKEY, key: &str, name: &str) -> Option<String> {
    let mut text = [0u16; 1024];
    let mut size = size_of_val(&text) as u32;
    let code = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            text.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (code == 0).then(|| unsafe { from_wide(text.as_ptr()) })
}

/// Whether apps should be dark.
pub fn dark_mode() -> bool {
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
    read_number(HKEY_CURRENT_USER, KEY, "AppsUseLightTheme") == Some(0)
}

// ── Start with Windows ──────────────────────────────────────────────────────

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "dualnet";

fn autostart_command() -> io::Result<String> {
    Ok(format!("\"{}\" --tray", env::current_exe()?.display()))
}

/// Whether Windows starts this very copy. An entry for a file that has since
/// moved would do nothing, so it does not count.
pub fn autostart() -> bool {
    let entry = read_text(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME);
    entry.is_some() && entry == autostart_command().ok()
}

pub fn set_autostart(on: bool) -> io::Result<()> {
    let (key, name) = (wide(RUN_KEY), wide(RUN_NAME));
    if !on {
        return check(unsafe {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr())
        });
    }
    let command = wide(&autostart_command()?);
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            command.as_ptr().cast::<c_void>(),
            size_of_val(&command[..]) as u32,
        )
    })
}

// ── Keep Wi-Fi connected ────────────────────────────────────────────────────
// Windows drops Wi-Fi while Ethernet is connected unless this policy is 0.

const WIFI_KEY: &str = r"SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy";
const WIFI_VALUE: &str = "fMinimizeConnections";

pub fn wifi_stays_connected() -> bool {
    read_number(HKEY_LOCAL_MACHINE, WIFI_KEY, WIFI_VALUE) == Some(0)
}

/// Sets the policy through Windows' own reg.exe, so none of dualnet's code runs
/// as administrator. Windows asks the user first.
pub fn keep_wifi_connected() -> io::Result<()> {
    let mut folder = [0u16; 260];
    unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), folder.len() as u32) };
    let file = wide(&format!(r"{}\reg.exe", unsafe { from_wide(folder.as_ptr()) }));
    let arguments =
        wide(&format!(r"add HKLM\{WIFI_KEY} /v {WIFI_VALUE} /t REG_DWORD /d 0 /f /reg:64"));
    let verb = wide("runas");
    let mut run: SHELLEXECUTEINFOW = unsafe { zeroed() };
    run.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    run.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    run.lpVerb = verb.as_ptr();
    run.lpFile = file.as_ptr();
    run.lpParameters = arguments.as_ptr();
    if unsafe { ShellExecuteExW(&mut run) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 1;
    unsafe {
        WaitForSingleObject(run.hProcess, INFINITE);
        GetExitCodeProcess(run.hProcess, &mut code);
        CloseHandle(run.hProcess);
    }
    match code {
        0 => Ok(()),
        code => Err(io::Error::other(format!("reg.exe exited with code {code}"))),
    }
}

/// Asks once. A declined prompt is remembered.
pub fn offer_wifi_setup() {
    let declined = data_file("setup-declined");
    if wifi_stays_connected() || declined.exists() {
        return;
    }
    if let Err(e) = keep_wifi_connected() {
        log(&format!("Wi-Fi policy not set: {e}"));
        let _ = write_file(&declined, "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_setting_survives_the_backup_file() {
        let setting = ProxySetting {
            flags: 7,
            server: "proxy.example:3128".into(),
            bypass: "<local>;*.example".into(),
            autoconfig: "http://example/\"p\".pac".into(),
        };
        let saved = serde_json::from_str(&setting.to_json()).unwrap();
        assert_eq!(ProxySetting::from_json(&saved), setting);
    }

    #[test]
    fn reads_backups_from_the_python_version() {
        let saved = json!({"flags": 1, "server": "", "bypass": "", "autoconfig": ""});
        assert_eq!(ProxySetting::from_json(&saved).flags, PROXY_TYPE_DIRECT);
        let saved = json!({"flags": 1});
        assert_eq!(ProxySetting::from_json(&saved).server, "");
    }

    #[test]
    fn a_damaged_backup_means_a_direct_connection() {
        for saved in [Value::Null, json!([]), json!({"flags": "x"}), json!({"flags": -1})] {
            let setting = ProxySetting::from_json(&saved);
            assert_eq!(setting.flags, PROXY_TYPE_DIRECT, "{saved}");
            assert_eq!(setting.server, "");
        }
    }

    #[test]
    fn text_survives_the_trip_to_utf16() {
        for text in ["", "Wi-Fi 2", "Подключение", "接続 🌐"] {
            assert_eq!(unsafe { from_wide(wide(text).as_ptr()) }, text);
        }
        assert_eq!(unsafe { from_wide(null()) }, "");
    }

    #[test]
    fn startup_runs_this_program_in_the_tray() {
        let command = autostart_command().unwrap();
        assert!(command.starts_with('"') && command.ends_with(".exe\" --tray"));
    }
}
