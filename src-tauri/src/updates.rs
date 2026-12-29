//! Release update checker and SHA-256 verified downloader.
//!
//! Mirrors `src/main/updates.ts`:
//! - Polls GitHub Releases `latest` metadata over HTTPS.
//! - Requires `SHA256SUMS.txt` and verifies the downloaded installer bytes against SHA-256 before
//!   moving them into place under `<dataDir>/updates/`.
//! - **Never auto-installs** or executes downloaded binaries.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use url::Url;

use crate::{AppUpdateState, UpdatePhase};

pub const RELEASE_REPOSITORY: &str = "shyoo/warmstart";

// ---------------------------------------------------------------------------- Streaming SHA-256

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Incremental FIPS 180-4 SHA-256 hasher.
#[derive(Clone, Debug)]
pub struct Sha256Hasher {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    pub fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.h, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.h, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.h, &block);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for word in self.h {
            for b in word.to_be_bytes() {
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
        out
    }

    fn compress(h: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
}

pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(bytes);
    hasher.finalize_hex()
}

pub fn sha256_file_hex(path: &Path) -> Result<String, std::io::Error> {
    let bytes = std::fs::read(path)?;
    Ok(sha256_bytes_hex(&bytes))
}

// ---------------------------------------------------------------------------- Release Metadata

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let core = rest.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn is_prerelease(raw: &str) -> bool {
    let rest = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let before_build = rest.split('+').next().unwrap_or(rest);
    before_build.contains('-')
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let (Some(next), Some(installed)) = (parse_version(candidate), parse_version(current)) else {
        return false;
    };
    if next != installed {
        return next > installed;
    }
    is_prerelease(current) && !is_prerelease(candidate)
}

fn platform_token(platform: &str) -> Option<&'static str> {
    match platform {
        "win32" | "windows" => Some("win"),
        "darwin" | "macos" => Some("mac"),
        "linux" => Some("linux"),
        _ => None,
    }
}

fn extensions_for(platform: &str) -> &'static [&'static str] {
    match platform {
        "win32" | "windows" => &[".exe"],
        "darwin" | "macos" => &[".dmg"],
        "linux" => &[".AppImage", ".deb"],
        _ => &[],
    }
}

pub fn select_release_asset<'a>(
    assets: &'a [ReleaseAsset],
    version: &str,
    platform: &str,
    arch: &str,
) -> Option<&'a ReleaseAsset> {
    let target = platform_token(platform)?;
    let prefix = format!("warmstart-{version}-{target}-{arch}").to_ascii_lowercase();
    for ext in extensions_for(platform) {
        let wanted = format!("{prefix}{ext}").to_ascii_lowercase();
        if let Some(asset) = assets
            .iter()
            .find(|a| a.name.to_ascii_lowercase() == wanted)
        {
            return Some(asset);
        }
    }
    None
}

