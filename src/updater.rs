//! multicat's updates. A small signed file says what the newest version is. A download is only used
//! when that file carries the maker's signature and the download matches it exactly, so a hijacked
//! download page cannot push anything. Installing asks Windows for permission once.
use serde::Deserialize;
use std::fs::File;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen,
    WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest,
};
use windows::Win32::Security::Cryptography::{
    BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALG_HANDLE, BCRYPT_ECDSA_PUBLIC_P256_MAGIC,
    BCRYPT_FLAGS, BCRYPT_KEY_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptDestroyKey, BCryptHash,
    BCryptImportKeyPair, BCryptVerifySignature,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, PWSTR};

pub const REPO_URL: &str = "https://github.com/bo3supersniper/multicat";
pub const PERCH_URL: &str = "https://github.com/bo3supersniper/perch";
pub const NOTE_LINES: usize = 5;

const APP: &str = "multicat";
const CHANGELOG: &str = include_str!("../CHANGELOG.md");
const MAX_INFO_BYTES: usize = 1 << 16;
const MAX_DOWNLOAD_BYTES: u64 = 512 << 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const FIRST_CHECK: Duration = Duration::from_secs(20);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// The first line of a settings file that isn't a comment.
fn setting(text: &'static str) -> &'static str {
    text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).unwrap_or("")
}

fn feed() -> String {
    setting(include_str!("../update/channel.txt")).to_owned()
}

fn public_key() -> &'static str {
    setting(include_str!("../update/public-key.txt"))
}

/// The key features of a version: the bold lines of its part of the update log.
pub fn features(version: &str) -> Vec<(&'static str, &'static str)> {
    CHANGELOG
        .lines()
        .skip_while(|l| l.strip_prefix("## ").and_then(|l| l.split(' ').next()) != Some(version))
        .skip(1)
        .take_while(|l| !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("- **")?.split_once("**"))
        .map(|(title, text)| (title.trim_end_matches('.'), text.trim()))
        .collect()
}

/// What `latest.json` says.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Release {
    pub app: String,
    pub version: String,
    pub file: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub published: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Unchecked,
    Checking,
    UpToDate,
    Available,
    Downloading {
        done: u64,
        total: u64,
    },
    Ready {
        path: PathBuf,
    },
    Failed(String),
}

enum Event {
    Checked(Result<Release, String>),
    Progress { done: u64, total: u64 },
    Downloaded(Result<PathBuf, String>),
}

pub struct Updater {
    pub phase: Phase,
    pub release: Option<Release>,
    pub running: String,
    rx: Option<Receiver<Event>>,
    next_check: Instant,
    // A daily check that fails (no internet, say) stays quiet.
    quiet: bool,
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl Updater {
    pub fn new() -> Self {
        Self {
            phase: Phase::Unchecked,
            release: None,
            running: env!("CARGO_PKG_VERSION").to_owned(),
            rx: None,
            next_check: Instant::now() + FIRST_CHECK,
            quiet: false,
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Checking | Phase::Downloading { .. })
    }

    /// A newer version is known about.
    pub fn waiting(&self) -> bool {
        matches!(self.phase, Phase::Available | Phase::Downloading { .. } | Phase::Ready { .. })
    }

    /// Checks shortly after starting, then daily.
    pub fn check_daily(&mut self) {
        if Instant::now() < self.next_check {
            return;
        }
        self.next_check = Instant::now() + DAY;
        if !self.waiting() && !self.busy() {
            self.check();
            self.quiet = true;
        }
    }

    pub fn check(&mut self) {
        if self.busy() {
            return;
        }
        self.quiet = false;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.phase = Phase::Checking;
        thread::spawn(move || {
            let _ = tx.send(Event::Checked(fetch_latest(&feed())));
        });
    }

    pub fn download(&mut self) {
        if self.busy() {
            return;
        }
        let Some(release) = self.release.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.phase = Phase::Downloading { done: 0, total: release.size };
        thread::spawn(move || {
            let result = download_release(&feed(), &release, |done, total| {
                let _ = tx.send(Event::Progress { done, total });
            });
            let _ = tx.send(Event::Downloaded(result));
        });
    }

    /// True when a new version was just found.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = self.rx.as_ref() else {
            return false;
        };
        let mut found = false;
        let mut finished = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Checked(Ok(release)) => {
                    finished = true;
                    found = is_newer(&release.version, &self.running);
                    self.phase = if found { Phase::Available } else { Phase::UpToDate };
                    self.release = Some(release);
                }
                Event::Checked(Err(err)) => {
                    finished = true;
                    self.phase = if self.quiet { Phase::Unchecked } else { Phase::Failed(err) };
                }
                Event::Progress { done, total } => {
                    self.phase = Phase::Downloading { done, total };
                }
                Event::Downloaded(Ok(path)) => {
                    finished = true;
                    self.phase = Phase::Ready { path };
                }
                Event::Downloaded(Err(err)) => {
                    finished = true;
                    self.phase = Phase::Failed(err);
                }
            }
        }
        if finished {
            self.rx = None;
        }
        found
    }

    pub fn launch_installer(&mut self) -> Result<bool, String> {
        let Phase::Ready { path } = &self.phase else {
            return Ok(false);
        };
        // The file has been lying around since the download, so it is checked again.
        let good = self
            .release
            .as_ref()
            .is_some_and(|r| std::fs::read(path).is_ok_and(|bytes| hash(&bytes) == r.sha256));
        if !good {
            let msg = "The downloaded update changed or is missing. Download it again.".to_owned();
            self.phase = Phase::Failed(msg.clone());
            return Err(msg);
        }
        spawn_update_helper(path)?;
        Ok(true)
    }

    pub fn release_notes_bullets(&self) -> Vec<String> {
        self.release.as_ref().map(|r| first_lines(&r.notes, NOTE_LINES)).unwrap_or_default()
    }

    pub fn release_url(&self) -> Option<String> {
        self.release.as_ref().map(|r| format!("{REPO_URL}/releases/tag/v{}", r.version))
    }
}

