//! Changes a game's own settings files for a cleaner picture, more frames or more detail, and puts them back.
//! Only settings files, only when the player asks, and never in a game with anti-cheat.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::display::Resolution;

enum To {
    Set(&'static str),
    /// Only ever lowers a number, so what the player already turned down stays down.
    AtMost(f64),
    AtLeast(f64),
    /// To the last of these names, from one of the others. A name that isn't here stays: it may be better.
    Up(&'static [&'static str]),
}
use To::{AtLeast, AtMost, Set, Up};

#[derive(Clone, Copy, PartialEq)]
enum Group {
    Clean,
    Fast,
    High,
}

/// `section` "*Engine" is every section that ends in Engine, except the editor's.
struct Tweak {
    section: &'static str,
    key: &'static str,
    to: To,
    group: Group,
}

const fn clean(section: &'static str, key: &'static str, to: To) -> Tweak {
    Tweak { section, key, to, group: Group::Clean }
}

const fn fast(section: &'static str, key: &'static str, to: To) -> Tweak {
    Tweak { section, key, to, group: Group::Fast }
}

const fn high(section: &'static str, key: &'static str, to: To) -> Tweak {
    Tweak { section, key, to, group: Group::High }
}

/// Unreal Engine 4 and 5, Engine.ini: console variables, which the engine reads from any game's file.
const UNREAL: &[Tweak] = &[
    clean("SystemSettings", "r.MotionBlurQuality", Set("0")),
    clean("SystemSettings", "r.SceneColorFringeQuality", Set("0")),
    clean("SystemSettings", "r.FilmGrain", Set("0")),
    clean("SystemSettings", "r.LensFlareQuality", Set("0")),
    clean("SystemSettings", "r.DepthOfFieldQuality", Set("0")),
    high("SystemSettings", "r.MaxAnisotropy", Set("16")),
    high("SystemSettings", "r.Shadow.MaxCSMResolution", Set("4096")),
];

/// Unreal Engine 4 and 5, GameUserSettings.ini: the quality levels (0 low to 3 epic) of the game's menu.
const UNREAL_LEVELS: &[Tweak] = &[
    fast("ScalabilityGroups", "sg.ShadowQuality", AtMost(1.0)),
    fast("ScalabilityGroups", "sg.GlobalIlluminationQuality", AtMost(1.0)),
    fast("ScalabilityGroups", "sg.ReflectionQuality", AtMost(1.0)),
    fast("ScalabilityGroups", "sg.EffectsQuality", AtMost(1.0)),
    fast("ScalabilityGroups", "sg.PostProcessQuality", AtMost(2.0)),
    fast("ScalabilityGroups", "sg.FoliageQuality", AtMost(2.0)),
    high("ScalabilityGroups", "sg.ViewDistanceQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.AntiAliasingQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.ShadowQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.GlobalIlluminationQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.ReflectionQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.PostProcessQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.TextureQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.EffectsQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.FoliageQuality", AtLeast(3.0)),
    high("ScalabilityGroups", "sg.ShadingQuality", AtLeast(3.0)),
];

const UNREAL_3: &[Tweak] = &[
    clean("SystemSettings", "MotionBlur", Set("False")),
    clean("SystemSettings", "MotionBlurPause", Set("False")),
    clean("SystemSettings", "MotionBlurSkinning", AtMost(0.0)),
    clean("SystemSettings", "DepthOfField", Set("False")),
    clean("SystemSettings", "LensFlares", Set("False")),
    clean("SystemSettings", "AllowRadialBlur", Set("False")),
    fast("SystemSettings", "bAllowLightShafts", Set("False")),
    fast("SystemSettings", "AmbientOcclusion", Set("False")),
    fast("SystemSettings", "DetailMode", AtMost(1.0)),
    fast("SystemSettings", "MaxShadowResolution", AtMost(1024.0)),
    fast("SystemSettings", "MaxWholeSceneDominantShadowResolution", AtMost(1024.0)),
    fast("SystemSettings", "ShadowFilterQualityBias", AtMost(0.0)),
    fast("SystemSettings", "ShadowTexelsPerPixel", AtMost(2.0)),
    high("SystemSettings", "bAllowLightShafts", Set("True")),
    high("SystemSettings", "AmbientOcclusion", Set("True")),
    high("SystemSettings", "DynamicShadows", Set("True")),
    high("SystemSettings", "bAllowHighQualityMaterials", Set("True")),
    high("SystemSettings", "DetailMode", AtLeast(2.0)),
    high("SystemSettings", "MaxAnisotropy", AtLeast(16.0)),
    high("SystemSettings", "SkeletalMeshLODBias", AtMost(0.0)),
    high("SystemSettings", "ParticleLODBias", AtMost(0.0)),
    high("SystemSettings", "MaxDrawDistanceScale", AtLeast(2.0)),
    high("SystemSettings", "DecalCullDistanceScale", AtLeast(2.0)),
    high("SystemSettings", "MaxShadowResolution", AtLeast(4096.0)),
    high("SystemSettings", "MaxWholeSceneDominantShadowResolution", AtLeast(4096.0)),
    high("SystemSettings", "ShadowFilterQualityBias", AtLeast(1.0)),
    high("SystemSettings", "ShadowTexelsPerPixel", AtLeast(4.0)),
];

