//! What a game needs from Windows: the redistributables behind the files its program names, and which
//! of those files aren't on this PC. Only reads.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use windows::core::{w, PCWSTR};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Need {
    /// The redistributable, or the file itself when it belongs to none.
    pub name: String,
    /// Where its maker offers it.
    pub link: Option<String>,
    pub missing: bool,
    pub files: Vec<String>,
}

/// Where Windows looks for what programs share.
pub struct Pc {
    windows: PathBuf,
    programs: PathBuf,
    programs_32: PathBuf,
    path: Vec<PathBuf>,
    /// The 64-bit Visual C++ 2015 or newer that is installed, as (14, 44).
    visual_c: Option<(u32, u32)>,
}

impl Pc {
    pub fn from_windows() -> Option<Pc> {
        let dir = |name| std::env::var_os(name).map(PathBuf::from);
        Some(Pc {
            windows: dir("SystemRoot")?,
            programs: dir("ProgramFiles")?,
            programs_32: dir("ProgramFiles(x86)")?,
            path: std::env::split_paths(&std::env::var_os("PATH")?).collect(),
            visual_c: installed(w!("Major")).zip(installed(w!("Minor"))),
        })
    }

    fn has(&self, dll: &str, wide: bool) -> bool {
        // These names are Windows' own promises, not files.
        if dll.starts_with("api-ms-") || dll.starts_with("ext-ms-") {
            return true;
        }
        let system = self.windows.join(if wide { "System32" } else { "SysWOW64" });
        [&system, &self.windows].into_iter().chain(&self.path).any(|d| d.join(dll).is_file()) || self.has_side_by_side(dll, wide)
    }

    /// Visual C++ 2005 and 2008 live in a folder of their own, one per version.
    fn has_side_by_side(&self, dll: &str, wide: bool) -> bool {
        let Some(version) = VISUAL_C.captures(dll).map(|c| c[1].to_string()).filter(|v| v == "80" || v == "90") else { return false };
        let start = format!("{}_microsoft.vc{version}.", if wide { "amd64" } else { "x86" });
        entries(&self.windows.join("WinSxS")).any(|(name, _)| name.starts_with(&start))
    }

    /// A newer .NET runs what an older one with the same first number did.
    fn has_dotnet(&self, framework: &str, major: u32, minor: u32, wide: bool) -> bool {
        let shared = if wide { &self.programs } else { &self.programs_32 }.join("dotnet/shared").join(framework);
        entries(&shared).any(|(name, _)| version(&name).is_some_and(|(a, b)| a == major && b >= minor))
    }
}

/// A number the 64-bit Visual C++ wrote down when it was installed.
fn installed(name: PCWSTR) -> Option<u32> {
    let (mut number, mut size) = (0u32, 4u32);
    let key = w!(r"SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64");
    // SAFETY: `number` is the four bytes `size` says, and only a four-byte value is accepted.
    unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key, name, RRF_RT_REG_DWORD, None, Some((&raw mut number).cast()), Some(&mut size)) }.ok().ok()?;
    Some(number)
}

/// A folder's names in lower case, and their paths.
fn entries(folder: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| (e.file_name().to_string_lossy().to_lowercase(), e.path()))
}

fn version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split('.').map(|p| p.parse().ok());
    Some((parts.next()??, parts.next()??))
}

static VISUAL_C: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:msvc[pr]|vcruntime|concrt|vcomp|vccorlib|vcamp|atl|mfcm?)(80|90|100|110|120|140)(?:u|_\d|_atomic_wait|_codecvt_ids|_threads)?\.dll$").unwrap());
static DIRECTX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:d3dx(?:9|10|11)_\d\d|d3dx10|d3dcompiler_(?:3\d|4[0-6])|d3dcsx_4\d|xinput1_[1-3]|xaudio2_[0-7]|x3daudio1_\d|xapofx1_\d|xactengine[23]_\d+)\.dll$").unwrap());

