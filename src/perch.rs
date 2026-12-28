//! Perch, the desktop overlay that can show and move this mixer. It connects by itself over the
//! link in `stream_deck.rs`; this only tells whether it is open, for the settings page.
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

pub fn running() -> bool {
    process_open("perch.exe")
}

fn process_open(name: &str) -> bool {
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        let mut more = Process32FirstW(list, &mut entry).is_ok();
        while more && !found {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            found = String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case(name);
            more = Process32NextW(list, &mut entry).is_ok();
        }
        let _ = CloseHandle(list);
        found
    }
}

#[test]
fn finds_programs_by_name() {
    let me = std::env::current_exe().unwrap();
    assert!(process_open(me.file_name().unwrap().to_str().unwrap()));
    assert!(!process_open("no such program.exe"));
}
