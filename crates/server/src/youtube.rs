//! Parent tool: turn a YouTube link into an MP3 download.
//!
//! The work is done by the external `yt-dlp` program (with `ffmpeg` for the
//! MP3 conversion), which must be installed on the server. Everyone using the
//! studio can use it (it costs no ElevenLabs credits). The result is offered
//! once through a short-lived, unguessable link, then deleted from the server.

use crate::api::{AppErr, Shared};
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::Json;
use musik_shared::*;
use rand::RngCore;
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::time::{Duration, Instant};
use tower::ServiceExt;
use tower_http::services::ServeFile;

/// How long a finished MP3 waits to be downloaded.
const LINK_TTL: Duration = Duration::from_secs(15 * 60);
/// Longest a single conversion may take.
const RUN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
pub struct Downloads {
    /// One conversion at a time (they are heavy on CPU and bandwidth).
    gate: tokio::sync::Mutex<()>,
    ready: std::sync::Mutex<HashMap<String, Ready>>,
}

struct Ready {
    dir: PathBuf,
    file: PathBuf,
    filename: String,
    created: Instant,
}

fn downloads_dir(data_dir: &FsPath) -> PathBuf {
    data_dir.join("downloads")
}

/// Remove conversions left over from an earlier run.
pub fn clear_leftovers(data_dir: &FsPath) {
    let _ = std::fs::remove_dir_all(downloads_dir(data_dir));
}

