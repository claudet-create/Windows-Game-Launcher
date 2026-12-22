//! Starts a game inside a Windows Job Object, so every process it spawns (launcher stubs,
//! anti-cheat helpers, the game itself) is tracked, and Stop ends them all.
//! The job has no kill-on-close limit: closing WGL never closes the game.
//! A game run as administrator can't be put in a job, so only its first process is followed.

use std::path::Path;

pub use crate::store::LaunchSpec;

/// Quotes one argument so `CommandLineToArgvW` (what games use) reads it back unchanged.
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"')) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn arguments(args: &[String]) -> String {
    args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ")
}

/// The full command line: quoted exe, then each quoted argument.
pub fn command_line(exe: &Path, args: &[String]) -> String {
    format!("{} {}", quote_arg(&exe.to_string_lossy()), arguments(args)).trim_end().to_string()
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_ELEVATION_REQUIRED, HANDLE, WAIT_TIMEOUT};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, QueryInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    use windows::Win32::System::Threading::*;
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct JobProcess {
        /// The job, or the game's first process when it runs as administrator.
        job: HANDLE,
        admin: bool,
    }

    /// What to tell the user when Windows won't start a game.
    pub(super) fn start_error(e: &windows::core::Error) -> String {
        if e.code() == ERROR_ELEVATION_REQUIRED.to_hresult() {
            "This game needs administrator rights. Turn on \"Run as administrator\" on its page, then press Play again.".into()
        } else if e.code() == ERROR_CANCELLED.to_hresult() {
            "The game wasn't started, because Windows wasn't given permission to run it as administrator.".into()
        } else {
            format!("Couldn't start the game: {e}")
        }
    }

    // The handle is only used through thread-safe Win32 calls.
    unsafe impl Send for JobProcess {}
    unsafe impl Sync for JobProcess {}

    impl JobProcess {
        pub fn spawn(spec: &LaunchSpec) -> Result<JobProcess, String> {
            Self::spawn_with_flags(spec, PROCESS_CREATION_FLAGS(0))
        }

        /// Same as `spawn`, without a console window (tests).
        pub fn spawn_hidden(spec: &LaunchSpec) -> Result<JobProcess, String> {
            Self::spawn_with_flags(spec, CREATE_NO_WINDOW)
        }

        fn spawn_with_flags(spec: &LaunchSpec, extra: PROCESS_CREATION_FLAGS) -> Result<JobProcess, String> {
            if !spec.exe.is_file() {
                return Err(format!("{} was not found", spec.exe.display()));
            }
            let exe = wide(&spec.exe.to_string_lossy());
            let cwd = wide(&spec.cwd.to_string_lossy());
            let mut cmdline = wide(&command_line(&spec.exe, &spec.args));
            unsafe {
                let job = CreateJobObjectW(None, PCWSTR::null()).map_err(|e| e.to_string())?;
                let si = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
                let mut pi = PROCESS_INFORMATION::default();
                let created = CreateProcessW(
                    PCWSTR(exe.as_ptr()),
                    Some(PWSTR(cmdline.as_mut_ptr())),
                    None,
                    None,
                    false,
                    CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | extra,
                    None,
                    PCWSTR(cwd.as_ptr()),
                    &si,
                    &mut pi,
                );
                if let Err(e) = created {
                    let _ = CloseHandle(job);
                    return Err(start_error(&e));
                }
                // Into the job before it runs a single instruction, so nothing escapes tracking.
                if let Err(e) = AssignProcessToJobObject(job, pi.hProcess) {
                    let _ = TerminateProcess(pi.hProcess, 1);
                    let _ = CloseHandle(pi.hThread);
                    let _ = CloseHandle(pi.hProcess);
                    let _ = CloseHandle(job);
                    return Err(format!("Couldn't track the game: {e}"));
                }
                ResumeThread(pi.hThread);
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
                Ok(JobProcess { job, admin: false })
            }
        }

        /// Starts the game as administrator. Windows asks the user first, and this waits for the
        /// answer. `hidden` (tests): no question, no window and no extra rights.
        pub fn spawn_admin(spec: &LaunchSpec, hidden: bool) -> Result<JobProcess, String> {
            if !spec.exe.is_file() {
                return Err(format!("{} was not found", spec.exe.display()));
            }
            let (exe, cwd, args) = (wide(&spec.exe.to_string_lossy()), wide(&spec.cwd.to_string_lossy()), wide(&arguments(&spec.args)));
            let verb = wide(if hidden { "open" } else { "runas" });
            let mut info = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
                lpVerb: PCWSTR(verb.as_ptr()),
                lpFile: PCWSTR(exe.as_ptr()),
                lpParameters: PCWSTR(args.as_ptr()),
                lpDirectory: PCWSTR(cwd.as_ptr()),
                nShow: if hidden { SW_HIDE.0 } else { SW_SHOWNORMAL.0 },
                ..Default::default()
            };
            unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
                let started = ShellExecuteExW(&mut info);
                if com.is_ok() {
                    CoUninitialize();
                }
                started.map_err(|e| start_error(&e))?;
            }
            if info.hProcess.is_invalid() {
                return Err("The game was started, but WGL can't follow it".into());
            }
            Ok(JobProcess { job: info.hProcess, admin: true })
        }

        /// Follows a process with only the rights WGL gets to one that runs as administrator.
        #[cfg(test)]
        pub fn follow(pid: u32) -> JobProcess {
            let job = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.unwrap();
            JobProcess { job, admin: true }
        }

        /// How many processes in the job are still alive.
        pub fn active_processes(&self) -> u32 {
            if self.admin {
                return (unsafe { WaitForSingleObject(self.job, 0) } == WAIT_TIMEOUT) as u32;
            }
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            let ok = unsafe {
                QueryInformationJobObject(
                    Some(self.job),
                    JobObjectBasicAccountingInformation,
                    &mut info as *mut _ as *mut std::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    None,
                )
            };
            if ok.is_ok() { info.ActiveProcesses } else { 0 }
        }

        /// The ids of the processes in the job (empty if Windows won't say).
        pub fn process_ids(&self) -> Vec<u32> {
            if self.admin {
                // shortcut: not the programs it starts, until it closes; follow parent ids if launchers that stay open need it
                return if self.active_processes() > 0 { vec![unsafe { GetProcessId(self.job) }] } else { Vec::new() };
            }
            #[repr(C)]
            struct List {
                assigned: u32,
                in_list: u32,
                ids: [usize; 256],
            }
            let mut list = List { assigned: 0, in_list: 0, ids: [0; 256] };
            let ok = unsafe {
                QueryInformationJobObject(
                    Some(self.job),
                    JobObjectBasicProcessIdList,
                    &mut list as *mut _ as *mut std::ffi::c_void,
                    std::mem::size_of::<List>() as u32,
                    None,
                )
            };
            if ok.is_err() {
                return Vec::new();
            }
            list.ids[..(list.in_list as usize).min(256)].iter().map(|&id| id as u32).collect()
        }

        /// Ends every process in the job. False if Windows won't let WGL, as with a game that runs as
        /// administrator.
        pub fn terminate(&self) -> bool {
            unsafe { if self.admin { TerminateProcess(self.job, 1) } else { TerminateJobObject(self.job, 1) } }.is_ok()
        }
    }

    /// Runs `f` with a handle to a process, if Windows gives one.
    fn with_process<T>(pid: u32, rights: PROCESS_ACCESS_RIGHTS, f: impl FnOnce(HANDLE) -> windows::core::Result<T>) -> Option<T> {
        unsafe {
            let h = OpenProcess(rights, false, pid).ok()?;
            let out = f(h).ok();
            let _ = CloseHandle(h);
            out
        }
    }

    /// The programs running now. Remembers paths, so only new processes are asked for theirs.
    #[derive(Default)]
    pub struct Processes(std::collections::HashMap<(u32, [u16; 260]), String>);

    impl Processes {
        /// Every process Windows lets us see: its id and its program's full path.
        pub fn look(&mut self) -> Vec<(u32, String)> {
            let mut now = std::collections::HashMap::new();
            unsafe {
                let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return Vec::new() };
                let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
                let mut more = Process32FirstW(snapshot, &mut e);
                while more.is_ok() {
                    // The name too, because Windows uses an id again once its process has gone.
                    let id = (e.th32ProcessID, e.szExeFile);
                    let path = self.0.remove(&id).unwrap_or_else(|| path_of(id.0).unwrap_or_default());
                    now.insert(id, path);
                    e.szExeFile = [0; 260];
                    more = Process32NextW(snapshot, &mut e);
                }
                let _ = CloseHandle(snapshot);
            }
            self.0 = now;
            self.0.iter().filter(|(_, path)| !path.is_empty()).map(|((pid, _), path)| (*pid, path.clone())).collect()
        }
    }

    fn path_of(pid: u32) -> Option<String> {
        with_process(pid, PROCESS_QUERY_LIMITED_INFORMATION, |h| unsafe {
            let (mut buf, mut len) = ([0u16; 1024], 1024);
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)?;
            Ok(String::from_utf16_lossy(&buf[..len as usize]))
        })
    }

    /// Ends a process WGL didn't start. False if Windows won't allow it.
    pub fn end(pid: u32) -> bool {
        with_process(pid, PROCESS_TERMINATE, |h| unsafe { TerminateProcess(h, 1) }).is_some()
    }

    /// Puts a process in Windows' efficiency mode, or lets Windows decide again.
    pub fn go_easy(pid: u32, on: bool) {
        let mask = if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 };
        let state = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: mask, StateMask: mask };
        with_process(pid, PROCESS_SET_INFORMATION, |h| unsafe {
            SetProcessInformation(h, ProcessPowerThrottling, &state as *const _ as *const _, std::mem::size_of_val(&state) as u32)
        });
    }

    #[cfg(test)]
    pub fn is_easy(pid: u32) -> Option<bool> {
        with_process(pid, PROCESS_QUERY_INFORMATION, |h| unsafe {
            let mut state = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ..Default::default() };
            GetProcessInformation(h, ProcessPowerThrottling, &mut state as *mut _ as *mut _, std::mem::size_of_val(&state) as u32)?;
            Ok(state.StateMask != 0)
        })
    }

    impl Drop for JobProcess {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.job);
            }
        }
    }
}