const UNREAL_3_ENGINE: &[Tweak] = &[
    // These games stop at 62 frames a second by themselves.
    fast("*Engine", "MaxSmoothedFrameRate", AtLeast(120.0)),
    // Megabytes for textures. More could run a 32-bit game out of memory.
    high("TextureStreaming", "PoolSize", AtLeast(512.0)),
];

/// The levels Resident Evil Requiem is known to take. Other games have some of their own.
const TO_HIGH: To = Up(&["Low", "Middle", "Normal", "Standard", "High"]);

/// Capcom's RE Engine, config.ini. Ray tracing and texture levels aren't here: their names aren't known.
const RE_ENGINE: &[Tweak] = &[
    clean("GameOption", "MotionBlurEnable", Set("False")),
    clean("GameOption", "FilmGrainEnable", Set("False")),
    clean("GameOption", "DepthOfFieldEnable", Set("False")),
    clean("GameOption", "LensDistortionSetting", Set("OFF")),
    fast("GameOption", "StrandsEnable", Set("False")),
    fast("GameOption", "SSREnable", Set("False")),
    fast("GameOption", "ContactShadowEnable", Set("False")),
    fast("GameOption", "ParticleLightingEnable", Set("False")),
    high("GameOption", "StrandsEnable", Set("True")),
    high("GameOption", "SSREnable", Set("True")),
    high("GameOption", "ContactShadowEnable", Set("True")),
    high("GameOption", "ParticleLightingEnable", Set("True")),
    high("GameOption", "DynamicShadowEnable", Set("True")),
    high("GameOption", "TextureSamplerQuality", Up(&["Bilinear", "Trilinear", "Anisotropic2", "Anisotropic4", "Anisotropic8", "Anisotropic16"])),
    high("GameOption", "MeshQuality", Up(&["LOWEST", "LOW", "STANDARD", "HIGH"])),
    high("GameOption", "TransparentBufferQuality", Up(&["LOWEST", "LOW", "STANDARD", "HIGH"])),
    high("GameOption", "ShadowQuality", TO_HIGH),
    high("GameOption", "AOQuality", TO_HIGH),
    high("GameOption", "SSSQuality", TO_HIGH),
    high("GameOption", "EffectQuality", TO_HIGH),
];

/// How a game's settings name its window.
struct WindowKeys {
    section: &'static str,
    width: &'static [&'static str],
    height: &'static [&'static str],
    mode: &'static [&'static str],
    windowed: &'static str,
}

const UNREAL_WINDOW: WindowKeys = WindowKeys {
    section: "*GameUserSettings",
    width: &["ResolutionSizeX", "LastUserConfirmedResolutionSizeX"],
    height: &["ResolutionSizeY", "LastUserConfirmedResolutionSizeY"],
    mode: &["FullscreenMode", "LastConfirmedFullscreenMode"],
    windowed: "2",
};

const UNREAL_3_WINDOW: WindowKeys = WindowKeys { section: "SystemSettings", width: &["ResX"], height: &["ResY"], mode: &["Fullscreen"], windowed: "False" };

struct Target {
    file: PathBuf,
    tweaks: &'static [Tweak],
    /// Whether settings that aren't in the file are added; otherwise only what is there is changed.
    add: bool,
}