/// The redistributable a file comes with, and where to get it.
fn redistributable(dll: &str, wide: bool) -> Option<(String, &'static str)> {
    let bits = if wide { "64-bit" } else { "32-bit" };
    if let Some(c) = VISUAL_C.captures(dll) {
        let list = "https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist";
        let (year, link) = match (&c[1], wide) {
            ("80", _) => ("2005", list),
            ("90", _) => ("2008", list),
            ("100", _) => ("2010", list),
            ("110", _) => ("2012", list),
            ("120", true) => ("2013", "https://aka.ms/highdpimfc2013x64enu"),
            ("120", false) => ("2013", "https://aka.ms/highdpimfc2013x86enu"),
            (_, true) => ("2015–2022", "https://aka.ms/vc14/vc_redist.x64.exe"),
            (_, false) => ("2015–2022", "https://aka.ms/vc14/vc_redist.x86.exe"),
        };
        return Some((format!("Visual C++ {year} ({bits})"), link));
    }
    if DIRECTX.is_match(dll) {
        return Some(("DirectX End-User Runtime".into(), "https://www.microsoft.com/download/details.aspx?id=35"));
    }
    Some(match dll {
        "gameinputredist.dll" => ("Game Input".into(), "https://github.com/microsoftconnect/GameInput/releases"),
        "openal32.dll" => ("OpenAL".into(), "https://www.openal.org/downloads/"),
        "physxloader.dll" | "physxloader64.dll" => ("NVIDIA PhysX".into(), "https://www.nvidia.com/en-us/drivers/physx/physx-9-19-0218-driver/"),
        "mf.dll" | "mfplat.dll" | "mfreadwrite.dll" => ("Media Feature Pack".into(), "https://support.microsoft.com/topic/media-feature-pack-list-for-windows-n-editions-c1c6fffa-d052-8338-7a79-a4bb980a700a"),
        _ => return None,
    })
}

/// What a Windows program says about itself.
#[derive(Debug, Default, PartialEq)]
struct Program {
    wide: bool,
    /// Files it can't start without, in lower case.
    imports: Vec<String>,
    /// The .NET version it was made for ("v4.0.30319"), if it is a .NET program.
    clr: Option<String>,
    /// The Visual C++ it was made with, as (14, 50).
    made_with: (u32, u32),
    /// It has the mark Unreal gives the starter of a game that uses Game Input.
    game_input: bool,
}

