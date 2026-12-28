use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::{os::windows::process::CommandExt, path::Path};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, IsUserAnAdmin, KNOWN_FOLDER_FLAG, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, PCWSTR, w};

#[derive(Clone, Copy)]
pub struct Attach {
    pub(super) port: u16,
    pub(super) device: u16,
}

impl Attach {
    pub fn new(port: u16, device: u16) -> Result<Self, String> {
        if port < 1024 || !(1..=30).contains(&device) {
            return Err("Invalid OpenWave USB/IP address".into());
        }
        Ok(Self { port, device })
    }

    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = args.into_iter();
        match (args.next(), args.next(), args.next(), args.next()) {
            (Some(command), Some(port), Some(device), None) if command == "attach" => {
                let number =
                    |value: &str| value.parse::<u16>().map_err(|_| "Invalid USB/IP address");
                Self::new(number(&port)?, number(&device)?)
            }
            _ => Err("Usage: openwave-vdev attach <local port> <device number>".into()),
        }
    }

    /// `attach <local port> <device number>...`: several devices on one port, so a single
    /// elevated helper run (one UAC prompt) can attach every virtual device at once.
    pub fn parse_many(args: impl IntoIterator<Item = String>) -> Result<Vec<Self>, String> {
        let usage = || "Usage: openwave-vdev attach <local port> <device number>...".to_string();
        let mut args = args.into_iter();
        if args.next().as_deref() != Some("attach") {
            return Err(usage());
        }
        let number = |value: String| value.parse::<u16>().map_err(|_| usage());
        let port = number(args.next().ok_or_else(usage)?)?;
        let mut requests = Vec::new();
        for device in args {
            let request = Self::new(port, number(device)?)?;
            if requests.iter().any(|seen: &Self| seen.device == request.device) {
                return Err(usage());
            }
            requests.push(request);
        }
        if requests.is_empty() || requests.len() > 30 {
            return Err(usage());
        }
        Ok(requests)
    }
}

pub(super) fn program_files() -> Result<PathBuf, String> {
    let folder =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG(0), None) }
            .map_err(|error| error.to_string())?;
    let path = unsafe { folder.to_string() };
    unsafe { CoTaskMemFree(Some(folder.0.cast())) };
    path.map(PathBuf::from).map_err(|error| error.to_string())
}

pub fn driver_path() -> Result<PathBuf, String> {
    let path = program_files()?.join("USBip").join("usbip.exe");
    if !path.is_file() {
        return Err("The OpenWave virtual audio driver setup has not completed.".into());
    }
    Ok(path)
}

/// Attaches every request. Without the service this elevates once for the whole batch
/// (upstream elevated once per device, so eight channels meant eight UAC prompts).
pub(crate) fn attach_all(requests: &[Attach], driver: &Path) -> Result<(), String> {
    let Some(first) = requests.first() else {
        return Ok(());
    };
    if requests.iter().any(|request| request.port != first.port) {
        return Err("Virtual devices must share one USB/IP port".into());
    }
    if super::service::use_service()? {
        return requests.iter().try_for_each(|request| super::service::attach(*request));
    }
    if unsafe { IsUserAnAdmin().as_bool() } {
        return requests.iter().try_for_each(|request| invoke(*request, driver));
    }
    let helper = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .with_file_name("openwave-vdev.exe");
    if !helper.is_file() {
        return Err("The OpenWave virtual device helper is missing".into());
    }
    let target = HSTRING::from(helper.as_os_str());
    let devices: Vec<String> = requests.iter().map(|request| request.device.to_string()).collect();
    let parameters = HSTRING::from(format!("attach {} {}", first.port, devices.join(" ")));
    let mut execute = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(target.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut execute) }
        .map_err(|error| format!("Could not authorize the virtual device: {error}"))?;
    if execute.hProcess.is_invalid() {
        return Err("The virtual device helper did not start".into());
    }
    // Each attach may take up to 10 s, plus time for the user to answer UAC.
    let wait_ms = 30_000 + 10_000 * requests.len() as u32;
    let result = if unsafe { WaitForSingleObject(execute.hProcess, wait_ms) } == WAIT_OBJECT_0 {
        let mut code = 0;
        match unsafe { GetExitCodeProcess(execute.hProcess, &mut code) } {
            Ok(()) if code == 0 => Ok(()),
            Ok(()) => Err(format!(
                "Virtual device helper failed ({code}). Check that the signed USBip client and driver are installed."
            )),
            Err(error) => Err(error.to_string()),
        }
    } else {
        Err("The virtual device helper did not respond".into())
    };
    let _ = unsafe { CloseHandle(execute.hProcess) };
    result
}

