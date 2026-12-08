//! Mirror the archive and verify each file against its SHA-256 checksum.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, StatusCode};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::{Dataset, is_usdt_perpetual};

/// Bucket listing and file download.
const LIST_BASE: &str = "https://s3-ap-northeast-1.amazonaws.com/data.binance.vision";
const FILE_BASE: &str = "https://data.binance.vision";
const ATTEMPTS: u32 = 5;

#[derive(Debug, Clone)]
pub struct Options {
    pub root: PathBuf,
    /// First month to load, `YYYY-MM`.
    pub from_month: String,
    /// Empty means every USDT perpetual of the archive.
    pub symbols: Vec<String>,
    pub datasets: Vec<Dataset>,
    pub jobs: usize,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub symbols: usize,
    pub downloaded: usize,
    pub present: usize,
    pub failed: Vec<String>,
}

pub fn client() -> Result<Client> {
    // A second call finds the provider installed already, which is fine.
    #[expect(deprecated, reason = "the same provider as in the collector")]
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.install_default();
    Ok(Client::builder().timeout(Duration::from_secs(60)).build()?)
}

pub(crate) async fn get(client: &Client, url: &str, query: &[(&str, &str)]) -> Result<Vec<u8>> {
    let mut url = reqwest::Url::parse(url)?;
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    let mut last = anyhow!("no attempt");
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 << attempt)).await;
        }
        match client.get(url.clone()).send().await {
            Ok(r) if r.status().is_success() => match r.bytes().await {
                Ok(b) => return Ok(b.to_vec()),
                Err(e) => last = e.into(),
            },
            Ok(r) if r.status() == StatusCode::NOT_FOUND => bail!("404 {url}"),
            Ok(r) => last = anyhow!("{} {url}", r.status()),
            Err(e) => last = e.into(),
        }
    }
    Err(last)
}

/// Text between `<tag>` and `</tag>`, in document order.
fn tags<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(&open)
        .skip(1)
        .filter_map(|part| part.split(&close).next())
        .collect()
}

/// Files and sub-directories below `prefix`, over all result pages.
async fn list(client: &Client, prefix: &str) -> Result<(Vec<String>, Vec<String>)> {
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    let mut marker = String::new();
    loop {
        let query = [("delimiter", "/"), ("prefix", prefix), ("marker", &marker)];
        let xml = String::from_utf8(get(client, LIST_BASE, &query).await?)?;
        files.extend(tags(&xml, "Key").iter().map(|k| (*k).to_owned()));
        for block in tags(&xml, "CommonPrefixes") {
            dirs.extend(tags(block, "Prefix").iter().map(|p| (*p).to_owned()));
        }
        if tags(&xml, "IsTruncated").first() != Some(&"true") {
            return Ok((files, dirs));
        }
        let next = tags(&xml, "NextMarker")
            .first()
            .map(|s| (*s).to_owned())
            .or_else(|| files.last().cloned())
            .context("truncated listing without a marker")?;
        if next <= marker {
            bail!("listing of {prefix} does not advance");
        }
        marker = next;
    }
}

async fn all_symbols(client: &Client) -> Result<Vec<String>> {
    let (_, dirs) = list(client, "data/futures/um/monthly/klines/").await?;
    Ok(dirs
        .iter()
        .filter_map(|d| d.trim_end_matches('/').rsplit('/').next())
        .filter(|s| is_usdt_perpetual(s))
        .map(str::to_owned)
        .collect())
}

/// `<SYMBOL>-<kind>-YYYY-MM.zip` is wanted when its month is not before `from`.
fn wanted(key: &str, from_month: &str) -> bool {
    key.strip_suffix(".zip")
        .and_then(|stem| stem.len().checked_sub(7).and_then(|i| stem.get(i..)))
        .is_some_and(|month| month >= from_month)
}

fn sha256_hex(data: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        // Writing into a String cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn expected_hash(checksum_file: &str) -> Option<&str> {
    checksum_file
        .split_whitespace()
        .next()
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
}

fn matches(path: &Path, checksum_path: &Path) -> bool {
    let (Ok(data), Ok(sum)) = (std::fs::read(path), std::fs::read_to_string(checksum_path)) else {
        return false;
    };
    expected_hash(&sum).is_some_and(|h| h.eq_ignore_ascii_case(&sha256_hex(&data)))
}