/// Accept only YouTube links; returns the cleaned-up URL.
pub fn youtube_url(input: &str) -> Option<String> {
    let url = reqwest::Url::parse(input.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let ok = ["youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com", "youtu.be", "www.youtu.be"].contains(&host.as_str());
    ok.then(|| url.to_string())
}

/// Find an external program: an explicit variable, then PATH, then the
/// usual per-user / extra locations (system services don't have those on PATH).
fn find_tool(name: &str, var: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(var).map(PathBuf::from) {
        return p.is_file().then_some(p);
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/bin"));
    }
    dirs.extend(["/usr/local/bin", "/usr/bin", "/snap/bin"].map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

fn not_installed(what: &str) -> AppErr {
    AppErr::new(
        StatusCode::NOT_IMPLEMENTED,
        format!("{what} is not installed on the server. See “YouTube → MP3” in the README for how to install it."),
    )
    .code("tool_missing")
}

/// GET /api/youtube: which tools are available.
pub async fn tools() -> Result<Json<YoutubeTools>, AppErr> {
    let version = match find_tool("yt-dlp", "MUSIK_YTDLP") {
        Some(bin) => {
            let run = tokio::process::Command::new(bin).arg("--version").kill_on_drop(true).output();
            match tokio::time::timeout(Duration::from_secs(10), run).await {
                Ok(Ok(out)) if out.status.success() => Some(String::from_utf8_lossy(&out.stdout).trim().to_string()),
                _ => Some("installed (version unknown)".into()),
            }
        }
        None => None,
    };
    Ok(Json(YoutubeTools { yt_dlp: version, ffmpeg: find_tool("ffmpeg", "MUSIK_FFMPEG").is_some() }))
}

/// Forget links nobody used, and delete their files.
fn sweep(s: &Shared) {
    let expired: Vec<PathBuf> = {
        let mut ready = s.youtube.ready.lock().unwrap();
        let old: Vec<String> = ready.iter().filter(|(_, r)| r.created.elapsed() > LINK_TTL).map(|(k, _)| k.clone()).collect();
        old.iter().filter_map(|k| ready.remove(k)).map(|r| r.dir).collect()
    };
    for dir in expired {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn token() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The most useful line of yt-dlp's error output.
fn ytdlp_error(stderr: &str) -> String {
    let line = stderr
        .lines()
        .rev()
        .find(|l| l.contains("ERROR"))
        .or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("unknown error");
    let line = line.trim().trim_start_matches("ERROR:").trim();
    line.chars().take(300).collect()
}

/// POST /api/youtube: download and convert, then hand out a link.
pub async fn convert(State(s): State<Shared>, Json(req): Json<YoutubeReq>) -> Result<Json<YoutubeResp>, AppErr> {
    let url = youtube_url(&req.url).ok_or_else(|| AppErr::bad("Paste a YouTube link (youtube.com or youtu.be)."))?;
    let ytdlp = find_tool("yt-dlp", "MUSIK_YTDLP").ok_or_else(|| not_installed("yt-dlp"))?;
    let ffmpeg = find_tool("ffmpeg", "MUSIK_FFMPEG").ok_or_else(|| not_installed("ffmpeg"))?;
    let _one_at_a_time = s.youtube.gate.try_lock().map_err(|_| {
        AppErr::new(StatusCode::CONFLICT, "Another conversion is running. Wait for it to finish.").code("busy")
    })?;
    sweep(&s);

    let id = token();
    let dir = downloads_dir(&s.store.dir).join(&id);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| AppErr::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // The URL comes after "--", so it can never be read as an option.
    let run = tokio::process::Command::new(&ytdlp)
        .args([
            "--ignore-config",
            "--no-playlist",
            "--no-progress",
            "--restrict-filenames",
            "--no-mtime",
            "--extract-audio",
            "--audio-format",
            "mp3",
            "--audio-quality",
            "0",
            "--max-filesize",
            "300M",
            "--match-filter",
            "duration <= 10800 & !is_live",
        ])
        .arg("--ffmpeg-location")
        .arg(&ffmpeg)
        .arg("--output")
        .arg(dir.join("%(title).80B.%(ext)s"))
        .arg("--")
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(RUN_TIMEOUT, run).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(AppErr::new(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not start yt-dlp: {e}")));
        }
        Err(_) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(AppErr::new(StatusCode::GATEWAY_TIMEOUT, "The conversion took longer than 15 minutes and was stopped."));
        }
    };
    if !out.status.success() {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let why = ytdlp_error(&String::from_utf8_lossy(&out.stderr));
        tracing::warn!("yt-dlp failed: {why}");
        return Err(AppErr::new(StatusCode::BAD_GATEWAY, format!("YouTube download failed: {why}")).code("ytdlp_failed"));
    }
    let mp3 = std::fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().map(|e| e == "mp3").unwrap_or(false));
    let Some(file) = mp3 else {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(AppErr::bad("Nothing was downloaded. Live streams and videos longer than 3 hours (or bigger than 300 MB) are skipped."));
    };
    let filename = file.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "audio.mp3".into());
    let size_bytes = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    s.youtube.ready.lock().unwrap().insert(
        id.clone(),
        Ready { dir, file, filename: filename.clone(), created: Instant::now() },
    );
    tracing::info!("converted a YouTube link to {filename} ({size_bytes} bytes)");
    Ok(Json(YoutubeResp { filename, size_bytes, download_url: format!("/api/youtube/file/{id}") }))
}

/// GET /api/youtube/file/{id}: the MP3, once (the random id is the key).
pub async fn file(State(s): State<Shared>, Path(id): Path<String>, req: Request) -> Result<Response, AppErr> {
    let ready = s.youtube.ready.lock().unwrap().remove(&id);
    let Some(r) = ready.filter(|r| r.created.elapsed() <= LINK_TTL) else {
        return Err(AppErr::new(StatusCode::NOT_FOUND, "This download link has expired or was already used. Convert the video again."));
    };
    let Ok(res) = ServeFile::new(&r.file).oneshot(req).await;
    let mut res = res.map(Body::new);
    let ascii: String = r.filename.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{ascii}\"")) {
        res.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // The file is already open for sending; removing it now is safe on Linux.
    let _ = std::fs::remove_dir_all(&r.dir);
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_youtube_links_are_accepted() {
        for ok in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://music.youtube.com/watch?v=x",
            "  https://m.youtube.com/shorts/abc  ",
        ] {
            assert!(youtube_url(ok).is_some(), "{ok}");
        }
        for bad in [
            "https://evil.com/watch?v=x",
            "https://youtube.com.evil.com/x",
            "file:///etc/passwd",
            "--exec=rm -rf /",
            "https://user:pw@youtube.com/watch?v=x",
            "ftp://youtube.com/x",
        ] {
            assert!(youtube_url(bad).is_none(), "{bad}");
        }
    }

    /// Full flow with a fake yt-dlp (no network): convert, download once,
    /// link is gone afterwards.
    #[tokio::test]
    async fn convert_then_download_once() {
        use axum::routing::{get, post};
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("musik-yt-{}", token()));
        std::fs::create_dir_all(&tmp).unwrap();
        let fake = tmp.join("yt-dlp");
        // Writes "<output dir>/Fake_Song.mp3" and checks the URL came after "--".
        std::fs::write(
            &fake,
            "#!/bin/sh\nout=\"\"; url=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --output) out=\"$2\"; shift;; --) url=\"$2\"; shift;; esac; shift; done\n\
             case \"$url\" in https://www.youtube.com/*) ;; *) echo \"ERROR: bad url $url\" >&2; exit 1;; esac\n\
             printf 'ID3fake' > \"$(dirname \"$out\")/Fake_Song.mp3\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("MUSIK_YTDLP", &fake);
        std::env::set_var("MUSIK_FFMPEG", &fake); // only needs to exist

        let s = crate::api::test_state_in(&tmp);
        let app = axum::Router::new()
            .route("/api/youtube", post(convert))
            .route("/api/youtube/file/{id}", get(file))
            .with_state(s.clone());
        let post_req = |url: &str| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/youtube")
                .header("content-type", "application/json")
                .body(Body::from(format!(r#"{{"url":"{url}"}}"#)))
                .unwrap()
        };
        // Not a YouTube link: refused before anything runs.
        assert_eq!(app.clone().oneshot(post_req("https://evil.com/x")).await.unwrap().status(), StatusCode::BAD_REQUEST);

        let res = app.clone().oneshot(post_req("https://www.youtube.com/watch?v=abc")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: YoutubeResp = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 10_000).await.unwrap()).unwrap();
        assert_eq!(body.filename, "Fake_Song.mp3");

        let get_req = || axum::http::Request::builder().uri(&body.download_url).body(Body::empty()).unwrap();
        let dl = app.clone().oneshot(get_req()).await.unwrap();
        assert_eq!(dl.status(), StatusCode::OK);
        assert!(dl.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().contains("Fake_Song.mp3"));
        assert_eq!(&axum::body::to_bytes(dl.into_body(), 10_000).await.unwrap()[..], b"ID3fake");
        // One-time link.
        assert_eq!(app.oneshot(get_req()).await.unwrap().status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn error_line_is_the_last_error() {
        let stderr = "WARNING: something\nERROR: [youtube] abc: Video unavailable\n";
        assert_eq!(ytdlp_error(stderr), "[youtube] abc: Video unavailable");
    }
}
