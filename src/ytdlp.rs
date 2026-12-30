//! Shared `yt-dlp` options read from the environment.
//!
//! YouTube increasingly answers datacenter/cloud IPs with "Sign in to confirm
//! you're not a bot". The durable server-side fix is handing `yt-dlp` cookies
//! exported from a signed-in browser (and keeping `yt-dlp` current); optional
//! proxy / player-client / IPv4 overrides cover the remaining cases. Every
//! `yt-dlp` invocation — Songbird's metadata query and the audio download
//! process — gets the same arguments so resolution and playback agree.
//!
//! Supported environment variables:
//!
//! - `YTDLP_COOKIES_FILE`: path to a Netscape-format `cookies.txt` (preferred
//!   for mounted files; writable so `yt-dlp` can refresh it).
//! - `YTDLP_COOKIES_B64`: base64 of `cookies.txt` contents (convenient as a
//!   Dokploy/secret env var). Written to a private temp file at startup.
//! - `YTDLP_COOKIES`: raw `cookies.txt` contents (multiline, or single-line
//!   with escaped `\n` / `\t`).
//! - `YTDLP_PROXY`: proxy URL passed as `--proxy` (e.g. a residential proxy).
//! - `YTDLP_PLAYER_CLIENT`: YouTube player-client override, e.g.
//!   `default,-web_embedded` or `tv_samsung,visionos`.
//! - `YTDLP_EXTRACTOR_ARGS`: extra `--extractor-args` value(s).
//! - `YTDLP_IPV4`: `1`/`true` to force IPv4 (`-4`).

use std::borrow::Cow;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine;

/// Filename used when cookie contents come from an environment variable.
const COOKIE_TEMP_FILE: &str = "fambot-yt-dlp-cookies.txt";

/// The exact magic header line the Netscape cookie parser requires. Python's
/// `http.cookiejar` matches the first line against `#( Netscape)? HTTP Cookie
/// File` with "HTTP" in upper case, so a misspelled header (e.g. `HTtP`, which
/// browser/extension exports sometimes produce) makes `yt-dlp` reject the whole
/// file with "does not look like a Netscape format cookies file".
const NETSCAPE_MAGIC_HEADER: &str = "# Netscape HTTP Cookie File";

/// Ensures the cookie contents start with the verbatim Netscape magic header.
///
/// Cookie exports pasted into an environment variable occasionally arrive with a
/// misspelled or missing header. Rather than letting `yt-dlp` refuse the file,
/// repair it here: a first line that is a comment mentioning "cookie file" is
/// replaced with the canonical header, and a file with no header gets one
/// prepended. Comment lines are ignored by the parser, so this is always safe.
fn sanitize_netscape_header(contents: &str) -> Cow<'_, str> {
    if contents.starts_with(NETSCAPE_MAGIC_HEADER) {
        return Cow::Borrowed(contents);
    }
    let mut lines: Vec<&str> = contents.lines().collect();
    if let Some(first) = lines.first() {
        if first.starts_with('#') && first.to_ascii_lowercase().contains("cookie file") {
            lines[0] = NETSCAPE_MAGIC_HEADER;
            return Cow::Owned(lines.join("\n") + "\n");
        }
    }
    Cow::Owned(format!("{NETSCAPE_MAGIC_HEADER}\n{contents}"))
}

/// Extra arguments for every `yt-dlp` invocation. Empty when nothing is
/// configured.
#[derive(Clone, Debug, Default)]
pub struct Config {
    args: Vec<String>,
    cookies: bool,
}

/// The parsed environment settings before they are turned into CLI args.
#[derive(Clone, Debug, Default)]
struct Settings {
    cookies_file: Option<String>,
    proxy: Option<String>,
    extractor_args: Option<String>,
    player_client: Option<String>,
    ipv4: bool,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str) -> bool {
    env_nonempty(name).is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn build_args(settings: &Settings) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(path) = &settings.cookies_file {
        args.push("--cookies".to_owned());
        args.push(path.clone());
    }
    if let Some(proxy) = &settings.proxy {
        args.push("--proxy".to_owned());
        args.push(proxy.clone());
    }
    if let Some(client) = &settings.player_client {
        args.push("--extractor-args".to_owned());
        args.push(format!("youtube:player_client={client}"));
    }
    if let Some(extractor_args) = &settings.extractor_args {
        args.push("--extractor-args".to_owned());
        args.push(extractor_args.clone());
    }
    if settings.ipv4 {
        args.push("-4".to_owned());
    }
    args
}

/// Writes cookie file contents to a private temp file yt-dlp can read (and
/// update). Returns its path on success.
fn write_cookie_file(contents: &str) -> Option<String> {
    let sanitized = sanitize_netscape_header(contents);
    if sanitized != contents {
        tracing::warn!(
            "yt-dlp cookie file header was not the verbatim Netscape magic line; repaired it"
        );
    }
    let contents = sanitized;
    let path: PathBuf = std::env::temp_dir().join(COOKIE_TEMP_FILE);
    let result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(contents.as_bytes())?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let mut file = std::fs::File::create(&path)?;
            file.write_all(contents.as_bytes())
        }
    })();
    match result {
        Ok(()) => Some(path.to_string_lossy().into_owned()),
        Err(error) => {
            tracing::warn!(%error, "could not write yt-dlp cookie file from env");
            None
        }
    }
}