pub fn run_helper(request: Attach) -> Result<(), String> {
    invoke(request, &driver_path()?)
}

pub fn run_helper_all(requests: Vec<Attach>) -> Result<(), String> {
    let driver = driver_path()?;
    requests.into_iter().try_for_each(|request| invoke(request, &driver))
}

pub(super) fn invoke(request: Attach, driver: &Path) -> Result<(), String> {
    let child = Command::new(driver)
        .creation_flags(0x0800_0000)
        .current_dir(driver.parent().ok_or("USBip installation folder unavailable")?)
        .args([
            "--tcp-port",
            &request.port.to_string(),
            "attach",
            "--remote",
            "127.0.0.1",
            "--bus-id",
            &format!("1-{}", request.device),
            "--once",
            "--terse",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not run usbip.exe: {error}"))?;
    wait_attach(child, 10_000)
}

fn wait_attach(mut child: Child, timeout_ms: u32) -> Result<(), String> {
    let error = match unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), timeout_ms) } {
        WAIT_OBJECT_0 => {
            let status = child.wait().map_err(|error| error.to_string())?;
            return if status.success() {
                Ok(())
            } else {
                Err(format!("USB/IP attach failed ({status})"))
            };
        }
        WAIT_TIMEOUT => "USB/IP attach timed out".into(),
        _ => std::io::Error::last_os_error().to_string(),
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_wait_handles_exit_failure_and_timeout() {
        let spawn = |program: &str, args: &[&str]| {
            Command::new(
                PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                    .join("System32")
                    .join(program),
            )
            .args(args)
            .creation_flags(0x0800_0000)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
        };
        wait_attach(spawn("cmd.exe", &["/d", "/c", "exit 0"]), 5000).unwrap();
        let error = wait_attach(spawn("cmd.exe", &["/d", "/c", "exit 7"]), 5000).unwrap_err();
        assert!(error.contains("USB/IP attach failed"));
        assert_eq!(wait_attach(spawn("more.com", &[]), 0).unwrap_err(), "USB/IP attach timed out");
    }

    #[test]
    fn accepts_only_local_attach_with_bounded_numeric_arguments() {
        let parse = |args: &[&str]| Attach::parse(args.iter().map(|arg| arg.to_string()));
        assert!(parse(&["attach", "65535", "1"]).is_ok());
        assert!(parse(&["attach", "65536", "1"]).is_err());
        assert!(parse(&["attach", "80", "1"]).is_err());
        assert!(parse(&["attach", "3240", "255"]).is_err());
        assert!(parse(&["attach", "3240", "1", "8.8.8.8"]).is_err());
        assert!(parse(&["attach", "1.1.1.1", "1"]).is_err());
        assert!(parse(&["install", "3240", "1"]).is_err());
    }

    #[test]
    fn batch_attach_parses_several_devices_on_one_port() {
        let parse = |args: &[&str]| Attach::parse_many(args.iter().map(|arg| arg.to_string()));
        let many = parse(&["attach", "3240", "1", "2", "8"]).unwrap();
        assert_eq!(many.iter().map(|a| a.device).collect::<Vec<_>>(), [1, 2, 8]);
        assert!(many.iter().all(|a| a.port == 3240));
        assert_eq!(parse(&["attach", "3240", "5"]).unwrap().len(), 1);
        assert!(parse(&["attach", "3240"]).is_err());
        assert!(parse(&["attach", "3240", "1", "1"]).is_err());
        assert!(parse(&["attach", "3240", "1", "31"]).is_err());
        assert!(parse(&["attach", "80", "1", "2"]).is_err());
        assert!(parse(&["attach", "3240", "1", "8.8.8.8"]).is_err());
        assert!(parse(&["detach", "3240", "1"]).is_err());
    }
}