impl Program {
    fn read(path: &Path) -> Option<Program> {
        let file = File::open(path).ok()?;
        let bytes = |at: u64, len: usize| {
            let mut b = vec![0; len];
            let got = file.seek_read(&mut b, at).ok()?;
            b.truncate(got);
            Some(b)
        };
        let number = |at: u64, len: usize| bytes(at, len).filter(|b| b.len() == len).map(|b| b.iter().rev().fold(0u64, |n, b| n << 8 | *b as u64));
        let text = |at: u64| bytes(at, 256).map(|b| b.iter().take_while(|c| **c != 0).map(|c| *c as char).collect::<String>());

        let pe = number(0x3c, 4).filter(|_| bytes(0, 2).is_some_and(|b| b == b"MZ"))?;
        if bytes(pe, 4)? != b"PE\0\0" {
            return None;
        }
        let optional = pe + 24;
        let wide = match number(optional, 2)? {
            0x10b => false,
            0x20b => true,
            _ => return None,
        };
        let sections = optional + number(pe + 20, 2)?;
        let sections = (0..number(pe + 6, 2)?).map(|i| {
            let s = sections + i * 40;
            Some((number(s + 12, 4)?, number(s + 8, 4)?.max(number(s + 16, 4)?), number(s + 20, 4)?))
        });
        let sections = sections.collect::<Option<Vec<_>>>()?;
        // Where something is in the file, from where it goes in memory.
        let place = |rva: u64| sections.iter().find(|(start, size, _)| (*start..start + size).contains(&rva)).map(|(start, _, raw)| rva - start + raw);
        let tables = optional + if wide { 112 } else { 96 };
        let table = |i: u64| if i < number(tables - 4, 4)? { number(tables + i * 8, 4).filter(|rva| *rva != 0) } else { None };

        let mut imports = vec![];
        if let Some(start) = table(1).and_then(place) {
            for i in 0..1000 {
                let Some(name) = number(start + i * 20 + 12, 4).filter(|n| *n != 0) else { break };
                imports.extend(place(name).and_then(text).filter(|n| !n.is_empty()).map(|n| n.to_lowercase()));
            }
        }
        let clr = table(14).and_then(place).and_then(|h| number(h + 8, 4)).and_then(place).filter(|m| bytes(*m, 4).is_some_and(|b| b == b"BSJB")).and_then(|m| text(m + 16));
        let made_with = (number(optional + 2, 1)? as u32, number(optional + 3, 1)? as u32);
        let inside = |root: u64, folder: u64, id: u64| {
            let count = number(folder + 12, 2)? + number(folder + 14, 2)?;
            let found = (0..count.min(1000)).map(|i| folder + 16 + i * 8).find(|e| number(*e, 4) == Some(id))?;
            Some(root + (number(found + 4, 4)? & 0x7fff_ffff))
        };
        let game_input = table(2).and_then(place).and_then(|root| inside(root, inside(root, root, 10)?, 206)).is_some();
        Some(Program { wide, imports, clr, made_with, game_input })
    }
}