/// Single-line secrets often carry escaped newlines/tabs; expand them when
/// there are no real line breaks yet.
fn unescape_cookie_env(value: &str) -> Cow<'_, str> {
    if value.contains('\n') || (!value.contains("\\n") && !value.contains("\\t")) {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(value.replace("\\n", "\n").replace("\\t", "\t"))
    }
}

/// Resolves the cookie path from `YTDLP_COOKIES_FILE`, `YTDLP_COOKIES_B64`,
/// or `YTDLP_COOKIES` (in that order of precedence).
fn resolve_cookies() -> Option<String> {
    if let Some(path) = env_nonempty("YTDLP_COOKIES_FILE") {
        if Path::new(&path).is_file() {
            return Some(path);
        }
        tracing::warn!(
            path = %path,
            "YTDLP_COOKIES_FILE does not exist or is not a file; ignoring it"
        );
    }

    if let Some(encoded) = env_nonempty("YTDLP_COOKIES_B64") {
        match base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) {
            Ok(bytes) => {
                let contents = String::from_utf8_lossy(&bytes);
                if contents.trim().is_empty() {
                    tracing::warn!(
                        "YTDLP_COOKIES_B64 decoded to an empty cookie file; ignoring it"
                    );
                } else if let Some(path) = write_cookie_file(&contents) {
                    return Some(path);
                }
            }
            Err(error) => {
                tracing::warn!(%error, "YTDLP_COOKIES_B64 is not valid base64; ignoring it");
            }
        }
    }

    if let Some(raw) = env_nonempty("YTDLP_COOKIES") {
        let contents = unescape_cookie_env(&raw);
        if contents.trim().is_empty() {
            tracing::warn!("YTDLP_COOKIES is empty; ignoring it");
        } else if let Some(path) = write_cookie_file(&contents) {
            return Some(path);
        }
    }

    None
}

impl Config {
    /// Builds the shared args from the current process environment.
    pub fn from_env() -> Self {
        let settings = Settings {
            cookies_file: resolve_cookies(),
            proxy: env_nonempty("YTDLP_PROXY"),
            extractor_args: env_nonempty("YTDLP_EXTRACTOR_ARGS"),
            player_client: env_nonempty("YTDLP_PLAYER_CLIENT"),
            ipv4: env_flag("YTDLP_IPV4"),
        };
        let args = build_args(&settings);
        let mut enabled = Vec::new();
        if settings.cookies_file.is_some() {
            enabled.push("cookies");
        }
        if settings.proxy.is_some() {
            enabled.push("proxy");
        }
        if settings.player_client.is_some() {
            enabled.push("player_client");
        }
        if settings.extractor_args.is_some() {
            enabled.push("extractor_args");
        }
        if settings.ipv4 {
            enabled.push("ipv4");
        }
        if !enabled.is_empty() {
            tracing::info!(options = ?enabled, "yt-dlp options configured");
        }
        Self {
            args,
            cookies: settings.cookies_file.is_some(),
        }
    }

    /// Arguments to prepend to every `yt-dlp` command.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Whether cookie authentication is configured.
    pub fn has_cookies(&self) -> bool {
        self.cookies
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_all_configured_args() {
        let settings = Settings {
            cookies_file: Some("/data/cookies.txt".to_owned()),
            proxy: Some("http://127.0.0.1:8080".to_owned()),
            player_client: Some("default,-web_embedded".to_owned()),
            extractor_args: Some("youtube:formats=missing_pot".to_owned()),
            ipv4: true,
        };
        assert_eq!(
            build_args(&settings),
            vec![
                "--cookies".to_owned(),
                "/data/cookies.txt".to_owned(),
                "--proxy".to_owned(),
                "http://127.0.0.1:8080".to_owned(),
                "--extractor-args".to_owned(),
                "youtube:player_client=default,-web_embedded".to_owned(),
                "--extractor-args".to_owned(),
                "youtube:formats=missing_pot".to_owned(),
                "-4".to_owned(),
            ]
        );
    }

    #[test]
    fn default_settings_need_no_args() {
        assert!(build_args(&Settings::default()).is_empty());
    }

    #[test]
    fn unescapes_single_line_cookie_env() {
        let raw = "# Netscape HTTP Cookie File\\n.youtube.com\\tTRUE\\t/\\tTRUE\\t0\\tSID\\tabc";
        assert_eq!(
            unescape_cookie_env(raw),
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc"
        );
        // Real multiline input is left untouched.
        assert_eq!(unescape_cookie_env("a\nb"), "a\nb");
    }

    #[test]
    fn leaves_valid_netscape_header_untouched() {
        let good = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n";
        assert_eq!(sanitize_netscape_header(good), good);
    }

    #[test]
    fn repairs_misspelled_netscape_header() {
        // The exact corruption seen in production: lowercase "t" in "HTtP".
        let broken = "# Netscape HTtP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n";
        assert_eq!(
            sanitize_netscape_header(broken),
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n"
        );
    }

    #[test]
    fn prepends_header_when_missing() {
        let no_header = ".youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n";
        assert_eq!(
            sanitize_netscape_header(no_header),
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n"
        );
    }
}
