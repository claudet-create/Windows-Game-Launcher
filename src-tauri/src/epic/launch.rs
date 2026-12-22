//! Epic game command lines, the way Legendary builds them (legendary/core.py, GPL-3.0).

use crate::install::split_command;

/// The game's own launch command followed by Epic's sign-in arguments.
pub fn epic_launch_args(
    launch_command: &str,
    exchange_code: &str,
    app_name: &str,
    display_name: &str,
    account_id: &str,
    locale: &str,
) -> Vec<String> {
    let mut args = split_command(launch_command);
    args.extend([
        "-AUTH_LOGIN=unused".to_string(),
        format!("-AUTH_PASSWORD={exchange_code}"),
        "-AUTH_TYPE=exchangecode".to_string(),
        format!("-epicapp={app_name}"),
        "-epicenv=Prod".to_string(),
        "-EpicPortal".to_string(),
        format!("-epicusername={display_name}"),
        format!("-epicuserid={account_id}"),
        format!("-epiclocale={locale}"),
    ]);
    args
}

/// The Windows user's locale name (e.g. "en-GB"), or "en-US".
pub fn user_locale() -> String {
    #[cfg(windows)]
    {
        let mut buf = [0u16; 85];
        let n = unsafe { windows::Win32::Globalization::GetUserDefaultLocaleName(&mut buf) };
        if n > 1 {
            return String::from_utf16_lossy(&buf[..(n as usize - 1)]);
        }
    }
    "en-US".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_legendary_style_arguments() {
        let args = epic_launch_args("-fromtest \"-map=My Map\"", "c0de", "Fortnite", "Ed \"The\" Gamer", "acc1", "en-GB");
        assert_eq!(
            args,
            vec![
                "-fromtest",
                "-map=My Map",
                "-AUTH_LOGIN=unused",
                "-AUTH_PASSWORD=c0de",
                "-AUTH_TYPE=exchangecode",
                "-epicapp=Fortnite",
                "-epicenv=Prod",
                "-EpicPortal",
                "-epicusername=Ed \"The\" Gamer",
                "-epicuserid=acc1",
                "-epiclocale=en-GB",
            ]
        );
    }

    #[test]
    fn empty_launch_command_adds_nothing_first() {
        let args = epic_launch_args("", "c", "App", "N", "id", "en-US");
        assert_eq!(args[0], "-AUTH_LOGIN=unused");
        assert_eq!(args.len(), 9);
    }
}