/// Reads `latest.json`, but only if the maker signed exactly these bytes, for this app.
fn trusted(text: &[u8], sig: &[u8], key: &str) -> Result<Release, String> {
    let bad = || "The update is not signed by multicat's maker, so it was ignored.".to_owned();
    let sig = std::str::from_utf8(sig).ok().and_then(unhex).ok_or_else(bad)?;
    let key = unhex(key).ok_or_else(bad)?;
    if sig.len() != 64 || key.len() != 64 || !signed(text, &sig, &key) {
        return Err(bad());
    }
    let mut release: Release = serde_json::from_slice(text)
        .map_err(|_| "The update information could not be read.".to_owned())?;
    let plain = |s: &str| {
        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    };
    if release.app != APP
        || !plain(&release.file)
        || !plain(&release.version)
        || !release.file.ends_with(".zip")
    {
        return Err(bad());
    }
    release.sha256.make_ascii_lowercase();
    Ok(release)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim().as_bytes();
    if s.len() % 2 != 0 {
        return None;
    }
    s.chunks(2).map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()).collect()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    let _ = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, bytes, &mut out) };
    out
}

fn hash(bytes: &[u8]) -> String {
    sha256(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// ECDSA on P-256 with SHA-256, checked by Windows.
fn signed(text: &[u8], sig: &[u8], key: &[u8]) -> bool {
    let mut blob = BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes().to_vec();
    blob.extend(32u32.to_le_bytes());
    blob.extend(key);
    unsafe {
        let mut handle = BCRYPT_KEY_HANDLE::default();
        if BCryptImportKeyPair(
            BCRYPT_ECDSA_P256_ALG_HANDLE,
            None,
            BCRYPT_ECCPUBLIC_BLOB,
            &mut handle,
            &blob,
            0,
        )
        .is_err()
        {
            return false;
        }
        let ok = BCryptVerifySignature(handle, None, &sha256(text), sig, BCRYPT_FLAGS(0)).is_ok();
        let _ = BCryptDestroyKey(handle);
        ok
    }
}

pub fn first_lines(notes: &str, max: usize) -> Vec<String> {
    notes
        .lines()
        .map(|l| l.trim().trim_start_matches(['-', '*', '•']).trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .take(max)
        .map(str::to_owned)
        .collect()
}

pub fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SemVer<'a> {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<&'a str>,
}

fn parse_semver(raw: &str) -> Option<SemVer<'_>> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, p.split('.').collect()),
        None => (without_build, Vec::new()),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer { major, minor, patch, pre })
}

fn cmp_semver(a: &SemVer<'_>, b: &SemVer<'_>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch)) {
        Ordering::Equal => {}
        ord => return ord,
    }
    match (a.pre.is_empty(), b.pre.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (pa, pb) in a.pre.iter().zip(b.pre.iter()) {
                let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => pa.cmp(pb),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.pre.len().cmp(&b.pre.len())
        }
    }
}

pub fn is_newer(candidate: &str, running: &str) -> bool {
    let Some(new) = parse_semver(candidate) else {
        return false;
    };
    match parse_semver(running) {
        Some(now) => cmp_semver(&new, &now).is_gt(),
        None => true,
    }
}

