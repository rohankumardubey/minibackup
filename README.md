# minibackup

`minibackup` is a small content-addressed backup system with interoperable C++,
C, and Rust implementations. The Rust implementation is the full-featured
reference CLI; the native implementations remain compact, fast versions of the
core backup format.

> [!WARNING]
> This project is still under active development. Test restores regularly and
> keep an independent copy of important data.

## Features

- Deduplicated, Zstandard-compressed, SHA-256-addressed chunks
- Fixed-size or content-defined chunking
- Parallel backup, restore, and integrity verification
- Snapshot labels and glob exclusions
- Configurable chunk size and compression level
- Repository statistics with text or JSON output
- Safe restore conflict policies and manifest path validation
- Snapshot deletion, retention pruning, and dry-run garbage collection
- Repository locking and interrupted-operation recovery
- Optional AES-256-GCM authenticated encryption with PBKDF2 key derivation
- Filesystem or mounted-volume repository synchronization
- Cron schedule generation and an interactive terminal console

### Implementation support

| Capability | Rust | C++ | C |
| --- | :---: | :---: | :---: |
| Backup, list, restore | Yes | Yes | Yes |
| SHA-256 content verification | Yes | Yes | Yes |
| Read shared unencrypted repositories | Yes | Yes | Yes |
| Labels, exclusions, progress | Yes | — | — |
| Parallel restore and verify | Yes | Verify | — |
| CDC and configurable compression | Yes | Read | Read |
| Stats, delete, prune, GC, recovery | Yes | — | — |
| Encryption, sync, schedule, TUI | Yes | — | — |

The manifest records each chunk’s actual size, so C and C++ can restore plain
repositories created with Rust’s content-defined chunker. Encrypted repositories
must currently be accessed with the Rust CLI.

## Install dependencies

On macOS with Homebrew:

```bash
brew install openssl@3 zstd jansson nlohmann-json rust
```

On Ubuntu or Debian:

```bash
sudo apt-get update
sudo apt-get install -y \
  build-essential pkg-config libssl-dev libzstd-dev \
  libjansson-dev nlohmann-json3-dev cargo
```

## Build

Build the full Rust CLI:

```bash
cargo build --release --manifest-path minibackup-rs/Cargo.toml
```

The binary is written to `minibackup-rs/target/release/minibackup-rs`.

To build all implementations and run a small benchmark:

```bash
FILE_SIZE_MB=8 FILES_COMP=1 FILES_RAND=1 RUNS=1 ./bench.sh
```

Running `./bench.sh` without overrides creates a 1 GiB source dataset and a
modified copy. Each cold run gets a clean repository; each incremental run is
seeded consistently from the original dataset.

## Quick start

Set a convenient variable for the examples:

```bash
MB=./minibackup-rs/target/release/minibackup-rs
```

Initialize a plain repository and create a labeled snapshot:

```bash
$MB init --repo ./backup-repo

$MB backup \
  --src "$HOME/Documents" \
  --repo ./backup-repo \
  --label "before-upgrade" \
  --exclude '**/.DS_Store' \
  --exclude '**/target/**' \
  --progress
```

`init` is optional for plain repositories; the first backup initializes one
automatically.

List and inspect the repository:

```bash
$MB list --repo ./backup-repo
$MB list --repo ./backup-repo --json
$MB stats --repo ./backup-repo
```

Verify actual chunk contents, not just their presence:

```bash
$MB verify \
  --repo ./backup-repo \
  --snapshot 20260820-120000-123456789 \
  --progress
```

Restore fails if a destination file already exists unless a different conflict
policy is selected:

```bash
$MB restore \
  --repo ./backup-repo \
  --snapshot 20260820-120000-123456789 \
  --dst ./restored \
  --conflict error \
  --progress

# Other policies:
# --conflict skip
# --conflict overwrite
```

## Chunking and compression

Fixed 1 MiB chunks remain the default and are ideal for comparing the three
implementations:

```bash
$MB backup --src ./data --repo ./backup-repo
```

Content-defined chunking retains more deduplication when bytes are inserted or
removed within a file:

```bash
$MB backup \
  --src ./data \
  --repo ./backup-repo \
  --chunking cdc \
  --chunk-size 1048576 \
  --compression-level 3
```

