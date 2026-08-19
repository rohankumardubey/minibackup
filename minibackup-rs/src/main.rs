use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use dashmap::DashSet;
use filetime::{set_file_times, FileTime};
use globset::{Glob, GlobSet, GlobSetBuilder};
use hostname as hn;
use memmap2::MmapOptions;
use openssl::hash::MessageDigest;
use openssl::pkcs5::pbkdf2_hmac;
use openssl::rand::rand_bytes;
use openssl::sha::sha256;
use openssl::symm::{Cipher, Crypter, Mode};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use walkdir::WalkDir;
use zstd_safe::{compress_bound, decompress as zstd_decompress, CCtx, CParameter};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const DEFAULT_CHUNK_SIZE: usize = 1 << 20; // 1 MiB
const CHUNKS_DIR: &str = "chunks";
const MANIFESTS_DIR: &str = "manifests";
const CONFIG_FILE: &str = "config.json";
const LOCK_FILE: &str = ".minibackup.lock";
const VERSION: &str = "0.5.0";
const ENCRYPTION_MAGIC: &[u8; 4] = b"MBE1";
const PBKDF2_ROUNDS: usize = 200_000;

#[derive(Debug, Serialize, Deserialize, Clone)]
struct ChunkRef {
    hash: String,
    size: usize,
    offset: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct FileEntry {
    path: String,
    size: i64,
    mode: u32,
    mod_time: i64,
    chunks: Vec<ChunkRef>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Snapshot {
    id: String,
    version: String,
    source_dir: String,
    host_name: String,
    started: i64,
    finished: i64,
    files: Vec<FileEntry>,
    total_files: i32,
    total_bytes: i64,
    stored_chunks: i32,
    reused_chunks: i32,
    #[serde(default)]
    label: Option<String>,
    #[serde(default = "default_chunking_name")]
    chunking: String,
    #[serde(default = "default_chunk_size")]
    chunk_size: usize,
    #[serde(default = "default_compression_level")]
    compression_level: i32,
    #[serde(default)]
    encrypted: bool,
}

fn default_chunking_name() -> String {
    "fixed".into()
}

fn default_chunk_size() -> usize {
    DEFAULT_CHUNK_SIZE
}

fn default_compression_level() -> i32 {
    1
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct RepoConfig {
    format_version: u32,
    encrypted: bool,
    #[serde(default)]
    salt: Option<String>,
    #[serde(default)]
    key_check: Option<String>,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            format_version: 1,
            encrypted: false,
            salt: None,
            key_check: None,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ChunkingMode {
    Fixed,
    Cdc,
}

impl ChunkingMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Cdc => "cdc",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ConflictPolicy {
    Error,
    Skip,
    Overwrite,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SyncDirection {
    Push,
    Pull,
}

#[derive(Clone)]
struct BackupOptions {
    chunking: ChunkingMode,
    chunk_size: usize,
    compression_level: i32,
    progress: bool,
    encryption_key: Option<[u8; 32]>,
}

#[derive(Parser)]
#[command(name = "minibackup-rs", version = VERSION)]
struct Cli {
    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a plain or encrypted repository.
    Init {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        encrypt: bool,
        #[arg(long, requires = "encrypt")]
        password_file: Option<PathBuf>,
    },
    /// Create a deduplicated snapshot of a directory.
    Backup {
        /// Directory to back up.
        #[arg(long)]
        src: PathBuf,
        /// Repository directory.
        #[arg(long)]
        repo: PathBuf,
        /// Human-readable snapshot label.
        #[arg(long)]
        label: Option<String>,
        /// Glob to exclude; may be repeated.
        #[arg(long = "exclude")]
        excludes: Vec<String>,
        /// Print per-file progress to stderr.
        #[arg(long)]
        progress: bool,
        /// Fixed or content-defined chunk boundaries.
        #[arg(long, value_enum, default_value = "fixed")]
        chunking: ChunkingMode,
        /// Fixed size or CDC target size in bytes.
        #[arg(long, default_value_t = DEFAULT_CHUNK_SIZE)]
        chunk_size: usize,
        /// Zstandard compression level (-7 through 22).
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(i32).range(-7..=22))]
        compression_level: i32,
        /// File containing the encryption password.
        #[arg(long)]
        password_file: Option<PathBuf>,
    },
    /// List snapshots in text or JSON form.
    List {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Restore a snapshot with an explicit conflict policy.
    Restore {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        dst: PathBuf,
        #[arg(long, value_enum, default_value = "error")]
        conflict: ConflictPolicy,
        #[arg(long)]
        progress: bool,
        #[arg(long)]
        password_file: Option<PathBuf>,
    },
    /// Decompress and SHA-256 verify every referenced chunk.
    Verify {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        progress: bool,
        #[arg(long)]
        password_file: Option<PathBuf>,
    },
    /// Report logical and physical repository usage.
    Stats {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Delete one snapshot manifest (dry-run unless --apply is used).
    Delete {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        apply: bool,
    },
    /// Remove chunks no snapshot references (dry-run unless --apply is used).
    Gc {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// Apply snapshot retention rules (dry-run unless --apply is used).
    Prune {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value_t = 0)]
        keep_last: usize,
        #[arg(long)]
        older_than_days: Option<u64>,
        #[arg(long)]
        apply: bool,
    },
    /// Remove stale lock and temporary files after an interrupted operation.
    Recover {
        #[arg(long)]
        repo: PathBuf,
    },
    /// Synchronize with another directory or mounted remote volume.
    Sync {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        remote: PathBuf,
        #[arg(long, value_enum)]
        direction: SyncDirection,
    },
    /// Print a cron entry for recurring backups.
    Schedule {
        #[arg(long)]
        src: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value_t = 1440)]
        every_minutes: u64,
    },
    /// Open the interactive terminal console.
    Tui {
        #[arg(long)]
        repo: PathBuf,
    },
}

fn ensure_dir(p: &Path) -> Result<()> {
    fs::create_dir_all(p).with_context(|| format!("mkdir -p {}", p.display()))
}
fn chunk_path(repo: &Path, hash_hex: &str) -> PathBuf {
    repo.join(CHUNKS_DIR)
        .join(&hash_hex[0..2])
        .join(format!("{hash_hex}.zst"))
}
fn manifest_path(repo: &Path, snap_id: &str) -> PathBuf {
    repo.join(MANIFESTS_DIR).join(format!("{snap_id}.json"))
}
fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), nanos));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.flush()?;
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

