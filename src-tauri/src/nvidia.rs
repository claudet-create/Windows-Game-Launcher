//! What NVIDIA's driver does for a game: its own frame generation in place of WGL's (DLSS Frame
//! Generation where a game has it, which the player turns on in the game, and Smooth Motion for any
//! other), and the frame limiter. WGL sets these in NVIDIA's settings for one program at a time.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use windows::core::{s, w, Interface};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

/// "Smooth Motion - Enable": NVIDIA doesn't document it. From nvidiaProfileInspector's
/// CustomSettingNames.xml; the driver's NvPresent64.dll reads the same number.
pub const SMOOTH_MOTION: u32 = 0xB0D3_84C0;
/// "Frame Rate Limiter" (NvApiDriverSettings.h): frames per second, 0 for no limit.
pub const FRAME_LIMIT: u32 = 0x1083_5002;
/// The first driver (581.08) with Smooth Motion for the RTX 40 series.
const DRIVER: u32 = 58108;

/// Whether this PC's graphics card and driver have Smooth Motion.
pub fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return false };
        (0..).map_while(|i| factory.EnumAdapters1(i).ok()).any(|a| {
            let name = a.GetDesc1().map(|d| String::from_utf16_lossy(&d.Description)).unwrap_or_default();
            let driver = a.CheckInterfaceSupport(&IDXGIDevice::IID).unwrap_or(0);
            has_smooth_motion(&name, driver)
        })
    })
}

/// `driver` is Windows' version number: NVIDIA's own is its last five digits.
fn has_smooth_motion(card: &str, driver: i64) -> bool {
    let series = card.split("GeForce RTX ").nth(1).and_then(|n| n.get(..4)).and_then(|n| n.parse::<u32>().ok());
    let version = ((driver >> 16 & 0xFFFF) % 10 * 10_000 + (driver & 0xFFFF)) as u32;
    series.is_some_and(|n| n >= 4000) && version >= DRIVER
}

/// Whether Smooth Motion is at work in one of these programs: the driver only loads this part into a
/// program then. Windows doesn't show what is loaded in a program that runs as administrator.
pub fn smooths(pids: &[u32]) -> bool {
    pids.iter().any(|&pid| has_loaded(pid, "nvpresent64.dll"))
}

fn has_loaded(pid: u32, dll: &str) -> bool {
    unsafe {
        // Windows asks to try again when the program is loading something at that moment.
        let Some(snapshot) = (0..3).find_map(|_| CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid).ok()) else { return false };
        let mut e = MODULEENTRY32W { dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32, ..Default::default() };
        let (mut more, mut found) = (Module32FirstW(snapshot, &mut e), false);
        while more.is_ok() && !found {
            let name = String::from_utf16_lossy(&e.szModule);
            found = name.split('\0').next().is_some_and(|n| n.eq_ignore_ascii_case(dll));
            more = Module32NextW(snapshot, &mut e);
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

/// What a look through a game's folder found.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    /// The game has DLSS Frame Generation of its own.
    pub own: bool,
    /// Unreal games start their real program from a small one: these are the real ones.
    pub shipping: Vec<PathBuf>,
    /// It has anti-cheat, which may take changed settings for cheating.
    pub anti_cheat: bool,
}

/// A game's folder, from its folder or its program.
pub fn root(path: &Path) -> &Path {
    let root = if path.is_file() { path.parent().unwrap_or(path) } else { path };
    if !root.ends_with("Binaries/Win64") && !root.ends_with("Binaries/Win32") {
        return root;
    }
    // An Unreal game's program is deep inside it: Binaries is in the project's folder, or in Unreal 3 beside it.
    let above = root.ancestors().nth(2).unwrap_or(root);
    if above.join("Engine").is_dir() { above } else { above.parent().unwrap_or(above) }
}

const ANTI_CHEAT: [&str; 7] = ["easyanticheat", "battleye", "anticheat", "anti-cheat", "_eac_", "_eac.", "start_protected_game"];

/// Looks through a game's folder (`path` may also be its program).
pub fn look(path: &Path) -> Found {
    let (mut found, mut folders, mut seen) = (Found::default(), std::collections::VecDeque::from([root(path).to_path_buf()]), 0);
    while let Some(folder) = folders.pop_front() {
        for e in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            seen += 1;
            if seen > 30_000 {
                return found; // shortcut: the nearest 30,000 files, more if a big game's DLSS is missed
            }
            let name = e.file_name().to_string_lossy().to_lowercase();
            found.anti_cheat |= ANTI_CHEAT.iter().any(|a| name.contains(a));
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push_back(e.path());
            } else if name == "nvngx_dlssg.dll" {
                found.own = true;
            } else if name.ends_with("-shipping.exe") {
                found.shipping.push(e.path());
            }
        }
    }
    found
}

