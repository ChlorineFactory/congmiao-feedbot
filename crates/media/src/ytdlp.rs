use feedbot_core::{MediaError, Ytdlp, YtdlpSpec};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use url::Url;

const GOOGLE_COOKIE_NAMES: &[&str] = &[
    "SID",
    "HSID",
    "SSID",
    "APISID",
    "SAPISID",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
    "NID",
];

const PROBE_TIMEOUT: Duration = Duration::from_secs(45);
const PLAYLIST_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Clone)]
pub struct YtdlpCli {
    bin: PathBuf,
    download_timeout: Duration,
    /// `RUNTIME[:PATH]` for `--js-runtimes`; `None` keeps yt-dlp's default (Deno).
    js_runtime: Option<String>,
    max_download_bytes: Option<u64>,
}

impl YtdlpCli {
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            download_timeout: DEFAULT_DOWNLOAD_TIMEOUT,
            js_runtime: None,
            max_download_bytes: None,
        }
    }

    /// Use only `runtime` (`RUNTIME[:PATH]`, e.g. `quickjs`) for YouTube's
    /// JavaScript challenges. Empty keeps yt-dlp's default.
    pub fn with_js_runtime(mut self, runtime: &str) -> Self {
        let runtime = runtime.trim();
        self.js_runtime = (!runtime.is_empty()).then(|| runtime.to_string());
        self
    }

    /// Leading arguments of every call: no user config, no warnings, and the
    /// configured JavaScript runtime.
    fn base_args(&self) -> Vec<String> {
        let mut args = vec!["--ignore-config".to_string(), "--no-warnings".to_string()];
        if let Some(runtime) = &self.js_runtime {
            args.extend([
                "--no-js-runtimes".into(),
                "--js-runtimes".into(),
                runtime.clone(),
            ]);
        }
        args
    }

    pub fn with_download_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.download_timeout = timeout;
        }
        self
    }

    pub fn with_max_download_bytes(mut self, bytes: u64) -> Self {
        if bytes > 0 {
            self.max_download_bytes = Some(bytes);
        }
        self
    }

    fn download_args(
        &self,
        url: &Url,
        tmpl_s: &str,
        spec: &YtdlpSpec,
        cookie_file: Option<&tempfile::TempPath>,
    ) -> Result<Vec<String>, MediaError> {
        let format = format_selector(spec);
        let mut args = self.base_args();
        args.extend([
            "--no-playlist".into(),
            "--no-progress".into(),
            "--socket-timeout".into(),
            "30".into(),
            "-f".into(),
            format,
            "-o".into(),
            tmpl_s.to_string(),
        ]);
        if let Some(max) = self.max_download_bytes {
            args.extend(["--max-filesize".into(), max.to_string()]);
        }
        if spec.audio_only {
            args.extend(["-x".into(), "--audio-format".into(), "m4a".into()]);
        } else {
            args.extend(["--merge-output-format".into(), "mp4".into()]);
        }
        args.extend(Self::cookie_args(cookie_file)?);
        args.push(url.as_str().to_string());
        Ok(args)
    }

    fn cookie_args(cookie_file: Option<&tempfile::TempPath>) -> Result<Vec<String>, MediaError> {
        let Some(path) = cookie_file else {
            return Ok(Vec::new());
        };
        let path = path
            .to_str()
            .ok_or_else(|| MediaError::Io("cookies 路径无效".into()))?;
        Ok(vec!["--cookies".into(), path.to_string()])
    }

    fn map_spawn(err: std::io::Error) -> MediaError {
        if err.kind() == std::io::ErrorKind::NotFound {
            MediaError::MissingYtdlp
        } else {
            MediaError::Ytdlp(err.to_string())
        }
    }

    async fn run(&self, args: &[String], timeout: Duration) -> Result<String, MediaError> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| MediaError::Ytdlp("yt-dlp 超时".into()))?
            .map_err(Self::map_spawn)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let msg = if stderr.is_empty() { stdout } else { stderr };
            return Err(MediaError::Ytdlp(msg));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

fn strip_httponly_prefix(line: &str) -> (&str, bool) {
    const PREFIX: &str = "#httponly_";
    if line
        .get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
    {
        (&line[PREFIX.len()..], true)
    } else {
        (line, false)
    }
}

fn strip_cookie_prefix(part: &str) -> &str {
    const PREFIX: &str = "cookie:";
    let trimmed = part.trim();
    if trimmed
        .get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
    {
        trimmed[PREFIX.len()..].trim()
    } else {
        trimmed
    }
}

pub fn looks_like_netscape(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    trimmed.starts_with("# Netscape")
        || trimmed.starts_with("# HTTP Cookie File")
        || trimmed.lines().any(|line| {
            let line = line.trim();
            let (rest, is_httponly) = strip_httponly_prefix(line);
            !line.is_empty()
                && (is_httponly || !line.starts_with('#'))
                && rest.matches('\t').count() >= 6
        })
}

