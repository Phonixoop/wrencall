//! In-app update check and self-update plumbing.
//!
//! The release side publishes, for every `vX.Y.Z` tag:
//!
//! * `wrencall-windows-x86_64.zip` — a zip whose **root** contains `wrencall.exe`
//! * `wrencall.exe` — the bare binary (unused here; we always take the zip)
//! * `wrencall-windows-x86_64.zip.sha256` — lowercase hex, two spaces, then the
//!   zip file name
//!
//! Everything here is blocking. Callers must run it on GPUI's background
//! executor so the render thread never waits on the network.
//!
//! ## Why an update is staged instead of written in place
//!
//! Windows locks the image file of a running process, so this process cannot
//! overwrite its own `wrencall.exe`. The new binary is written next to it as
//! `wrencall.exe.new` and a small batch script performs the swap *after* the
//! app exits.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// Latest published (non-draft, non-prerelease) release.
const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/Phonixoop/wrencall/releases/latest";
/// Asset we download, exactly as CI names it.
const ZIP_ASSET: &str = "wrencall-windows-x86_64.zip";
/// Checksum manifest published next to the zip.
const SHA256_ASSET: &str = "wrencall-windows-x86_64.zip.sha256";
/// Binary name inside the archive and on disk.
const EXE_NAME: &str = "wrencall.exe";
/// GitHub answers 403 to API calls without a `User-Agent`; setting it on the
/// agent covers the API request *and* every asset download.
const USER_AGENT: &str = "wrencall";
/// Refuse oversized archives/binaries rather than filling the disk.
const MAX_EXE_BYTES: u64 = 256 * 1024 * 1024;

/// A newer release the user can install.
///
/// `Clone` because it is carried inside `crate::state::UpdateStatus`, which the
/// UI reads out of the view state.
#[derive(Clone, Debug)]
pub struct UpdateInfo {
    /// Remote version without the tag's leading `v`, e.g. `"0.2.0"`.
    pub version: String,
    /// The tag exactly as published, e.g. `"v0.2.0"`; kept for links/notes.
    #[allow(dead_code)]
    pub tag: String,
    /// Release body (markdown), kept for future release notes.
    #[allow(dead_code)]
    pub notes: String,
    /// `browser_download_url` of the zip asset.
    pub zip_url: String,
    /// `browser_download_url` of the checksum asset, when one was published.
    pub sha256_url: Option<String>,
}

/// The version this binary was built as.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

// ----------------------------------------------------------------------
// Version comparison (pure)
// ----------------------------------------------------------------------

/// Parses a release tag, tolerating the leading `v` the project uses.
fn parse_tag_version(tag: &str) -> Option<semver::Version> {
    let trimmed = tag.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    semver::Version::parse(stripped).ok()
}

/// Whether `remote_tag` names a strictly newer release than `current`.
///
/// Unparseable tags are never an update, so a malformed tag cannot offer a
/// bogus upgrade.
pub fn is_newer(remote_tag: &str, current: &str) -> bool {
    match (parse_tag_version(remote_tag), parse_tag_version(current)) {
        (Some(remote), Some(current)) => remote > current,
        _ => false,
    }
}

// ----------------------------------------------------------------------
// Network
// ----------------------------------------------------------------------

/// A GitHub-shaped client: the `User-Agent` rides on every request it makes.
///
/// API calls get a whole-request deadline. Downloads must not (a big archive
/// legitimately takes a while), so they get connect/response deadlines only —
/// enough to stop a dead socket without killing a slow transfer.
enum Limits {
    WholeRequest(Duration),
    SlowTransfer,
}

fn agent(limits: Limits) -> ureq::Agent {
    let builder = ureq::Agent::config_builder().user_agent(USER_AGENT);
    let builder = match limits {
        Limits::WholeRequest(timeout) => builder.timeout_global(Some(timeout)),
        // A 10-minute ceiling on the body is far above any real connection's
        // need for a ~60 MB binary, but it does stop a half-open socket from
        // pinning a background thread forever.
        Limits::SlowTransfer => builder
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_recv_body(Some(Duration::from_secs(600))),
    };
    builder.build().into()
}

