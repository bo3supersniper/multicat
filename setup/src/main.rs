//! The one file people download. It holds the whole release zip. Opened normally, it asks Windows
//! for permission once and starts a second copy that installs; then it opens multicat, without
//! those rights. `--uninstall` removes multicat, and `--check <folder>` only unpacks.
#![windows_subsystem = "windows"]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PWSTR, Result, w};

static ZIP: &[u8] = include_bytes!(env!("MULTICAT_ZIP"));
const NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let code = match args[..] {
        ["--check", dir] => unpack(Path::new(dir)).is_none() as i32,
        // The copy that has the rights. The owner is whoever opened the first one.
        ["--install-for", sid] => run("install-multicat.ps1", Some(sid)),
        ["--remove"] => run("uninstall-multicat.ps1", None),
        ["--uninstall"] => {
            if ask("Remove multicat from this PC? Your settings are kept.")
                && elevated("--remove") == Some(0)
            {
                say("multicat was removed.", MB_ICONINFORMATION);
            }
            0
        }
        _ => {
            let Ok(sid) = my_sid() else { return say("Windows didn't say who you are.", MB_ICONERROR) };
            match elevated(&format!("--install-for {sid}")) {
                Some(0) => {
                    let app = program_files().join("multicat");
                    let _ = Command::new(app.join("multicat.exe")).current_dir(app).spawn();
                }
                Some(_) => say("multicat could not be installed. Close it if it is open, then try again.", MB_ICONERROR),
                None => say("multicat needs your permission to install, so nothing was changed.", MB_ICONINFORMATION),
            }
            0
        }
    };
    std::process::exit(code);
}

fn program_files() -> PathBuf {
    std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()).into()
}
fn system(file: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32").join(file)
}

/// Unpacks into a new folder and returns multicat's folder in it.
fn unpack(dir: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let zip = dir.join("multicat.zip");
    std::fs::write(&zip, ZIP).ok()?;
    let ok = Command::new(system("tar.exe")).arg("-xf").arg(&zip).arg("-C").arg(dir).creation_flags(NO_WINDOW).status().ok()?.success();
    let _ = std::fs::remove_file(zip);
    let app = dir.join("multicat");
    (ok && app.join("multicat.exe").is_file()).then_some(app)
}

fn run(script: &str, owner: Option<&str>) -> i32 {
    // Only administrators can write here, so nothing can swap the files before they are used.
    let dir = program_files().join(format!("multicat-setup-{}", std::process::id()));
    let code = unpack(&dir).and_then(|app| {
        let mut c = Command::new(system(r"WindowsPowerShell\v1.0\powershell.exe"));
        c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(app.join("setup").join(script));
        if let Some(sid) = owner { c.arg("-Source").arg(&app).args(["-OwnerSid", sid]); }
        c.current_dir(system("")).creation_flags(NO_WINDOW).status().ok()?.code()
    });
    let _ = std::fs::remove_dir_all(&dir);
    code.unwrap_or(1)
}

/// Runs this file again with administrator rights and waits. None if the user said no.
fn elevated(args: &str) -> Option<i32> {
    let me = HSTRING::from(std::env::current_exe().ok()?.as_path());
    let args = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(me.as_ptr()),
        lpParameters: windows::core::PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).ok()?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Some(code as i32)
    }
}

fn my_sid() -> Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let mut buf = [0u64; 32];
        let mut n = 0;
        let got = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), size_of_val(&buf) as u32, &mut n);
        let _ = CloseHandle(token);
        got?;
        let mut text = PWSTR::null();
        ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text)?;
        let sid = text.to_string().unwrap_or_default();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid)
    }
}

fn say(text: &str, icon: MESSAGEBOX_STYLE) {
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("multicat"), MB_OK | icon); }
}
fn ask(text: &str) -> bool {
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("multicat"), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

#[test]
fn knows_who_opened_it() {
    assert!(my_sid().unwrap().starts_with("S-1-5-21-"));
}