struct RepoLock {
    path: PathBuf,
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_repo_lock(repo: &Path) -> Result<RepoLock> {
    ensure_dir(repo)?;
    let path = repo.join(LOCK_FILE);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| {
            format!(
                "repository is locked ({}); run recover only if no minibackup process is active",
                path.display()
            )
        })?;
    writeln!(
        file,
        "pid={} started={}",
        std::process::id(),
        Utc::now().timestamp()
    )?;
    Ok(RepoLock { path })
}

fn config_path(repo: &Path) -> PathBuf {
    repo.join(CONFIG_FILE)
}

fn load_repo_config(repo: &Path) -> Result<RepoConfig> {
    let path = config_path(repo);
    if !path.exists() {
        return Ok(RepoConfig::default());
    }
    let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
    serde_json::from_reader(file).with_context(|| format!("parse {}", path.display()))
}

fn write_repo_config(repo: &Path, config: &RepoConfig) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(config)?;
    bytes.push(b'\n');
    atomic_write(&config_path(repo), &bytes)
}

fn read_password(password_file: Option<&Path>) -> Result<Vec<u8>> {
    let password = if let Some(path) = password_file {
        fs::read_to_string(path)
            .with_context(|| format!("read password file {}", path.display()))?
    } else {
        env::var("MINIBACKUP_PASSWORD")
            .context("encrypted repository requires --password-file or MINIBACKUP_PASSWORD")?
    };
    let password = password.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        bail!("encryption password must not be empty");
    }
    Ok(password.as_bytes().to_vec())
}

fn encryption_key(config: &RepoConfig, password_file: Option<&Path>) -> Result<Option<[u8; 32]>> {
    if !config.encrypted {
        return Ok(None);
    }
    let salt_hex = config
        .salt
        .as_deref()
        .context("encrypted repository config has no salt")?;
    let salt = hex::decode(salt_hex).context("repository salt is not valid hex")?;
    let password = read_password(password_file)?;
    let mut key = [0u8; 32];
    pbkdf2_hmac(
        &password,
        &salt,
        PBKDF2_ROUNDS,
        MessageDigest::sha256(),
        &mut key,
    )?;
    if let Some(expected) = config.key_check.as_deref() {
        let mut check_input = Vec::with_capacity(key.len() + salt.len());
        check_input.extend_from_slice(&key);
        check_input.extend_from_slice(&salt);
        if sha256_hex(&check_input) != expected {
            bail!("incorrect repository password");
        }
    }
    Ok(Some(key))
}

fn encrypt_bytes(plaintext: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    let cipher = Cipher::aes_256_gcm();
    let mut nonce = [0u8; 12];
    rand_bytes(&mut nonce)?;
    let mut crypter = Crypter::new(cipher, Mode::Encrypt, key, Some(&nonce))?;
    let mut ciphertext = vec![0u8; plaintext.len() + cipher.block_size()];
    let mut written = crypter.update(plaintext, &mut ciphertext)?;
    written += crypter.finalize(&mut ciphertext[written..])?;
    ciphertext.truncate(written);
    let mut tag = [0u8; 16];
    crypter.get_tag(&mut tag)?;

    let mut output = Vec::with_capacity(ENCRYPTION_MAGIC.len() + nonce.len() + tag.len() + written);
    output.extend_from_slice(ENCRYPTION_MAGIC);
    output.extend_from_slice(&nonce);
    output.extend_from_slice(&tag);
    output.extend_from_slice(&ciphertext);
    Ok(output)
}

