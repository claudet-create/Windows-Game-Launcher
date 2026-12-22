//! Rotating file logs with tokens, codes and passwords redacted from every line.

use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

const SECRET_KEYS: &str = "access_token|refresh_token|authorizationCode|authorization_code|exchange_code|code|password|f_token|-AUTH_PASSWORD";

fn json_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r#""({SECRET_KEYS})"(\s*:\s*)"[^"]*""#)).unwrap())
}

fn query_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"(^|[?&\s])({SECRET_KEYS})=[^&\s]*")).unwrap())
}

fn header_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(authorization:\s*(?:bearer|basic)\s+)\S+").unwrap())
}

/// Steam's sign-in tokens and QR code addresses, wherever they turn up.
fn steam_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"eyJ[\w-]+\.[\w-]+\.[\w-]+|Atn[ar]\|\S+|(s\.team/q/|openid\.oa2\.authorization_code=)[^\s&]+").unwrap())
}

pub fn redact(line: &str) -> String {
    let s = json_re().replace_all(line, r#""$1"$2"***""#);
    let s = query_re().replace_all(&s, "$1$2=***");
    let s = header_re().replace_all(&s, "${1}***");
    steam_re().replace_all(&s, "${1}***").into_owned()
}

/// Wraps a writer so everything written passes through `redact`.
pub struct RedactingWriter<W: Write>(pub W);

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        self.0.write_all(redact(&text).as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

static GUARD: OnceLock<tracing_appender::non_blocking::WorkerGuard> = OnceLock::new();

/// Daily-rotating `wgl.*.log` files in `dir`, keeping the last 7.
pub fn init_logging(dir: &Path) {
    if let Some(guard) = init_logging_as(dir, "wgl") {
        let _ = GUARD.set(guard);
    }
}

/// Same, with log files named `<prefix>.*.log`. Lines are written in the background until the
/// returned guard is dropped, which flushes them (drop it before `process::exit`).
pub fn init_logging_as(dir: &Path, prefix: &str) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let appender = match tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix("log")
        .max_log_files(7)
        .build(dir)
    {
        Ok(a) => a,
        Err(_) => return None,
    };
    let (writer, guard) = tracing_appender::non_blocking(RedactingWriter(appender));
    let _ = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,wgl_lib=debug".into()),
        )
        .try_init();
    Some(guard)
}

/// One line describing a panic: where and what, redacted.
pub fn panic_line(info: &std::panic::PanicHookInfo<'_>) -> String {
    let what = info
        .payload()
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into());
    let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
    let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
    redact(&format!("panic in thread '{thread}' at {at}: {what}"))
}

/// Release builds abort on a panic, so the normal (buffered) log never sees it. This appends the
/// panic and a backtrace to `<dir>/crash.log` synchronously before the process ends.
pub fn install_panic_hook(dir: &Path) {
    install_panic_hook_as(dir, "crash.log");
}

/// Same, writing to `<dir>/<file>`.
pub fn install_panic_hook_as(dir: &Path, file: &str) {
    let path = dir.join(file);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let line = panic_line(info);
        let backtrace = std::backtrace::Backtrace::force_capture();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let _ = writeln!(f, "[unix {stamp}] {line}\n{}\n", redact(&backtrace.to_string()));
        }
        tracing::error!("{line}");
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_line_names_the_place_and_message_and_redacts() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let s2 = seen.clone();
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| *s2.lock().unwrap() = panic_line(info)));
        let _ = std::panic::catch_unwind(|| panic!("boom refresh_token=abc"));
        std::panic::set_hook(prev);
        let line = seen.lock().unwrap().clone();
        assert!(line.contains("logging.rs:"), "{line}");
        assert!(line.contains("boom refresh_token=***"), "{line}");
    }

    #[test]
    fn redacts_json_token_fields() {
        let line = r#"resp {"access_token":"eg1~abc","refresh_token":"xyz","expires_in":7200}"#;
        assert_eq!(redact(line), r#"resp {"access_token":"***","refresh_token":"***","expires_in":7200}"#);
    }

    #[test]
    fn redacts_json_with_spaces_after_colon() {
        assert_eq!(redact(r#"{"authorizationCode": "abc123"}"#), r#"{"authorizationCode": "***"}"#);
    }

    #[test]
    fn redacts_query_params() {
        assert_eq!(
            redact("POST grant_type=authorization_code&code=abc&token_type=eg1"),
            "POST grant_type=authorization_code&code=***&token_type=eg1"
        );
        assert_eq!(redact("refresh_token=zzz"), "refresh_token=***");
        assert_eq!(redact("password=hunter2&x=1"), "password=***&x=1");
    }

    #[test]
    fn redacts_authorization_headers() {
        assert_eq!(redact("Authorization: bearer eg1~token.part"), "Authorization: bearer ***");
        assert_eq!(redact("authorization: Basic MzRhMDJj"), "authorization: Basic ***");
    }

    #[test]
    fn redacts_cdn_access_tokens() {
        assert_eq!(
            redact("error sending request for url (https://cdn.example/Builds/x/m.manifest?f_token=exp~abc123&other=1)"),
            "error sending request for url (https://cdn.example/Builds/x/m.manifest?f_token=***&other=1)"
        );
        assert_eq!(redact(r#"{"f_token":"exp~abc"}"#), r#"{"f_token":"***"}"#);
    }

    #[test]
    fn redacts_steam_tokens_and_sign_in_codes_wherever_they_appear() {
        assert_eq!(redact("logon eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiI3NjUifQ.c2lnLV8 failed"), "logon *** failed");
        assert_eq!(redact("show https://s.team/q/1/1234567890 now"), "show https://s.team/q/*** now");
        assert_eq!(redact("got Atnr|EwICIHx-/+= and ?openid.oa2.authorization_code=ANabc&x=1"), "got *** and ?openid.oa2.authorization_code=***&x=1");
    }

    #[test]
    fn redacts_exchange_codes_in_launch_arguments() {
        assert_eq!(redact("x -AUTH_PASSWORD=abc -AUTH_TYPE=exchangecode"), "x -AUTH_PASSWORD=*** -AUTH_TYPE=exchangecode");
    }

    #[test]
    fn leaves_other_text_alone() {
        let line = "Downloading chunk 12/400 for game Hades (grant_type=authorization_code)";
        assert_eq!(redact(line), line);
    }
}