/// Where a game keeps its settings.
pub struct Found {
    pub folder: PathBuf,
    /// The files there that one the player downloaded may replace.
    pub names: Vec<String>,
    targets: Vec<Target>,
    window: Option<(PathBuf, &'static WindowKeys)>,
}

impl Found {
    /// Whether WGL can set the size of the game's window.
    pub fn sizes(&self) -> bool {
        self.window.as_ref().is_some_and(|(file, keys)| Ini::read(file).is_ok_and(|ini| ini.window(keys).is_some()))
    }
}

pub enum Look {
    Ready(Found),
    AntiCheat,
    /// The game makes its settings file when it first runs.
    StartFirst,
    Unknown,
}

/// The player's folders.
pub struct Dirs {
    pub documents: PathBuf,
    pub local_app_data: PathBuf,
}

impl Dirs {
    pub fn from_windows() -> Option<Dirs> {
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{FOLDERID_Documents, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
        let documents = unsafe {
            let p = SHGetKnownFolderPath(&FOLDERID_Documents, KF_FLAG_DEFAULT, None).ok()?;
            let text = p.to_string();
            CoTaskMemFree(Some(p.0 as _));
            text.ok()?.into()
        };
        Some(Dirs { documents, local_app_data: std::env::var_os("LOCALAPPDATA")?.into() })
    }
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect()
}

fn name_of(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn ends_with(name: &str, end: &str) -> bool {
    name.to_ascii_lowercase().ends_with(&end.to_ascii_lowercase())
}

/// Finds the settings of the game at `path` (its folder, or its program).
pub fn look(path: &Path, dirs: &Dirs) -> Look {
    let game = crate::nvidia::look(path);
    if game.anti_cheat {
        return Look::AntiCheat;
    }
    let root = crate::nvidia::root(path);
    if root.join("re_chunk_000.pak").is_file() {
        let file = root.join("config.ini");
        return match file.is_file() {
            true => Look::Ready(Found { folder: root.into(), names: vec!["config.ini".into()], targets: vec![Target { file, tweaks: RE_ENGINE, add: false }], window: None }),
            false => Look::StartFirst,
        };
    }
    // Unreal 4 and 5: Project/Binaries/Win64/Name-Shipping.exe keeps its settings under the project's name.
    // When the path is that program itself, no other will do.
    let programs = if game.shipping.iter().any(|s| s == path) { vec![path.to_path_buf()] } else { game.shipping };
    let projects: Vec<String> = programs.iter().filter_map(|exe| exe.ancestors().nth(3)).map(name_of).filter(|n| n != "Engine").collect();
    if !projects.is_empty() {
        let config = |project: &String| dirs.local_app_data.join(project).join("Saved").join("Config");
        let newest = |p: &PathBuf| p.metadata().and_then(|m| m.modified()).ok();
        let folder = projects.iter().flat_map(|p| entries(&config(p))).filter(|p| name_of(p).starts_with("Win") && p.is_dir()).max_by_key(newest);
        let Some(folder) = folder else { return Look::StartFirst };
        return Look::Ready(Found {
            names: ["Engine.ini", "GameUserSettings.ini", "Scalability.ini", "Game.ini", "Input.ini"].map(String::from).to_vec(),
            targets: vec![Target { file: folder.join("Engine.ini"), tweaks: UNREAL, add: true }, Target { file: folder.join("GameUserSettings.ini"), tweaks: UNREAL_LEVELS, add: false }],
            window: Some((folder.join("GameUserSettings.ini"), &UNREAL_WINDOW)),
            folder,
        });
    }
    // Unreal 3: NameGame/Config here has the defaults; the player's own are in Documents/My Games/<title>.
    let Some(project) = entries(root).into_iter().find(|p| entries(&p.join("Config")).iter().any(|f| name_of(f).eq_ignore_ascii_case("DefaultEngine.ini"))) else { return Look::Unknown };
    let own = |config: &Path| -> Vec<PathBuf> {
        let ini = |n: &str| ends_with(n, ".ini") && !n.to_ascii_lowercase().starts_with("default");
        entries(config).into_iter().filter(|f| ini(&name_of(f))).collect()
    };
    let mut places: Vec<PathBuf> = entries(&dirs.documents.join("My Games")).into_iter().map(|t| t.join(name_of(&project)).join("Config")).filter(|c| !own(c).is_empty()).collect();
    if places.len() > 1 {
        // Several games share a project name (UDKGame): only the one titled like the game's folder will do.
        places.retain(|c| c.ancestors().nth(2).is_some_and(|t| name_of(t).eq_ignore_ascii_case(&name_of(root))));
    }
    let folder = places.pop().unwrap_or_else(|| project.join("Config"));
    let files = own(&folder);
    let target = |end, tweaks| files.iter().find(|f| ends_with(&name_of(f), end)).map(|f| Target { file: f.clone(), tweaks, add: false });
    let targets: Vec<Target> = [target("SystemSettings.ini", UNREAL_3), target("Engine.ini", UNREAL_3_ENGINE)].into_iter().flatten().collect();
    if targets.is_empty() {
        return Look::StartFirst;
    }
    // This happens without a press of its own, so never in the game's own folder.
    let window = files.iter().find(|f| ends_with(&name_of(f), "SystemSettings.ini") && !f.starts_with(root)).map(|f| (f.clone(), &UNREAL_3_WINDOW));
    Look::Ready(Found { folder, names: files.iter().map(|f| name_of(f)).collect(), targets, window })
}

/// A setting WGL changed, and what it was (none: it wasn't there).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Edit {
    pub file: PathBuf,
    pub section: String,
    pub key: String,
    pub before: Option<String>,
    pub after: String,
}

/// A whole file the player replaced, and where the original is kept (none: there was no such file).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Swap {
    pub file: PathBuf,
    pub original: Option<PathBuf>,
}

/// What WGL did to a game's settings, so it can be undone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// "clean", "fast", "high", "clean_high", "file" or (kept apart from those) "window".
    pub choice: String,
    pub edits: Vec<Edit>,
    pub swap: Option<Swap>,
}

pub enum Want<'a> {
    Clean,
    Fast,
    High,
    CleanHigh,
    File(&'a Path),
}

/// Does it. `save` keeps the record, before anything is changed. If a file can't be written,
/// everything is put back.
pub fn optimize(found: &Found, want: Want, originals: &Path, save: impl Fn(Option<&Record>) -> Result<(), String>) -> Result<Record, String> {
    let (mut edits, mut swap, mut writes) = (vec![], None, vec![]);
    let choice = match want {
        Want::File(from) => {
            let wanted = name_of(from);
            let name = found.names.iter().find(|n| n.eq_ignore_ascii_case(&wanted)).ok_or_else(|| format!("This game has no {wanted}. It can take: {}", found.names.join(", ")))?;
            let size = from.metadata().map_err(|e| e.to_string())?.len();
            if size > 4 << 20 {
                return Err("That file is too big to be a settings file".into());
            }
            let bytes = std::fs::read(from).map_err(|e| e.to_string())?;
            if bytes.contains(&0) && !bytes.starts_with(&[0xFF, 0xFE]) {
                return Err("That isn't a settings file".into());
            }
            let file = found.folder.join(name);
            swap = Some(Swap { original: keep(&file, originals)?, file: file.clone() });
            writes.push((file, bytes));
            "file"
        }
        _ => {
            let (choice, groups): (_, &[Group]) = match want {
                Want::Fast => ("fast", &[Group::Clean, Group::Fast]),
                Want::High => ("high", &[Group::High]),
                Want::CleanHigh => ("clean_high", &[Group::Clean, Group::High]),
                _ => ("clean", &[Group::Clean]),
            };
            for t in &found.targets {
                let mut ini = Ini::read(&t.file)?;
                let new = ini.edits(t, groups);
                if new.is_empty() {
                    continue;
                }
                keep(&t.file, originals)?;
                new.iter().for_each(|e| ini.put(&e.section, &e.key, Some(&e.after)));
                writes.push((t.file.clone(), ini.bytes()));
                edits.extend(new);
            }
            if edits.is_empty() {
                return Err("This game's settings are already like that".into());
            }
            choice
        }
    };
    let record = Record { choice: choice.into(), edits, swap };
    save(Some(&record))?;
    for (file, bytes) in writes {
        if let Err(e) = write(&file, &bytes) {
            undo(&record)?;
            save(None)?;
            return Err(e);
        }
    }
    Ok(record)
}