/// Whether NVIDIA's settings can be reached at all, which is all the frame limiter needs.
pub fn present() -> bool {
    static PRESENT: OnceLock<bool> = OnceLock::new();
    *PRESENT.get_or_init(|| Session::open().is_ok())
}

/// A setting WGL changed for a program, and what it was (none: not set).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub program: PathBuf,
    pub setting: u32,
    pub before: Option<u32>,
}

/// Gives each program the `wanted` settings (id and value), and puts back those of WGL's earlier
/// `changes` that aren't wanted any more. Returns the changes that are left. All or nothing: after an
/// error the settings are as they were.
pub fn sync(programs: &[&Path], wanted: &[(u32, u32)], changes: &[Change]) -> Result<Vec<Change>, String> {
    if wanted.is_empty() && changes.is_empty() {
        return Ok(vec![]);
    }
    let s = Session::open()?;
    let left = s.sync(programs, wanted, changes)?;
    s.save()?;
    Ok(left)
}

/// How NVIDIA's settings name a program: `folder/program.exe`.
fn app_name(exe: &Path) -> String {
    let part = |p: Option<&std::ffi::OsStr>| p.unwrap_or_default().to_string_lossy().to_lowercase();
    format!("{}/{}", part(exe.parent().and_then(Path::file_name)), part(exe.file_name()))
}

type Handle = *mut c_void;
type Text = [u16; 2048];

fn text(s: &str) -> Text {
    let mut t = [0; 2048];
    for (to, from) in t[..2047].iter_mut().zip(s.encode_utf16()) {
        *to = from;
    }
    t
}

/// NVAPI's structs start with their size and version.
const fn version<T>() -> u32 {
    std::mem::size_of::<T>() as u32 | 1 << 16
}

#[repr(C)]
struct Profile {
    version: u32,
    name: Text,
    gpus: u32,
    predefined: u32,
    apps: u32,
    settings: u32,
}

#[repr(C)]
struct Application {
    version: u32,
    predefined: u32,
    name: Text,
    friendly: Text,
    launcher: Text,
}

#[repr(C)]
struct Setting {
    version: u32,
    name: Text,
    id: u32,
    kind: u32,
    location: u32,
    is_predefined: u32,
    predefined_valid: u32,
    /// Unions of a number, 4 + 4096 bytes and a text.
    predefined: [u32; 1025],
    current: [u32; 1025],
}

/// `Setting::location` of one set in the program's own profile.
const CURRENT_PROFILE: u32 = 0;
const SETTING_NOT_FOUND: i32 = -160;
const PROFILE_NOT_FOUND: i32 = -163;
const EXECUTABLE_NOT_FOUND: i32 = -166;

/// An NVAPI function by its number (nvapi_interface.h).
fn function(id: u32) -> Result<*const c_void, String> {
    static QUERY: OnceLock<Option<usize>> = OnceLock::new();
    let query = QUERY.get_or_init(|| unsafe {
        let dll = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        GetProcAddress(dll, s!("nvapi_QueryInterface")).map(|f| f as usize)
    });
    let query: extern "C" fn(u32) -> *const c_void = unsafe { std::mem::transmute(query.ok_or("NVIDIA's driver isn't installed")?) };
    let f = query(id);
    if f.is_null() { Err(format!("NVIDIA's driver has no function {id:#x}")) } else { Ok(f) }
}