/// Returns `true` when the file was downloaded, `false` when it was there.
async fn fetch_file(client: &Client, base: &str, key: &str, dir: &Path) -> Result<bool> {
    let name = key.rsplit('/').next().context("key without a name")?;
    // On Windows these characters could leave the symbol directory.
    if name.contains(['\\', ':']) || name.contains("..") {
        bail!("unsafe file name: {name}");
    }
    let path = dir.join(name);
    let checksum_path = dir.join(format!("{name}.CHECKSUM"));
    {
        let (p, c) = (path.clone(), checksum_path.clone());
        if tokio::task::spawn_blocking(move || matches(&p, &c)).await? {
            return Ok(false);
        }
    }
    let url = format!("{base}/{key}");
    let sum = String::from_utf8(get(client, &format!("{url}.CHECKSUM"), &[]).await?)?;
    let expected = expected_hash(&sum).context("unreadable checksum file")?;
    let data = get(client, &url, &[]).await?;
    if !expected.eq_ignore_ascii_case(&sha256_hex(&data)) {
        bail!("checksum mismatch: {key}");
    }
    tokio::fs::create_dir_all(dir).await?;
    let partial = dir.join(format!("{name}.part"));
    tokio::fs::write(&partial, &data).await?;
    tokio::fs::rename(&partial, &path).await?;
    tokio::fs::write(&checksum_path, sum).await?;
    Ok(true)
}

/// Downloads everything that is missing. A failed file does not stop the run.
pub async fn sync(options: &Options) -> Result<Summary> {
    let client = client()?;
    let symbols = if options.symbols.is_empty() {
        all_symbols(&client).await?
    } else {
        options.symbols.clone()
    };
    if let Some(bad) = symbols.iter().find(|s| !is_usdt_perpetual(s)) {
        bail!("not a USDT perpetual: {bad}");
    }
    let permits = Arc::new(Semaphore::new(options.jobs.max(1)));
    let mut summary = Summary {
        symbols: symbols.len(),
        ..Summary::default()
    };

    let mut listings = JoinSet::new();
    for symbol in &symbols {
        for &dataset in &options.datasets {
            let (client, permits, symbol) = (client.clone(), permits.clone(), symbol.clone());
            listings.spawn(async move {
                let _permit = permits.acquire_owned().await;
                let prefix = dataset.remote_prefix(&symbol);
                (dataset, symbol, list(&client, &prefix).await)
            });
        }
    }
    let mut files = Vec::new();
    while let Some(done) = listings.join_next().await {
        let (dataset, symbol, result) = done?;
        match result {
            Ok((keys, _)) => {
                let dir = dataset.local_dir(&options.root).join(&symbol);
                files.extend(
                    keys.into_iter()
                        .filter(|k| wanted(k, &options.from_month))
                        .map(|k| (k, dir.clone())),
                );
            }
            Err(e) => summary
                .failed
                .push(format!("list {symbol} {}: {e:#}", dataset.name())),
        }
    }
    println!("{} symbols, {} archive files", symbols.len(), files.len());

    let total = files.len();
    let mut downloads = JoinSet::new();
    for (key, dir) in files {
        let (client, permits) = (client.clone(), permits.clone());
        downloads.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let result = fetch_file(&client, FILE_BASE, &key, &dir).await;
            (key, result)
        });
    }
    let mut done_count = 0usize;
    while let Some(done) = downloads.join_next().await {
        let (key, result) = done?;
        match result {
            Ok(true) => summary.downloaded += 1,
            Ok(false) => summary.present += 1,
            Err(e) => summary.failed.push(format!("{key}: {e:#}")),
        }
        done_count += 1;
        if done_count.is_multiple_of(5_000) {
            println!("{done_count}/{total}");
        }
    }
    Ok(summary)
}

