//! Opening .torrent files and magnet: links with Flood. Everything goes under
//! HKEY_CURRENT_USER, so no elevation is needed. Flood is also registered as
//! a capable app, which lists it under Windows' Default apps; if the user
//! already picked another app there, Windows keeps that choice until they
//! change it.

use std::io;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::UI::Shell::{
    ASSOCF_IS_PROTOCOL, ASSOCF_NONE, ASSOCSTR_EXECUTABLE, AssocQueryStringW, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify,
    ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::tr;

const TORRENT_PROGID: &str = "Flood.Torrent";
const MAGNET_PROGID: &str = "Flood.Magnet";
const CAPABILITIES: &str = r"Software\Flood\Capabilities";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

/// Set a string value, creating the key as needed. `None` is the default value.
fn set(key: &str, name: Option<&str>, value: &str) -> io::Result<()> {
    let key = wide(key);
    let name = name.map(wide);
    let value = wide(value);
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()),
            REG_SZ,
            value.as_ptr().cast(),
            (value.len() * 2) as u32,
        )
    })
}

fn get(key: &str, name: Option<&str>) -> Option<String> {
    let key = wide(key);
    let name = name.map(wide);
    let name_ptr = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
    let mut len = 0u32;
    let code = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name_ptr, RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut len)
    };
    if code != ERROR_SUCCESS {
        return None;
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2)];
    let code = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name_ptr, RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len)
    };
    if code != ERROR_SUCCESS {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn delete_tree(key: &str) -> io::Result<()> {
    let key = wide(key);
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        code => check(code),
    }
}

fn delete_value(key: &str, name: Option<&str>) -> io::Result<()> {
    let key = wide(key);
    let name = name.map(wide);
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr())) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        code => check(code),
    }
}

fn exe() -> io::Result<String> {
    Ok(std::env::current_exe()?.to_string_lossy().into_owned())
}

fn command(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

fn notify_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

pub fn register() -> io::Result<()> {
    let exe = exe()?;
    let cmd = command(&exe);
    let icon = format!("\"{exe}\",0");

    let torrent = format!(r"Software\Classes\{TORRENT_PROGID}");
    set(&torrent, None, &tr!("Arquivo torrent", "Torrent file"))?;
    set(&format!(r"{torrent}\DefaultIcon"), None, &icon)?;
    set(&format!(r"{torrent}\shell\open\command"), None, &cmd)?;

    // The ProgId behind the Default apps entry, and the plain `magnet` key
    // that applies when no other choice was made.
    for key in [format!(r"Software\Classes\{MAGNET_PROGID}"), r"Software\Classes\magnet".to_owned()] {
        set(&key, None, "URL:Magnet link")?;
        set(&key, Some("URL Protocol"), "")?;
        set(&format!(r"{key}\DefaultIcon"), None, &icon)?;
        set(&format!(r"{key}\shell\open\command"), None, &cmd)?;
    }

    set(r"Software\Classes\.torrent", None, TORRENT_PROGID)?;
    set(r"Software\Classes\.torrent", Some("Content Type"), "application/x-bittorrent")?;
    set(r"Software\Classes\.torrent\OpenWithProgids", Some(TORRENT_PROGID), "")?;

    set(CAPABILITIES, Some("ApplicationName"), "Flood")?;
    set(CAPABILITIES, Some("ApplicationDescription"), &tr!("Cliente BitTorrent", "BitTorrent client"))?;
    set(&format!(r"{CAPABILITIES}\FileAssociations"), Some(".torrent"), TORRENT_PROGID)?;
    set(&format!(r"{CAPABILITIES}\URLAssociations"), Some("magnet"), MAGNET_PROGID)?;
    set(r"Software\RegisteredApplications", Some("Flood"), CAPABILITIES)?;

    notify_shell();
    Ok(())
}

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Start Flood in the tray when the user signs in to Windows.
pub fn set_autostart(on: bool) -> io::Result<()> {
    if on { set(RUN, Some("Flood"), &format!("\"{}\" --tray", exe()?)) } else { delete_value(RUN, Some("Flood")) }
}

pub fn autostart() -> bool {
    get(RUN, Some("Flood")).is_some()
}

pub fn unregister() -> io::Result<()> {
    delete_value(RUN, Some("Flood"))?;
    delete_tree(&format!(r"Software\Classes\{TORRENT_PROGID}"))?;
    delete_tree(&format!(r"Software\Classes\{MAGNET_PROGID}"))?;
    delete_tree(r"Software\Flood")?;
    delete_value(r"Software\RegisteredApplications", Some("Flood"))?;
    delete_value(r"Software\Classes\.torrent\OpenWithProgids", Some(TORRENT_PROGID))?;
    // Only undo the shared keys while they still point at us.
    if get(r"Software\Classes\.torrent", None).as_deref() == Some(TORRENT_PROGID) {
        delete_value(r"Software\Classes\.torrent", None)?;
    }
    if get(r"Software\Classes\magnet\shell\open\command", None).is_some_and(|c| c.to_lowercase().contains("flood")) {
        delete_tree(r"Software\Classes\magnet")?;
    }
    notify_shell();
    Ok(())
}

/// The program Windows actually runs for an extension or protocol, after
/// the user's own choice in Default apps.
fn effective_exe(assoc: &str, protocol: bool) -> Option<PathBuf> {
    let assoc = wide(assoc);
    let flags = if protocol { ASSOCF_IS_PROTOCOL } else { ASSOCF_NONE };
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let hr = unsafe { AssocQueryStringW(flags, ASSOCSTR_EXECUTABLE, assoc.as_ptr(), std::ptr::null(), buf.as_mut_ptr(), &mut len) };
    if hr < 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
}

fn is_us(path: Option<PathBuf>) -> bool {
    let (Some(path), Ok(me)) = (path, std::env::current_exe()) else { return false };
    let canon = |p: &PathBuf| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()).to_string_lossy().to_lowercase();
    canon(&path) == canon(&me)
}

pub struct Status {
    /// Our keys exist.
    pub registered: bool,
    pub torrent: bool,
    pub magnet: bool,
}

pub fn status() -> Status {
    let registered = get(&format!(r"Software\Classes\{TORRENT_PROGID}\shell\open\command"), None).is_some();
    Status { registered, torrent: is_us(effective_exe(".torrent", false)), magnet: is_us(effective_exe("magnet", true)) }
}

/// Default apps, opened on Flood's page.
pub fn open_default_apps() {
    open_url("ms-settings:defaultapps?registeredAppUser=Flood");
}

/// Open a link with whatever handles it. This goes through ShellExecute:
/// `explorer <uri>` drops a query string and just opens a folder window.
pub fn open_url(url: &str) {
    let verb = wide("open");
    let url = wide(url);
    unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), url.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    }
}