/// Turns any ureq failure into one readable line for the footer.
fn describe_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::StatusCode(code) => format!("GitHub responded with HTTP {code}"),
        ureq::Error::HostNotFound => "could not reach GitHub (DNS lookup failed)".to_owned(),
        ureq::Error::Timeout(_) => "GitHub took too long to respond".to_owned(),
        ureq::Error::ConnectionFailed => "could not connect to GitHub".to_owned(),
        other => format!("network error: {other}"),
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

impl Release {
    fn asset_url(&self, name: &str) -> Option<String> {
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .map(|asset| asset.browser_download_url.clone())
    }
}

/// Asks GitHub for the latest release.
///
/// * `Ok(Some(info))` — a strictly newer release exists.
/// * `Ok(None)` — up to date, or the repository has published no release yet.
/// * `Err(message)` — failure, already human readable.
pub fn check_for_update() -> Result<Option<UpdateInfo>, String> {
    let response = agent(Limits::WholeRequest(Duration::from_secs(20)))
        .get(LATEST_RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .call();

    let mut response = match response {
        Ok(response) => response,
        // Nothing published yet is not worth showing to the user.
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(err) => return Err(describe_error(&err)),
    };

    let body = response
        .body_mut()
        .with_config()
        // Release JSON is small; 1 MiB bounds a hostile reply.
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|err| describe_error(&err))?;

    let release: Release = serde_json::from_str(&body)
        .map_err(|err| format!("could not read GitHub's release metadata: {err}"))?;

    if !is_newer(&release.tag_name, current_version()) {
        return Ok(None);
    }

    let Some(zip_url) = release.asset_url(ZIP_ASSET) else {
        return Err(format!(
            "release {} has no {ZIP_ASSET} asset",
            release.tag_name
        ));
    };

    Ok(Some(UpdateInfo {
        version: release
            .tag_name
            .trim()
            .trim_start_matches(['v', 'V'])
            .to_owned(),
        tag: release.tag_name.trim().to_owned(),
        sha256_url: release.asset_url(SHA256_ASSET),
        notes: release.body,
        zip_url,
    }))
}

// ----------------------------------------------------------------------
// Download + stage
// ----------------------------------------------------------------------

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Reads a `.sha256` manifest (`"<hex>  <file name>"`).
fn parse_sha256_manifest(text: &str) -> Option<String> {
    let line = text.lines().find(|line| !line.trim().is_empty())?;
    let token = line.split_whitespace().next()?;
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

/// Downloads, verifies and stages a release.
///
/// The new binary lands beside the running executable as `<name>.new` — never
/// over it, because Windows locks the running image. Returns the staged size in
/// bytes. `on_progress` receives `0.0..=1.0`.
pub fn download_and_stage(
    info: &UpdateInfo,
    on_progress: impl Fn(f32),
) -> Result<usize, String> {
    let staging_dir = std::env::temp_dir().join(format!("wrencall-update-{}", std::process::id()));
    std::fs::create_dir_all(&staging_dir)
        .map_err(|err| format!("cannot create a temporary folder: {err}"))?;
    let zip_path = staging_dir.join(ZIP_ASSET);

    let download = fetch_and_verify_zip(info, &zip_path, &on_progress);
    // The archive is only an intermediate; drop it on every path.
    let _ = std::fs::remove_file(&zip_path);
    let _ = std::fs::remove_dir(&staging_dir);
    let zip_bytes = download?;

    let exe_bytes = extract_exe_from_zip(&zip_bytes)?;

    let exe = std::env::current_exe()
        .map_err(|err| format!("cannot locate the running executable: {err}"))?;
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "the executable path has no parent folder".to_owned())?;
    let staged = exe_dir.join(staged_name(&exe));

    std::fs::write(&staged, &exe_bytes)
        .map_err(|err| format!("cannot write {}: {err}", staged.display()))?;

    on_progress(1.0);
    Ok(exe_bytes.len())
}

