//! Version-aware CDN download and local file cache manager.
//!
//! Downloads and caches MTGJSON data files from the CDN. Checks Meta.json for
//! version changes and re-downloads each file whose recorded version no longer
//! matches the CDN. Individual files are downloaded lazily on first access.

use crate::config;
use crate::error::{MtgjsonError, Result};
use crate::ProgressCallback;
use flate2::read::GzDecoder;
use reqwest::blocking::Client;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Per-file version manifest kept in the cache directory. Maps each cached CDN
/// filename to the MTGJSON version it was downloaded at.
const VERSIONS_FILE: &str = "versions.json";

/// Downloads and caches MTGJSON data files from the CDN.
///
/// Checks Meta.json for version changes and re-downloads each file whose
/// recorded version no longer matches the CDN. Individual files are downloaded
/// lazily on first access.
pub struct CacheManager {
    /// Directory where cached files are stored.
    pub cache_dir: PathBuf,
    /// If true, never download from CDN (use cached files only).
    pub offline: bool,
    timeout: Duration,
    client: Option<Client>,
    remote_ver: Option<String>,
    on_progress: Option<ProgressCallback>,
    /// CDN base URL; overridden in tests.
    base_url: String,
}

impl CacheManager {
    /// Create a new cache manager.
    ///
    /// If `cache_dir` is `None`, uses the platform-appropriate default cache directory.
    /// Creates the cache directory if it does not exist.
    pub fn new(
        cache_dir: Option<PathBuf>,
        offline: bool,
        timeout: Duration,
        on_progress: Option<ProgressCallback>,
    ) -> Result<Self> {
        let dir = cache_dir.unwrap_or_else(config::default_cache_dir);
        fs::create_dir_all(&dir)?;
        Ok(Self {
            cache_dir: dir,
            offline,
            timeout,
            client: None,
            remote_ver: None,
            on_progress,
            base_url: config::CDN_BASE.to_string(),
        })
    }

    /// Lazy HTTP client, created on first use.
    pub fn client(&mut self) -> &Client {
        if self.client.is_none() {
            self.client = Some(
                Client::builder()
                    .timeout(self.timeout)
                    .redirect(reqwest::redirect::Policy::limited(10))
                    .build()
                    .expect("failed to build HTTP client"),
            );
        }
        self.client.as_ref().unwrap()
    }