`--chunk-size` is the exact size for fixed chunking and the target size for CDC.
Compression levels use Zstandard’s `-7` through `22` range.

## Encrypted repositories

Encryption is repository-wide and must be selected during initialization. Each
compressed chunk is encrypted independently with AES-256-GCM. The plaintext
SHA-256 remains the chunk identifier so deduplication continues to work.

Use a password file:

```bash
$MB init \
  --repo ./private-repo \
  --encrypt \
  --password-file /secure/path/minibackup-password

$MB backup \
  --src "$HOME/Documents" \
  --repo ./private-repo \
  --password-file /secure/path/minibackup-password
```

Or set `MINIBACKUP_PASSWORD` for a single process:

```bash
MINIBACKUP_PASSWORD='use-a-password-manager' \
  $MB verify --repo ./private-repo --snapshot <id>
```

Passwords are processed with PBKDF2-HMAC-SHA256 using a random repository salt.
The repository stores a password verifier so an incorrect password is rejected
before new chunks can be written. The password itself is never stored.

## Retention and garbage collection

Destructive commands are dry-run by default:

```bash
$MB delete --repo ./backup-repo --snapshot <id>
$MB prune --repo ./backup-repo --keep-last 10 --older-than-days 30
$MB gc --repo ./backup-repo
```

Review the output, then repeat with `--apply`:

```bash
$MB prune --repo ./backup-repo --keep-last 10 --older-than-days 30 --apply
$MB gc --repo ./backup-repo --apply
```

Deleting or pruning removes manifests. `gc --apply` performs the separate step
of deleting chunks no remaining manifest references.

## Recovery, synchronization, and scheduling

If a process was killed and left a lock or temporary file behind, first confirm
that no backup process is still running, then use:

```bash
$MB recover --repo ./backup-repo
```

Synchronize to another directory, external drive, or mounted remote volume:

```bash
$MB sync --repo ./backup-repo --remote /Volumes/Backup/minibackup --direction push
$MB sync --repo ./backup-repo --remote /Volumes/Backup/minibackup --direction pull
```

Synchronization is additive: it copies missing or changed repository files and
does not delete files at the destination.

Generate a cron entry for hourly, daily, weekly, or minute-based backups:

```bash
$MB schedule --src "$HOME/Documents" --repo ./backup-repo --every-minutes 1440
```

Open the interactive console:

```bash
$MB tui --repo ./backup-repo
```

The console supports `list`, `stats`, `verify <id>`, `gc`, and `quit`.

## Repository format

- Chunk identity: lowercase SHA-256 of the uncompressed bytes
- Chunk compression: Zstandard
- Plain chunk path: `chunks/<first-two-hash-chars>/<hash>.zst`
- Snapshot manifests: `manifests/<snapshot-id>.json`
- Repository settings: `config.json`
- Encrypted chunk framing: `MBE1`, 12-byte nonce, 16-byte GCM tag, ciphertext

Manifests include file paths, sizes, permissions, modification times, ordered
chunk references, chunking settings, compression level, label, and encryption
status. New fields have defaults so existing manifests remain readable.

## Benchmark options

| Variable | Default | Meaning |
| --- | ---: | --- |
| `FILE_SIZE_MB` | `256` | Size of each generated file |
| `FILES_COMP` | `2` | Number of zero-filled files |
| `FILES_RAND` | `2` | Number of deterministic pseudo-random files |
| `RUNS` | `2` | Timed repetitions; the fastest is reported |
| `BENCH_ROOT` | `./bench_workspace` | Generated data and repositories |
| `CPP_BIN`, `C_BIN`, `RS_BIN` | built-in paths | Override implementation binaries |

## Current limitations

- Encryption and repository-management commands are currently Rust-only.
- Filesystem sync expects a local or mounted path; native S3/SSH transports are
  not bundled.
- Empty directories, symlinks, ACLs, and extended attributes are not preserved.
- The CDC fallback reads a file into memory on filesystems that reject `mmap`.
- Schedule generation prints a cron entry but does not modify the user’s
  crontab automatically.

## License

Licensed under the [MIT License](LICENSE).