/// Streams the archive to disk, hashing as it goes, then checks the published
/// sha256 when there is one.
fn fetch_and_verify_zip(
    info: &UpdateInfo,
    zip_path: &Path,
    on_progress: &impl Fn(f32),
) -> Result<Vec<u8>, String> {
    let mut response = agent(Limits::SlowTransfer)
        .get(&info.zip_url)
        .header("Accept", "application/octet-stream")
        .call()
        .map_err(|err| describe_error(&err))?;

    let total = response.body().content_length().unwrap_or(0);
    let mut reader = response.body_mut().as_reader();
    let mut file = std::fs::File::create(zip_path)
        .map_err(|err| format!("cannot create the update download: {err}"))?;

    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut last_pct: i32 = -1;

    on_progress(0.0);
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|err| format!("the update download failed: {err}"))?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|err| format!("cannot write the update download: {err}"))?;
        hasher.update(&buffer[..read]);
        written += read as u64;

        if total > 0 {
            let pct = ((written as f64 / total as f64) * 100.0).floor() as i32;
            if pct != last_pct {
                last_pct = pct;
                on_progress((written as f32 / total as f32).clamp(0.0, 1.0));
            }
        }
    }
    file.flush()
        .map_err(|err| format!("cannot finish writing the update download: {err}"))?;
    drop(file);

    if written == 0 {
        return Err("the update download was empty".to_owned());
    }

    if let Some(sha_url) = &info.sha256_url {
        let expected = fetch_sha256_manifest(sha_url)?;
        let actual = to_hex(&hasher.finalize());
        if expected != actual {
            return Err(format!(
                "checksum mismatch, aborting (expected {expected}, got {actual})"
            ));
        }
    }

    std::fs::read(zip_path).map_err(|err| format!("cannot read the downloaded update: {err}"))
}

fn fetch_sha256_manifest(url: &str) -> Result<String, String> {
    let mut response = agent(Limits::WholeRequest(Duration::from_secs(20)))
        .get(url)
        .call()
        .map_err(|err| describe_error(&err))?;
    let text = response
        .body_mut()
        .with_config()
        .limit(4096)
        .read_to_string()
        .map_err(|err| describe_error(&err))?;
    parse_sha256_manifest(&text)
        .ok_or_else(|| "the published checksum file is not a valid sha256 manifest".to_owned())
}

/// Pulls `wrencall.exe` out of the release zip.
///
/// The contract puts the exe at the zip root; matching on the file name alone
/// also tolerates it being wrapped in a folder later.
fn extract_exe_from_zip(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|err| format!("the downloaded file is not a valid zip: {err}"))?;

    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|err| format!("cannot read the update archive: {err}"))?;
        if !entry.is_file() {
            continue;
        }
        let is_exe = Path::new(entry.name())
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(EXE_NAME));
        if !is_exe {
            continue;
        }

        let mut out = Vec::new();
        entry
            .take(MAX_EXE_BYTES + 1)
            .read_to_end(&mut out)
            .map_err(|err| format!("cannot extract {EXE_NAME} from the update: {err}"))?;
        if out.len() as u64 > MAX_EXE_BYTES {
            return Err(format!("the {EXE_NAME} in the update is unreasonably large"));
        }
        if out.is_empty() {
            return Err(format!("the update archive contains an empty {EXE_NAME}"));
        }
        return Ok(out);
    }

    Err(format!("the update archive does not contain {EXE_NAME}"))
}

/// `wrencall.exe` → `wrencall.exe.new`, preserving the binary's own name.
fn staged_name(exe: &Path) -> String {
    let name = exe
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(EXE_NAME);
    format!("{name}.new")
}

// ----------------------------------------------------------------------
// Relaunch
// ----------------------------------------------------------------------