/// Parse `<64-hex>  [*]<filename>` from `SHA256SUMS.txt`.
pub fn checksum_for_asset(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let mut split = trimmed.splitn(2, char::is_whitespace);
        let hash = split.next()?;
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Some(rest) = split.next() else { continue };
        let filename = rest.trim_start().strip_prefix('*').unwrap_or(rest.trim_start());
        if filename == asset_name {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn node_arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

// ---------------------------------------------------------------------------- UpdateManager

#[derive(Clone, Debug)]
pub struct UpdateConfig {
    pub current_version: String,
    pub repository: String,
    pub data_dir: PathBuf,
    pub platform: String,
    pub arch: String,
    pub api_base_url: String,
    pub require_https: bool,
}

impl UpdateConfig {
    pub fn production(current_version: impl Into<String>, data_dir: PathBuf) -> Self {
        Self {
            current_version: current_version.into(),
            repository: RELEASE_REPOSITORY.to_string(),
            data_dir,
            platform: crate::node_platform_name().to_string(),
            arch: node_arch_name().to_string(),
            api_base_url: "https://api.github.com".to_string(),
            require_https: true,
        }
    }
}

pub type UpdateStateCallback = Arc<dyn Fn(AppUpdateState, Option<PathBuf>) + Send + Sync>;

/// Checks GitHub releases and downloads a checksum-verified installer without ever running it.
pub struct UpdateManager {
    config: UpdateConfig,
    http: reqwest::Client,
    state: Mutex<AppUpdateState>,
    downloaded_path: Mutex<Option<PathBuf>>,
    on_state: Mutex<UpdateStateCallback>,
}

impl UpdateManager {
    pub fn new(config: UpdateConfig, http: reqwest::Client) -> Self {
        let current_version = config.current_version.clone();
        Self {
            config,
            http,
            state: Mutex::new(AppUpdateState {
                phase: UpdatePhase::Idle,
                current_version,
                version: None,
                asset_name: None,
                downloaded_bytes: 0,
                total_bytes: None,
                message: None,
            }),
            downloaded_path: Mutex::new(None),
            on_state: Mutex::new(Arc::new(|_, _| {})),
        }
    }

    pub fn set_on_state(&self, cb: UpdateStateCallback) {
        *self.on_state.lock().expect("update callback mutex poisoned") = cb;
    }

    pub fn state(&self) -> AppUpdateState {
        self.state.lock().expect("update state mutex poisoned").clone()
    }

    pub fn downloaded_path(&self) -> Option<PathBuf> {
        self.downloaded_path
            .lock()
            .expect("update path mutex poisoned")
            .clone()
    }

    fn emit_state(&self, next: AppUpdateState) {
        *self.state.lock().expect("update state mutex poisoned") = next.clone();
        let path = self.downloaded_path();
        let cb = Arc::clone(&self.on_state.lock().expect("update callback mutex poisoned"));
        cb(next, path);
    }

    fn set_phase(
        &self,
        phase: UpdatePhase,
        version: Option<String>,
        asset_name: Option<String>,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        message: Option<String>,
    ) -> AppUpdateState {
        let next = AppUpdateState {
            phase,
            current_version: self.config.current_version.clone(),
            version,
            asset_name,
            downloaded_bytes,
            total_bytes,
            message,
        };
        self.emit_state(next.clone());
        next
    }

    fn ensure_scheme(&self, raw_url: &str, label: &str) -> Result<Url, String> {
        let parsed = Url::parse(raw_url).map_err(|_| format!("{label} URL is invalid"))?;
        if self.config.require_https && parsed.scheme() != "https" {
            return Err(format!("{label} is not served over HTTPS; refusing it"));
        }
        Ok(parsed)
    }

    pub async fn check_and_download(&self) -> AppUpdateState {
        self.set_phase(UpdatePhase::Checking, None, None, 0, None, None);
        match self.run_check_and_download().await {
            Ok(state) => state,
            Err(message) => {
                self.set_phase(UpdatePhase::Error, None, None, 0, None, Some(message))
            }
        }
    }

    async fn run_check_and_download(&self) -> Result<AppUpdateState, String> {
        let api_url = format!(
            "{}/repos/{}/releases/latest",
            self.config.api_base_url.trim_end_matches('/'),
            self.config.repository
        );
        self.ensure_scheme(&api_url, "release API")?;

        let release_resp = self
            .http
            .get(&api_url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "Warmstart")
            .send()
            .await
            .map_err(|e| format!("failed to check latest release: {e}"))?;

        if release_resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(self.set_phase(
                UpdatePhase::Unavailable,
                None,
                None,
                0,
                None,
                Some("No published release is available yet.".to_string()),
            ));
        }
        if !release_resp.status().is_success() {
            return Err(format!(
                "GitHub release check returned HTTP {}",
                release_resp.status().as_u16()
            ));
        }
        let release: GitHubRelease = release_resp
            .json()
            .await
            .map_err(|e| format!("invalid release metadata: {e}"))?;
        if release.draft || release.prerelease {
            return Err("GitHub returned an invalid stable release record".to_string());
        }

        let version = release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name)
            .to_string();
        if !is_newer_version(&version, &self.config.current_version) {
            return Ok(self.set_phase(
                UpdatePhase::Current,
                Some(version),
                None,
                0,
                None,
                Some("Warmstart is up to date.".to_string()),
            ));
        }

        let Some(asset) = select_release_asset(
            &release.assets,
            &version,
            &self.config.platform,
            &self.config.arch,
        ) else {
            return Ok(self.set_phase(
                UpdatePhase::Unavailable,
                Some(version.clone()),
                None,
                0,
                None,
                Some(format!(
                    "Warmstart {version} has no installer for {}-{}.",
                    self.config.platform, self.config.arch
                )),
            ));
        };

        let checksum_asset = release
            .assets
            .iter()
            .find(|a| a.name == "SHA256SUMS.txt")
            .ok_or_else(|| {
                format!("Warmstart {version} has no SHA256SUMS.txt; refusing to download it")
            })?;
        self.ensure_scheme(&checksum_asset.browser_download_url, "release checksums")?;

        let checksum_resp = self
            .http
            .get(&checksum_asset.browser_download_url)
            .header("Accept", "application/octet-stream")
            .header("User-Agent", "Warmstart")
            .send()
            .await
            .map_err(|e| format!("could not read release checksums: {e}"))?;
        if !checksum_resp.status().is_success() {
            return Err(format!(
                "could not read release checksums (HTTP {})",
                checksum_resp.status().as_u16()
            ));
        }
        let checksum_text = checksum_resp
            .text()
            .await
            .map_err(|e| format!("could not decode release checksums: {e}"))?;
        let expected_hash = checksum_for_asset(&checksum_text, &asset.name)
            .ok_or_else(|| format!("SHA256SUMS.txt does not name {}", asset.name))?;

        self.download_verified(asset, &version, &expected_hash).await
    }

    async fn download_verified(
        &self,
        asset: &ReleaseAsset,
        version: &str,
        expected_hash: &str,
    ) -> Result<AppUpdateState, String> {
        self.ensure_scheme(&asset.browser_download_url, "release download")?;

        let updates_dir = self.config.data_dir.join("updates");
        std::fs::create_dir_all(&updates_dir)
            .map_err(|e| format!("failed to create updates dir: {e}"))?;

        let safe_name = Path::new(&asset.name)
            .file_name()
            .ok_or_else(|| "release asset name is invalid".to_string())?;
        let destination = updates_dir.join(safe_name);

        if sha256_file_hex(&destination).is_ok_and(|h| h == expected_hash) {
            *self
                .downloaded_path
                .lock()
                .expect("update path mutex poisoned") = Some(destination);
            return Ok(self.set_phase(
                UpdatePhase::Downloaded,
                Some(version.to_string()),
                Some(asset.name.clone()),
                asset.size,
                Some(asset.size),
                Some("Already downloaded and verified. Open it when you are ready to install.".to_string()),
            ));
        }

        let mut resp = self
            .http
            .get(&asset.browser_download_url)
            .header("Accept", "application/octet-stream")
            .header("User-Agent", "Warmstart")
            .send()
            .await
            .map_err(|e| format!("could not download {}: {e}", asset.name))?;
        if !resp.status().is_success() {
            return Err(format!(
                "could not download {} (HTTP {})",
                asset.name,
                resp.status().as_u16()
            ));
        }
        if self.config.require_https && resp.url().scheme() != "https" {
            return Err("release download left HTTPS; refusing it".to_string());
        }

        let total = resp
            .content_length()
            .or((asset.size > 0).then_some(asset.size));
        self.set_phase(
            UpdatePhase::Downloading,
            Some(version.to_string()),
            Some(asset.name.clone()),
            0,
            total,
            None,
        );

        let partial = updates_dir.join(format!("{}.part", safe_name.to_string_lossy()));
        let mut file = std::fs::File::create(&partial)
            .map_err(|e| format!("failed to create partial download file: {e}"))?;
        let mut hasher = Sha256Hasher::new();
        let mut downloaded = 0u64;

        let stream_res: Result<(), String> = async {
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| format!("download stream failed: {e}"))?
            {
                file.write_all(&chunk)
                    .map_err(|e| format!("failed writing update chunk: {e}"))?;
                hasher.update(&chunk);
                downloaded += chunk.len() as u64;
                self.set_phase(
                    UpdatePhase::Downloading,
                    Some(version.to_string()),
                    Some(asset.name.clone()),
                    downloaded,
                    total,
                    None,
                );
            }
            file.sync_all()
                .map_err(|e| format!("failed syncing partial download: {e}"))?;
            Ok(())
        }
        .await;
        drop(file);

        if let Err(err) = stream_res {
            let _ = std::fs::remove_file(&partial);
            return Err(err);
        }

        let actual_hash = hasher.finalize_hex();
        if actual_hash != expected_hash {
            let _ = std::fs::remove_file(&partial);
            return Err(format!(
                "downloaded {} did not match its published SHA-256 checksum",
                asset.name
            ));
        }

        let _ = std::fs::remove_file(&destination);
        if let Err(e) = std::fs::rename(&partial, &destination) {
            let _ = std::fs::remove_file(&partial);
            return Err(format!("failed moving verified update into place: {e}"));
        }

        prune_old_installers(&updates_dir, &destination, KEEP_INSTALLERS);

        *self
            .downloaded_path
            .lock()
            .expect("update path mutex poisoned") = Some(destination);
        Ok(self.set_phase(
            UpdatePhase::Downloaded,
            Some(version.to_string()),
            Some(asset.name.clone()),
            downloaded,
            total,
            Some("Downloaded and verified. Open it when you are ready to install.".to_string()),
        ))
    }
}

