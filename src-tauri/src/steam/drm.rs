//! Whether a game will start without the Steam app. WGL only reads the signs; it never works
//! around them.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How sure WGL is that a game needs the Steam app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Need {
    /// Ships Steam's library, so it may.
    Maybe,
    /// May, and it closed straight away last time.
    Probably,
    /// Wrapped in Steam's copy protection.
    Yes,
}

impl Need {
    pub fn of<'a>(wrapped: bool, mut files: impl Iterator<Item = &'a str>) -> Option<Need> {
        if wrapped {
            return Some(Need::Yes);
        }
        let steams = |path: &str| {
            let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
            name.eq_ignore_ascii_case("steam_api.dll") || name.eq_ignore_ascii_case("steam_api64.dll")
        };
        files.any(steams).then_some(Need::Maybe)
    }

    /// What a run that ended by itself after `ran` says about it.
    pub fn after_run(self, ran: Duration) -> Need {
        match self {
            Need::Maybe if ran < Duration::from_secs(15) => Need::Probably,
            Need::Probably if ran >= Duration::from_secs(120) => Need::Maybe,
            other => other,
        }
    }
}

/// Whether a Windows program carries Steam's copy protection, which adds a `.bind` section.
/// `start` is the beginning of the file; the first few kilobytes are enough.
pub fn is_wrapped(start: &[u8]) -> bool {
    let number = |at: usize, len: usize| start.get(at..at + len).map(|b| b.iter().rev().fold(0usize, |n, b| n << 8 | *b as usize));
    let Some(pe) = number(0x3c, 4).filter(|pe| start.starts_with(b"MZ") && start.get(*pe..pe + 4) == Some(b"PE\0\0")) else { return false };
    let (Some(sections), Some(optional)) = (number(pe + 6, 2), number(pe + 20, 2)) else { return false };
    (0..sections).any(|i| start.get(pe + 24 + optional + i * 40..).is_some_and(|s| s.starts_with(b".bind\0")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe(sections: &[&str]) -> Vec<u8> {
        let mut b = vec![0u8; 0x80];
        b[..2].copy_from_slice(b"MZ");
        b[0x3c] = 0x80;
        b.extend(b"PE\0\0");
        let mut coff = [0u8; 20];
        coff[2] = sections.len() as u8;
        coff[16] = 0xF0; // size of the optional header
        b.extend(coff);
        b.extend([0u8; 0xF0]);
        for s in sections {
            let mut h = [0u8; 40];
            h[..s.len()].copy_from_slice(s.as_bytes());
            b.extend(h);
        }
        b
    }

    #[test]
    fn a_wrapped_program_is_recognised() {
        assert!(is_wrapped(&exe(&[".text", ".rdata", ".bind"])));
        assert!(!is_wrapped(&exe(&[".text", ".rdata"])));
    }

    #[test]
    fn anything_that_isnt_a_program_is_not_wrapped() {
        for junk in [&b""[..], b"MZ", &[0u8; 300], &exe(&[".text", ".bind"])[..0x90]] {
            assert!(!is_wrapped(junk));
        }
    }

    #[test]
    fn steams_own_library_means_maybe() {
        let need = |wrapped, files: &[&str]| Need::of(wrapped, files.iter().copied());
        assert_eq!(need(true, &["a.exe"]), Some(Need::Yes));
        assert_eq!(need(false, &["a.exe", "Bin\\Steam_API64.dll"]), Some(Need::Maybe));
        assert_eq!(need(false, &["a.exe", "mysteam_api.dll"]), None);
    }

    #[test]
    fn how_long_it_ran_settles_a_maybe() {
        use std::time::Duration;
        let s = Duration::from_secs;
        assert_eq!(Need::Maybe.after_run(s(5)), Need::Probably);
        assert_eq!(Need::Maybe.after_run(s(60)), Need::Maybe);
        assert_eq!(Need::Probably.after_run(s(5)), Need::Probably);
        assert_eq!(Need::Probably.after_run(s(130)), Need::Maybe);
        assert_eq!(Need::Yes.after_run(s(500)), Need::Yes);
    }
}