/// Before a game starts: gives it a window of size `to` on this `screen`, for upscaling to fill, or
/// (`None`) puts back what an earlier call changed. A smaller window the player chose stays.
pub fn set_window(found: Option<&Found>, want: Option<(Resolution, Resolution)>, before: Option<&Record>, originals: &Path, save: impl Fn(Option<&Record>) -> Result<(), String>) -> Result<(), String> {
    let put_back = || match before {
        Some(r) => undo(r).and_then(|_| save(None)),
        None => Ok(()),
    };
    let (Some((to, screen)), Some((file, keys))) = (want, found.and_then(|f| f.window.as_ref())) else { return put_back() };
    let Some(now) = Ini::read(file)?.window(keys) else { return put_back() };
    let ours = before.is_some_and(|r| r.edits.iter().all(|e| match e.key.as_str() {
        k if keys.width.contains(&k) => same(&e.after, &now.size.width.to_string()),
        k if keys.height.contains(&k) => same(&e.after, &now.size.height.to_string()),
        _ => true,
    }));
    if now.windowed && now.size.width < screen.width && now.size.height < screen.height && (now.size == to || !ours) {
        return Ok(());
    }
    put_back()?;
    let mut ini = Ini::read(file)?;
    let Some(now) = ini.window(keys) else { return Ok(()) };
    let (width, height) = (to.width.to_string(), to.height.to_string());
    let wanted = [(keys.width, width.as_str()), (keys.height, height.as_str()), (keys.mode, keys.windowed)];
    let edits: Vec<Edit> = wanted.iter().flat_map(|(names, after)| names.iter().map(move |k| (*k, *after))).filter_map(|(key, after)| {
        let before = ini.get(&now.section, key).filter(|now| !same(now, after))?;
        Some(Edit { file: file.clone(), section: now.section.clone(), key: key.into(), before: Some(before.into()), after: after.into() })
    }).collect();
    keep(file, originals)?;
    edits.iter().for_each(|e| ini.put(&e.section, &e.key, Some(&e.after)));
    save(Some(&Record { choice: "window".into(), edits, swap: None }))?;
    write(file, &ini.bytes()).or_else(|e| save(None).and(Err(e)))
}

/// Puts back what WGL changed. Settings the player has changed since stay as they are.
pub fn undo(record: &Record) -> Result<(), String> {
    if let Some(s) = &record.swap {
        match &s.original {
            Some(original) => write(&s.file, &std::fs::read(original).map_err(|e| format!("Couldn't read the original settings: {e}"))?)?,
            None if s.file.exists() => std::fs::remove_file(&s.file).map_err(|e| e.to_string())?,
            None => {}
        }
    }
    let mut files: Vec<&PathBuf> = record.edits.iter().map(|e| &e.file).collect();
    files.dedup();
    for file in files.into_iter().filter(|f| f.exists()) {
        let mut ini = Ini::read(file)?;
        let before = ini.text.clone();
        for e in record.edits.iter().filter(|e| &e.file == file) {
            if ini.get(&e.section, &e.key).is_some_and(|now| same(now, &e.after)) {
                ini.put(&e.section, &e.key, e.before.as_deref());
            }
        }
        if ini.text != before {
            write(file, &ini.bytes())?;
        }
    }
    Ok(())
}

/// Copies a file to WGL's folder before it changes, under a name of its own.
fn keep(file: &Path, originals: &Path) -> Result<Option<PathBuf>, String> {
    if !file.exists() {
        return Ok(None);
    }
    let failed = |e: std::io::Error| format!("Couldn't keep a copy of {}: {e}", name_of(file));
    std::fs::create_dir_all(originals).map_err(failed)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let to = originals.join(format!("{now}-{}", name_of(file)));
    std::fs::copy(file, &to).map_err(failed)?;
    Ok(Some(to))
}

/// All or nothing: the old file stays until the new one is complete.
fn write(file: &Path, bytes: &[u8]) -> Result<(), String> {
    if file.metadata().is_ok_and(|m| m.permissions().readonly()) {
        return Err(format!("{} is read-only. Turn that off in its properties first.", name_of(file)));
    }
    let part = file.with_extension("ini.wgl-part");
    std::fs::write(&part, bytes).and_then(|_| std::fs::rename(&part, file)).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        format!("Couldn't change {}: {e}", name_of(file))
    })
}