    /// Read the per-file version manifest.
    ///
    /// A missing or unreadable manifest yields an empty map, so every file is
    /// treated as unversioned.
    fn load_versions(&self) -> BTreeMap<String, String> {
        fs::read_to_string(self.cache_dir.join(VERSIONS_FILE))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Record the version a file was downloaded at.
    ///
    /// The manifest is re-read first so entries written by other processes are
    /// preserved, and replaced atomically.
    fn save_file_version(&self, filename: &str, version: &str) {
        let path = self.cache_dir.join(VERSIONS_FILE);
        let tmp = self.cache_dir.join(format!("{}.tmp", VERSIONS_FILE));
        let mut versions = self.load_versions();
        versions.insert(filename.to_string(), version.to_string());
        let written = serde_json::to_string_pretty(&versions)
            .map_err(std::io::Error::other)
            .and_then(|json| fs::write(&tmp, json))
            .and_then(|_| fs::rename(&tmp, &path));
        if let Err(e) = written {
            eprintln!("Failed to write cache version manifest: {}", e);
            let _ = fs::remove_file(&tmp);
        }
    }

    /// Fetch the current MTGJSON version from Meta.json on the CDN.
    ///
    /// Returns the version string (e.g. `"5.2.2+20240101"`), or `None` if
    /// offline or the CDN is unreachable. Caches the result until
    /// [`reset_remote_version`](Self::reset_remote_version) is called.
    pub fn remote_version(&mut self) -> Result<Option<String>> {
        if self.remote_ver.is_some() {
            return Ok(self.remote_ver.clone());
        }
        if self.offline {
            return Ok(None);
        }
        let client = self.client().clone();
        let url = format!("{}/Meta.json", self.base_url);
        let fetched = client
            .get(&url)
            .send()
            .and_then(|resp| resp.error_for_status())
            .and_then(|resp| resp.json::<serde_json::Value>());
        match fetched {
            Ok(data) => {
                // Try data.version first, then meta.version
                let version = ["data", "meta"]
                    .iter()
                    .filter_map(|key| data.get(key)?.get("version")?.as_str())
                    .find(|v| !v.is_empty())
                    .map(|s| s.to_string());
                self.remote_ver = version.clone();
                Ok(version)
            }
            Err(e) => {
                eprintln!("Failed to fetch MTGJSON version from CDN: {}", e);
                Ok(None)
            }
        }
    }

    /// Forget the cached CDN version so the next check re-fetches it.
    pub fn reset_remote_version(&mut self) {
        self.remote_ver = None;
    }

    /// Check if any cached data file is out of date compared to the CDN.
    ///
    /// Files that are not cached are ignored (they are downloaded on demand),
    /// so an empty cache is never stale. Returns `false` if everything cached
    /// is up to date or if the CDN version cannot be determined.
    pub fn is_stale(&mut self) -> Result<bool> {
        let remote = match self.remote_version()? {
            Some(v) => v,
            None => return Ok(false), // Can't check, assume fresh
        };
        let versions = self.load_versions();
        let parquet = config::parquet_files();
        let json = config::json_files();
        Ok(parquet.values().chain(json.values()).any(|filename| {
            versions.get(*filename) != Some(&remote) && self.cache_dir.join(filename).exists()
        }))
    }

    /// Download a single file from the CDN.
    ///
    /// Downloads to a temp file first and renames on success, so an
    /// interrupted download never leaves a corrupt partial file behind.
    fn download_file(&mut self, filename: &str, dest: &Path) -> Result<()> {
        let url = format!("{}/{}", self.base_url, filename);
        eprintln!("Downloading {}", url);

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp_dest = dest.with_extension(format!(
            "{}.tmp",
            dest.extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
        ));

        let client = self.client().clone();
        let on_progress = self.on_progress.clone();
        let fname = filename.to_string();

        let result = (|| -> Result<()> {
            let mut resp = client.get(&url).send()?.error_for_status()?;
            let total = resp.content_length().unwrap_or(0);

            if on_progress.is_some() {
                // Stream with progress reporting
                let mut file = fs::File::create(&tmp_dest)?;
                let mut downloaded: u64 = 0;
                let mut buf = [0u8; 8192];
                loop {
                    let n = resp.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    file.write_all(&buf[..n])?;
                    downloaded += n as u64;
                    if let Some(ref cb) = on_progress {
                        cb(&fname, downloaded, total);
                    }
                }
            } else {
                // Bulk download (original behavior)
                let bytes = resp.bytes()?;
                fs::write(&tmp_dest, &bytes)?;
            }

            fs::rename(&tmp_dest, dest)?;
            Ok(())
        })();

        if result.is_err() {
            // Clean up partial temp file on any error
            let _ = fs::remove_file(&tmp_dest);
        }

        result
    }

    /// Return the local path of a CDN file, downloading it when it is missing
    /// or when its recorded version differs from the CDN's.
    ///
    /// Staleness is tracked per file, so refreshing one file never marks the
    /// others as current.
    fn ensure(&mut self, kind: &str, filename: &str) -> Result<PathBuf> {
        let local_path = self.cache_dir.join(filename);
        let exists = local_path.exists();

        if self.offline {
            if exists {
                return Ok(local_path);
            }
            return Err(MtgjsonError::NotFound(format!(
                "{} file {} not cached and offline mode is enabled",
                kind, filename
            )));
        }

        // The version is captured before downloading: if the CDN publishes a
        // new build mid-download the file is recorded at the older version and
        // simply re-fetched on the next check, never mislabelled as newer.
        let remote = self.remote_version()?;
        let stale = match &remote {
            Some(v) => self.load_versions().get(filename) != Some(v),
            None => false,
        };

        if !exists || stale {
            self.download_file(filename, &local_path)?;
            if let Some(version) = &remote {
                self.save_file_version(filename, version);
            }
        }

        Ok(local_path)
    }

    /// Ensure a parquet file is cached locally, downloading if needed.
    ///
    /// # Arguments
    ///
    /// * `view_name` - Logical view name (e.g. `"cards"`, `"sets"`).
    ///
    /// # Returns
    ///
    /// Local filesystem path to the cached parquet file.
    pub fn ensure_parquet(&mut self, view_name: &str) -> Result<PathBuf> {
        let parquet_files = config::parquet_files();
        let filename = parquet_files.get(view_name).ok_or_else(|| {
            MtgjsonError::NotFound(format!("Unknown parquet view: {}", view_name))
        })?;
        self.ensure("Parquet", filename)
    }

    /// Ensure a JSON file is cached locally, downloading if needed.
    ///
    /// # Arguments
    ///
    /// * `name` - Logical file name (e.g. `"meta"`, `"all_prices_today"`).
    ///
    /// # Returns
    ///
    /// Local filesystem path to the cached JSON file.
    pub fn ensure_json(&mut self, name: &str) -> Result<PathBuf> {
        let json_files = config::json_files();
        let filename = json_files.get(name).ok_or_else(|| {
            MtgjsonError::NotFound(format!("Unknown JSON file: {}", name))
        })?;
        self.ensure("JSON", filename)
    }

    /// Load and parse a JSON file (handles `.gz` transparently).
    ///
    /// If the cached file is corrupt (truncated download, disk error),
    /// it is deleted automatically so the next call re-downloads a fresh copy.
    pub fn load_json(&mut self, name: &str) -> Result<serde_json::Value> {
        let path = self.ensure_json(name)?;

        let parse_result = if path.extension().and_then(|e| e.to_str()) == Some("gz") {
            let file = fs::File::open(&path)?;
            let reader = BufReader::new(file);
            let decoder = GzDecoder::new(reader);
            let mut buf_reader = BufReader::new(decoder);
            let mut contents = String::new();
            buf_reader.read_to_string(&mut contents)?;
            serde_json::from_str(&contents).map_err(MtgjsonError::from)
        } else {
            let contents = fs::read_to_string(&path)?;
            serde_json::from_str(&contents).map_err(MtgjsonError::from)
        };

        match parse_result {
            Ok(value) => Ok(value),
            Err(e) => {
                eprintln!(
                    "Corrupt cache file {}: {} -- removing",
                    path.display(),
                    e
                );
                let _ = fs::remove_file(&path);
                Err(MtgjsonError::NotFound(format!(
                    "Cache file '{}' was corrupt and has been removed. \
                     Retry to re-download. Original error: {}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown"),
                    e
                )))
            }
        }
    }

