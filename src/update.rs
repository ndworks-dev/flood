//! Updating Flood from its GitHub releases.
//!
//! The app looks up the latest release now and then, and installs one only
//! when the user asks. Installing downloads the release package, checks it
//! against the release's `SHA256SUMS.txt` and swaps the executable: Windows
//! won't overwrite a running exe but lets it be renamed, so the old one moves
//! aside as `flood.old.exe` and the new one takes its name. The app then
//! restarts into it, and the next start deletes the old file. Windows' own
//! `curl.exe` and `tar.exe` do the downloading and unpacking, so no TLS stack
//! is linked in.
//!
//! Everything here blocks; callers run it off the UI thread.

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::tr;

/// CI builds take the repository they were built from, so a fork updates
/// from its own releases.
const REPO: &str = match option_env!("GITHUB_REPOSITORY") {
    Some(repo) => repo,
    None => "ndworks-dev/flood",
};
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const EXE_NAME: &str = "flood.exe";

#[derive(Clone)]
pub struct Release {
    pub version: String,
    /// The release page, for its notes.
    pub page: String,
    zip_name: String,
    zip_url: String,
    sums_url: String,
}

/// `0.3.1` or `v0.3.1` as comparable numbers; anything after `-` or `+` is
/// ignored.
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

pub fn is_newer(version: &str) -> bool {
    matches!((parse_version(version), parse_version(CURRENT)), (Some(l), Some(c)) if l > c)
}

fn system32(exe: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join(exe)
}