fn same(a: &str, b: &str) -> bool {
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// How the file is written, so it is written back the same way.
enum Kind {
    Utf8,
    Utf16,
    /// Anything else: every byte is kept as it is.
    Bytes,
}

struct Ini {
    text: String,
    kind: Kind,
}

/// A game's window, as its settings have it.
struct Window {
    section: String,
    size: Resolution,
    windowed: bool,
}

impl Ini {
    fn read(file: &Path) -> Result<Ini, String> {
        let bytes = match std::fs::read(file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            other => other.map_err(|e| format!("Couldn't read {}: {e}", name_of(file)))?,
        };
        if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            let text = String::from_utf16(&units).map_err(|_| format!("Couldn't read {}", name_of(file)))?;
            return Ok(Ini { text, kind: Kind::Utf16 });
        }
        Ok(match String::from_utf8(bytes) {
            Ok(text) => Ini { text, kind: Kind::Utf8 },
            Err(e) => Ini { text: e.into_bytes().into_iter().map(char::from).collect(), kind: Kind::Bytes },
        })
    }

    fn bytes(&self) -> Vec<u8> {
        match self.kind {
            Kind::Utf8 => self.text.clone().into_bytes(),
            Kind::Utf16 => [0xFF, 0xFE].into_iter().chain(self.text.encode_utf16().flat_map(u16::to_le_bytes)).collect(),
            Kind::Bytes => self.text.chars().map(|c| c as u8).collect(),
        }
    }

    /// Every line's place, with the section it is in.
    fn lines(&self) -> impl Iterator<Item = (std::ops::Range<usize>, &str, &str)> {
        let (mut at, mut section) = (0, "");
        self.text.split_inclusive('\n').map(move |line| {
            let start = at;
            at += line.len();
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if let Some(name) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = name;
            }
            (start..at, section, trimmed)
        })
    }

    fn find(&self, section: &str, key: &str) -> Option<(std::ops::Range<usize>, &str)> {
        self.lines().filter(|(_, s, _)| s.eq_ignore_ascii_case(section)).find_map(|(at, _, line)| {
            let (k, v) = line.split_once('=')?;
            k.trim().eq_ignore_ascii_case(key).then_some((at, v.trim()))
        })
    }

    fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.find(section, key).map(|(_, v)| v)
    }

    /// `None` takes the setting out.
    fn put(&mut self, section: &str, key: &str, value: Option<&str>) {
        let eol = if self.text.contains("\r\n") || self.text.is_empty() { "\r\n" } else { "\n" };
        if let Some((at, _)) = self.find(section, key) {
            let line = &self.text[at.clone()];
            let ending = &line[line.trim_end_matches(['\r', '\n']).len()..];
            let new = value.map(|v| format!("{}={v}{ending}", line.split('=').next().unwrap_or(key))).unwrap_or_default();
            self.text.replace_range(at, &new);
            return;
        }
        let Some(value) = value else { return };
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push_str(eol);
        }
        let header = self.lines().find(|(_, s, line)| line.starts_with('[') && s.eq_ignore_ascii_case(section)).map(|(at, ..)| at.end);
        match header {
            Some(end) => self.text.insert_str(end, &format!("{key}={value}{eol}")),
            None => self.text.push_str(&format!("{}[{section}]{eol}{key}={value}{eol}", if self.text.is_empty() { "" } else { eol })),
        }
    }

    /// The sections a tweak's or window's `section` stands for.
    fn sections<'a>(&'a self, name: &'a str) -> Vec<&'a str> {
        match name.strip_prefix('*') {
            Some(end) => self.lines().filter(|(_, s, line)| line.starts_with('[') && ends_with(s, end) && !s.starts_with("UnrealEd.")).map(|(_, s, _)| s).collect(),
            None => vec![name],
        }
    }

    fn window(&self, keys: &WindowKeys) -> Option<Window> {
        self.sections(keys.section).into_iter().find_map(|s| {
            let number = |key| self.get(s, key)?.parse().ok();
            let size = Resolution { width: number(keys.width[0])?, height: number(keys.height[0])? };
            let windowed = same(keys.mode.iter().find_map(|k| self.get(s, k))?, keys.windowed);
            Some(Window { section: s.into(), size, windowed })
        })
    }

    fn edits(&self, target: &Target, groups: &[Group]) -> Vec<Edit> {
        let mut out = vec![];
        for t in target.tweaks.iter().filter(|t| groups.contains(&t.group)) {
            for section in self.sections(t.section) {
                let before = self.get(section, t.key);
                let number = |limit: f64, needs: fn(&f64, &f64) -> bool| {
                    let now = before?;
                    now.parse().ok().filter(|n| needs(n, &limit)).map(|_| if now.contains('.') { format!("{limit:.6}") } else { limit.to_string() })
                };
                let after = match t.to {
                    Set(v) if before.map_or(target.add, |now| !same(now, v)) => Some(v.to_string()),
                    Set(_) => None,
                    AtMost(limit) => number(limit, f64::gt),
                    AtLeast(limit) => number(limit, f64::lt),
                    Up(names) => before.and_then(|now| {
                        let (best, lower) = names.split_last()?;
                        lower.iter().any(|n| same(n, now)).then(|| best.to_string())
                    }),
                };
                out.extend(after.map(|after| Edit { file: target.file.clone(), section: section.into(), key: t.key.into(), before: before.map(String::from), after }));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;

    struct Pc {
        dir: tempfile::TempDir,
        saved: RefCell<Option<Record>>,
    }

    impl Pc {
        fn new() -> Pc {
            Pc { dir: tempfile::tempdir().unwrap(), saved: RefCell::default() }
        }
        fn path(&self, p: &str) -> PathBuf {
            self.dir.path().join(p)
        }
        fn put(&self, p: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
            let p = self.path(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, bytes).unwrap();
            p
        }
        fn look(&self) -> Look {
            look(&self.path("game"), &Dirs { documents: self.path("docs"), local_app_data: self.path("local") })
        }
        fn found(&self) -> Found {
            match self.look() {
                Look::Ready(f) => f,
                _ => panic!("no settings found"),
            }
        }
        fn go(&self, want: Want) -> Result<Record, String> {
            optimize(&self.found(), want, &self.path("originals"), |r| {
                *self.saved.borrow_mut() = r.cloned();
                Ok(())
            })
        }
    }

    const OUTLAST: &str = "[SystemSettings]\r\nMotionBlur=True\r\nDepthOfField=True\r\nMaxShadowResolution=2048\r\nShadowTexelsPerPixel=4.000000\r\nDetailMode=0\r\n\r\n[SystemSettingsBucket1]\r\nMotionBlur=True\r\n";

    #[test]
    fn unreal_3_settings_change_and_come_back_exactly() {
        let pc = Pc::new();
        pc.put("game/OLGame/Config/DefaultEngine.ini", "");
        let file = pc.put("docs/My Games/Outlast/OLGame/Config/OLSystemSettings.ini", OUTLAST);
        let engine = "[UnrealEd.EditorEngine]\r\nMaxSmoothedFrameRate=62\r\n[OLGame.OLEngine]\r\nMaxSmoothedFrameRate=62.000000\r\n";
        let cap = pc.put("docs/My Games/Outlast/OLGame/Config/OLEngine.ini", engine);

        pc.go(Want::Clean).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), OUTLAST.replacen("MotionBlur=True", "MotionBlur=False", 1).replace("DepthOfField=True", "DepthOfField=False"));
        assert_eq!(fs::read_to_string(&cap).unwrap(), engine);
        undo(pc.saved.borrow().as_ref().unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), OUTLAST);

        let record = pc.go(Want::Fast).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("MaxShadowResolution=1024\r\n") && text.contains("ShadowTexelsPerPixel=2.000000\r\n"), "{text}");
        assert!(text.contains("DetailMode=0\r\n"), "never raised");
        assert_eq!(fs::read_to_string(&cap).unwrap(), engine.replace("62.000000", "120.000000"), "not the editor's");
        undo(&record).unwrap();
        assert_eq!((fs::read_to_string(&file).unwrap(), fs::read_to_string(&cap).unwrap()), (OUTLAST.to_string(), engine.to_string()));
    }

    #[test]
    fn unreal_settings_are_added_and_taken_out_again() {
        let pc = Pc::new();
        pc.put("game/Hill/Binaries/Win64/Hill-Win64-Shipping.exe", "");
        assert!(matches!(pc.look(), Look::StartFirst));
        let engine = pc.put("local/Hill/Saved/Config/Windows/Engine.ini", "[Core.System]\r\nPaths=a\r\n");
        let levels = pc.put("local/Hill/Saved/Config/Windows/GameUserSettings.ini", "[ScalabilityGroups]\r\nsg.ShadowQuality=3\r\nsg.EffectsQuality=0\r\n");
        pc.go(Want::Fast).unwrap();
        let text = fs::read_to_string(&engine).unwrap();
        assert!(text.starts_with("[Core.System]\r\nPaths=a\r\n\r\n[SystemSettings]\r\n") && text.contains("r.MotionBlurQuality=0\r\n"), "{text}");
        assert_eq!(fs::read_to_string(&levels).unwrap(), "[ScalabilityGroups]\r\nsg.ShadowQuality=1\r\nsg.EffectsQuality=0\r\n");
        undo(pc.saved.borrow().as_ref().unwrap()).unwrap();
        assert!(!fs::read_to_string(&engine).unwrap().contains("r."));
        assert!(fs::read_to_string(&levels).unwrap().contains("sg.ShadowQuality=3"));
    }

    fn requiem(pc: &Pc, config: impl AsRef<[u8]>) -> PathBuf {
        pc.put("game/re_chunk_000.pak", "");
        pc.put("game/config.ini", config)
    }

    #[test]
    fn undo_keeps_what_the_player_changed_since() {
        let pc = Pc::new();
        let file = requiem(&pc, "[GameOption]\nFilmGrainEnable=True\nMotionBlurEnable=True\nRayTracingSetting=High\n");
        let record = pc.go(Want::Fast).unwrap();
        assert_eq!(record.edits.len(), 2, "only what is there");
        fs::write(&file, "[GameOption]\nFilmGrainEnable=False\nMotionBlurEnable=On\nRayTracingSetting=Off\n").unwrap();
        undo(&record).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "[GameOption]\nFilmGrainEnable=True\nMotionBlurEnable=On\nRayTracingSetting=Off\n");
        assert!(pc.go(Want::Clean).is_ok());
        assert_eq!(pc.go(Want::Clean).unwrap_err(), "This game's settings are already like that");
    }

    #[test]
    fn high_fidelity_only_ever_raises() {
        let pc = Pc::new();
        let before = "[GameOption]\nFilmGrainEnable=True\nSSREnable=False\nMeshQuality=HIGHEST\nTransparentBufferQuality=STANDARD\nTextureSamplerQuality=Anisotropic2\nAOQuality=Low\nShadowQuality=SomethingNew\n";
        let file = requiem(&pc, before);
        let raised = before.replace("SSREnable=False", "SSREnable=True").replace("STANDARD", "HIGH").replace("Anisotropic2", "Anisotropic16").replace("AOQuality=Low", "AOQuality=High");
        let record = pc.go(Want::High).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), raised);
        undo(&record).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
        assert_eq!(pc.go(Want::CleanHigh).unwrap().choice, "clean_high");
        assert_eq!(fs::read_to_string(&file).unwrap(), raised.replace("FilmGrainEnable=True", "FilmGrainEnable=False"));
    }

    #[test]
    fn upscaling_gives_the_game_a_smaller_window_and_puts_it_back() {
        let pc = Pc::new();
        let (screen, big, small) = (Resolution { width: 3840, height: 2160 }, Resolution { width: 2560, height: 1440 }, Resolution { width: 1920, height: 1080 });
        let start = |want: Option<Resolution>| {
            let before = pc.saved.borrow().clone();
            let found = pc.found();
            assert!(found.sizes());
            set_window(Some(&found), want.map(|w| (w, screen)), before.as_ref(), &pc.path("originals"), |r| {
                *pc.saved.borrow_mut() = r.cloned();
                Ok(())
            }).unwrap()
        };
        pc.put("game/OLGame/Config/DefaultEngine.ini", "");
        let text = |w, h, full| format!("[SystemSettings]\r\nFullscreen={full}\r\nResX={w}\r\nResY={h}\r\n[SystemSettingsMobile]\r\nResX=1\r\n");
        let file = pc.put("docs/My Games/Outlast/OLGame/Config/OLSystemSettings.ini", text(3840, 2160, "True"));
        let is = |w, h, full| assert_eq!(fs::read_to_string(&file).unwrap(), text(w, h, full));
        start(None);
        is(3840, 2160, "True");
        start(Some(big));
        is(2560, 1440, "False");
        start(Some(big));
        start(Some(small));
        is(1920, 1080, "False");
        start(None);
        is(3840, 2160, "True");
        assert!(pc.saved.borrow().is_none());

        // The player's own smaller window stays, also when WGL had set another.
        start(Some(big));
        fs::write(&file, text(1600, 900, "False")).unwrap();
        start(Some(big));
        is(1600, 900, "False");
        // One that fills the screen leaves nothing to upscale.
        fs::write(&file, text(3840, 2160, "False")).unwrap();
        start(Some(big));
        is(2560, 1440, "False");
    }

    #[test]
    fn unreal_windows_are_found_in_the_games_own_section() {
        let pc = Pc::new();
        pc.put("game/Hill/Binaries/Win64/Hill-Win64-Shipping.exe", "");
        let text = "[/Script/Hill.HillGameUserSettings]\nResolutionSizeX=2560\nResolutionSizeY=1440\nLastUserConfirmedResolutionSizeX=2560\nFullscreenMode=1\nLastConfirmedFullscreenMode=1\nPreferredFullscreenMode=1\n";
        let file = pc.put("local/Hill/Saved/Config/Windows/GameUserSettings.ini", text);
        let (screen, to) = (Resolution { width: 2560, height: 1440 }, Resolution { width: 1280, height: 720 });
        set_window(Some(&pc.found()), Some((to, screen)), None, &pc.path("originals"), |r| { *pc.saved.borrow_mut() = r.cloned(); Ok(()) }).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "[/Script/Hill.HillGameUserSettings]\nResolutionSizeX=1280\nResolutionSizeY=720\nLastUserConfirmedResolutionSizeX=1280\nFullscreenMode=2\nLastConfirmedFullscreenMode=2\nPreferredFullscreenMode=1\n");
        undo(pc.saved.borrow().as_ref().unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn a_downloaded_file_takes_the_originals_place_until_undone() {
        let pc = Pc::new();
        let file = requiem(&pc, "original");
        let wrong = pc.put("downloads/readme.ini", "x");
        assert!(pc.go(Want::File(&wrong)).unwrap_err().contains("It can take: config.ini"));
        let program = pc.put("downloads/config.ini", b"MZ\0\0");
        assert!(pc.go(Want::File(&program)).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "original");
        let mine = pc.put("downloads/config.ini", "better");
        let record = pc.go(Want::File(&mine)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "better");
        undo(&record).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "original");
    }

    #[test]
    fn a_file_that_cant_be_changed_leaves_everything_as_it_was() {
        let pc = Pc::new();
        let file = requiem(&pc, "[GameOption]\nFilmGrainEnable=True\n");
        let set = |on| {
            let mut p = file.metadata().unwrap().permissions();
            p.set_readonly(on);
            fs::set_permissions(&file, p).unwrap();
        };
        set(true);
        assert!(pc.go(Want::Clean).unwrap_err().contains("read-only"));
        assert!(pc.saved.borrow().is_none());
        set(false);
    }

    #[test]
    fn other_ways_of_writing_text_are_kept() {
        let pc = Pc::new();
        let wide = |s: &str| [0xFF, 0xFE].into_iter().chain(s.encode_utf16().flat_map(u16::to_le_bytes)).collect::<Vec<u8>>();
        let file = requiem(&pc, wide("[GameOption]\r\nFilmGrainEnable=True\r\n"));
        pc.go(Want::Clean).unwrap();
        assert_eq!(fs::read(&file).unwrap(), wide("[GameOption]\r\nFilmGrainEnable=False\r\n"));
        fs::write(&file, b"[GameOption]\nName=\xE9\nFilmGrainEnable=True").unwrap();
        pc.go(Want::Clean).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"[GameOption]\nName=\xE9\nFilmGrainEnable=False");
    }

    #[test]
    fn a_program_deep_in_its_game_never_leads_to_another_game() {
        let pc = Pc::new();
        let dirs = Dirs { documents: pc.path("docs"), local_app_data: pc.path("local") };
        for p in ["Hill", "Other"] {
            pc.put(&format!("games/{p}/Binaries/Win64/{p}-Win64-Shipping.exe"), "");
            pc.put(&format!("local/{p}/Saved/Config/Windows/Engine.ini"), "");
        }
        let old = pc.put("games/Old/Binaries/Win32/Old.exe", "");
        pc.put("games/Old/Engine/x", "");
        pc.put("games/Old/OldGame/Config/DefaultEngine.ini", "");
        pc.put("docs/My Games/Old/OldGame/Config/OldSystemSettings.ini", "[SystemSettings]\n");
        for (exe, folder) in [(pc.path("games/Hill/Binaries/Win64/Hill-Win64-Shipping.exe"), "local/Hill/Saved/Config/Windows"), (old, "docs/My Games/Old/OldGame/Config")] {
            let Look::Ready(found) = look(&exe, &dirs) else { panic!("{folder}") };
            assert_eq!(found.folder, pc.path(folder));
        }
    }

    #[test]
    fn games_with_anti_cheat_are_left_alone() {
        let pc = Pc::new();
        requiem(&pc, "[GameOption]\nFilmGrainEnable=True\n");
        pc.put("game/EasyAntiCheat/Settings.json", "");
        assert!(matches!(pc.look(), Look::AntiCheat));
        assert!(matches!(look(&pc.path("nothing"), &Dirs { documents: pc.path("d"), local_app_data: pc.path("l") }), Look::Unknown));
    }

    #[test]
    #[ignore = "needs a game in WGL_GAME; reads it and the player's settings, and changes only copies"]
    fn a_real_game() {
        let game = PathBuf::from(std::env::var("WGL_GAME").unwrap());
        let found = match look(&game, &Dirs::from_windows().unwrap()) {
            Look::Ready(f) => f,
            Look::AntiCheat => return println!("anti-cheat"),
            Look::StartFirst => return println!("start it first"),
            Look::Unknown => return println!("unknown"),
        };
        println!("{} files in {}", found.names.len(), found.folder.display());
        let dir = tempfile::tempdir().unwrap();
        if let Some((file, keys)) = &found.window {
            let copy = dir.path().join("window.ini");
            fs::copy(file, &copy).unwrap();
            let copied = Found { folder: dir.path().into(), names: vec![], targets: vec![], window: Some((copy.clone(), keys)) };
            let saved = RefCell::new(None);
            let (to, screen) = (Resolution { width: 2560, height: 1440 }, Resolution { width: 3840, height: 2160 });
            set_window(Some(&copied), Some((to, screen)), None, &dir.path().join("originals"), |r| { *saved.borrow_mut() = r.cloned(); Ok(()) }).unwrap();
            let record: Option<Record> = saved.borrow().clone();
            println!("window: {:?}", record.iter().flat_map(|r| &r.edits).map(|e| format!("{} {:?} -> {}", e.key, e.before, e.after)).collect::<Vec<_>>());
            set_window(Some(&copied), None, record.as_ref(), dir.path(), |_| Ok(())).unwrap();
            assert!(fs::read(file).unwrap() == fs::read(&copy).unwrap(), "the window isn't back");
        }
        let targets = found.targets.into_iter().map(|t| {
            let copy = dir.path().join(name_of(&t.file));
            fs::copy(&t.file, &copy).unwrap();
            (t.file.clone(), Target { file: copy, ..t })
        });
        let (real, copies): (Vec<PathBuf>, Vec<Target>) = targets.unzip();
        let copies = Found { folder: dir.path().into(), names: found.names, targets: copies, window: None };
        for want in [Want::Clean, Want::Fast, Want::High, Want::CleanHigh] {
            let record = match optimize(&copies, want, &dir.path().join("originals"), |_| Ok(())) {
                Ok(record) => record,
                Err(e) => {
                    println!("{e}");
                    continue;
                }
            };
            println!("{}:", record.choice);
            record.edits.iter().for_each(|e| println!("  [{}] {}: {} -> {}", e.section, e.key, e.before.as_deref().unwrap_or("(none)"), e.after));
            undo(&record).unwrap();
            for (r, c) in real.iter().zip(&copies.targets) {
                assert!(fs::read(r).unwrap() == fs::read(&c.file).unwrap(), "{} isn't the same after undoing", r.display());
            }
        }
    }
}