/// Calls an NVAPI function: `Ok(false)` for the given "not found" answer.
macro_rules! nv {
    ($id:expr, $missing:expr, $($arg:expr => $t:ty),*) => {{
        let id: u32 = $id;
        let f: extern "C" fn($($t),*) -> i32 = unsafe { std::mem::transmute(function(id)?) };
        match f($($arg),*) {
            0 => Ok::<bool, String>(true),
            e if e == $missing => Ok(false),
            e => Err(format!("NVIDIA's settings said no ({id:#x}: {e})")),
        }
    }};
}

// The published functions for one setting refuse the ones NVIDIA doesn't document. These newer ones
// are what nvidiaProfileInspector uses (NvapiDrsWrapper.cs).
const SET_SETTING: u32 = 0x8a2c_f5f5;
const GET_SETTING: u32 = 0xea99_498d;
const DELETE_SETTING: u32 = 0xd20d_29df;

/// NVIDIA's settings, as read when opened. Nothing changes for real until `save`.
struct Session(Handle);

impl Session {
    fn open() -> Result<Session, String> {
        nv!(0x0150_e828, 1,)?; // NvAPI_Initialize
        let mut h: Handle = std::ptr::null_mut();
        nv!(0x0694_d52e, 1, &mut h => *mut Handle)?; // DRS_CreateSession
        let s = Session(h);
        nv!(0x375d_bd6b, 1, s.0 => Handle)?; // DRS_LoadSettings
        Ok(s)
    }

    fn save(&self) -> Result<(), String> {
        nv!(0xfcbc_7e14, 1, self.0 => Handle).map(drop) // DRS_SaveSettings
    }

    /// The profile a program is in, NVIDIA's own or not.
    fn profile_of(&self, exe: &Path) -> Result<Option<Handle>, String> {
        let mut path = text(&exe.to_string_lossy());
        let mut app = Box::new(Application { version: version::<Application>(), predefined: 0, name: text(""), friendly: text(""), launcher: text("") });
        let mut profile: Handle = std::ptr::null_mut();
        // DRS_FindApplicationByName
        let found = nv!(0xeee5_66b2, EXECUTABLE_NOT_FOUND, self.0 => Handle, &mut path => *mut Text, &mut profile => *mut Handle, &mut *app => *mut Application)?;
        Ok(found.then_some(profile))
    }

    /// The profile WGL made for a program NVIDIA didn't know.
    fn own_profile(&self, exe: &Path) -> Result<Option<Handle>, String> {
        let mut name = text(&own_name(exe));
        let mut profile: Handle = std::ptr::null_mut();
        // DRS_FindProfileByName
        let found = nv!(0x7e4a_9a0b, PROFILE_NOT_FOUND, self.0 => Handle, &mut name => *mut Text, &mut profile => *mut Handle)?;
        Ok(found.then_some(profile))
    }

    fn get(&self, exe: &Path, id: u32) -> Result<Option<u32>, String> {
        let Some(profile) = self.profile_of(exe)? else { return Ok(None) };
        let (mut s, mut unused) = (setting(id, 0), 0);
        let found = nv!(GET_SETTING, SETTING_NOT_FOUND, self.0 => Handle, profile => Handle, id => u32, &mut *s => *mut Setting, &mut unused => *mut u32)?;
        // Not one that applies to every program: that stays where it is.
        Ok((found && s.location == CURRENT_PROFILE).then_some(s.current[0]))
    }