#[cfg(windows)]
pub use imp::{end, go_easy, JobProcess, Processes};
#[cfg(all(test, windows))]
pub use imp::is_easy;

#[cfg(not(windows))]
pub struct JobProcess;

#[cfg(not(windows))]
impl JobProcess {
    pub fn spawn(_spec: &LaunchSpec) -> Result<JobProcess, String> {
        Err("launching is only supported on Windows".into())
    }
    pub fn active_processes(&self) -> u32 {
        0
    }
    pub fn process_ids(&self) -> Vec<u32> {
        Vec::new()
    }
    pub fn terminate(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    #[test]
    fn quote_arg_follows_windows_rules() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg(r#"Ed "The" Gamer"#), r#""Ed \"The\" Gamer""#);
        assert_eq!(quote_arg(r"C:\Games [x]\"), r#""C:\Games [x]\\""#);
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_arg(r"no\space\needed"), r"no\space\needed");
    }

    #[test]
    fn command_line_quotes_exe_and_args() {
        assert_eq!(
            command_line(Path::new(r"C:\A B\g.exe"), &["-x".to_string(), "y z".to_string()]),
            r#""C:\A B\g.exe" -x "y z""#
        );
    }

    #[cfg(windows)]
    fn cmd(args: &[&str]) -> LaunchSpec {
        LaunchSpec {
            exe: PathBuf::from(std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into())),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: std::env::temp_dir(),
        }
    }

    #[cfg(windows)]
    fn wait_until(mut f: impl FnMut() -> bool, max: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < max {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        f()
    }

    #[cfg(windows)]
    #[test]
    fn a_child_keeps_the_game_running_after_the_stub_exits_and_stop_ends_it() {
        // cmd starts ping and exits at once, like a launcher stub.
        let p = JobProcess::spawn_hidden(&cmd(&["/c", "start", "/b", "ping", "-n", "6", "127.0.0.1"])).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        assert!(p.active_processes() >= 1, "child not tracked");
        p.terminate();
        assert!(wait_until(|| p.active_processes() == 0, Duration::from_secs(2)), "stop left processes running");
    }

    #[cfg(windows)]
    #[test]
    fn process_ids_lists_the_running_job() {
        let p = JobProcess::spawn_hidden(&cmd(&["/c", "ping", "-n", "6", "127.0.0.1"])).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!p.process_ids().is_empty(), "no ids for a running job");
        p.terminate();
        assert!(wait_until(|| p.process_ids().is_empty(), Duration::from_secs(2)), "ids left after stop");
    }

    #[cfg(windows)]
    #[test]
    fn a_process_that_exits_leaves_no_active_processes() {
        let p = JobProcess::spawn_hidden(&cmd(&["/c", "exit", "0"])).unwrap();
        assert!(wait_until(|| p.active_processes() == 0, Duration::from_secs(3)));
    }

    #[cfg(windows)]
    #[test]
    fn a_game_started_through_windows_is_followed_until_it_ends() {
        let p = JobProcess::spawn_admin(&cmd(&["/c", "ping", "-n", "8", "127.0.0.1"]), true).unwrap();
        assert_eq!((p.active_processes(), p.process_ids().len()), (1, 1));
        assert!(p.terminate());
        assert!(wait_until(|| p.active_processes() == 0 && p.process_ids().is_empty(), Duration::from_secs(2)));
    }

    #[cfg(windows)]
    #[test]
    fn says_what_to_do_when_a_game_needs_administrator_rights() {
        use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_ELEVATION_REQUIRED, ERROR_FILE_NOT_FOUND};
        assert!(imp::start_error(&ERROR_ELEVATION_REQUIRED.into()).contains("Run as administrator"));
        assert!(imp::start_error(&ERROR_CANCELLED.into()).contains("permission"));
        assert!(imp::start_error(&ERROR_FILE_NOT_FOUND.into()).starts_with("Couldn't start the game"));
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_exe_is_an_error() {
        let spec = LaunchSpec { exe: PathBuf::from(r"C:\definitely\missing\game.exe"), args: vec![], cwd: std::env::temp_dir() };
        assert!(JobProcess::spawn(&spec).is_err());
        assert!(JobProcess::spawn_admin(&spec, true).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn finds_eases_and_ends_a_program_someone_else_started() {
        let p = JobProcess::spawn_hidden(&cmd(&["/c", "ping", "-n", "8", "127.0.0.1"])).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let mut seen = Processes::default();
        for _ in 0..2 {
            let all = seen.look();
            let path = p.process_ids().iter().find_map(|pid| all.iter().find(|(id, path)| id == pid && path.to_lowercase().ends_with(r"\cmd.exe"))).cloned();
            assert!(path.is_some(), "the running cmd.exe isn't listed");
        }
        let pid = p.process_ids()[0];
        go_easy(pid, true);
        assert_eq!(is_easy(pid), Some(true));
        go_easy(pid, false);
        assert_eq!(is_easy(pid), Some(false));
        assert!(p.process_ids().into_iter().all(end));
        assert!(wait_until(|| p.active_processes() == 0, Duration::from_secs(2)));
        assert!(!end(0), "a process Windows protects");
    }
}