pub fn open_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Refusing to open a non-HTTPS URL".to_owned());
    }
    let op = wide("open");
    let target = wide(url);
    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (rc.0 as isize) <= 32 {
        return Err("Could not open link in default browser".to_owned());
    }
    Ok(())
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

struct WinHttpHandle(*mut core::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

struct ParsedUrl {
    host: String,
    port: u16,
    path: String,
    https: bool,
}

fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    let url_w = wide(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut extra_buf = vec![0u16; 1024];
    let mut parts = URL_COMPONENTS {
        dwStructSize: size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: PWSTR(extra_buf.as_mut_ptr()),
        dwExtraInfoLength: extra_buf.len() as u32,
        ..Default::default()
    };
    unsafe { WinHttpCrackUrl(&url_w[..url_w.len() - 1], 0, &mut parts) }
        .map_err(|_| "Invalid update URL".to_owned())?;
    let host = String::from_utf16_lossy(&host_buf[..parts.dwHostNameLength as usize]);
    let mut path = String::from_utf16_lossy(&path_buf[..parts.dwUrlPathLength as usize]);
    let extra = String::from_utf16_lossy(&extra_buf[..parts.dwExtraInfoLength as usize]);
    path.push_str(&extra);
    if path.is_empty() {
        path.push('/');
    }
    let https = parts.nScheme.0 == 2;
    if !https && host != "127.0.0.1" && host != "localhost" {
        return Err("Update URL must use HTTPS".to_owned());
    }
    Ok(ParsedUrl { host, port: parts.nPort, path, https })
}

pub(crate) fn download_pinned_https(
    url: &str,
    destination: &mut File,
    limit: u64,
    allow_https_redirects: bool,
) -> Result<(), String> {
    let mut written = 0;
    winhttp_get_with_redirects(url, None, Some(allow_https_redirects), |chunk, total| {
        written += chunk.len() as u64;
        if total > limit || written > limit {
            return Err("The installer download exceeds the size limit".into());
        }
        destination.write_all(chunk).map_err(|error| error.to_string())
    })?;
    destination.flush().map_err(|error| error.to_string())
}

fn winhttp_get(
    url: &str,
    extra_headers: Option<&str>,
    on_chunk: impl FnMut(&[u8], u64) -> Result<(), String>,
) -> Result<(), String> {
    winhttp_get_with_redirects(url, extra_headers, None, on_chunk)
}

fn winhttp_get_with_redirects(
    url: &str,
    extra_headers: Option<&str>,
    installer_redirects: Option<bool>,
    mut on_chunk: impl FnMut(&[u8], u64) -> Result<(), String>,
) -> Result<(), String> {
    let parsed = parse_url(url)?;
    if installer_redirects.is_some() && !parsed.https {
        return Err("The installer download requires HTTPS".into());
    }
    let agent = wide(&format!("multicat/{}", env!("CARGO_PKG_VERSION")));
    let session = WinHttpHandle(unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("Could not initialize Windows HTTP client".to_owned());
    }

    let host_w = wide(&parsed.host);
    let conn = WinHttpHandle(unsafe {
        WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), parsed.port, 0)
    });
    if conn.0.is_null() {
        return Err("Could not connect to update server".to_owned());
    }

    let method_w = wide("GET");
    let path_w = wide(&parsed.path);
    let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
    let req = WinHttpHandle(unsafe {
        WinHttpOpenRequest(
            conn.0,
            PCWSTR(method_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    });
    if req.0.is_null() {
        return Err("Could not create update request".to_owned());
    }

    if let Some(allow_redirects) = installer_redirects {
        use windows::Win32::Networking::WinHttp::{
            WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
            WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WinHttpSetOption, WinHttpSetTimeouts,
        };
        let policy = if allow_redirects {
            WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP
        } else {
            WINHTTP_OPTION_REDIRECT_POLICY_NEVER
        };
        unsafe {
            WinHttpSetOption(
                Some(req.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy.to_ne_bytes()),
            )
            .and_then(|_| WinHttpSetTimeouts(req.0, 15_000, 15_000, 15_000, 30_000))
        }
        .map_err(|error| error.to_string())?;
    }

    let headers_w = extra_headers.map(wide);
    let send_res = unsafe {
        match &headers_w {
            Some(h) => WinHttpSendRequest(req.0, Some(&h[..h.len() - 1]), None, 0, 0, 0),
            None => WinHttpSendRequest(req.0, None, None, 0, 0, 0),
        }
    };
    send_res.map_err(|error| format!("Could not reach {}: {error}", parsed.host))?;

    unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }
        .map_err(|_| "The update server did not answer".to_owned())?;

    let mut status: u32 = 0;
    let mut status_size = size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut status_size,
            std::ptr::null_mut(),
        )
    }
    .map_err(|_| "Could not read update server status".to_owned())?;

    match status {
        200..=299 => {}
        404 => return Err("No release has been published yet".to_owned()),
        403 | 429 => return Err("GitHub rate limit reached; try again later".to_owned()),
        code => return Err(format!("Update server returned HTTP {code}")),
    }

    let mut content_len: u32 = 0;
    let mut len_size = size_of::<u32>() as u32;
    let total = if unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut content_len as *mut u32).cast()),
            &mut len_size,
            std::ptr::null_mut(),
        )
    }
    .is_ok()
    {
        u64::from(content_len)
    } else {
        0
    };

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut available: u32 = 0;
        unsafe { WinHttpQueryDataAvailable(req.0, &mut available) }
            .map_err(|_| "Connection interrupted while reading update".to_owned())?;
        if available == 0 {
            break;
        }
        let to_read = (available as usize).min(buf.len()) as u32;
        let mut read: u32 = 0;
        unsafe { WinHttpReadData(req.0, buf.as_mut_ptr().cast(), to_read, &mut read) }
            .map_err(|_| "Connection interrupted while reading update".to_owned())?;
        if read == 0 {
            break;
        }
        on_chunk(&buf[..read as usize], total)?;
    }

    Ok(())
}

