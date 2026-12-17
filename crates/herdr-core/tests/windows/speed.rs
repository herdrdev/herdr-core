use super::*;
use std::mem::{size_of, zeroed};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::*;

/// Whether Windows may slow `pid` down: its power throttling is not switched
/// off. None where this Windows cannot say (Windows Server 2022 can't).
fn throttled(pid: u32) -> Option<bool> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        assert!(!process.is_null(), "open {pid}: {}", std::io::Error::last_os_error());
        let mut state: PROCESS_POWER_THROTTLING_STATE = zeroed();
        state.Version = PROCESS_POWER_THROTTLING_CURRENT_VERSION;
        let size = size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32;
        let read = GetProcessInformation(process, ProcessPowerThrottling, (&raw mut state).cast(), size);
        let error = std::io::Error::last_os_error();
        CloseHandle(process);
        if read == 0 && error.raw_os_error() == Some(87) {
            return None;
        }
        assert_ne!(read, 0, "read {pid}: {error}");
        let off = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
        Some(state.ControlMask & off == 0 || state.StateMask & off != 0)
    }
}

#[test]
fn nothing_hc_runs_is_power_throttled() {
    if throttled(std::process::id()).is_none() {
        eprintln!("this Windows cannot report power throttling: nothing to check");
        return;
    }
    let s = Session::new();
    let pid_file = s.root.join("pid.txt");
    let child =
        s.file("child.ps1", &format!("$PID | Out-File -Encoding ascii '{}'; Start-Sleep 60", pid_file.display()));
    let t = s.bg(&["cmd", "/c", &format!("powershell -NoProfile -File {child}")]);
    wait_until("grandchild started", || std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty()));
    let status = s.json(&["server", "status"]);
    let holder = status["holder"]["pid"].as_u64().unwrap();
    let hosts = Command::new("powershell")
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "(Get-CimInstance Win32_Process -Filter \"ParentProcessId={holder}\" | Where-Object {{ $_.Name -in 'conhost.exe','OpenConsole.exe' }}).ProcessId"
        ))
        .output()
        .unwrap();
    let hosts: Vec<u64> =
        String::from_utf8_lossy(&hosts.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect();
    assert!(!hosts.is_empty(), "the holder starts a console host for the terminal");
    let mut all = vec![
        ("core", status["pid"].as_u64().unwrap()),
        ("holder", holder),
        ("program", s.json(&["get", &t])["pid"].as_u64().unwrap()),
        ("what the program started", std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap()),
    ];
    all.extend(hosts.iter().map(|&h| ("console host", h)));
    let start = Instant::now();
    loop {
        let left: Vec<_> = all.iter().filter(|&&(_, pid)| throttled(pid as u32) != Some(false)).collect();
        if left.is_empty() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "still power throttled: {left:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}