/// What the game started by `program` needs, with what is missing first. None when that can't be read.
pub fn look(program: &Path, folder: &Path, pc: &Pc) -> Option<Vec<Need>> {
    Program::read(program)?;
    let (mut inside, mut programs, mut folders, mut seen) = (HashSet::new(), VecDeque::from([program.to_path_buf()]), VecDeque::from([folder.to_path_buf()]), 0);
    while let Some(next) = folders.pop_front().filter(|_| seen < 30_000) {
        // shortcut: the nearest 30,000 files, more if a big game's own file is ever called missing
        for (name, path) in entries(&next) {
            seen += 1;
            if path.is_dir() {
                folders.push_back(path);
            } else if name.ends_with("-shipping.exe") {
                programs.push_back(path); // an Unreal game's real program, which a small one starts
            } else if name.ends_with(".dll") {
                inside.insert(name);
            }
        }
    }

    let mut needs: Vec<Need> = vec![];
    let mut note = |name: String, link: Option<String>, missing: bool, file: &str| match needs.iter_mut().find(|n| n.name == name) {
        Some(n) => {
            n.missing |= missing;
            if missing && !n.files.iter().any(|f| f == file) {
                n.files.push(file.into());
            }
        }
        None => needs.push(Need { name, link, missing, files: if missing { vec![file.into()] } else { vec![] } }),
    };
    let mut done = HashSet::new();
    while let Some(path) = programs.pop_front() {
        if !done.insert(path.clone()) {
            continue;
        }
        let (Some(p), Some(dir)) = (Program::read(&path), path.parent()) else { continue };
        for dll in p.imports {
            let beside = [dir, program.parent().unwrap_or(dir)].map(|d| d.join(&dll)).into_iter().find(|f| f.is_file());
            if let Some(own) = beside {
                programs.push_back(own);
                continue;
            }
            // In another of the game's folders: it may tell Windows to look there.
            if inside.contains(&dll) {
                continue;
            }
            let has = pc.has(&dll, p.wide);
            match redistributable(&dll, p.wide) {
                // Part of Windows, except in its N editions.
                Some((name, _)) if has && name == "Media Feature Pack" => {}
                Some((name, link)) => note(name, Some(link.into()), !has, &dll),
                None if !has => note(dll.clone(), None, true, &dll),
                None => {}
            }
        }
        let Some(file) = path.file_name().map(|n| n.to_string_lossy().to_string()).filter(|n| n.to_lowercase().ends_with(".exe")) else { continue };
        if let Some(clr) = p.clr {
            // .NET 4 is part of Windows 10 and 11, and runs older programs that say so.
            let config = std::fs::read_to_string(path.with_file_name(format!("{file}.config"))).unwrap_or_default();
            if clr.starts_with("v2") && !config.contains("version=\"v4") {
                let has = pc.windows.join("Microsoft.NET/Framework/v2.0.50727/mscorwks.dll").is_file();
                note(".NET Framework 3.5".into(), Some("https://learn.microsoft.com/dotnet/framework/install/dotnet-35-windows".into()), !has, &file);
            }
            let xna = b"\0Microsoft.Xna.Framework\0";
            if clr.starts_with("v4") && !inside.contains("microsoft.xna.framework.dll") && std::fs::read(&path).is_ok_and(|b| b.windows(xna.len()).any(|w| w == xna)) {
                let has = pc.windows.join("Microsoft.NET/assembly/GAC_32/Microsoft.Xna.Framework").is_dir();
                note("XNA Framework 4.0".into(), Some("https://www.microsoft.com/download/details.aspx?id=20914".into()), !has, &file);
            }
        }
        // Unreal's small starter checks these itself, and won't start the game without them.
        // shortcut: the first two numbers of the version, all four if a starter ever refuses one WGL accepts
        if path == program && p.wide && path.metadata().is_ok_and(|m| m.len() < 16 << 20) {
            let own = std::fs::read(&path).unwrap_or_default();
            let says = |text: &str| {
                let text: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
                own.windows(text.len()).any(|w| w == text)
            };
            if says(r"\VC\Runtimes\x64") && !inside.contains("msvcp140_2.dll") {
                let (name, link) = redistributable("msvcp140_2.dll", true).expect("a Visual C++ file");
                match pc.visual_c {
                    Some(has) if has < p.made_with => {
                        let (a, b) = p.made_with;
                        note(format!("Visual C++ {a}.{b} or newer (64-bit)"), Some(link.into()), true, &format!("this PC has {}.{}", has.0, has.1));
                    }
                    has => note(name, Some(link.into()), has.is_none(), "msvcp140_2.dll"),
                }
            }
            if p.game_input && says("GameInputRedist.msi") {
                let (name, link) = redistributable("gameinputredist.dll", true).expect("Game Input's file");
                note(name, Some(link.into()), !pc.has("gameinputredist.dll", true), "gameinputredist.dll");
            }
        }
        for (framework, major, minor) in dotnet(&path.with_extension("runtimeconfig.json")) {
            let kind = match framework.as_str() {
                "Microsoft.NETCore.App" => ".NET Runtime",
                "Microsoft.WindowsDesktop.App" => ".NET Desktop Runtime",
                _ => continue,
            };
            let name = format!("{kind} {major}.{minor} ({})", if p.wide { "64-bit" } else { "32-bit" });
            note(name, Some(format!("https://dotnet.microsoft.com/download/dotnet/{major}.{minor}")), !pc.has_dotnet(&framework, major, minor, p.wide), &file);
        }
    }
    needs.sort_by_key(|n| !n.missing);
    Some(needs)
}