fn fetch_small(url: &str) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    winhttp_get(url, None, |chunk, _| {
        if body.len() + chunk.len() > MAX_INFO_BYTES {
            return Err("The update information is larger than it should be".to_owned());
        }
        body.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(body)
}

fn fetch_latest(feed: &str) -> Result<Release, String> {
    let text = fetch_small(&format!("{feed}latest.json"))?;
    let sig = fetch_small(&format!("{feed}latest.json.sig"))?;
    trusted(&text, &sig, public_key())
}

fn download_release(
    feed: &str,
    release: &Release,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf, String> {
    if release.size > MAX_DOWNLOAD_BYTES {
        return Err("Update file exceeds maximum supported size".to_owned());
    }
    let mut bytes = Vec::with_capacity(release.size as usize);
    let mut reported = 0;
    winhttp_get(&format!("{feed}{}", release.file), None, |chunk, _| {
        bytes.extend_from_slice(chunk);
        let done = bytes.len() as u64;
        if done > release.size {
            return Err("The download does not match the update".to_owned());
        }
        if done - reported >= 256 * 1024 || done == release.size {
            reported = done;
            on_progress(done, release.size);
        }
        Ok(())
    })?;
    if hash(&bytes) != release.sha256 {
        return Err("The download was damaged. Try again later.".to_owned());
    }
    let dir = updates_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not prepare update folder: {e}"))?;
    let path = dir.join(&release.file);
    let mut file = File::create(&path).map_err(|e| format!("Could not save the update: {e}"))?;
    file.write_all(&bytes).map_err(|e| format!("Could not save the update: {e}"))?;
    Ok(path)
}

fn updates_dir() -> PathBuf {
    std::env::temp_dir().join("multicat-updates")
}

fn ps_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

/// Waits for this copy to close, unpacks the update and runs the installer inside it, which asks
/// for administrator rights. Whatever happens, multicat is opened again afterwards.
fn build_update_script(pid: u32, zip: &Path, exe: &Path, stage: &Path) -> String {
    format!(
        concat!(
            "$ErrorActionPreference = 'Stop'\n",
            "Wait-Process -Id {pid} -ErrorAction SilentlyContinue\n",
            "Start-Sleep -Milliseconds 400\n",
            "$stage = {stage}\n",
            "$app = {exe}\n",
            "try {{\n",
            "    if (Test-Path $stage) {{ Remove-Item -Recurse -Force $stage }}\n",
            "    Expand-Archive -LiteralPath {zip} -DestinationPath $stage -Force\n",
            "    $setup = Join-Path $stage 'multicat\\setup\\install-multicat.ps1'\n",
            "    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $setup -Source (Join-Path $stage 'multicat')\n",
            "    $installed = Join-Path $env:ProgramFiles 'multicat\\multicat.exe'\n",
            "    if ($LASTEXITCODE -eq 0 -and (Test-Path $installed)) {{ $app = $installed }}\n",
            "}} catch {{ }}\n",
            "Start-Process -FilePath $app\n",
            "Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue\n",
            "Remove-Item -Force {zip} -ErrorAction SilentlyContinue\n",
            "Remove-Item -Force $PSCommandPath -ErrorAction SilentlyContinue\n",
        ),
        pid = pid,
        stage = ps_quote(stage),
        zip = ps_quote(zip),
        exe = ps_quote(exe),
    )
}

fn spawn_update_helper(zip: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Could not find multicat: {e}"))?;
    let pid = std::process::id();
    let dir = updates_dir();
    let script_path = dir.join(format!("apply-update-{pid}.ps1"));
    let script = build_update_script(pid, zip, &exe, &dir.join(format!("stage-{pid}")));
    // The mark tells Windows PowerShell the file is UTF-8, for user names with accents.
    std::fs::write(&script_path, format!("\u{feff}{script}"))
        .map_err(|e| format!("Could not write updater script: {e}"))?;
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Could not start update helper: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_stable_and_prerelease() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(is_newer("0.5.0", "0.5.0-rc.1"));
        assert!(!is_newer("0.5.0-rc.1", "0.5.0"));
        assert!(is_newer("0.5.0-rc.10", "0.5.0-rc.9"));
        assert!(!is_newer("0.5.0+two", "0.5.0+one"));
        assert!(!is_newer("nightly", "0.1.0"));
        assert!(!is_newer("1.2", "0.1.0"));
    }

    // Signed the way release.ps1 signs, with a throwaway key. Perch's maker key is never needed here.
    const KEY: &str = "7d2693f4478f994dc2aa761ba2c5b53c99d76cf18f2e5c6942a53e9c6043d1d51c3762eb47a075e7f92b3120b90e3097e7cde1ff575c619819b852238445d296";
    const TEXT: &str = r#"{"app":"multicat","version":"9.0.0","file":"multicat-windows-x64.zip","sha256":"AB","size":12,"notes":"Hi"}"#;
    const SIG: &str = "f094acee1bbe176a4bb256abd1d25307dd3f9d9885bd735bdb75ce16ac1aa4530ec9187ccfc6d4545393fcbb88bbfce1c81be987d292ede5eb43dcb6ffa82b1f";
    const OTHER_APP: &str = r#"{"app":"perch","version":"9.0.0","file":"multicat-windows-x64.zip","sha256":"AB","size":12}"#;
    const OTHER_SIG: &str = "771f4eae68f8d6f9ad3eab5b0d3ca85b4465abd813b46c2eaf412a4cb036b68b0804822d66f5be14d983eb787b3a54d22ee26bd74b9856d7c5ded07eae7f16aa";

    #[test]
    fn only_the_makers_signature_for_this_app_counts() {
        let release = trusted(TEXT.as_bytes(), SIG.as_bytes(), KEY).unwrap();
        assert_eq!((release.version.as_str(), release.sha256.as_str()), ("9.0.0", "ab"));
        let changed = TEXT.replace("9.0.0", "9.0.1");
        assert!(trusted(changed.as_bytes(), SIG.as_bytes(), KEY).is_err());
        assert!(trusted(TEXT.as_bytes(), SIG.as_bytes(), public_key()).is_err());
        assert!(trusted(TEXT.as_bytes(), b"", KEY).is_err());
        assert!(trusted(OTHER_APP.as_bytes(), OTHER_SIG.as_bytes(), KEY).is_err());
    }

    #[test]
    fn this_version_has_key_features() {
        let list = features(env!("CARGO_PKG_VERSION"));
        assert!((1..=5).contains(&list.len()), "CHANGELOG.md needs 1 to 5 bold lines");
        for (title, text) in list {
            assert!(
                title.len() <= 40 && !text.is_empty() && text.len() <= 140,
                "too long: {title}"
            );
        }
        assert!(features("99.0.0").is_empty());
        assert!(feed().starts_with("https://github.com/") && feed().ends_with('/'));
    }

    #[test]
    fn formats_byte_sizes_cleanly() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(10 * 1024), "10 KB");
        assert_eq!(format_bytes(12 * 1024 * 1024 + 512 * 1024), "12.5 MB");
    }

    #[test]
    fn update_script_quotes_paths_and_reopens() {
        let script = build_update_script(
            4242,
            Path::new(r"C:\Users\Jo O'Neil\multicat.zip"),
            Path::new(r"C:\Program Files\multicat\multicat.exe"),
            Path::new(r"C:\Temp\stage"),
        );
        assert!(script.contains("Wait-Process -Id 4242"));
        assert!(script.contains(r"'C:\Users\Jo O''Neil\multicat.zip'"));
        assert!(script.contains("Start-Process -FilePath $app"));
    }
}