    /// `None` takes the setting out of the program's profile.
    fn set(&self, exe: &Path, id: u32, value: Option<u32>) -> Result<(), String> {
        let profile = match (self.profile_of(exe)?, value) {
            (Some(p), _) => p,
            (None, None) => return Ok(()),
            (None, Some(_)) => {
                let mut new = Box::new(Profile { version: version::<Profile>(), name: text(&own_name(exe)), gpus: 1, predefined: 0, apps: 0, settings: 0 });
                let mut p: Handle = std::ptr::null_mut();
                nv!(0xcc17_6068, 1, self.0 => Handle, &mut *new => *mut Profile, &mut p => *mut Handle)?; // DRS_CreateProfile
                let mut app = Box::new(Application { version: version::<Application>(), predefined: 0, name: text(&app_name(exe)), friendly: text(&app_name(exe)), launcher: text("") });
                nv!(0x4347_a9de, 1, self.0 => Handle, p => Handle, &mut *app => *mut Application)?; // DRS_CreateApplication
                p
            }
        };
        match value {
            Some(v) => nv!(SET_SETTING, 1, self.0 => Handle, profile => Handle, &mut *setting(id, v) => *mut Setting, 0 => u32, 0 => u32)?,
            None => nv!(DELETE_SETTING, SETTING_NOT_FOUND, self.0 => Handle, profile => Handle, id => u32)?,
        };
        Ok(())
    }

    fn sync(&self, programs: &[&Path], wanted: &[(u32, u32)], changes: &[Change]) -> Result<Vec<Change>, String> {
        let (mut left, done): (Vec<Change>, Vec<Change>) =
            changes.iter().cloned().partition(|c| programs.contains(&c.program.as_path()) && wanted.iter().any(|(id, _)| *id == c.setting));
        for c in &done {
            self.set(&c.program, c.setting, c.before)?;
        }
        for exe in programs {
            for &(id, value) in wanted {
                let before = self.get(exe, id)?;
                if before == Some(value) {
                    continue;
                }
                self.set(exe, id, Some(value))?;
                if !left.iter().any(|c| c.program == *exe && c.setting == id) {
                    left.push(Change { program: exe.to_path_buf(), setting: id, before });
                }
            }
        }
        for c in done.iter().filter(|c| !left.iter().any(|l| l.program == c.program)) {
            if let Some(p) = self.own_profile(&c.program)? {
                nv!(0x1709_3206, 1, self.0 => Handle, p => Handle)?; // DRS_DeleteProfile
            }
        }
        Ok(left)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = (|| nv!(0xdad9_cff8, 1, self.0 => Handle))(); // DRS_DestroySession
    }
}

fn own_name(exe: &Path) -> String {
    format!("WGL: {}", app_name(exe))
}