pub fn cookies_to_netscape(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if looks_like_netscape(trimmed) {
        if trimmed.starts_with('#') {
            return trimmed.to_string();
        }
        return format!("# Netscape HTTP Cookie File\n{trimmed}");
    }
    let mut body = String::from("# Netscape HTTP Cookie File\n");
    for part in trimmed.split([';', '\n', '\r']) {
        let part = strip_cookie_prefix(part);
        if part.is_empty() {
            continue;
        }
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty()
            || value.is_empty()
            || name.contains(['\t', '\r', '\n', '\0'])
            || value.contains(['\t', '\r', '\n', '\0'])
        {
            continue;
        }
        let secure = name.starts_with("__Secure-") || name == "LOGIN_INFO";
        let flag = if secure { "TRUE" } else { "FALSE" };
        body.push_str(&format!(
            ".youtube.com\tTRUE\t/\t{flag}\t0\t{name}\t{value}\n"
        ));
        if GOOGLE_COOKIE_NAMES.contains(&name) {
            body.push_str(&format!(
                ".google.com\tTRUE\t/\t{flag}\t0\t{name}\t{value}\n"
            ));
        }
    }
    body
}

fn write_cookies_file(raw: &str) -> Result<tempfile::TempPath, MediaError> {
    let mut file = tempfile::NamedTempFile::new().map_err(|e| MediaError::Io(e.to_string()))?;
    file.write_all(cookies_to_netscape(raw).as_bytes())
        .map_err(|e| MediaError::Io(e.to_string()))?;
    file.flush().map_err(|e| MediaError::Io(e.to_string()))?;
    Ok(file.into_temp_path())
}

fn json_from_stdout(stdout: &str) -> Result<Value, MediaError> {
    let trimmed = stdout.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    let Some(start) = trimmed.find('{') else {
        return Err(MediaError::Ytdlp("yt-dlp 未返回 JSON".into()));
    };
    serde_json::from_str(&trimmed[start..])
        .map_err(|e| MediaError::Ytdlp(format!("解析 yt-dlp JSON 失败: {e}")))
}

#[async_trait::async_trait]
impl Ytdlp for YtdlpCli {
    async fn probe_json(&self, url: &Url, cookies: Option<&str>) -> Result<Value, MediaError> {
        let cookie_file = cookies
            .filter(|s| !s.trim().is_empty())
            .map(write_cookies_file)
            .transpose()?;
        let mut args = self.base_args();
        args.extend(
            [
                "--no-playlist",
                "--skip-download",
                "--retries",
                "1",
                "--extractor-retries",
                "1",
                "--socket-timeout",
                "15",
                "-J",
            ]
            .map(str::to_string),
        );
        args.extend(Self::cookie_args(cookie_file.as_ref())?);
        args.push(url.as_str().to_string());
        let stdout = self.run(&args, PROBE_TIMEOUT).await?;
        drop(cookie_file);
        json_from_stdout(&stdout)
    }

    async fn probe_playlist(
        &self,
        url: &Url,
        cookies: Option<&str>,
        limit: u32,
    ) -> Result<Value, MediaError> {
        let cookie_file = cookies
            .filter(|s| !s.trim().is_empty())
            .map(write_cookies_file)
            .transpose()?;
        let mut args = self.base_args();
        args.extend(
            [
                "--flat-playlist",
                "--skip-download",
                "--extractor-retries",
                "1",
                "--socket-timeout",
                "15",
                "--playlist-end",
            ]
            .map(str::to_string),
        );
        args.push(limit.max(1).to_string());
        args.push("-J".into());
        args.extend(Self::cookie_args(cookie_file.as_ref())?);
        args.push(url.as_str().to_string());
        let stdout = self.run(&args, PLAYLIST_TIMEOUT).await?;
        drop(cookie_file);
        json_from_stdout(&stdout)
    }

    async fn download(&self, url: &Url, dest: &Path, spec: &YtdlpSpec) -> Result<(), MediaError> {
        let cookie_file = spec
            .cookies
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(write_cookies_file)
            .transpose()?;
        let parent = dest.parent().unwrap_or(Path::new("."));
        let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("media");
        let tmpl = parent.join(format!("{stem}.%(ext)s"));
        let tmpl_s = tmpl
            .to_str()
            .ok_or_else(|| MediaError::Io("下载路径无效".into()))?
            .to_string();
        let args = self.download_args(url, &tmpl_s, spec, cookie_file.as_ref())?;
        let stdout = self.run(&args, self.download_timeout).await?;
        drop(cookie_file);
        if dest.exists() {
            return Ok(());
        }
        let found = std::fs::read_dir(parent)
            .map_err(|e| MediaError::Io(e.to_string()))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s == stem)
            });
        let Some(found) = found else {
            if stdout.to_ascii_lowercase().contains("max-filesize") {
                return Err(MediaError::Ytdlp("文件超过下载体积上限".into()));
            }
            return Err(MediaError::Ytdlp("yt-dlp 未写出文件".into()));
        };
        if found != dest {
            std::fs::rename(&found, dest).map_err(|e| MediaError::Io(e.to_string()))?;
        }
        Ok(())
    }
}