/// The .NET parts a program expects on the PC. A game that brings its own names none here.
fn dotnet(config: &Path) -> Vec<(String, u32, u32)> {
    let json: serde_json::Value = std::fs::read_to_string(config).ok().and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok()).unwrap_or_default();
    let options = &json["runtimeOptions"];
    let several = options["frameworks"].as_array().into_iter().flatten();
    several.chain([&options["framework"]]).filter_map(|f| version(f["version"].as_str()?).map(|(a, b)| (f["name"].as_str().unwrap_or_default().to_string(), a, b))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that needs `imports`, laid out like a real one.
    fn exe(wide: bool, imports: &[&str], clr: Option<&str>) -> Vec<u8> {
        const RVA: u32 = 0x1000;
        let mut data = vec![0u8; (imports.len() + 1) * 20];
        for (i, name) in imports.iter().enumerate() {
            let at = RVA + data.len() as u32;
            data[i * 20 + 12..i * 20 + 16].copy_from_slice(&at.to_le_bytes());
            data.extend(name.as_bytes());
            data.push(0);
        }
        let header = RVA + data.len() as u32;
        if let Some(v) = clr {
            data.extend([0; 8]);
            data.extend((header + 12).to_le_bytes());
            data.extend(b"BSJB");
            data.extend([0; 12]);
            data.extend(v.as_bytes());
            data.push(0);
        }
        let tables = if wide { 112 } else { 96 };
        let mut optional = vec![0u8; tables + 128];
        optional[..2].copy_from_slice(&(if wide { 0x20bu16 } else { 0x10b }).to_le_bytes());
        optional[tables - 4] = 16;
        optional[tables + 8..tables + 12].copy_from_slice(&RVA.to_le_bytes());
        if clr.is_some() {
            optional[tables + 112..tables + 116].copy_from_slice(&header.to_le_bytes());
        }
        let mut b = vec![0u8; 0x80];
        b[..2].copy_from_slice(b"MZ");
        b[0x3c] = 0x80;
        b.extend(b"PE\0\0");
        let mut coff = [0u8; 20];
        coff[2] = 1;
        coff[16..18].copy_from_slice(&(optional.len() as u16).to_le_bytes());
        b.extend(coff);
        b.extend(optional);
        let mut section = [0u8; 40];
        section[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        section[12..16].copy_from_slice(&RVA.to_le_bytes());
        section[16..20].copy_from_slice(&(data.len() as u32).to_le_bytes());
        section[20..24].copy_from_slice(&(b.len() as u32 + 40).to_le_bytes());
        b.extend(section);
        b.extend(data);
        b
    }

    struct Rig {
        tmp: tempfile::TempDir,
        pc: Pc,
    }

    impl Rig {
        fn new() -> Rig {
            let tmp = tempfile::tempdir().unwrap();
            let at = |p: &str| tmp.path().join(p);
            let pc = Pc { windows: at("win"), programs: at("pf"), programs_32: at("pf86"), path: vec![at("path")], visual_c: None };
            Rig { tmp, pc }
        }
        fn put(&self, path: &str, bytes: impl AsRef<[u8]>) -> &Self {
            let p = self.tmp.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
            self
        }
        /// Names, with "!" in front of what is missing.
        fn look(&self) -> Vec<String> {
            let game = self.tmp.path().join("game");
            let needs = look(&game.join("game.exe"), &game, &self.pc).unwrap();
            needs.into_iter().map(|n| if n.missing { format!("!{}", n.name) } else { n.name }).collect()
        }
    }

    #[test]
    fn redistributables_are_named_and_the_missing_come_first() {
        let r = Rig::new();
        r.put("game/game.exe", exe(true, &["KERNEL32.dll", "VCRUNTIME140.dll", "MSVCP140.dll", "d3dx9_43.dll", "api-ms-win-crt-heap-l1-1-0.dll", "MFPlat.DLL"], None));
        r.put("win/System32/kernel32.dll", "").put("win/System32/vcruntime140.dll", "").put("win/System32/msvcp140.dll", "").put("win/System32/mfplat.dll", "");
        assert_eq!(r.look(), ["!DirectX End-User Runtime", "Visual C++ 2015–2022 (64-bit)"]);
        r.put("win/System32/d3dx9_43.dll", "");
        assert_eq!(r.look(), ["Visual C++ 2015–2022 (64-bit)", "DirectX End-User Runtime"]);
    }

    #[test]
    fn a_32_bit_game_needs_the_32_bit_one() {
        let r = Rig::new();
        r.put("game/game.exe", exe(false, &["msvcr120.dll"], None)).put("win/System32/msvcr120.dll", "");
        assert_eq!(r.look(), ["!Visual C++ 2013 (32-bit)"]);
        r.put("win/SysWOW64/msvcr120.dll", "");
        assert_eq!(r.look(), ["Visual C++ 2013 (32-bit)"]);
    }

    #[test]
    fn the_games_own_files_are_followed_and_a_lost_one_is_named() {
        let r = Rig::new();
        r.put("game/game.exe", exe(true, &["Engine.dll", "vcruntime140.dll", "plugin.dll"], None));
        r.put("game/vcruntime140.dll", exe(true, &[], None)).put("game/plugins/plugin.dll", "");
        r.put("game/engine.dll", exe(true, &["lost.dll", "game.exe"], None));
        assert_eq!(r.look(), ["!lost.dll"]);
    }

    #[test]
    fn an_unreal_games_real_program_is_looked_at_too() {
        let r = Rig::new();
        r.put("game/game.exe", exe(true, &[], None)).put("game/G/Binaries/Win64/G-Win64-Shipping.exe", exe(true, &["xinput1_3.dll"], None));
        assert_eq!(r.look(), ["!DirectX End-User Runtime"]);
    }

    /// Unreal's small starter, made with Visual C++ 14.50. `asks` is the number it keeps when the game uses Game Input.
    fn starter(asks: u32) -> Vec<u8> {
        let mut b = exe(true, &[], None);
        let optional = 0x80 + 24;
        b[optional + 2..optional + 4].copy_from_slice(&[14, 50]);
        // The program's data: kind 10, with `asks` in it.
        b[optional + 112 + 16..optional + 112 + 20].copy_from_slice(&(0x1000u32 + 20).to_le_bytes());
        for (id, next) in [(10, 0x8000_0018u32), (asks, 0x30)] {
            b.extend([0; 14]);
            b.extend(1u16.to_le_bytes());
            b.extend((id as u32).to_le_bytes());
            b.extend(next.to_le_bytes());
        }
        let size = 20 + 48u32;
        let section = optional + 112 + 128;
        b[section + 8..section + 12].copy_from_slice(&size.to_le_bytes());
        b[section + 16..section + 20].copy_from_slice(&size.to_le_bytes());
        b.extend([r"SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64", "GameInputRedist.msi"].concat().encode_utf16().flat_map(u16::to_le_bytes));
        b
    }

    #[test]
    fn an_unreal_starter_wants_visual_c_as_new_as_itself() {
        let mut r = Rig::new();
        r.put("game/game.exe", starter(201)).put("win/System32/vcruntime140.dll", "");
        r.put("game/G/Binaries/Win64/G-Win64-Shipping.exe", exe(true, &["vcruntime140.dll"], None));
        r.pc.visual_c = Some((14, 44));
        assert_eq!(r.look(), ["!Visual C++ 14.50 or newer (64-bit)", "Visual C++ 2015–2022 (64-bit)"]);
        r.pc.visual_c = None;
        assert_eq!(r.look(), ["!Visual C++ 2015–2022 (64-bit)"]);
        for new_enough in [(14, 50), (14, 52), (15, 0)] {
            r.pc.visual_c = Some(new_enough);
            assert_eq!(r.look(), ["Visual C++ 2015–2022 (64-bit)"]);
        }
        r.pc.visual_c = Some((14, 44));
        r.put("game/G/Binaries/Win64/msvcp140_2.dll", "");
        assert_eq!(r.look(), ["Visual C++ 2015–2022 (64-bit)"], "the game brings its own");
    }

    #[test]
    fn game_input_is_only_needed_by_a_game_that_says_so() {
        let mut r = Rig::new();
        r.pc.visual_c = Some((14, 50));
        r.put("game/game.exe", starter(201));
        assert_eq!(r.look(), ["Visual C++ 2015–2022 (64-bit)"]);
        r.put("game/game.exe", starter(206));
        assert_eq!(r.look(), ["!Game Input", "Visual C++ 2015–2022 (64-bit)"]);
        r.put("win/System32/gameinputredist.dll", "");
        assert_eq!(r.look(), ["Visual C++ 2015–2022 (64-bit)", "Game Input"]);
    }

    #[test]
    fn visual_c_2008_is_found_in_its_own_folder() {
        let r = Rig::new();
        r.put("game/game.exe", exe(false, &["MSVCR90.dll"], None)).put("win/WinSxS/amd64_microsoft.vc90.crt_1/x", "");
        assert_eq!(r.look(), ["!Visual C++ 2008 (32-bit)"]);
        r.put("win/WinSxS/x86_microsoft.vc90.crt_1/x", "");
        assert_eq!(r.look(), ["Visual C++ 2008 (32-bit)"]);
    }

    #[test]
    fn dotnet_games_say_which_one_they_need() {
        let r = Rig::new();
        r.put("win/SysWOW64/mscoree.dll", "").put("game/game.exe", exe(false, &["mscoree.dll"], Some("v2.0.50727")));
        assert_eq!(r.look(), ["!.NET Framework 3.5"]);
        r.put("game/game.exe.config", r#"<supportedRuntime version="v4.0"/>"#);
        assert!(r.look().is_empty());
        let mut xna = exe(false, &["mscoree.dll"], Some("v4.0.30319"));
        xna.extend(b"\0Microsoft.Xna.Framework\0");
        r.put("game/game.exe", xna);
        assert_eq!(r.look(), ["!XNA Framework 4.0"]);
    }

    #[test]
    fn a_newer_dotnet_with_the_same_first_number_will_do() {
        let r = Rig::new();
        r.put("game/game.exe", exe(true, &[], None));
        r.put("game/game.runtimeconfig.json", r#"{"runtimeOptions":{"framework":{"name":"Microsoft.NETCore.App","version":"6.0.0"}}}"#);
        r.put("pf/dotnet/shared/Microsoft.NETCore.App/8.0.1/x", "");
        assert_eq!(r.look(), ["!.NET Runtime 6.0 (64-bit)"]);
        r.put("pf/dotnet/shared/Microsoft.NETCore.App/6.0.36/x", "");
        assert_eq!(r.look(), [".NET Runtime 6.0 (64-bit)"]);
        r.put("game/game.runtimeconfig.json", r#"{"runtimeOptions":{"includedFrameworks":[{"name":"Microsoft.NETCore.App","version":"6.0.0"}]}}"#);
        assert!(r.look().is_empty());
    }

    #[test]
    fn damaged_programs_are_refused_not_trusted() {
        let whole = exe(true, &["a.dll"], Some("v4"));
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("x.exe");
        for len in (0..whole.len()).step_by(5) {
            std::fs::write(&p, &whole[..len]).unwrap();
            let _ = Program::read(&p);
        }
        std::fs::write(&p, vec![0xff; 4096]).unwrap();
        assert_eq!(Program::read(&p), None);
        for i in (0..whole.len()).step_by(3) {
            let mut b = whole.clone();
            b[i] = 0xff;
            std::fs::write(&p, &b).unwrap();
            let _ = Program::read(&p);
        }
    }

    /// `WGL_GAME` is a real game's program and `WGL_FOLDER` its folder. `WGL_VISUAL_C` ("14.44") pretends that one is installed.
    #[test]
    #[ignore]
    fn a_real_game() {
        let at = |n| PathBuf::from(std::env::var(n).unwrap());
        let start = std::time::Instant::now();
        let mut pc = Pc::from_windows().unwrap();
        pc.visual_c = std::env::var("WGL_VISUAL_C").ok().and_then(|v| version(&v)).or(pc.visual_c);
        println!("{:#?} in {:?}", look(&at("WGL_GAME"), &at("WGL_FOLDER"), &pc), start.elapsed());
    }
}