/// Starts a detached helper that swaps in `wrencall.exe.new` and relaunches.
///
/// **The caller must exit right after this returns `Ok`.** The script retries
/// `del wrencall.exe` until Windows releases the running image, and that only
/// happens once this process is gone (it gives up after ~60 seconds).
#[cfg(windows)]
pub fn relaunch_with_new_binary() -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let exe = std::env::current_exe()
        .map_err(|err| format!("cannot locate the running executable: {err}"))?;
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "the executable path has no parent folder".to_owned())?;
    let exe_name = exe
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(EXE_NAME)
        .to_owned();
    let staged = staged_name(&exe);

    if !exe_dir.join(&staged).exists() {
        return Err("the update was not staged; download it again".to_owned());
    }

    // Every path is quoted because install folders routinely contain spaces.
    // We `cd` into the install folder first and then use bare file names, so
    // nothing can be mis-split.
    //
    // Delete-then-rename instead of `move /Y` straight onto the old file:
    // Windows refuses to rename over a *locked* image, and a half-completed
    // `move /Y` can leave a damaged destination. Deleting first turns the swap
    // into a rename into a free name, and "delete succeeded" is exactly the
    // signal that the previous process has exited.
    //
    // `ping -n 2 127.0.0.1` is a console-free ~1s sleep; `timeout` needs a real
    // console, which this hidden script does not get.
    //
    // `(goto) 2>nul & del "%~f0"` releases the batch file's own read handle
    // before deleting it — a plain `del "%~f0"` often fails because cmd is
    // still reading the file it is executing.
    //
    // The rename is retried too: antivirus scanners and shell previews can
    // hold the freshly written `.new` file for a moment. If it still refuses,
    // `copy` is tried as a last resort so the user is not left with a deleted
    // exe and only a `.new` file.
    let script = format!(
        "@echo off\r\n\
         setlocal\r\n\
         cd /d \"{dir}\"\r\n\
         set tries=0\r\n\
         :wait\r\n\
         del \"{exe}\" >nul 2>nul\r\n\
         if not exist \"{exe}\" goto :swap\r\n\
         set /a tries+=1\r\n\
         if %tries% GEQ 60 goto :giveup\r\n\
         ping -n 2 127.0.0.1 >nul\r\n\
         goto :wait\r\n\
         :swap\r\n\
         move /Y \"{staged}\" \"{exe}\" >nul 2>nul\r\n\
         if not exist \"{exe}\" goto :retry\r\n\
         if not exist \"{staged}\" goto :launch\r\n\
         :retry\r\n\
         set /a tries+=1\r\n\
         if %tries% GEQ 90 goto :recover\r\n\
         ping -n 2 127.0.0.1 >nul\r\n\
         goto :swap\r\n\
         :recover\r\n\
         if not exist \"{exe}\" copy /Y \"{staged}\" \"{exe}\" >nul 2>nul\r\n\
         :launch\r\n\
         if not exist \"{exe}\" goto :giveup\r\n\
         start \"\" \"{exe}\"\r\n\
         :giveup\r\n\
         (goto) 2>nul & del \"%~f0\"\r\n",
        dir = exe_dir.display(),
        exe = exe_name,
        staged = staged,
    );

    let script_path = std::env::temp_dir().join("wrencall-update.cmd");
    std::fs::write(&script_path, script).map_err(|err| {
        format!(
            "cannot write the update script {}: {err}",
            script_path.display()
        )
    })?;

    std::process::Command::new("cmd")
        .arg("/C")
        .arg(&script_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|err| format!("cannot start the update helper: {err}"))?;

    Ok(())
}

/// Self-update replaces a running Windows image; other platforms do not need
/// this dance, and the app only ships Windows builds today.
#[cfg(not(windows))]
pub fn relaunch_with_new_binary() -> Result<(), String> {
    Err("in-app updates are only supported on Windows builds".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_tag_with_v_prefix_is_an_update() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("V1.0.0", "0.9.9"));
    }

    #[test]
    fn equal_or_older_tag_is_not_an_update() {
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("v0.0.1", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
    }

    #[test]
    fn unparseable_tag_is_not_an_update() {
        assert!(!is_newer("nightly", "0.1.0"));
        assert!(!is_newer("", "0.1.0"));
    }

    #[test]
    fn checksum_manifest_takes_the_first_hex_token() {
        let manifest =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  wrencall-windows-x86_64.zip\n";
        assert_eq!(
            parse_sha256_manifest(manifest).as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert!(parse_sha256_manifest("not-a-checksum  file.zip").is_none());
    }

    #[test]
    fn exe_is_extracted_from_the_zip_root() {        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options: zip::write::SimpleFileOptions = Default::default();
        writer
            .start_file(EXE_NAME, options)
            .expect("start zip entry");
        writer.write_all(b"fake-binary").expect("write zip entry");
        let bytes = writer.finish().expect("finish zip").into_inner();

        assert_eq!(
            extract_exe_from_zip(&bytes).expect("extract"),
            b"fake-binary".to_vec()
        );
    }
}