/// Downloads the named archive files. A key that the archive does not have
/// counts as absent, not as failed.
pub async fn mirror_keys(files: Vec<(String, PathBuf)>, jobs: usize) -> Result<(Summary, usize)> {
    let client = client()?;
    let permits = Arc::new(Semaphore::new(jobs.max(1)));
    let total = files.len();
    let mut downloads = JoinSet::new();
    for (key, dir) in files {
        let (client, permits) = (client.clone(), permits.clone());
        downloads.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let result = fetch_file(&client, FILE_BASE, &key, &dir).await;
            (key, result)
        });
    }
    let (mut summary, mut absent, mut done_count) = (Summary::default(), 0, 0usize);
    while let Some(done) = downloads.join_next().await {
        let (key, result) = done?;
        match result {
            Ok(true) => summary.downloaded += 1,
            Ok(false) => summary.present += 1,
            // `get` reports a missing file as "404 <url>".
            Err(e) if e.to_string().starts_with("404 ") => absent += 1,
            Err(e) => summary.failed.push(format!("{key}: {e:#}")),
        }
        done_count += 1;
        if done_count.is_multiple_of(5_000) {
            println!("{done_count}/{total}");
        }
    }
    Ok((summary, absent))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use super::*;
    use crate::test_dir::TestDir;

    const KEY: &str = "data/x/BTCUSDT-15m-2021-01.zip";
    const NAME: &str = "BTCUSDT-15m-2021-01.zip";

    /// Local HTTP server. It answers the file and its checksum and records
    /// the requested paths.
    fn server(data: &'static [u8], checksum: String) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                let body = if path.ends_with(".CHECKSUM") {
                    checksum.as_bytes()
                } else {
                    data
                };
                seen.lock().unwrap().push(path);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });
        (base, requests)
    }

    fn local_client() -> Client {
        // Installs the TLS provider; the test client must not use a proxy.
        client().unwrap();
        Client::builder().no_proxy().build().unwrap()
    }

    fn checksum_line(data: &[u8]) -> String {
        format!("{}  {NAME}\n", sha256_hex(data))
    }

    #[test]
    fn matches_needs_both_files_and_the_same_hash() {
        let dir = TestDir::new("matches");
        let (file, sum) = (dir.path().join("f"), dir.path().join("f.CHECKSUM"));
        assert!(!matches(&file, &sum));
        std::fs::write(&file, b"abc").unwrap();
        assert!(!matches(&file, &sum));
        std::fs::write(&sum, checksum_line(b"abc")).unwrap();
        assert!(matches(&file, &sum));
        std::fs::write(&sum, sha256_hex(b"abc").to_uppercase()).unwrap();
        assert!(matches(&file, &sum));
        std::fs::write(&sum, checksum_line(b"abd")).unwrap();
        assert!(!matches(&file, &sum));
        std::fs::write(&sum, "<html>").unwrap();
        assert!(!matches(&file, &sum));
    }

    #[tokio::test]
    async fn a_verified_file_is_skipped_and_a_broken_one_loads_again() {
        let dir = TestDir::new("skip");
        let target = dir.path().join("BTCUSDT");
        let (base, requests) = server(b"payload", checksum_line(b"payload"));
        let client = local_client();
        let count = || requests.lock().unwrap().len();

        assert!(fetch_file(&client, &base, KEY, &target).await.unwrap());
        assert_eq!(std::fs::read(target.join(NAME)).unwrap(), b"payload");
        assert!(target.join(format!("{NAME}.CHECKSUM")).is_file());
        assert!(!target.join(format!("{NAME}.part")).exists());
        assert_eq!(count(), 2);

        assert!(!fetch_file(&client, &base, KEY, &target).await.unwrap());
        assert_eq!(count(), 2, "a verified file needs no request");

        std::fs::write(target.join(NAME), b"broken").unwrap();
        assert!(fetch_file(&client, &base, KEY, &target).await.unwrap());
        assert_eq!(std::fs::read(target.join(NAME)).unwrap(), b"payload");
        assert_eq!(count(), 4);

        std::fs::remove_file(target.join(format!("{NAME}.CHECKSUM"))).unwrap();
        assert!(fetch_file(&client, &base, KEY, &target).await.unwrap());
        assert_eq!(count(), 6);
    }

    #[tokio::test]
    async fn a_checksum_mismatch_stores_nothing() {
        let dir = TestDir::new("mismatch");
        let client = local_client();
        let (base, _) = server(b"payload", checksum_line(b"other"));

        let new = dir.path().join("new");
        let error = fetch_file(&client, &base, KEY, &new).await.unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"), "{error}");
        assert!(!new.exists());

        // An older file stays as it is.
        let old = dir.path().join("old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(NAME), b"older").unwrap();
        assert!(fetch_file(&client, &base, KEY, &old).await.is_err());
        assert_eq!(std::fs::read(old.join(NAME)).unwrap(), b"older");
        assert!(!old.join(format!("{NAME}.CHECKSUM")).exists());

        let (html, _) = server(b"payload", "<html>".to_owned());
        let error = fetch_file(&client, &html, KEY, &new).await.unwrap_err();
        assert!(error.to_string().contains("unreadable checksum"), "{error}");
        assert!(!new.exists());
    }

    #[tokio::test]
    async fn an_unsafe_file_name_is_refused_without_a_request() {
        let dir = TestDir::new("unsafe");
        let (base, requests) = server(b"payload", checksum_line(b"payload"));
        for key in ["a/..", "a/C:x.zip", "a/b\\c.zip"] {
            let result = fetch_file(&local_client(), &base, key, dir.path()).await;
            assert!(result.is_err(), "{key}");
        }
        assert!(requests.lock().unwrap().is_empty());
    }

    #[test]
    fn month_filter_and_listing_tags() {
        assert!(wanted("a/B-15m-2020-01.zip", "2020-01"));
        assert!(!wanted("a/B-15m-2019-12.zip", "2020-01"));
        assert!(!wanted("a/B-15m-2020-01.zip.CHECKSUM", "2020-01"));
        let xml = "<Key>a</Key><x/><Key>b</Key>";
        assert_eq!(tags(xml, "Key"), ["a", "b"]);
    }

    #[test]
    fn checksum_of_known_input() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let line = format!("{}  file.zip\n", sha256_hex(b"abc"));
        assert_eq!(expected_hash(&line).map(str::len), Some(64));
        assert_eq!(expected_hash("<html>"), None);
    }
}