fn decrypt_bytes(stored: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    if stored.len() < 32 || &stored[..4] != ENCRYPTION_MAGIC {
        bail!("encrypted chunk has an invalid header");
    }
    let nonce = &stored[4..16];
    let tag = &stored[16..32];
    let ciphertext = &stored[32..];
    let cipher = Cipher::aes_256_gcm();
    let mut crypter = Crypter::new(cipher, Mode::Decrypt, key, Some(nonce))?;
    crypter.set_tag(tag)?;
    let mut plaintext = vec![0u8; ciphertext.len() + cipher.block_size()];
    let mut written = crypter.update(ciphertext, &mut plaintext)?;
    written += crypter
        .finalize(&mut plaintext[written..])
        .context("chunk authentication failed")?;
    plaintext.truncate(written);
    Ok(plaintext)
}

fn build_excludes(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(
            Glob::new(pattern).with_context(|| format!("invalid exclude pattern: {pattern}"))?,
        );
    }
    builder.build().context("build exclude patterns")
}

fn chunk_ranges(data: &[u8], mode: ChunkingMode, target: usize) -> Result<Vec<(usize, usize)>> {
    if target < 4096 {
        bail!("chunk size must be at least 4096 bytes");
    }
    if target > 64 * 1024 * 1024 {
        bail!("chunk size must not exceed 64 MiB");
    }
    if data.is_empty() {
        return Ok(Vec::new());
    }
    if matches!(mode, ChunkingMode::Fixed) {
        return Ok((0..data.len())
            .step_by(target)
            .map(|start| (start, (start + target).min(data.len())))
            .collect());
    }

    let min_size = (target / 2).max(4096);
    let max_size = target.saturating_mul(2).max(min_size + 1);
    let mask = target.next_power_of_two() - 1;
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < data.len() {
        let hard_end = (start + max_size).min(data.len());
        let mut end = (start + min_size).min(hard_end);
        let mut hash = 0u64;
        while end < hard_end {
            hash = hash.rotate_left(1) ^ (data[end] as u64).wrapping_mul(0x9e3779b185ebca87);
            end += 1;
            if (hash as usize & mask) == 0 {
                break;
            }
        }
        ranges.push((start, end));
        start = end;
    }
    Ok(ranges)
}
#[inline]
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha256(bytes))
}