/// `-f` selector. With a size limit, formats whose known size fits come
/// first (the video part keeps room for audio); the plain rule follows, and
/// what is still too large gets transcoded.
fn format_selector(spec: &YtdlpSpec) -> String {
    if spec.audio_only {
        return "bestaudio/best".into();
    }
    let h = spec.max_height.unwrap_or(1080);
    let plain = format!("bv*[height<={h}]+ba/b[height<={h}]/b");
    match spec.max_bytes {
        Some(max) => {
            let total = max / 10 * 9;
            let video = total / 100 * 85;
            format!(
                "bv*[height<={h}][filesize_approx<={video}]+ba/b[height<={h}][filesize_approx<={total}]/{plain}"
            )
        }
        None => plain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_runtime_replaces_default() {
        let plain = YtdlpCli::new("yt-dlp").with_js_runtime("  ");
        assert_eq!(plain.base_args(), ["--ignore-config", "--no-warnings"]);
        let quickjs = YtdlpCli::new("yt-dlp").with_js_runtime("quickjs:/usr/local/bin/qjs");
        assert_eq!(
            quickjs.base_args(),
            [
                "--ignore-config",
                "--no-warnings",
                "--no-js-runtimes",
                "--js-runtimes",
                "quickjs:/usr/local/bin/qjs"
            ]
        );
    }

    #[test]
    fn format_prefers_fitting_sizes() {
        let mut spec = YtdlpSpec {
            audio_only: false,
            max_height: Some(720),
            cookies: None,
            max_bytes: None,
        };
        assert_eq!(
            format_selector(&spec),
            "bv*[height<=720]+ba/b[height<=720]/b"
        );
        spec.max_bytes = Some(50_000_000);
        assert_eq!(
            format_selector(&spec),
            "bv*[height<=720][filesize_approx<=38250000]+ba/b[height<=720][filesize_approx<=45000000]/bv*[height<=720]+ba/b[height<=720]/b"
        );
        spec.audio_only = true;
        assert_eq!(format_selector(&spec), "bestaudio/best");
    }

    #[test]
    fn cookie_header_to_netscape() {
        let n = cookies_to_netscape("SID=abc; LOGIN_INFO=xyz; PREF=f1");
        assert!(n.contains("# Netscape"));
        assert!(n.contains(".google.com"));
        assert!(n.contains("SID\tabc"));
        assert!(n.contains(".youtube.com"));
        assert!(n.contains("LOGIN_INFO\txyz"));
    }

    #[test]
    fn netscape_passthrough() {
        let raw = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n";
        assert_eq!(cookies_to_netscape(raw), raw.trim());
    }

    #[test]
    fn cookie_prefix_and_empty() {
        let n = cookies_to_netscape("Cookie: SID=abc; LOGIN_INFO=xyz");
        assert!(n.contains("SID\tabc"));
        assert!(n.contains("LOGIN_INFO\txyz"));
        assert!(cookies_to_netscape("   ").is_empty());
        assert!(looks_like_netscape(
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n"
        ));
    }

    #[test]
    fn download_args_include_max_filesize_and_no_progress() {
        let cli = YtdlpCli::new("yt-dlp").with_max_download_bytes(2_147_483_648);
        let spec = YtdlpSpec {
            audio_only: false,
            max_height: Some(720),
            cookies: None,
            max_bytes: Some(50_000_000),
        };
        let url = Url::parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap();
        let args = cli
            .download_args(&url, "/tmp/out.%(ext)s", &spec, None)
            .unwrap();
        assert!(!args.iter().any(|a| a == "--newline"));
        assert!(args.iter().any(|a| a == "--no-progress"));
        assert!(args.windows(2).any(|w| w == ["--socket-timeout", "30"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--max-filesize", "2147483648"])
        );
    }

    #[test]
    fn netscape_and_cookie_edge_cases() {
        assert!(looks_like_netscape(
            "#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tLOGIN_INFO\tabc"
        ));
        let n = cookies_to_netscape("cookie: SID=abc; BAD=1\t2; LOGIN_INFO=xyz");
        assert!(n.contains(".youtube.com\tTRUE\t/\tFALSE\t0\tSID\tabc"));
        assert!(n.contains(".google.com\tTRUE\t/\tFALSE\t0\tSID\tabc"));
        assert!(n.contains(".youtube.com\tTRUE\t/\tTRUE\t0\tLOGIN_INFO\txyz"));
        assert!(!n.contains("BAD"));
    }
}