    /// Remove all cached files and recreate the cache directory.
    pub fn clear(&self) -> Result<()> {
        if self.cache_dir.exists() {
            fs::remove_dir_all(&self.cache_dir)?;
            fs::create_dir_all(&self.cache_dir)?;
        }
        Ok(())
    }

    /// Close the HTTP client, if open.
    pub fn close(&mut self) {
        self.client = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::io::{BufRead, BufReader as IoBufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const VIEWS: [&str; 3] = ["cards", "card_identifiers", "sets"];

    #[derive(Default)]
    struct CdnState {
        version: String,
        hits: HashMap<String, usize>,
        fail: HashSet<String>,
    }

    /// Local HTTP server standing in for the CDN: serves Meta.json and stamps
    /// every data file with the version that was current when it was served.
    struct FakeCdn {
        url: String,
        state: Arc<Mutex<CdnState>>,
    }

    impl FakeCdn {
        fn new(version: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let state = Arc::new(Mutex::new(CdnState {
                version: version.to_string(),
                ..Default::default()
            }));
            let shared = Arc::clone(&state);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let mut reader = IoBufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).is_err() {
                        continue;
                    }
                    // Drain the request headers.
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                        line.clear();
                    }
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .trim_start_matches('/')
                        .to_string();

                    let (status, body) = {
                        let mut st = shared.lock().unwrap();
                        *st.hits.entry(path.clone()).or_default() += 1;
                        if st.fail.contains(&path) {
                            ("500 Internal Server Error", "boom".to_string())
                        } else if path == "Meta.json" {
                            (
                                "200 OK",
                                format!(r#"{{"data":{{"version":"{}"}}}}"#, st.version),
                            )
                        } else {
                            ("200 OK", format!("{}@{}", path, st.version))
                        }
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                }
            });
            Self { url, state }
        }

        fn set_version(&self, version: &str) {
            self.state.lock().unwrap().version = version.to_string();
        }

        fn fail(&self, view: &str) {
            let filename = config::parquet_files()[view].to_string();
            self.state.lock().unwrap().fail.insert(filename);
        }

        fn hits(&self, path: &str) -> usize {
            *self.state.lock().unwrap().hits.get(path).unwrap_or(&0)
        }

        fn downloads(&self, view: &str) -> usize {
            self.hits(config::parquet_files()[view])
        }