pub const KEEP_INSTALLERS: usize = 2;

fn is_finalized_installer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".part") || !lower.starts_with("warmstart-") {
        return false;
    }
    [".exe", ".msi", ".dmg", ".appimage", ".deb", ".zip", ".tar.gz"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Remove older finalized installers in `updates_dir`, keeping `keep_path` plus the newest
/// remaining files up to `keep`. Never touches `.part` files.
pub fn prune_old_installers(updates_dir: &Path, keep_path: &Path, keep: usize) -> usize {
    let Ok(entries) = std::fs::read_dir(updates_dir) else {
        return 0;
    };
    let keep_name = keep_path.file_name().map(|n| n.to_os_string());
    let mut others: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        if keep_name.as_deref() == Some(name.as_os_str()) {
            continue;
        }
        if !is_finalized_installer(&name.to_string_lossy()) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        others.push((modified, path));
    }
    others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let keep_others = keep.saturating_sub(usize::from(keep_name.is_some()));
    let mut removed = 0usize;
    for (_, path) in others.into_iter().skip(keep_others) {
        if std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn sha256_matches_nist_and_streams_across_chunk_boundaries() {
        assert_eq!(
            sha256_bytes_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h = Sha256Hasher::new();
        h.update(b"abcdbcdecdefdefgefghfghighij");
        h.update(b"hijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            h.finalize_hex(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn version_comparison_and_asset_checksum_parsing() {
        assert!(is_newer_version("0.3.19", "0.3.18"));
        assert!(is_newer_version("v0.4.0", "0.3.18"));
        assert!(is_newer_version("0.3.18", "0.3.18-rc.1"));
        assert!(!is_newer_version("0.3.18", "0.3.18"));
        assert!(!is_newer_version("0.3.17", "0.3.18"));

        let assets = vec![ReleaseAsset {
            name: "warmstart-0.3.19-win-x64.exe".into(),
            browser_download_url: "https://example/a.exe".into(),
            size: 10,
        }];
        assert!(select_release_asset(&assets, "0.3.19", "win32", "x64").is_some());
        assert!(select_release_asset(&assets, "0.3.19", "darwin", "arm64").is_none());

        let expected = "a".repeat(64);
        let sums = format!("{expected} *warmstart-0.3.19-win-x64.exe\n");
        assert_eq!(
            checksum_for_asset(&sums, "warmstart-0.3.19-win-x64.exe"),
            Some(expected)
        );
        assert_eq!(checksum_for_asset(&sums, "other.exe"), None);
    }

    async fn spawn_update_server(payload: Vec<u8>, published_hash: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let base_c = base.clone();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else { continue };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let (status, ctype, body): (&str, &str, Vec<u8>) = match path {
                    "/repos/shyoo/warmstart/releases/latest" => {
                        let json = serde_json::json!({
                            "tag_name": "v0.3.19",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                {
                                    "name": "warmstart-0.3.19-win-x64.exe",
                                    "browser_download_url": format!("{base_c}/asset.exe"),
                                    "size": payload.len()
                                },
                                {
                                    "name": "SHA256SUMS.txt",
                                    "browser_download_url": format!("{base_c}/SHA256SUMS.txt"),
                                    "size": 100
                                }
                            ]
                        });
                        ("200 OK", "application/json", json.to_string().into_bytes())
                    }
                    "/SHA256SUMS.txt" => (
                        "200 OK",
                        "text/plain",
                        format!("{published_hash}  warmstart-0.3.19-win-x64.exe\n").into_bytes(),
                    ),
                    "/asset.exe" => ("200 OK", "application/octet-stream", payload.clone()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };

                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });
        (base, handle)
    }

    #[tokio::test]
    async fn download_verifies_matching_sha256_and_never_leaves_partial() {
        let payload = b"fake-installer-binary-bytes".to_vec();
        let good_hash = sha256_bytes_hex(&payload);
        let (base, server) = spawn_update_server(payload.clone(), good_hash).await;
        let dir = std::env::temp_dir().join(format!(
            "warmstart-tauri-upd-ok-{}",
            uuid::Uuid::new_v4().simple()
        ));

        let mgr = UpdateManager::new(
            UpdateConfig {
                current_version: "0.3.18".into(),
                repository: RELEASE_REPOSITORY.into(),
                data_dir: dir.clone(),
                platform: "win32".into(),
                arch: "x64".into(),
                api_base_url: base,
                require_https: false,
            },
            reqwest::Client::builder().no_proxy().build().unwrap(),
        );
        let final_state = mgr.check_and_download().await;
        assert_eq!(final_state.phase, UpdatePhase::Downloaded);
        assert_eq!(final_state.version.as_deref(), Some("0.3.19"));
        let path = mgr.downloaded_path().expect("downloaded path set");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert!(!dir
            .join("updates")
            .join("warmstart-0.3.19-win-x64.exe.part")
            .exists());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_rejects_sha256_mismatch_and_deletes_partial() {
        let payload = b"tampered-bytes".to_vec();
        let wrong_hash = "0".repeat(64);
        let (base, server) = spawn_update_server(payload, wrong_hash).await;
        let dir = std::env::temp_dir().join(format!(
            "warmstart-tauri-upd-bad-{}",
            uuid::Uuid::new_v4().simple()
        ));

        let mgr = UpdateManager::new(
            UpdateConfig {
                current_version: "0.3.18".into(),
                repository: RELEASE_REPOSITORY.into(),
                data_dir: dir.clone(),
                platform: "win32".into(),
                arch: "x64".into(),
                api_base_url: base,
                require_https: false,
            },
            reqwest::Client::builder().no_proxy().build().unwrap(),
        );
        let final_state = mgr.check_and_download().await;
        assert_eq!(final_state.phase, UpdatePhase::Error);
        assert!(final_state
            .message
            .as_deref()
            .unwrap_or("")
            .contains("SHA-256"));
        assert!(mgr.downloaded_path().is_none());
        assert!(!dir
            .join("updates")
            .join("warmstart-0.3.19-win-x64.exe")
            .exists());
        assert!(!dir
            .join("updates")
            .join("warmstart-0.3.19-win-x64.exe.part")
            .exists());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_old_installers_keeps_latest_and_preserves_partials() {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-tauri-upd-prune-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let v1 = dir.join("warmstart-0.3.11-win-x64.exe");
        let v2 = dir.join("warmstart-0.3.13-win-x64.exe");
        let v3 = dir.join("warmstart-0.3.15-win-x64.exe");
        let keep = dir.join("warmstart-0.3.19-win-x64.exe");
        let part = dir.join("warmstart-0.3.20-win-x64.exe.part");
        for p in [&v1, &v2, &v3, &keep, &part] {
            std::fs::write(p, b"bin").unwrap();
        }
        let removed = prune_old_installers(&dir, &keep, KEEP_INSTALLERS);
        assert_eq!(removed, 2);
        assert!(keep.exists());
        assert!(part.exists());
        assert!(!v1.exists());
        assert!(!v2.exists());
        assert!(v3.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