/// Build a thread-safe set of existing chunk hashes (without ".zst")
fn build_chunk_index(repo: &Path) -> Arc<DashSet<String>> {
    let set = DashSet::new();
    let root = repo.join(CHUNKS_DIR);
    if let Ok(dirs) = fs::read_dir(&root) {
        for dir in dirs.flatten() {
            if dir.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if let Ok(files) = fs::read_dir(dir.path()) {
                    for f in files.flatten() {
                        if f.file_type().map(|t| t.is_file()).unwrap_or(false) {
                            if let Some(stem) = f.path().file_stem().and_then(|s| s.to_str()) {
                                set.insert(stem.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    Arc::new(set)
}

struct ProcessResult {
    entry: FileEntry,
    stored: i32,
    reused: i32,
}

fn process_file(
    full: &Path,
    rel: &Path,
    repo: &Path,
    index: &Arc<DashSet<String>>,
    options: &BackupOptions,
) -> Result<ProcessResult> {
    let meta = fs::metadata(full)?;
    if !meta.is_file() {
        bail!("not a file: {}", full.display());
    }

    let mode: u32 = {
        #[cfg(unix)]
        {
            meta.permissions().mode()
        }
        #[cfg(not(unix))]
        {
            0o644
        }
    };
    let mod_time = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let size = meta.len() as i64;
    let mut entry = FileEntry {
        path: rel.to_string_lossy().replace('\\', "/"),
        size,
        mode,
        mod_time,
        chunks: Vec::new(),
    };

    // Reusable zstd context + output buffer per file.
    let mut cctx = CCtx::create();
    cctx.set_parameter(CParameter::CompressionLevel(options.compression_level))
        .map_err(|e| anyhow::anyhow!("zstd set param: {:?}", e))?;
    let largest_chunk = match options.chunking {
        ChunkingMode::Fixed => options.chunk_size,
        ChunkingMode::Cdc => options.chunk_size.saturating_mul(2),
    };
    let mut out_buf = vec![0u8; compress_bound(largest_chunk)];

    let mut stored = 0;
    let mut reused = 0;
    let mut process_data = |data: &[u8]| -> Result<()> {
        for (start, end) in chunk_ranges(data, options.chunking, options.chunk_size)? {
            let chunk = &data[start..end];
            let hash = sha256_hex(chunk);
            let destination = chunk_path(repo, &hash);

            // The DashSet claim prevents duplicate work within this process.
            // Cross-process writers are serialized by the repository lock.
            if index.insert(hash.clone()) {
                let written = cctx
                    .compress2(out_buf.as_mut_slice(), chunk)
                    .map_err(|error| anyhow::anyhow!("zstd compress2: {error:?}"))?;
                let compressed = &out_buf[..written];
                if let Some(key) = options.encryption_key.as_ref() {
                    atomic_write(&destination, &encrypt_bytes(compressed, key)?)?;
                } else {
                    atomic_write(&destination, compressed)?;
                }
                stored += 1;
            } else {
                reused += 1;
            }

            entry.chunks.push(ChunkRef {
                hash,
                size: chunk.len(),
                offset: start as i64,
            });
        }
        Ok(())
    };

    // mmap avoids an extra allocation for normal files. The fallback supports
    // filesystems that reject mmap and enables content-defined chunking too.
    let file = File::open(full)?;
    match unsafe { MmapOptions::new().map(&file) } {
        Ok(mmap) => process_data(&mmap)?,
        Err(_) => {
            let mut data = Vec::with_capacity(size.max(0) as usize);
            File::open(full)?.read_to_end(&mut data)?;
            process_data(&data)?;
        }
    }

    let bytes_read: i64 = entry.chunks.iter().map(|chunk| chunk.size as i64).sum();
    if bytes_read != size {
        bail!("source size changed while reading: {}", full.display());
    }

    Ok(ProcessResult {
        entry,
        stored,
        reused,
    })
}

fn now_id() -> String {
    Utc::now().format("%Y%m%d-%H%M%S-%9f").to_string()
}
fn hostname() -> String {
    hn::get()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "unknown".into())
}

fn do_backup(
    src: &Path,
    repo: &Path,
    label: Option<String>,
    exclude_patterns: &[String],
    options: &BackupOptions,
) -> Result<Snapshot> {
    if !src.is_dir() {
        bail!("backup source is not a directory: {}", src.display());
    }
    let canonical_src = fs::canonicalize(src)?;
    let canonical_repo = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    if canonical_repo.starts_with(&canonical_src) {
        bail!("repository must not be inside the backup source");
    }

    let _lock = acquire_repo_lock(repo)?;
    ensure_dir(&repo.join(CHUNKS_DIR))?;
    ensure_dir(&repo.join(MANIFESTS_DIR))?;
    let excludes = build_excludes(exclude_patterns)?;

    let mut snap = Snapshot {
        id: now_id(),
        version: VERSION.into(),
        source_dir: fs::canonicalize(src)
            .unwrap_or(src.to_path_buf())
            .to_string_lossy()
            .into(),
        host_name: hostname(),
        started: Utc::now().timestamp(),
        finished: 0,
        files: Vec::new(),
        total_files: 0,
        total_bytes: 0,
        stored_chunks: 0,
        reused_chunks: 0,
        label,
        chunking: options.chunking.as_str().into(),
        chunk_size: options.chunk_size,
        compression_level: options.compression_level,
        encrypted: options.encryption_key.is_some(),
    };

    // Thread-safe set of existing chunks (preload from repo)
    let index = build_chunk_index(repo);

    // Collect files before publishing any manifest. Traversal errors must fail
    // the backup instead of silently creating an incomplete snapshot.
    let mut files = Vec::new();
    for entry in WalkDir::new(src) {
        let entry = entry.with_context(|| format!("walk {}", src.display()))?;
        if entry.file_type().is_file() {
            let rel = entry.path().strip_prefix(src).with_context(|| {
                format!(
                    "make {} relative to {}",
                    entry.path().display(),
                    src.display()
                )
            })?;
            if !excludes.is_match(rel) {
                files.push((entry.path().to_path_buf(), rel.to_path_buf()));
            }
        }
    }

    let completed = AtomicUsize::new(0);
    let total = files.len();
    let results: Result<Vec<ProcessResult>> = files
        .par_iter()
        .map(|(full, rel)| {
            let result = process_file(full, rel, repo, &index, options)
                .with_context(|| format!("back up {}", full.display()));
            if options.progress {
                let current = completed.fetch_add(1, Ordering::Relaxed) + 1;
                eprintln!("[{current}/{total}] {}", rel.display());
            }
            result
        })
        .collect();

    for res in results? {
        snap.total_files += 1;
        snap.total_bytes += res.entry.size;
        snap.stored_chunks += res.stored;
        snap.reused_chunks += res.reused;
        snap.files.push(res.entry);
    }
    snap.files.sort_by(|left, right| left.path.cmp(&right.path));
    snap.finished = Utc::now().timestamp();

    let mp = manifest_path(repo, &snap.id);
    let mut manifest = serde_json::to_vec_pretty(&snap)?;
    manifest.push(b'\n');
    atomic_write(&mp, &manifest)?;
    println!(
        "Snapshot {} created. Files: {}, Bytes: {}, Chunks: stored={} reused={}",
        snap.id, snap.total_files, snap.total_bytes, snap.stored_chunks, snap.reused_chunks
    );
    Ok(snap)
}

fn load_snapshot(path: &Path) -> Result<Snapshot> {
    let f = File::open(path)?;
    let s: Snapshot = serde_json::from_reader(f)?;
    Ok(s)
}

fn read_snapshots(repo: &Path) -> Result<Vec<Snapshot>> {
    let dir = repo.join(MANIFESTS_DIR);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut snapshots = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext| ext == "json")
        {
            snapshots.push(
                load_snapshot(&entry.path())
                    .with_context(|| format!("load manifest {}", entry.path().display()))?,
            );
        }
    }
    snapshots.sort_by(|left, right| {
        right
            .started
            .cmp(&left.started)
            .then(right.id.cmp(&left.id))
    });
    Ok(snapshots)
}

fn list_snapshots(repo: &Path, as_json: bool) -> Result<()> {
    let snapshots = read_snapshots(repo)?;
    if as_json {
        serde_json::to_writer_pretty(io::stdout().lock(), &snapshots)?;
        println!();
        return Ok(());
    }
    if snapshots.is_empty() {
        println!("No snapshots found.");
        return Ok(());
    }
    for snapshot in snapshots {
        let label = snapshot
            .label
            .as_deref()
            .map(|value| format!(" | label={value}"))
            .unwrap_or_default();
        println!(
            "{}{} | started={} | files={} | bytes={} | chunks stored={} reused={} | {} {}",
            snapshot.id,
            label,
            chrono::DateTime::<Utc>::from_timestamp(snapshot.started, 0)
                .unwrap_or_else(Utc::now)
                .to_rfc3339(),
            snapshot.total_files,
            snapshot.total_bytes,
            snapshot.stored_chunks,
            snapshot.reused_chunks,
            snapshot.chunking,
            if snapshot.encrypted {
                "encrypted"
            } else {
                "plain"
            }
        );
    }
    Ok(())
}

fn read_chunk(repo: &Path, chunk: &ChunkRef, key: Option<&[u8; 32]>) -> Result<Vec<u8>> {
    let path = chunk_path(repo, &chunk.hash);
    let stored = fs::read(&path).with_context(|| format!("read chunk {}", path.display()))?;
    let compressed = if let Some(key) = key {
        decrypt_bytes(&stored, key).with_context(|| format!("decrypt chunk {}", chunk.hash))?
    } else {
        stored
    };
    let mut output = vec![0u8; chunk.size];
    let written = zstd_decompress(output.as_mut_slice(), &compressed)
        .map_err(|error| anyhow::anyhow!("decompress chunk {}: {error:?}", chunk.hash))?;
    if written != chunk.size {
        bail!(
            "chunk {} decompressed to {} bytes; expected {}",
            chunk.hash,
            written,
            chunk.size
        );
    }
    Ok(output)
}

fn safe_restore_path(dst: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!("unsafe path in manifest: {relative}");
    }
    Ok(dst.join(path))
}

fn do_restore(
    repo: &Path,
    id: &str,
    dst: &Path,
    conflict: ConflictPolicy,
    progress: bool,
    key: Option<[u8; 32]>,
) -> Result<()> {
    let snapshot = load_snapshot(&manifest_path(repo, id))?;
    ensure_dir(dst)?;
    let completed = AtomicUsize::new(0);
    let total = snapshot.files.len();
    snapshot
        .files
        .par_iter()
        .try_for_each(|file_entry| -> Result<()> {
            let output_path = safe_restore_path(dst, &file_entry.path)?;
            if output_path.exists() {
                match conflict {
                    ConflictPolicy::Error => {
                        bail!("destination already exists: {}", output_path.display())
                    }
                    ConflictPolicy::Skip => return Ok(()),
                    ConflictPolicy::Overwrite => {}
                }
            }
            if let Some(parent) = output_path.parent() {
                ensure_dir(parent)?;
            }
            let tmp = output_path.with_extension(format!(
                "tmp.{}.{}",
                std::process::id(),
                std::thread::current().name().unwrap_or("worker")
            ));
            {
                let mut output = File::create(&tmp)
                    .with_context(|| format!("create restore temp file {}", tmp.display()))?;
                #[cfg(unix)]
                output.set_permissions(fs::Permissions::from_mode(file_entry.mode & 0o777))?;
                for chunk in &file_entry.chunks {
                    output.write_all(&read_chunk(repo, chunk, key.as_ref())?)?;
                }
                output.flush()?;
            }
            let metadata = fs::metadata(&tmp)?;
            if metadata.len() != file_entry.size as u64 {
                bail!("restored size mismatch for {}", file_entry.path);
            }
            let mtime = FileTime::from_unix_time(file_entry.mod_time, 0);
            let _ = set_file_times(&tmp, FileTime::now(), mtime);
            fs::rename(&tmp, &output_path)
                .with_context(|| format!("publish restored file {}", output_path.display()))?;
            if progress {
                let current = completed.fetch_add(1, Ordering::Relaxed) + 1;
                eprintln!("[{current}/{total}] {}", file_entry.path);
            }
            Ok(())
        })?;
    println!("Restored snapshot {id} to {}", dst.display());
    Ok(())
}

fn do_verify(repo: &Path, id: &str, progress: bool, key: Option<[u8; 32]>) -> Result<()> {
    let snapshot = load_snapshot(&manifest_path(repo, id))?;
    let mut chunks = HashMap::<String, usize>::new();
    for file_entry in &snapshot.files {
        for chunk in &file_entry.chunks {
            chunks.entry(chunk.hash.clone()).or_insert(chunk.size);
        }
    }
    let completed = AtomicUsize::new(0);
    let total = chunks.len();
    let failures: Vec<String> = chunks
        .par_iter()
        .filter_map(|(hash, size)| {
            let chunk = ChunkRef {
                hash: hash.clone(),
                size: *size,
                offset: 0,
            };
            let failure = match read_chunk(repo, &chunk, key.as_ref()) {
                Ok(data) if sha256_hex(&data) == *hash => None,
                Ok(_) => Some(format!("{hash}: SHA-256 mismatch")),
                Err(error) => Some(format!("{hash}: {error:#}")),
            };
            if progress {
                let current = completed.fetch_add(1, Ordering::Relaxed) + 1;
                eprintln!("[{current}/{total}] {hash}");
            }
            failure
        })
        .collect();
    if failures.is_empty() {
        println!("Snapshot {id}: {total} unique chunks verified.");
        Ok(())
    } else {
        for failure in &failures {
            eprintln!("corrupt: {failure}");
        }
        bail!(
            "snapshot {id}: {} corrupt or missing chunks",
            failures.len()
        )
    }
}

#[derive(Serialize)]
struct RepoStats {
    snapshots: usize,
    files_across_snapshots: u64,
    logical_bytes_across_snapshots: u64,
    referenced_chunks: usize,
    stored_chunks: usize,
    stored_bytes: u64,
    unreferenced_chunks: usize,
}

fn repository_stats(repo: &Path) -> Result<RepoStats> {
    let snapshots = read_snapshots(repo)?;
    let mut referenced = HashSet::new();
    let mut files = 0u64;
    let mut logical_bytes = 0u64;
    for snapshot in &snapshots {
        files += snapshot.total_files.max(0) as u64;
        logical_bytes += snapshot.total_bytes.max(0) as u64;
        for file_entry in &snapshot.files {
            for chunk in &file_entry.chunks {
                referenced.insert(chunk.hash.clone());
            }
        }
    }
    let mut stored_chunks = 0usize;
    let mut stored_bytes = 0u64;
    let mut unreferenced = 0usize;
    let chunks_root = repo.join(CHUNKS_DIR);
    if chunks_root.exists() {
        for entry in WalkDir::new(&chunks_root) {
            let entry = entry?;
            if entry.file_type().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "zst")
            {
                stored_chunks += 1;
                stored_bytes += entry.metadata()?.len();
                if let Some(hash) = entry.path().file_stem().and_then(|stem| stem.to_str()) {
                    if !referenced.contains(hash) {
                        unreferenced += 1;
                    }
                }
            }
        }
    }
    Ok(RepoStats {
        snapshots: snapshots.len(),
        files_across_snapshots: files,
        logical_bytes_across_snapshots: logical_bytes,
        referenced_chunks: referenced.len(),
        stored_chunks,
        stored_bytes,
        unreferenced_chunks: unreferenced,
    })
}

fn print_stats(repo: &Path, as_json: bool) -> Result<()> {
    let stats = repository_stats(repo)?;
    if as_json {
        serde_json::to_writer_pretty(io::stdout().lock(), &stats)?;
        println!();
    } else {
        println!("Snapshots:              {}", stats.snapshots);
        println!("Files across snapshots: {}", stats.files_across_snapshots);
        println!(
            "Logical bytes:          {}",
            stats.logical_bytes_across_snapshots
        );
        println!("Referenced chunks:      {}", stats.referenced_chunks);
        println!("Stored chunks:          {}", stats.stored_chunks);
        println!("Stored bytes:           {}", stats.stored_bytes);
        println!("Unreferenced chunks:    {}", stats.unreferenced_chunks);
    }
    Ok(())
}

fn delete_snapshot(repo: &Path, id: &str, apply: bool) -> Result<()> {
    let path = manifest_path(repo, id);
    if !path.exists() {
        bail!("snapshot not found: {id}");
    }
    if apply {
        let _lock = acquire_repo_lock(repo)?;
        fs::remove_file(&path)?;
        println!("Deleted snapshot {id}. Run gc --apply to reclaim unreferenced chunks.");
    } else {
        println!("Would delete snapshot {id}. Re-run with --apply to confirm.");
    }
    Ok(())
}

fn referenced_hashes(repo: &Path) -> Result<HashSet<String>> {
    let mut hashes = HashSet::new();
    for snapshot in read_snapshots(repo)? {
        for file_entry in snapshot.files {
            for chunk in file_entry.chunks {
                hashes.insert(chunk.hash);
            }
        }
    }
    Ok(hashes)
}

fn garbage_collect(repo: &Path, apply: bool) -> Result<()> {
    let _lock = apply.then(|| acquire_repo_lock(repo)).transpose()?;
    let referenced = referenced_hashes(repo)?;
    let mut candidates = Vec::new();
    let mut bytes = 0u64;
    let chunks_root = repo.join(CHUNKS_DIR);
    if chunks_root.exists() {
        for entry in WalkDir::new(&chunks_root) {
            let entry = entry?;
            if entry.file_type().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "zst")
            {
                let hash = entry
                    .path()
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or_default();
                if !referenced.contains(hash) {
                    bytes += entry.metadata()?.len();
                    candidates.push(entry.path().to_path_buf());
                }
            }
        }
    }
    if apply {
        for path in &candidates {
            fs::remove_file(path)?;
        }
        println!("Removed {} chunks ({} bytes).", candidates.len(), bytes);
    } else {
        println!(
            "Would remove {} chunks ({} bytes). Re-run with --apply to confirm.",
            candidates.len(),
            bytes
        );
    }
    Ok(())
}

fn prune_snapshots(
    repo: &Path,
    keep_last: usize,
    older_than_days: Option<u64>,
    apply: bool,
) -> Result<()> {
    let snapshots = read_snapshots(repo)?;
    let cutoff = older_than_days.map(|days| Utc::now().timestamp() - (days as i64 * 86_400));
    let candidates: Vec<_> = snapshots
        .iter()
        .enumerate()
        .filter(|(index, snapshot)| {
            *index >= keep_last && cutoff.is_none_or(|cutoff| snapshot.started < cutoff)
        })
        .collect();
    for (_, snapshot) in &candidates {
        println!(
            "{} {}",
            if apply { "delete" } else { "would delete" },
            snapshot.id
        );
    }
    if apply {
        let _lock = acquire_repo_lock(repo)?;
        for (_, snapshot) in &candidates {
            fs::remove_file(manifest_path(repo, &snapshot.id))?;
        }
    } else if !candidates.is_empty() {
        println!("Re-run with --apply to confirm.");
    }
    println!("{} snapshot(s) selected.", candidates.len());
    Ok(())
}

fn recover_repository(repo: &Path) -> Result<()> {
    let mut removed = 0usize;
    let lock = repo.join(LOCK_FILE);
    if lock.exists() {
        fs::remove_file(&lock)?;
        removed += 1;
    }
    for entry in WalkDir::new(repo) {
        let entry = entry?;
        if entry.file_type().is_file() && entry.file_name().to_string_lossy().contains(".tmp.") {
            fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    println!("Recovery removed {removed} stale lock/temp file(s).");
    Ok(())
}

fn mirror_repository(source: &Path, destination: &Path) -> Result<usize> {
    ensure_dir(destination)?;
    let mut copied = 0usize;
    for entry in WalkDir::new(source) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry.path().strip_prefix(source)?;
        let name = entry.file_name().to_string_lossy();
        if name == LOCK_FILE || name.contains(".tmp.") {
            continue;
        }
        let target = destination.join(relative);
        let should_copy = match fs::metadata(&target) {
            Ok(metadata) => metadata.len() != entry.metadata()?.len(),
            Err(_) => true,
        };
        if should_copy {
            atomic_write(&target, &fs::read(entry.path())?)?;
            copied += 1;
        }
    }
    Ok(copied)
}

fn sync_repository(repo: &Path, remote: &Path, direction: SyncDirection) -> Result<()> {
    let (source, destination) = match direction {
        SyncDirection::Push => (repo, remote),
        SyncDirection::Pull => (remote, repo),
    };
    if !source.exists() {
        bail!("sync source does not exist: {}", source.display());
    }
    let _lock = acquire_repo_lock(destination)?;
    let copied = mirror_repository(source, destination)?;
    println!(
        "Synchronized {copied} file(s) to {}.",
        destination.display()
    );
    Ok(())
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn print_schedule(src: &Path, repo: &Path, every_minutes: u64) -> Result<()> {
    if every_minutes == 0 {
        bail!("--every-minutes must be greater than zero");
    }
    let executable = env::current_exe()?;
    let schedule = match every_minutes {
        1..=59 => format!("*/{every_minutes} * * * *"),
        60..=1_380 if every_minutes.is_multiple_of(60) => {
            format!("0 */{} * * *", every_minutes / 60)
        }
        1_440 => "0 2 * * *".into(),
        10_080 => "0 2 * * 0".into(),
        _ => bail!(
            "unsupported cron interval; use 1-59 minutes, whole hours, 1440 (daily), or 10080 (weekly)"
        ),
    };
    println!("Add this line with `crontab -e`:");
    println!(
        "{} {} backup --src {} --repo {} >> {}/minibackup.log 2>&1",
        schedule,
        shell_quote(&executable),
        shell_quote(src),
        shell_quote(repo),
        shell_quote(repo)
    );
    Ok(())
}

fn run_tui(repo: &Path) -> Result<()> {
    println!("minibackup interactive console — commands: list, stats, verify <id>, gc, quit");
    let stdin = io::stdin();
    loop {
        print!("minibackup> ");
        io::stdout().flush()?;
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let parts: Vec<_> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["list"] => list_snapshots(repo, false)?,
            ["stats"] => print_stats(repo, false)?,
            ["verify", id] => {
                let config = load_repo_config(repo)?;
                let key = encryption_key(&config, None)?;
                do_verify(repo, id, true, key)?;
            }
            ["gc"] => garbage_collect(repo, false)?,
            ["quit" | "exit"] => break,
            [] => {}
            _ => println!("unknown command"),
        }
    }
    Ok(())
}

fn init_repository(repo: &Path, encrypt: bool, password_file: Option<&Path>) -> Result<()> {
    ensure_dir(repo)?;
    let _lock = acquire_repo_lock(repo)?;
    if config_path(repo).exists() {
        bail!("repository is already initialized: {}", repo.display());
    }
    let (salt, key_check) = if encrypt {
        let password = read_password(password_file)?;
        let mut salt = [0u8; 16];
        rand_bytes(&mut salt)?;
        let mut key = [0u8; 32];
        pbkdf2_hmac(
            &password,
            &salt,
            PBKDF2_ROUNDS,
            MessageDigest::sha256(),
            &mut key,
        )?;
        let mut check_input = Vec::with_capacity(key.len() + salt.len());
        check_input.extend_from_slice(&key);
        check_input.extend_from_slice(&salt);
        (Some(hex::encode(salt)), Some(sha256_hex(&check_input)))
    } else {
        (None, None)
    };
    write_repo_config(
        repo,
        &RepoConfig {
            format_version: 1,
            encrypted: encrypt,
            salt,
            key_check,
        },
    )?;
    ensure_dir(&repo.join(CHUNKS_DIR))?;
    ensure_dir(&repo.join(MANIFESTS_DIR))?;
    println!(
        "Initialized {} repository at {}.",
        if encrypt { "encrypted" } else { "plain" },
        repo.display()
    );
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Commands::Init {
            repo,
            encrypt,
            password_file,
        } => init_repository(&repo, encrypt, password_file.as_deref())?,
        Commands::Backup {
            src,
            repo,
            label,
            excludes,
            progress,
            chunking,
            chunk_size,
            compression_level,
            password_file,
        } => {
            ensure_dir(&repo)?;
            let config = load_repo_config(&repo)?;
            if !config_path(&repo).exists() {
                write_repo_config(&repo, &config)?;
            }
            let options = BackupOptions {
                chunking,
                chunk_size,
                compression_level,
                progress,
                encryption_key: encryption_key(&config, password_file.as_deref())?,
            };
            do_backup(&src, &repo, label, &excludes, &options)?;
        }
        Commands::List { repo, json } => list_snapshots(&repo, json)?,
        Commands::Restore {
            repo,
            snapshot,
            dst,
            conflict,
            progress,
            password_file,
        } => {
            let config = load_repo_config(&repo)?;
            let key = encryption_key(&config, password_file.as_deref())?;
            do_restore(&repo, &snapshot, &dst, conflict, progress, key)?;
        }
        Commands::Verify {
            repo,
            snapshot,
            progress,
            password_file,
        } => {
            let config = load_repo_config(&repo)?;
            let key = encryption_key(&config, password_file.as_deref())?;
            do_verify(&repo, &snapshot, progress, key)?;
        }
        Commands::Stats { repo, json } => print_stats(&repo, json)?,
        Commands::Delete {
            repo,
            snapshot,
            apply,
        } => delete_snapshot(&repo, &snapshot, apply)?,
        Commands::Gc { repo, apply } => garbage_collect(&repo, apply)?,
        Commands::Prune {
            repo,
            keep_last,
            older_than_days,
            apply,
        } => prune_snapshots(&repo, keep_last, older_than_days, apply)?,
        Commands::Recover { repo } => recover_repository(&repo)?,
        Commands::Sync {
            repo,
            remote,
            direction,
        } => sync_repository(&repo, &remote, direction)?,
        Commands::Schedule {
            src,
            repo,
            every_minutes,
        } => print_schedule(&src, &repo, every_minutes)?,
        Commands::Tui { repo } => run_tui(&repo)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_defined_ranges_cover_input_without_gaps() {
        let data: Vec<u8> = (0..300_000).map(|index| (index % 251) as u8).collect();
        let ranges = chunk_ranges(&data, ChunkingMode::Cdc, 32_768).unwrap();
        assert_eq!(ranges.first().unwrap().0, 0);
        assert_eq!(ranges.last().unwrap().1, data.len());
        for window in ranges.windows(2) {
            assert_eq!(window[0].1, window[1].0);
        }
        assert!(ranges.iter().all(|(start, end)| end - start <= 65_536));
    }

    #[test]
    fn encrypted_chunks_authenticate_and_round_trip() {
        let key = [7u8; 32];
        let encrypted = encrypt_bytes(b"backup payload", &key).unwrap();
        assert_eq!(&encrypted[..4], ENCRYPTION_MAGIC);
        assert_eq!(decrypt_bytes(&encrypted, &key).unwrap(), b"backup payload");
        assert!(decrypt_bytes(&encrypted, &[8u8; 32]).is_err());
    }

    #[test]
    fn restore_rejects_parent_traversal() {
        assert!(safe_restore_path(Path::new("/tmp/output"), "../escape").is_err());
        assert!(safe_restore_path(Path::new("/tmp/output"), "/absolute").is_err());
        assert!(safe_restore_path(Path::new("/tmp/output"), "safe/file").is_ok());
    }
}