fn setting(id: u32, value: u32) -> Box<Setting> {
    let mut s = Box::new(Setting { version: version::<Setting>(), name: text(""), id, kind: 0, location: CURRENT_PROFILE, is_predefined: 0, predefined_valid: 0, predefined: [0; 1025], current: [0; 1025] });
    s.current[0] = value;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_cards_with_a_newer_driver_have_smooth_motion() {
        let driver = |nvidia: i64| (32i64 << 48) | ((10 + nvidia / 10_000) << 16) | (nvidia % 10_000);
        for (card, version, has) in [
            ("NVIDIA GeForce RTX 4070", 61088, true),
            ("NVIDIA GeForce RTX 4060 Laptop GPU", 58108, true),
            ("NVIDIA GeForce RTX 5090\0\0", 61088, true),
            ("NVIDIA GeForce RTX 4070", 57700, false),
            ("NVIDIA GeForce RTX 3080", 61088, false),
            ("NVIDIA GeForce GTX 1660", 61088, false),
            ("AMD Radeon RX 7900 XTX", 61088, false),
            ("Quadro RTX 4000", 61088, false),
        ] {
            assert_eq!(has_smooth_motion(card, driver(version)), has, "{card} {version}");
        }
    }

    #[test]
    fn finds_a_games_own_frame_generation_and_unreals_real_program() {
        let dir = tempfile::tempdir().unwrap();
        let put = |p: &str| {
            let p = dir.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"").unwrap();
            p
        };
        let start = put("Game.exe");
        let real = put("Game/Binaries/Win64/Game-Win64-Shipping.exe");
        assert_eq!(look(dir.path()), Found { shipping: vec![real.clone()], ..Default::default() });
        assert!(!look(&start).own);
        put("Engine/Plugins/DLSS/nvngx_dlssg.dll");
        assert!(look(dir.path()).own && look(&start).own);
        assert!(look(&real).own, "the user added the real program itself");
        assert_eq!(look(&dir.path().join("gone")), Found::default());
    }

    #[test]
    #[ignore = "needs a real game folder in WGL_GAME; only reads it"]
    fn looks_through_a_real_game() {
        let start = std::time::Instant::now();
        let found = look(Path::new(&std::env::var("WGL_GAME").unwrap()));
        println!("{found:?} in {:?}", start.elapsed());
    }

    #[test]
    fn programs_are_named_like_nvidia_does() {
        assert_eq!(app_name(Path::new(r"C:\Games\Some Game\Bin\Play.EXE")), "bin/play.exe");
    }

    #[test]
    fn sees_what_a_program_has_loaded() {
        let me = std::process::id();
        assert!(has_loaded(me, "KERNEL32.dll"));
        assert!(!has_loaded(me, "nvpresent64.dll"), "nothing smooths a test");
        assert!(!smooths(&[]));
    }

    #[test]
    #[ignore = "needs an NVIDIA card; never saves, so nothing changes"]
    fn settings_go_on_and_off_for_one_program() {
        assert!(supported() && present());
        let s = Session::open().unwrap();
        let ours = Path::new(r"C:\Somewhere\WGL Selftest\wgl-selftest.exe");
        let both = [(SMOOTH_MOTION, 1), (FRAME_LIMIT, 60)];
        assert!(s.profile_of(ours).unwrap().is_none());
        let changes = s.sync(&[ours], &both, &[]).unwrap();
        assert_eq!(changes.iter().map(|c| (c.setting, c.before)).collect::<Vec<_>>(), [(SMOOTH_MOTION, None), (FRAME_LIMIT, None)]);
        assert_eq!((s.get(ours, SMOOTH_MOTION).unwrap(), s.get(ours, FRAME_LIMIT).unwrap()), (Some(1), Some(60)));
        assert_eq!(s.sync(&[ours], &both, &changes).unwrap(), changes, "nothing new to do");
        assert!(s.profile_of(Path::new(r"C:\Elsewhere\Other\wgl-selftest.exe")).unwrap().is_none(), "only this program");

        // Another limit keeps what was there before WGL; one of the two can go by itself.
        let changes = s.sync(&[ours], &[(FRAME_LIMIT, 90)], &changes).unwrap();
        assert_eq!(changes, [Change { program: ours.into(), setting: FRAME_LIMIT, before: None }]);
        assert_eq!((s.get(ours, SMOOTH_MOTION).unwrap(), s.get(ours, FRAME_LIMIT).unwrap()), (None, Some(90)));
        assert!(s.sync(&[ours], &[], &changes).unwrap().is_empty());
        assert!(s.profile_of(ours).unwrap().is_none() && s.own_profile(ours).unwrap().is_none());

        // A program NVIDIA has a profile for keeps that profile, and the player's own limit comes back.
        let known = Path::new(r"C:\Games\PDK\pdk.exe");
        s.set(known, FRAME_LIMIT, Some(144)).unwrap();
        let changes = s.sync(&[known], &[(FRAME_LIMIT, 60)], &[]).unwrap();
        assert_eq!((changes[0].before, s.get(known, FRAME_LIMIT).unwrap()), (Some(144), Some(60)));
        s.sync(&[known], &[], &changes).unwrap();
        assert_eq!(s.get(known, FRAME_LIMIT).unwrap(), Some(144));

        assert!(Session::open().unwrap().profile_of(ours).unwrap().is_none(), "nothing was saved");
    }
}