/// Run a Windows tool without a console window; its stdout on success.
fn run(exe: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new(system32(exe))
        .args(args)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("{exe}: {e}"))?;
    if out.status.success() { Ok(out.stdout) } else { Err(format!("{exe}: {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

/// HTTPS only, redirects included: release assets redirect to GitHub's CDN.
fn download(url: &str, to: Option<&Path>) -> Result<Vec<u8>, String> {
    let agent = format!("flood/{CURRENT}");
    let mut args = vec!["--fail", "--silent", "--show-error", "--location", "--proto", "=https", "--proto-redir", "=https"];
    args.extend(["--max-time", "600", "--user-agent", &agent, "--header", "Accept: application/vnd.github+json"]);
    let to = to.map(|p| p.display().to_string());
    if let Some(to) = &to {
        args.extend(["--output", to]);
    }
    args.push(url);
    run("curl.exe", &args)
}

pub fn latest_release() -> Result<Release, String> {
    let body = download(&format!("https://api.github.com/repos/{REPO}/releases/latest"), None)?;
    let v: Value =
        serde_json::from_slice(&body).map_err(|e| tr!("Resposta inesperada do GitHub: {}", "Unexpected answer from GitHub: {}", e))?;
    let tag = v["tag_name"].as_str().ok_or_else(|| tr!("A última versão não tem tag", "The latest release has no tag"))?;
    let version = tag.trim_start_matches('v').to_string();
    if parse_version(&version).is_none() {
        return Err(tr!("A última versão tem uma tag inesperada: {}", "The latest release has an unexpected tag: {}", tag));
    }
    let assets = v["assets"].as_array().map(Vec::as_slice).unwrap_or_default();
    let asset = |pick: &dyn Fn(&str) -> bool| {
        assets.iter().find_map(|a| {
            let name = a["name"].as_str().filter(|n| pick(n))?;
            Some((name.to_string(), a["browser_download_url"].as_str()?.to_string()))
        })
    };
    let (zip_name, zip_url) = asset(&|n| n.starts_with("Flood-") && n.ends_with("-windows-x64.zip"))
        .ok_or_else(|| tr!("{} não tem pacote para Windows", "{} has no Windows package", tag))?;
    let (_, sums_url) = asset(&|n| n == "SHA256SUMS.txt").ok_or_else(|| tr!("{} não tem checksums", "{} has no checksums", tag))?;
    let page = v["html_url"].as_str().unwrap_or_default().to_string();
    Ok(Release { version, page, zip_name, zip_url, sums_url })
}

pub(crate) fn sha256(data: &[u8]) -> Result<[u8; 32], String> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let len = u32::try_from(data.len()).map_err(|_| "file too large to hash".to_owned())?;
    let mut out = [0u8; 32];
    let status = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, std::ptr::null(), 0, data.as_ptr(), len, out.as_mut_ptr(), 32) };
    if status != 0 {
        return Err(format!("BCryptHash: NTSTATUS {status:#x}"));
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The hash `SHA256SUMS.txt` lists for `name`.
fn expected_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

fn update_dir() -> PathBuf {
    crate::settings::data_dir().join("update")
}

fn old_exe(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}

/// Download, check and put `release` in place of the running executable.
/// Returns the path to start the new version from.
pub fn install(release: &Release) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = update_dir();
    let _ = fs::remove_dir_all(&dir);
    let files = dir.join("files");
    fs::create_dir_all(&files).map_err(|e| format!("{}: {e}", files.display()))?;

    let zip = dir.join(&release.zip_name);
    download(&release.zip_url, Some(&zip))?;
    let sums = String::from_utf8_lossy(&download(&release.sums_url, None)?).into_owned();
    let expected = expected_sum(&sums, &release.zip_name)
        .ok_or_else(|| tr!("Os checksums não listam o pacote", "The checksums don't list the package"))?;
    let actual = hex(&sha256(&fs::read(&zip).map_err(|e| e.to_string())?)?);
    if actual != expected {
        return Err(tr!("O pacote baixado não confere com o checksum", "The downloaded package doesn't match its checksum"));
    }

    let (zip_arg, files_arg) = (zip.display().to_string(), files.display().to_string());
    run("tar.exe", &["-xf", &zip_arg, "-C", &files_arg])?;
    let new = files.join(EXE_NAME);
    if !new.exists() {
        return Err(tr!("O pacote não tem {}", "The package has no {}", EXE_NAME));
    }

    let old = old_exe(&exe);
    let _ = fs::remove_file(&old);
    fs::rename(&exe, &old).map_err(|e| tr!("Não foi possível substituir {}: {}", "Couldn't replace {}: {}", exe.display(), e))?;
    if let Err(e) = fs::copy(&new, &exe) {
        let _ = fs::rename(&old, &exe);
        return Err(tr!("Não foi possível substituir {}: {}", "Couldn't replace {}: {}", exe.display(), e));
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(exe)
}

/// Delete what the last update left behind. The previous process may still
/// be exiting and holding its exe, so keep trying for a little while.
pub fn clean_up() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = old_exe(&exe);
    let _ = fs::remove_dir_all(update_dir());
    if !old.exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..30 {
            if fs::remove_file(&old).is_ok() || !old.exists() {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

static RESTART: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Start `exe` once this process has shut down.
pub fn restart_into(exe: PathBuf) {
    *RESTART.lock().unwrap_or_else(|e| e.into_inner()) = Some(exe);
}

/// Called last thing in `main`, after the session and the single-instance
/// pipe are gone, so the new process becomes the primary instance.
pub fn restart_if_requested() {
    if let Some(exe) = RESTART.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = Command::new(exe).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.3.1"), Some((0, 3, 1)));
        assert_eq!(parse_version("1.10.0-rc.1"), Some((1, 10, 0)));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert!(parse_version("0.10.0") > parse_version("0.9.9"));
    }

    #[test]
    fn checksums() {
        assert_eq!(hex(&sha256(b"abc").unwrap()), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let sums = "AA11  install.ps1\r\nbb22  Flood-0.3.1-windows-x64.zip\r\n";
        assert_eq!(expected_sum(sums, "Flood-0.3.1-windows-x64.zip").as_deref(), Some("bb22"));
        assert_eq!(expected_sum(sums, "Flood-0.3.0-windows-x64.zip"), None);
    }

    #[test]
    fn old_name() {
        assert_eq!(old_exe(Path::new(r"C:\x\flood.exe")), PathBuf::from(r"C:\x\flood.old.exe"));
    }
}