        fn cache(&self, dir: &Path, offline: bool) -> CacheManager {
            let mut cache = CacheManager::new(
                Some(dir.to_path_buf()),
                offline,
                Duration::from_secs(10),
                None,
            )
            .unwrap();
            cache.base_url = self.url.clone();
            // Never route the loopback test server through a system proxy.
            cache.client = Some(Client::builder().no_proxy().build().unwrap());
            cache
        }
    }

    fn content(cache: &CacheManager, view: &str) -> String {
        fs::read_to_string(cache.cache_dir.join(config::parquet_files()[view])).unwrap()
    }

    fn expected(view: &str, version: &str) -> String {
        format!("{}@{}", config::parquet_files()[view], version)
    }

    fn ensure_all(cache: &mut CacheManager) {
        for view in VIEWS {
            cache.ensure_parquet(view).unwrap();
        }
    }

    /// A fresh process on a stale cache must re-download every requested
    /// file, not just the first one.
    #[test]
    fn stale_cache_redownloads_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = FakeCdn::new("5.2.0+20260101");
        ensure_all(&mut cdn.cache(dir.path(), false));

        cdn.set_version("5.2.0+20260102");
        let mut cache = cdn.cache(dir.path(), false); // new process
        assert!(cache.is_stale().unwrap());
        ensure_all(&mut cache);

        for view in VIEWS {
            assert_eq!(content(&cache, view), expected(view, "5.2.0+20260102"));
            assert_eq!(cdn.downloads(view), 2, "{view}");
        }
        assert!(!cache.is_stale().unwrap());
    }

    /// The remote version is cached until reset; afterwards each file is
    /// checked individually and current files are not re-fetched.
    #[test]
    fn reset_remote_version_rechecks_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = FakeCdn::new("v1");
        let mut cache = cdn.cache(dir.path(), false);
        ensure_all(&mut cache);

        cdn.set_version("v2");
        assert!(!cache.is_stale().unwrap()); // still comparing against "v1"
        cache.reset_remote_version();
        assert!(cache.is_stale().unwrap());

        // Refreshing one file must leave the others stale.
        cache.ensure_parquet("cards").unwrap();
        assert!(cache.is_stale().unwrap());
        assert_eq!(content(&cache, "cards"), expected("cards", "v2"));
        assert_eq!(content(&cache, "sets"), expected("sets", "v1"));

        ensure_all(&mut cache);
        ensure_all(&mut cache); // already current: no extra downloads
        for view in VIEWS {
            assert_eq!(content(&cache, view), expected(view, "v2"));
            assert_eq!(cdn.downloads(view), 2, "{view}");
        }
        assert!(!cache.is_stale().unwrap());
    }

    /// A cache written by an older SDK only has the shared version.txt, which
    /// cannot say which files are current: each file is re-fetched once.
    #[test]
    fn legacy_version_file_is_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = FakeCdn::new("v2");
        fs::create_dir_all(dir.path().join("parquet")).unwrap();
        for view in VIEWS {
            let path = dir.path().join(config::parquet_files()[view]);
            fs::write(path, expected(view, "v1")).unwrap();
        }
        fs::write(dir.path().join("version.txt"), "v2").unwrap();

        let mut cache = cdn.cache(dir.path(), false);
        ensure_all(&mut cache);
        for view in VIEWS {
            assert_eq!(content(&cache, view), expected(view, "v2"));
        }
        // Left untouched for older SDKs sharing the directory.
        let legacy = fs::read_to_string(dir.path().join("version.txt")).unwrap();
        assert_eq!(legacy, "v2");
    }

    #[test]
    fn empty_cache_is_not_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = FakeCdn::new("v1").cache(dir.path(), false);
        assert!(!cache.is_stale().unwrap());
    }

    #[test]
    fn corrupt_manifest_is_treated_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = FakeCdn::new("v1");
        let mut cache = cdn.cache(dir.path(), false);
        cache.ensure_parquet("cards").unwrap();
        fs::write(dir.path().join(VERSIONS_FILE), "{not json").unwrap();

        assert!(cache.is_stale().unwrap());
        cache.ensure_parquet("cards").unwrap();
        assert_eq!(cdn.downloads("cards"), 2);
        assert!(!cache.is_stale().unwrap());
    }

    /// A failed refresh must not mark the file as current.
    #[test]
    fn failed_download_stays_stale() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = FakeCdn::new("v1");
        let mut cache = cdn.cache(dir.path(), false);
        cache.ensure_parquet("cards").unwrap();

        cdn.set_version("v2");
        cache.reset_remote_version();
        cdn.fail("cards");

        assert!(cache.ensure_parquet("cards").is_err());
        assert!(cache.is_stale().unwrap());
        assert_eq!(content(&cache, "cards"), expected("cards", "v1")); // old copy intact
    }

    #[test]
    fn offline_uses_cached_files() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = FakeCdn::new("v1");
        cdn.cache(dir.path(), false).ensure_parquet("cards").unwrap();
        cdn.set_version("v2");

        let mut cache = cdn.cache(dir.path(), true);
        cache.ensure_parquet("cards").unwrap();
        assert_eq!(content(&cache, "cards"), expected("cards", "v1"));
        assert!(cache.ensure_parquet("sets").is_err());
        assert!(!cache.is_stale().unwrap());
        assert_eq!(cdn.hits("Meta.json"), 1); // none while offline
    }

    /// An unreachable Meta.json must not block use of files already cached.
    #[test]
    fn unreachable_meta_serves_cached_files() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = FakeCdn::new("v1");
        cdn.cache(dir.path(), false).ensure_parquet("cards").unwrap();

        cdn.state.lock().unwrap().fail.insert("Meta.json".to_string());
        let mut cache = cdn.cache(dir.path(), false);
        assert!(!cache.is_stale().unwrap());
        cache.ensure_parquet("cards").unwrap();
        assert_eq!(cdn.downloads("cards"), 1);
    }
}
