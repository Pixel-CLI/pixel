// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Immutable on-disk gram shard.
//!
//! Single-file format, mmapped read side, atomic publish (tmp + fsync +
//! rename). Layout (all integers little-endian):
//!
//! ```text
//! header (fixed 192 bytes):
//!   magic  b"GPXSHARD"                            8
//!   version u32                                   4
//!   reserved u32                                  4
//!   commit_oid [u8; 40]  (hex, zero-padded)      40
//!   extractor_id [u8; 64] (utf8, zero-padded)    64
//!   file_count u32                                4
//!   gram_count u64                                8
//!   files_off u64, files_len u64                 16
//!   lookup_off u64, lookup_len u64               16
//!   postings_off u64, postings_len u64           16
//!   padding to 192
//! files:    per file: u32 path_len, path bytes
//! v2 text shards: one SHA-256 per file ID, between files and lookup.
//! lookup:   gram_count records of 20 bytes: u64 hash, u64 postings_off(rel), u32 postings_len
//!           sorted by hash — binary-searched via mmap
//! postings: delta-varint (LEB128) encoded sorted file-id lists
//! ```
//!
//! Only the whole file is mmapped; queries touch the lookup section via
//! binary search and decode one posting run. Storing gram *hashes* (never
//! gram bytes) is safe: a collision can only widen the candidate set, and
//! regex verification is authoritative.

use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use memmap2::Mmap;

pub const MAGIC: &[u8; 8] = b"GPXSHARD";
pub const VERSION: u32 = 1;
pub(crate) const TEXT_VERSION: u32 = 2;
pub(crate) type ContentDigest = [u8; 32];

pub(crate) fn content_digest(content: &[u8]) -> ContentDigest {
    use sha2::{Digest, Sha256};
    Sha256::digest(content).into()
}
const HEADER_LEN: usize = 192;
const LOOKUP_RECORD: usize = 20;
/// Safety caps to prevent OOM / overflow on malformed shards. A real shard
/// for a large monorepo might have ~1M files and ~10M grams; these caps are
/// well above that while still blocking absurd header values.
const MAX_FILE_COUNT: u32 = 1_000_000;
const MAX_GRAM_COUNT: u64 = 268_435_456; // 256M grams
const MAX_PATH_LEN: usize = 4096;

#[derive(Debug)]
pub enum ShardError {
    Io(io::Error),
    Corrupt(&'static str),
    VersionMismatch { found: u32 },
}

impl From<io::Error> for ShardError {
    fn from(e: io::Error) -> Self {
        ShardError::Io(e)
    }
}

impl std::fmt::Display for ShardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShardError::Io(e) => write!(f, "shard io error: {e}"),
            ShardError::Corrupt(what) => write!(f, "corrupt shard: {what}"),
            ShardError::VersionMismatch { found } => {
                write!(f, "shard version {found} != supported {VERSION}")
            }
        }
    }
}

impl std::error::Error for ShardError {}

// --- varint (LEB128, u32) ---

#[inline]
pub fn write_varint(buf: &mut Vec<u8>, mut v: u32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            buf.push(byte);
            break;
        }
        buf.push(byte | 0x80);
    }
}

#[inline]
pub fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let mut v: u32 = 0;
    let mut shift = 0;
    loop {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        // The fifth byte holds the last 4 bits of a u32 (7 * 4 = 28) and
        // ends the varint: anything above 0x0f cannot come from
        // `write_varint`, and its extra bits would be shifted out unseen.
        if shift == 28 && byte > 0x0f {
            return None;
        }
        v |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift >= 35 {
            return None;
        }
    }
}

// --- builder ---

/// The hasher of the test-only gram map. Its keys are already xxh3 hashes
/// (`gram_hash`), spread over all 64 bits, so the map uses them as they are
/// instead of hashing them a second time with SipHash.
#[cfg(test)]
#[derive(Default)]
struct GramKeyHasher(u64);

#[cfg(test)]
impl std::hash::Hasher for GramKeyHasher {
    // The map's keys are u64: std hashes them through `write_u64`, never
    // here, so no mutation of this body can reach a build.
    #[cfg_attr(test, mutants::skip)]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }

    fn write_u64(&mut self, key: u64) {
        self.0 = key;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// (gram hash, file id) pairs held in memory before a sorted run spills to
/// disk. 8 Mi pairs is 128 MiB of 16-byte tuples: together with the merge
/// buffers this is the builder's whole memory budget, whatever the size of
/// the tree being indexed.
pub const DEFAULT_RUN_PAIRS: usize = 8 * 1024 * 1024;

/// One spilled pair on disk: u64 gram hash, u32 file id, little-endian.
const RUN_RECORD: usize = 12;
/// Buffer per sorted run during the merge.
const MERGE_BUF: usize = 64 * 1024;

/// Monotonic suffix so concurrent builders never share a spill file name.
static SPILL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A temporary file that is removed when dropped, on success and on error.
struct SpillFile(PathBuf);

impl Drop for SpillFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// One sorted source of (gram hash, file id) pairs during the merge.
enum PairSource {
    Memory(std::vec::IntoIter<(u64, u32)>),
    Disk(BufReader<fs::File>),
}

impl PairSource {
    fn next_pair(&mut self) -> io::Result<Option<(u64, u32)>> {
        match self {
            PairSource::Memory(it) => Ok(it.next()),
            PairSource::Disk(reader) => {
                let mut rec = [0u8; RUN_RECORD];
                match reader.read_exact(&mut rec) {
                    Ok(()) => {
                        let mut hash = [0u8; 8];
                        hash.copy_from_slice(&rec[..8]);
                        let mut id = [0u8; 4];
                        id.copy_from_slice(&rec[8..]);
                        Ok(Some((u64::from_le_bytes(hash), u32::from_le_bytes(id))))
                    }
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
                    Err(e) => Err(e),
                }
            }
        }
    }
}

/// Builds a shard with bounded memory.
///
/// Postings are accumulated as (gram hash, file id) pairs. Whenever the
/// buffer reaches `run_pairs`, it is sorted and spilled to a run file in
/// `spill_dir`. [`ShardBuilder::write`] merges the runs in gram order and
/// streams the lookup and postings sections through temporary files, so peak
/// memory is the pair budget plus one buffer per run, and the disk, not the
/// heap, holds the rest. The output bytes are identical to an in-memory build.
pub struct ShardBuilder {
    /// Unsorted (gram hash, file id) pairs of the current run.
    pairs: Vec<(u64, u32)>,
    run_pairs: usize,
    /// Disk directory for runs and merge sections. Never tmpfs.
    spill_dir: PathBuf,
    /// Sorted runs already on disk.
    runs: Vec<SpillFile>,
    /// First spill failure. `add_file` cannot return it, so `write` does.
    spill_error: Option<io::Error>,
    files: Vec<String>,
    digests: Vec<ContentDigest>,
    extractor_id: String,
    commit_oid: Option<String>,
}

/// The cache's spill directory, or the system temp directory when no cache
/// directory can be determined.
#[cfg(not(test))]
#[cfg_attr(test, mutants::skip)] // compiled out of this crate's tests: nothing there can observe it
fn default_spill_dir() -> PathBuf {
    crate::cache::spill_dir().unwrap_or_else(std::env::temp_dir)
}

/// Under this crate's tests, a per-process directory that no test owns.
/// The cache tests repoint the process-global `XDG_CACHE_HOME` at scratch
/// directories they delete (or at a file), so a shard written by a parallel
/// test lost its spill directory mid-write: `prop_shard_roundtrip` failed
/// with `NotFound` under the release job's single-process `cargo test`.
#[cfg(test)]
fn default_spill_dir() -> PathBuf {
    std::env::temp_dir().join(format!("pixel-index-test-spill-{}", std::process::id()))
}

impl ShardBuilder {
    /// A builder that spills to the cache's spill directory (or the system
    /// temp directory when no cache directory can be determined).
    pub fn new(extractor_id: &str) -> Self {
        Self::with_spill(extractor_id, default_spill_dir(), DEFAULT_RUN_PAIRS)
    }

    /// A builder with an explicit spill directory and run budget. Tests use
    /// a tiny budget to force many runs.
    pub fn with_spill(extractor_id: &str, spill_dir: PathBuf, run_pairs: usize) -> Self {
        Self {
            pairs: Vec::new(),
            run_pairs: run_pairs.max(1),
            spill_dir,
            runs: Vec::new(),
            spill_error: None,
            files: Vec::new(),
            digests: Vec::new(),
            extractor_id: extractor_id.to_string(),
            commit_oid: None,
        }
    }

    pub fn set_commit_oid(&mut self, oid: &str) {
        self.commit_oid = Some(oid.to_string());
    }

    /// Register a file and its (pre-deduped or not) gram hashes.
    /// Returns the assigned file id.
    pub fn add_file(&mut self, path: &str, mut hashes: Vec<u64>) -> u32 {
        let id = self.files.len() as u32;
        self.files.push(path.to_string());
        hashes.sort_unstable();
        hashes.dedup();
        self.pairs.extend(hashes.into_iter().map(|h| (h, id)));
        if self.pairs.len() >= self.run_pairs
            && self.spill_error.is_none()
            && let Err(error) = self.spill_run()
        {
            self.spill_error = Some(error);
        }
        id
    }

    fn unique_path(&self, suffix: &str) -> PathBuf {
        let seq = SPILL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.spill_dir
            .join(format!(".pixel-{}-{seq}.{suffix}", std::process::id()))
    }

    /// Sort the current pairs and write them as one run file.
    fn spill_run(&mut self) -> io::Result<()> {
        if self.pairs.is_empty() {
            return Ok(());
        }
        self.pairs.sort_unstable();
        // Recreate the directory if it was removed since the builder was
        // created: spill files are only ever needed for the build in progress.
        pixel_git::sidecar::private_dir(&self.spill_dir)?;
        let run = SpillFile(self.unique_path("run"));
        {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&run.0)?;
            let mut w = BufWriter::new(file);
            let mut rec = [0u8; RUN_RECORD];
            for &(hash, id) in &self.pairs {
                rec[..8].copy_from_slice(&hash.to_le_bytes());
                rec[8..].copy_from_slice(&id.to_le_bytes());
                w.write_all(&rec)?;
            }
            w.flush()?;
        }
        self.pairs.clear();
        self.runs.push(run);
        Ok(())
    }

    /// Write the shard to `dest` atomically (tmp + fsync + rename).
    pub fn write(self, dest: &Path) -> Result<(), ShardError> {
        self.write_version(dest, VERSION)
    }

    pub(crate) fn add_text_file(&mut self, path: &str, hashes: Vec<u64>, digest: ContentDigest) {
        self.add_file(path, hashes);
        self.digests.push(digest);
    }

    pub(crate) fn write_text(self, dest: &Path) -> Result<(), ShardError> {
        assert_eq!(self.digests.len(), self.files.len());
        self.write_version(dest, TEXT_VERSION)
    }

    fn write_version(mut self, dest: &Path, version: u32) -> Result<(), ShardError> {
        let tmp: PathBuf = dest.with_extension("tmp");
        if let Some(parent) = dest.parent() {
            // Owner-only (0700), and never created or chmodded through a
            // link.
            pixel_git::sidecar::private_dir(parent)?;
        }
        match fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(ShardError::Io(error)),
        }
        if let Some(error) = self.spill_error.take() {
            return Err(ShardError::Io(error));
        }

        // Merge every run plus the in-memory tail into sorted-by-gram
        // lookup and postings sections, each written to its own temp file.
        pixel_git::sidecar::private_dir(&self.spill_dir)?;
        let lookup_tmp = SpillFile(self.unique_path("lookup"));
        let postings_tmp = SpillFile(self.unique_path("postings"));
        let (gram_count, postings_len) = {
            self.pairs.sort_unstable();
            let mut sources = Vec::with_capacity(self.runs.len() + 1);
            sources.push(PairSource::Memory(
                std::mem::take(&mut self.pairs).into_iter(),
            ));
            for run in &self.runs {
                sources.push(PairSource::Disk(BufReader::with_capacity(
                    MERGE_BUF,
                    fs::File::open(&run.0)?,
                )));
            }
            let mut lookup = BufWriter::new(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lookup_tmp.0)?,
            );
            let mut postings = BufWriter::new(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&postings_tmp.0)?,
            );
            let counts = merge_pairs(sources, &mut lookup, &mut postings)?;
            lookup.flush()?;
            postings.flush()?;
            counts
        };

        {
            let file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            let mut w = BufWriter::new(file);

            let mut files_buf: Vec<u8> = Vec::new();
            for path in &self.files {
                files_buf.extend_from_slice(&(path.len() as u32).to_le_bytes());
                files_buf.extend_from_slice(path.as_bytes());
            }
            let lookup_len = gram_count * LOOKUP_RECORD as u64;

            let files_off = HEADER_LEN as u64;
            let lookup_off = files_off + files_buf.len() as u64 + self.digests.len() as u64 * 32;
            let postings_off = lookup_off + lookup_len;

            let mut header = [0u8; HEADER_LEN];
            header[0..8].copy_from_slice(MAGIC);
            header[8..12].copy_from_slice(&version.to_le_bytes());
            // 12..16 reserved
            let oid = self.commit_oid.as_deref().unwrap_or("");
            let oid_bytes = oid.as_bytes();
            header[16..16 + oid_bytes.len().min(40)]
                .copy_from_slice(&oid_bytes[..oid_bytes.len().min(40)]);
            let ex = self.extractor_id.as_bytes();
            header[56..56 + ex.len().min(64)].copy_from_slice(&ex[..ex.len().min(64)]);
            header[120..124].copy_from_slice(&(self.files.len() as u32).to_le_bytes());
            header[124..132].copy_from_slice(&gram_count.to_le_bytes());
            header[132..140].copy_from_slice(&files_off.to_le_bytes());
            header[140..148].copy_from_slice(&(files_buf.len() as u64).to_le_bytes());
            header[148..156].copy_from_slice(&lookup_off.to_le_bytes());
            header[156..164].copy_from_slice(&lookup_len.to_le_bytes());
            header[164..172].copy_from_slice(&postings_off.to_le_bytes());
            header[172..180].copy_from_slice(&postings_len.to_le_bytes());

            w.write_all(&header)?;
            w.write_all(&files_buf)?;
            w.write_all(self.digests.as_flattened())?;
            io::copy(&mut BufReader::new(fs::File::open(&lookup_tmp.0)?), &mut w)?;
            io::copy(
                &mut BufReader::new(fs::File::open(&postings_tmp.0)?),
                &mut w,
            )?;
            w.flush()?;
            w.get_ref().sync_all()?;
        }
        fs::rename(&tmp, dest)?;
        Ok(())
    }
}

/// Merge sorted pair sources into the lookup and postings streams. Returns
/// (gram count, postings bytes). Ids within a gram ascend, so each posting
/// list is delta-varint encoded exactly as the in-memory builder did.
fn merge_pairs<L: Write, P: Write>(
    mut sources: Vec<PairSource>,
    lookup: &mut L,
    postings: &mut P,
) -> io::Result<(u64, u64)> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let mut heap = BinaryHeap::with_capacity(sources.len());
    for (index, source) in sources.iter_mut().enumerate() {
        if let Some(pair) = source.next_pair()? {
            heap.push(Reverse((pair, index)));
        }
    }

    // The gram currently being emitted: hash, postings offset, byte length,
    // last file id written.
    let mut open: Option<(u64, u64, u32, u32)> = None;
    let mut grams = 0u64;
    let mut total = 0u64;
    let mut scratch = Vec::with_capacity(8);

    while let Some(Reverse(((hash, id), index))) = heap.pop() {
        if let Some(pair) = sources[index].next_pair()? {
            heap.push(Reverse((pair, index)));
        }
        let delta = match open {
            Some((open_hash, _, _, prev)) if open_hash == hash => id - prev,
            _ => {
                if let Some((open_hash, start, len, _)) = open.take() {
                    write_lookup(lookup, open_hash, start, len)?;
                }
                grams += 1;
                id
            }
        };
        scratch.clear();
        write_varint(&mut scratch, delta);
        postings.write_all(&scratch)?;
        let written = scratch.len() as u32;
        total += u64::from(written);
        open = Some(match open {
            Some((open_hash, start, len, _)) if open_hash == hash => {
                (open_hash, start, len + written, id)
            }
            _ => (hash, total - u64::from(written), written, id),
        });
    }
    if let Some((hash, start, len, _)) = open {
        write_lookup(lookup, hash, start, len)?;
    }
    Ok((grams, total))
}

fn write_lookup<L: Write>(lookup: &mut L, hash: u64, start: u64, len: u32) -> io::Result<()> {
    lookup.write_all(&hash.to_le_bytes())?;
    lookup.write_all(&start.to_le_bytes())?;
    lookup.write_all(&len.to_le_bytes())
}

// --- reader ---

pub struct Shard {
    mmap: Mmap,
    view: View,
}

/// The section layout of a shard, checked against its bytes: every section
/// lies inside them, in order, and the counts fit their sections. It reads
/// no string, so the reads it bounds (`postings`, `digest_at`) are proved
/// over any header (`proofs`); the paths and ids are `View`'s.
#[derive(Clone, Copy)]
struct Sections {
    file_count: u32,
    gram_count: u64,
    files_off: usize,
    files_len: usize,
    lookup_off: usize,
    postings_off: usize,
    postings_len: usize,
    digest_offset: Option<usize>,
}

/// What `Shard::open` reads from a shard's bytes: its `Sections`, and the
/// file paths, each one staying in the repository. The mapping stays with
/// `Shard`, so the checks and the reads after them run over a byte slice.
struct View {
    sections: Sections,
    /// File IDs ordered by path for lookup in the immutable digest table.
    path_order: Vec<u32>,
    files: Vec<String>,
    extractor_id: String,
    commit_oid: Option<String>,
}

impl Shard {
    pub fn open(path: &Path) -> Result<Self, ShardError> {
        // Never through a link: a repository can commit one at the name.
        let file = pixel_git::nofollow::open_read(path)?;
        // SAFETY: Mmap::map is unsafe because the file could change under the
        // mapping. Shards are written to a temp path and renamed into place
        // (`Shard::write`), so a mapped file is never modified; every offset
        // read is checked against the mapping length first (`Sections::read`).
        let mmap = unsafe { Mmap::map(&file)? };
        let view = View::read(&mmap)?;
        Ok(Self { mmap, view })
    }

    /// Old text shards are rebuilt under the normal build lock. Recall
    /// segments still use the original gram-only format via `open`.
    pub(crate) fn open_text(path: &Path) -> Result<Self, ShardError> {
        let shard = Self::open(path)?;
        if shard.view.sections.digest_offset.is_none() {
            return Err(ShardError::Corrupt("text shard has no content digests"));
        }
        Ok(shard)
    }

    pub(crate) fn digest(&self, path: &str) -> Option<&ContentDigest> {
        self.view.digest(&self.mmap, path)
    }

    pub fn file_count(&self) -> u32 {
        self.view.files.len() as u32
    }

    pub fn files(&self) -> &[String] {
        &self.view.files
    }

    pub fn path_of(&self, file_id: u32) -> Option<&str> {
        self.view.files.get(file_id as usize).map(String::as_str)
    }

    pub fn extractor_id(&self) -> &str {
        &self.view.extractor_id
    }

    pub fn commit_oid(&self) -> Option<&str> {
        self.view.commit_oid.as_deref()
    }

    pub fn gram_count(&self) -> u64 {
        self.view.sections.gram_count
    }

    /// Sorted file ids containing `hash` (empty if absent).
    pub fn postings(&self, hash: u64) -> Vec<u32> {
        self.view.sections.postings(&self.mmap, hash)
    }
}

impl Sections {
    /// Check the header and section layout of `bytes`, a whole shard file.
    fn read(bytes: &[u8]) -> Result<Self, ShardError> {
        let file_len = bytes.len();
        if file_len < HEADER_LEN {
            return Err(ShardError::Corrupt("file shorter than header"));
        }
        if &bytes[0..8] != MAGIC {
            return Err(ShardError::Corrupt("bad magic"));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != VERSION && version != TEXT_VERSION {
            return Err(ShardError::VersionMismatch { found: version });
        }
        let read_u64 = |off: usize| -> usize {
            u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap()) as usize
        };
        let file_count = u32::from_le_bytes(bytes[120..124].try_into().unwrap());
        let gram_count = u64::from_le_bytes(bytes[124..132].try_into().unwrap());
        // Cap absurd header values to prevent OOM / overflow.
        if file_count > MAX_FILE_COUNT {
            return Err(ShardError::Corrupt("file_count exceeds safety cap"));
        }
        if gram_count > MAX_GRAM_COUNT {
            return Err(ShardError::Corrupt("gram_count exceeds safety cap"));
        }
        let files_off = read_u64(132);
        let files_len = read_u64(140);
        let lookup_off = read_u64(148);
        let lookup_len = read_u64(156);
        let postings_off = read_u64(164);
        let postings_len = read_u64(172);
        // Checked section-bounds: each offset+length must fit within the file
        // and not wrap around. Use checked_add to reject overflow.
        let check_section = |off: usize, len: usize| -> bool {
            off.checked_add(len).is_some_and(|end| end <= file_len)
        };
        if !check_section(files_off, files_len)
            || !check_section(lookup_off, lookup_len)
            || !check_section(postings_off, postings_len)
        {
            return Err(ShardError::Corrupt("section bounds exceed file"));
        }
        // lookup_len must equal gram_count * LOOKUP_RECORD; use checked_mul.
        let expected_lookup = (gram_count as usize).checked_mul(LOOKUP_RECORD);
        if expected_lookup != Some(lookup_len) {
            return Err(ShardError::Corrupt("lookup length mismatch"));
        }
        // Sections must be in order and non-overlapping (files → lookup → postings).
        if !(files_off >= HEADER_LEN
            && lookup_off >= files_off + files_len
            && postings_off >= lookup_off + lookup_len)
        {
            return Err(ShardError::Corrupt("sections out of order or overlapping"));
        }
        if file_count as usize > files_len / 4 {
            return Err(ShardError::Corrupt(
                "file_count exceeds file table capacity",
            ));
        }

        let digest_offset = (version == TEXT_VERSION).then_some(files_off + files_len);
        if let Some(start) = digest_offset
            && lookup_off - start != file_count as usize * 32
        {
            return Err(ShardError::Corrupt("content digest table length mismatch"));
        }
        Ok(Self {
            file_count,
            gram_count,
            files_off,
            files_len,
            lookup_off,
            postings_off,
            postings_len,
            digest_offset,
        })
    }

    /// The content digest of file `id` (below `file_count`) in `bytes`, the
    /// shard these sections were read from; `None` for a gram-only shard.
    fn digest_at<'a>(&self, bytes: &'a [u8], id: u32) -> Option<&'a ContentDigest> {
        let start = self.digest_offset?;
        let offset = start + id as usize * 32;
        bytes[offset..offset + 32].try_into().ok()
    }

    /// Sorted file ids containing `hash` in `bytes`, the shard these
    /// sections were read from (empty if absent or corrupt: search fails
    /// open).
    fn postings(&self, bytes: &[u8], hash: u64) -> Vec<u32> {
        let n = self.gram_count as usize;
        // n * LOOKUP_RECORD is already validated in open(), but guard anyway.
        let lookup_len = match n.checked_mul(LOOKUP_RECORD) {
            Some(len) if self.lookup_off + len <= bytes.len() => len,
            _ => return Vec::new(),
        };
        let lookup = &bytes[self.lookup_off..self.lookup_off + lookup_len];
        let record_hash = |i: usize| -> u64 {
            u64::from_le_bytes(
                lookup[i * LOOKUP_RECORD..i * LOOKUP_RECORD + 8]
                    .try_into()
                    .unwrap(),
            )
        };
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = lo.midpoint(hi);
            if record_hash(mid) < hash {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= n || record_hash(lo) != hash {
            return Vec::new();
        }
        let rec = &lookup[lo * LOOKUP_RECORD..(lo + 1) * LOOKUP_RECORD];
        let off = u64::from_le_bytes(rec[8..16].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(rec[16..20].try_into().unwrap()) as usize;
        // Bounds-check the posting run against the postings section.
        let relative_end = match off.checked_add(len) {
            Some(end) if end <= self.postings_len => end,
            _ => return Vec::new(), // corrupt record; fail open (no candidates)
        };
        let run_start = match self.postings_off.checked_add(off) {
            Some(start) => start,
            None => return Vec::new(),
        };
        let run_end = self.postings_off + relative_end;
        let run = &bytes[run_start..run_end];
        let mut ids = Vec::new();
        let mut pos = 0usize;
        let mut prev = 0u32;
        while pos < run.len() {
            match read_varint(run, &mut pos) {
                Some(delta) => {
                    let id = if ids.is_empty() {
                        delta
                    } else {
                        match prev.checked_add(delta) {
                            Some(id) => id,
                            None => return Vec::new(),
                        }
                    };
                    // Sanity: file ids must be < file_count (already validated).
                    if id >= self.file_count {
                        return Vec::new();
                    }
                    ids.push(id);
                    prev = id;
                }
                None => return Vec::new(),
            }
        }
        ids
    }
}

impl View {
    /// Read the sections, the header strings and the path table of `bytes`.
    fn read(bytes: &[u8]) -> Result<Self, ShardError> {
        let sections = Sections::read(bytes)?;
        let oid_raw = &bytes[16..56];
        let oid_end = oid_raw.iter().position(|&b| b == 0).unwrap_or(40);
        let commit_oid = if oid_end == 0 {
            None
        } else {
            Some(
                std::str::from_utf8(&oid_raw[..oid_end])
                    .map_err(|_| ShardError::Corrupt("commit oid not utf8"))?
                    .to_string(),
            )
        };
        let ex_raw = &bytes[56..120];
        let ex_end = ex_raw.iter().position(|&b| b == 0).unwrap_or(64);
        let extractor_id = std::str::from_utf8(&ex_raw[..ex_end])
            .map_err(|_| ShardError::Corrupt("extractor id not utf8"))?
            .to_string();
        // Path table: cap allocation to file_count (already capped by `Sections`).
        let mut files = Vec::with_capacity(sections.file_count as usize);
        let fbuf = &bytes[sections.files_off..sections.files_off + sections.files_len];
        let mut pos = 0usize;
        for _ in 0..sections.file_count {
            if pos + 4 > fbuf.len() {
                return Err(ShardError::Corrupt("truncated file table"));
            }
            let len = u32::from_le_bytes(fbuf[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if len > MAX_PATH_LEN {
                return Err(ShardError::Corrupt("file path exceeds safety cap"));
            }
            if pos.checked_add(len).is_none_or(|end| end > fbuf.len()) {
                return Err(ShardError::Corrupt("truncated file path"));
            }
            let path = std::str::from_utf8(&fbuf[pos..pos + len])
                .map_err(|_| ShardError::Corrupt("path not utf8"))?;
            // Search joins every path to the root and reads it: a path that
            // could leave the repository makes the whole shard untrusted.
            if !pixel_git::repo_path::is_normal_relative(path) {
                return Err(ShardError::Corrupt("file path leaves the repository"));
            }
            files.push(path.to_string());
            pos += len;
        }

        let mut path_order = Vec::new();
        if sections.digest_offset.is_some() {
            path_order.extend(0..sections.file_count);
            path_order.sort_unstable_by_key(|&id| &files[id as usize]);
        }

        Ok(Self {
            sections,
            path_order,
            files,
            extractor_id,
            commit_oid,
        })
    }

    /// The content digest of `path` in `bytes`, the shard this view was
    /// read from.
    fn digest<'a>(&self, bytes: &'a [u8], path: &str) -> Option<&'a ContentDigest> {
        let i = self
            .path_order
            .binary_search_by(|&id| self.files[id as usize].as_str().cmp(path))
            .ok()?;
        self.sections.digest_at(bytes, self.path_order[i])
    }
}

/// Kani proofs (`cargo kani -p pixel-index`): exhaustive over every byte
/// sequence they bound, where the tests above check chosen cases. Compiled
/// only by Kani, never into a release binary (#1669).
#[cfg(kani)]
mod proofs {
    use super::{HEADER_LEN, MAGIC, Sections, TEXT_VERSION, VERSION, read_varint, write_varint};

    /// Any bytes, any start position: `read_varint` never panics, and a
    /// value it returns consumed between one and five bytes.
    #[kani::proof]
    #[kani::unwind(7)]
    fn read_varint_never_panics_and_reads_at_most_five_bytes() {
        let bytes: [u8; 6] = kani::any();
        let len: usize = kani::any_where(|&len| len <= bytes.len());
        let start: usize = kani::any();
        let mut pos = start;
        if read_varint(&bytes[..len], &mut pos).is_some() {
            assert!((1..=5).contains(&(pos - start)));
        }
    }

    /// Every `u32` the writer encodes reads back to itself, consuming
    /// exactly the bytes written.
    #[kani::proof]
    #[kani::unwind(7)]
    fn every_u32_round_trips_through_the_varint() {
        let value: u32 = kani::any();
        let mut written = Vec::with_capacity(5);
        write_varint(&mut written, value);
        let mut pos = 0;
        assert_eq!(read_varint(&written, &mut pos), Some(value));
        assert_eq!(pos, written.len());
    }

    /// A five-byte varint is read only when its last byte fits the four
    /// bits a `u32` has left, so no bit is ever dropped (#1668).
    #[kani::proof]
    #[kani::unwind(7)]
    fn a_five_byte_varint_never_drops_a_bit() {
        let bytes: [u8; 5] = kani::any();
        let mut pos = 0;
        if read_varint(&bytes, &mut pos).is_some() && pos == 5 {
            assert!(bytes[4] <= 0x0f);
        }
    }

    /// The most bytes after the header a proof lets vary: a file table, a
    /// digest, two lookup records and a short posting run.
    const TAIL: usize = 64;

    /// A shard of at most `HEADER_LEN + room` bytes (`room` up to `TAIL`)
    /// whose counts, section offsets and lengths and section contents are
    /// any value. Fixed: the magic and version, since any other is refused
    /// before an offset is read. CBMC's cost grows with `room`, through the
    /// posting run the varint loop walks byte by byte.
    fn any_shard(room: usize) -> ([u8; HEADER_LEN + TAIL], usize) {
        let mut bytes = [0u8; HEADER_LEN + TAIL];
        bytes[0..8].copy_from_slice(MAGIC);
        let version = if kani::any() { VERSION } else { TEXT_VERSION };
        bytes[8..12].copy_from_slice(&version.to_le_bytes());
        let counts_and_sections: [u8; 60] = kani::any();
        bytes[120..180].copy_from_slice(&counts_and_sections);
        let tail: [u8; TAIL] = kani::any();
        bytes[HEADER_LEN..].copy_from_slice(&tail);
        let len: usize = kani::any_where(|&len| len <= HEADER_LEN + room);
        (bytes, len)
    }

    /// Whatever its header says, a shard whose sections `Sections::read`
    /// accepts answers every posting lookup without panicking, overflowing
    /// or reading outside the file, and names only ids below its file
    /// count, in order (#1672).
    #[kani::proof]
    #[kani::unwind(30)]
    #[kani::solver(cadical)]
    fn accepted_sections_answer_postings_inside_the_file() {
        // One lookup record (20 bytes) and a run of up to 8 bytes.
        let (bytes, len) = any_shard(28);
        let bytes = &bytes[..len];
        if let Ok(sections) = Sections::read(bytes) {
            let ids = sections.postings(bytes, kani::any());
            for &id in &ids {
                assert!(id < sections.file_count);
            }
            for pair in ids.windows(2) {
                assert!(pair[0] <= pair[1]);
            }
        }
    }

    /// The content digest of every file id lies inside the file.
    #[kani::proof]
    #[kani::unwind(70)]
    fn accepted_sections_keep_every_digest_inside_the_file() {
        let (bytes, len) = any_shard(TAIL);
        let bytes = &bytes[..len];
        if let Ok(sections) = Sections::read(bytes) {
            let id: u32 = kani::any_where(|&id| id < sections.file_count);
            if sections.digest_offset.is_some() {
                assert!(sections.digest_at(bytes, id).is_some());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::hash::{BuildHasher, Hasher};

    /// The gram map must spread its keys by their own bits: they are
    /// already xxh3 hashes, and a hasher that collapsed them (a constant, a
    /// zero) would keep the map correct but turn every insert into a probe
    /// of one long chain.
    #[test]
    fn gram_key_hasher_uses_the_key_as_its_hash() {
        let build = std::hash::BuildHasherDefault::<super::GramKeyHasher>::default();
        for key in [0u64, 1, 0x9e37_79b9_7f4a_7c15, u64::MAX] {
            assert_eq!(build.hash_one(key), key);
        }
        let mut h = super::GramKeyHasher::default();
        h.write_u64(7);
        h.write_u64(42);
        assert_eq!(h.finish(), 42, "the last key replaces the state");
    }
    use super::*;
    use crate::gram::{GramExtractor, SparseGramExtractor};
    use crate::weights::Crc32Weigher;
    use proptest::prelude::*;
    use std::collections::{HashMap, HashSet};

    fn build_and_open(files: &[(&str, &[u8])], dir: &Path) -> (Shard, HashMap<u64, Vec<u32>>) {
        let ex = SparseGramExtractor::new(Crc32Weigher);
        let mut builder = ShardBuilder::new(&ex.id());
        builder.set_commit_oid("0123456789abcdef0123456789abcdef01234567");
        let mut expected: HashMap<u64, Vec<u32>> = HashMap::new();
        for (i, (path, content)) in files.iter().enumerate() {
            let mut hits = Vec::new();
            ex.grams(content, &mut hits);
            let hashes: Vec<u64> = hits.iter().map(|h| h.hash).collect();
            for h in hashes.iter().copied().collect::<HashSet<_>>() {
                expected.entry(h).or_default().push(i as u32);
            }
            builder.add_file(path, hashes);
        }
        for ids in expected.values_mut() {
            ids.sort_unstable();
        }
        let dest = dir.join("shard.bin");
        builder.write(&dest).unwrap();
        (Shard::open(&dest).unwrap(), expected)
    }

    #[test]
    fn roundtrip_metadata_and_postings() {
        let dir_guard = tempfile::Builder::new()
            .prefix("gpx-shard-test-")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let files: Vec<(&str, &[u8])> = vec![
            ("src/a.rs", b"fn handleClick() { openMenu(); }" as &[u8]),
            ("src/b.rs", b"fn openMenu() { let x = MAX_FILE_SIZE; }"),
            ("README.md", b"gitpixel handleClick docs"),
        ];
        let (shard, expected) = build_and_open(&files, &dir);

        assert_eq!(shard.file_count(), 3);
        assert_eq!(shard.path_of(0), Some("src/a.rs"));
        assert_eq!(
            shard.commit_oid(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert!(shard.extractor_id().starts_with("sparse-crc32"));
        assert_eq!(shard.gram_count(), expected.len() as u64);

        for (h, ids) in &expected {
            assert_eq!(&shard.postings(*h), ids, "postings mismatch for {h:#x}");
        }
        assert!(shard.postings(0xdead_beef_dead_beef).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn covering_query_finds_containing_files() {
        let dir_guard = tempfile::Builder::new()
            .prefix("gpx-shard-test2-")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let files: Vec<(&str, &[u8])> = vec![
            ("a", b"the quick brown fox jumps over handleClick" as &[u8]),
            ("b", b"nothing interesting here at all"),
            ("c", b"more handleClick usage in this one"),
        ];
        let (shard, _) = build_and_open(&files, &dir);
        let ex = SparseGramExtractor::new(Crc32Weigher);

        let covering = ex.covering(b"handleClick");
        let q = crate::posting::GramQuery::And(
            covering
                .into_iter()
                .map(crate::posting::GramQuery::Literal)
                .collect(),
        );
        let candidates =
            crate::posting::resolve_query(&q, shard.file_count(), &|h| shard.postings(h));
        assert_eq!(candidates, vec![0, 2]);
        std::fs::remove_dir_all(&dir).ok();
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]
        #[test]
        fn prop_shard_roundtrip(
            contents in proptest::collection::vec(
                proptest::collection::vec(any::<u8>(), 0..300), 1..12),
        ) {
            let dir_guard = tempfile::Builder::new().prefix("gpx-shard-prop-").tempdir().unwrap();
            let dir = dir_guard.path().to_path_buf();
            let names: Vec<String> = (0..contents.len()).map(|i| format!("f{i}")).collect();
            let files: Vec<(&str, &[u8])> = names
                .iter()
                .zip(&contents)
                .map(|(n, c)| (n.as_str(), c.as_slice()))
                .collect();
            let (shard, expected) = build_and_open(&files, &dir);
            for (h, ids) in &expected {
                prop_assert_eq!(&shard.postings(*h), ids);
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// Regression: a malformed shard file must be rejected gracefully, not
    /// crash or OOM. Test various forms of corruption.
    #[test]
    fn malformed_shard_rejected_gracefully() {
        let dir_guard = tempfile::Builder::new()
            .prefix("gpx-shard-mal-")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();

        // 1. Truncated header (< 192 bytes).
        let p = dir.join("trunc.bin");
        std::fs::write(&p, b"GPXSHARD\x00\x00").unwrap();
        assert!(Shard::open(&p).is_err(), "truncated header must reject");

        // 2. Bad magic.
        let p = dir.join("badmagic.bin");
        let mut buf = vec![0u8; 192];
        buf[0..8].copy_from_slice(b"BADMAGIC");
        std::fs::write(&p, &buf).unwrap();
        assert!(Shard::open(&p).is_err(), "bad magic must reject");

        // 3. Absurd file_count (would cause OOM via Vec::with_capacity).
        let p = dir.join("huge_count.bin");
        let mut buf = vec![0u8; 192];
        buf[0..8].copy_from_slice(MAGIC);
        buf[8..12].copy_from_slice(&VERSION.to_le_bytes());
        // file_count = u32::MAX
        buf[120..124].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&p, &buf).unwrap();
        assert!(
            Shard::open(&p).is_err(),
            "absurd file_count must reject (not OOM)"
        );

        // 4. Absurd gram_count (would cause overflow in lookup_len calc).
        let p = dir.join("huge_gram.bin");
        let mut buf = vec![0u8; 192];
        buf[0..8].copy_from_slice(MAGIC);
        buf[8..12].copy_from_slice(&VERSION.to_le_bytes());
        buf[120..124].copy_from_slice(&1u32.to_le_bytes()); // file_count = 1
        buf[124..132].copy_from_slice(&u64::MAX.to_le_bytes()); // gram_count = MAX
        std::fs::write(&p, &buf).unwrap();
        assert!(
            Shard::open(&p).is_err(),
            "absurd gram_count must reject (not overflow)"
        );

        // 5. Section bounds exceeding file size.
        let p = dir.join("oob.bin");
        let mut buf = vec![0u8; 192];
        buf[0..8].copy_from_slice(MAGIC);
        buf[8..12].copy_from_slice(&VERSION.to_le_bytes());
        buf[120..124].copy_from_slice(&1u32.to_le_bytes());
        buf[124..132].copy_from_slice(&1u64.to_le_bytes()); // gram_count = 1
        buf[132..140].copy_from_slice(&1000u64.to_le_bytes()); // files_off = 1000 (beyond file)
        std::fs::write(&p, &buf).unwrap();
        assert!(
            Shard::open(&p).is_err(),
            "out-of-bounds section must reject"
        );

        // 6. Plausible count with no room for even the path-length prefixes.
        let p = dir.join("impossible_file_count.bin");
        let mut buf = vec![0u8; 192];
        buf[0..8].copy_from_slice(MAGIC);
        buf[8..12].copy_from_slice(&VERSION.to_le_bytes());
        buf[120..124].copy_from_slice(&MAX_FILE_COUNT.to_le_bytes());
        buf[132..140].copy_from_slice(&(HEADER_LEN as u64).to_le_bytes());
        buf[148..156].copy_from_slice(&(HEADER_LEN as u64).to_le_bytes());
        buf[164..172].copy_from_slice(&(HEADER_LEN as u64).to_le_bytes());
        std::fs::write(&p, &buf).unwrap();
        assert!(
            Shard::open(&p).is_err(),
            "file_count larger than its table can encode must reject"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_posting_cannot_escape_section_or_overflow_delta() {
        let dir_guard = tempfile::Builder::new()
            .prefix("gpx-shard-posting-mal-")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let path = dir.join("shard.bin");
        let mut builder = ShardBuilder::new("test");
        builder.add_file("a", vec![7]);
        builder.add_file("b", vec![7]);
        builder.write(&path).unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        let lookup_off = u64::from_le_bytes(bytes[148..156].try_into().unwrap()) as usize;
        let postings_len = u64::from_le_bytes(bytes[172..180].try_into().unwrap()) as usize;
        bytes.extend_from_slice(&[0]);
        bytes[lookup_off + 8..lookup_off + 16]
            .copy_from_slice(&(postings_len as u64).to_le_bytes());
        bytes[lookup_off + 16..lookup_off + 20].copy_from_slice(&1u32.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let shard = Shard::open(&path).unwrap();
        assert!(
            shard.postings(7).is_empty(),
            "posting must not read appended bytes"
        );
        drop(shard);

        let overflow_run = [1, 0xff, 0xff, 0xff, 0xff, 0x0f];
        let overflow_off = postings_len;
        bytes.truncate(bytes.len() - 1);
        bytes.extend_from_slice(&overflow_run);
        bytes[172..180]
            .copy_from_slice(&((postings_len + overflow_run.len()) as u64).to_le_bytes());
        bytes[lookup_off + 8..lookup_off + 16]
            .copy_from_slice(&(overflow_off as u64).to_le_bytes());
        bytes[lookup_off + 16..lookup_off + 20]
            .copy_from_slice(&(overflow_run.len() as u32).to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let shard = Shard::open(&path).unwrap();
        assert!(
            shard.postings(7).is_empty(),
            "delta overflow must fail closed"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_replaces_temp_symlink_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir_guard = tempfile::Builder::new()
            .prefix("gpx-shard-link-")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let external = dir.join("external.txt");
        std::fs::write(&external, b"unchanged").unwrap();
        let dest = dir.join("index.shard");
        symlink(&external, dest.with_extension("tmp")).unwrap();

        let mut builder = ShardBuilder::new("trigram");
        builder.add_file("a.rs", vec![7]);
        builder.write(&dest).unwrap();

        assert_eq!(std::fs::read(&external).unwrap(), b"unchanged");
        assert_eq!(Shard::open(&dest).unwrap().file_count(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn scratch(tag: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("gpx-shard-{tag}-"))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn open_should_refuse_a_shard_whose_paths_leave_the_repository() {
        use super::{Shard, ShardBuilder, ShardError};
        let dir_guard = scratch("escape");
        let dir = dir_guard.path().to_path_buf();
        for escaping in ["../../.aws/credentials", "/etc/passwd", "a/./b"] {
            let path = dir.join("forged.shard");
            let mut builder = ShardBuilder::new("ex");
            builder.add_file("ok.rs", vec![1]);
            builder.add_file(escaping, vec![2]);
            builder.write(&path).unwrap();
            assert!(
                matches!(Shard::open(&path), Err(ShardError::Corrupt(reason)) if reason == "file path leaves the repository"),
                "{escaping} accepted"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_should_refuse_a_shard_reached_through_a_link() {
        use super::{Shard, ShardBuilder, ShardError};
        let dir_guard = scratch("link");
        let dir = dir_guard.path().to_path_buf();
        let real = dir.join("real.shard");
        let mut builder = ShardBuilder::new("ex");
        builder.add_file("ok.rs", vec![1]);
        builder.write(&real).unwrap();
        assert_eq!(Shard::open(&real).unwrap().files(), ["ok.rs"]);
        let link = dir.join("base.shard");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(Shard::open(&link), Err(ShardError::Io(_))));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_should_accept_a_path_at_the_length_cap_and_refuse_one_past_it() {
        use super::{MAX_PATH_LEN, Shard, ShardBuilder, ShardError};
        let dir_guard = scratch("path-cap");
        let dir = dir_guard.path().to_path_buf();
        let path = dir.join("cap.shard");
        let at_cap = "a".repeat(MAX_PATH_LEN);
        let mut builder = ShardBuilder::new("ex");
        builder.add_file(&at_cap, vec![1]);
        builder.write(&path).unwrap();
        assert_eq!(Shard::open(&path).unwrap().files(), [at_cap.as_str()]);

        let mut builder = ShardBuilder::new("ex");
        builder.add_file(&"a".repeat(MAX_PATH_LEN + 1), vec![1]);
        builder.write(&path).unwrap();
        assert!(
            matches!(Shard::open(&path), Err(ShardError::Corrupt(reason)) if reason == "file path exceeds safety cap")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A build that spills many sorted runs to disk must produce exactly the
    /// bytes of an in-memory build of the same files, and leave no run files
    /// behind.
    #[test]
    fn spilled_build_is_byte_identical_to_in_memory_build() {
        let dir = std::env::temp_dir().join(format!("gpx-spill-eq-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<(String, Vec<u64>)> = (0..300u64)
            .map(|i| {
                (
                    format!("dir/f{i:04}.rs"),
                    (0..40u64).map(|k| (i * 7919 + k * 104_729) % 97).collect(),
                )
            })
            .collect();
        let build = |run_pairs: usize, name: &str| {
            let dest = dir.join(name);
            let mut builder = ShardBuilder::with_spill("trigram", dir.clone(), run_pairs);
            builder.set_commit_oid("abc123");
            for (path, hashes) in &files {
                builder.add_file(path, hashes.clone());
            }
            builder.write(&dest).unwrap();
            std::fs::read(&dest).unwrap()
        };
        let in_memory = build(usize::MAX, "mem.shard");
        let spilled = build(17, "spill.shard");
        assert_eq!(in_memory, spilled);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.ends_with(".shard"))
            .collect();
        assert!(leftovers.is_empty(), "leftover spill files: {leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A fifth byte has room for 4 payload bits (7 * 4 = 28 of 32). One
    /// with a higher bit cannot come from `write_varint`: the reader must
    /// refuse it like a truncated varint instead of dropping the extra bits
    /// and answering another number (#1668).
    #[test]
    fn read_varint_should_refuse_a_fifth_byte_that_does_not_fit_a_u32() {
        for fifth in [0x10u8, 0x40, 0x7f] {
            let bytes = [0x80, 0x80, 0x80, 0x80, fifth];
            let mut pos = 0;
            assert_eq!(
                read_varint(&bytes, &mut pos),
                None,
                "fifth byte {fifth:#04x}"
            );
        }
    }

    /// The edge of the refusal: `0x0f` is the largest fifth byte, and it is
    /// exactly what the writer emits for `u32::MAX`.
    #[test]
    fn read_varint_should_read_u32_max_from_the_largest_fifth_byte() {
        let mut written = Vec::new();
        write_varint(&mut written, u32::MAX);
        assert_eq!(written, [0xff, 0xff, 0xff, 0xff, 0x0f]);
        let mut pos = 0;
        assert_eq!(read_varint(&written, &mut pos), Some(u32::MAX));
        assert_eq!(pos, 5);
    }

    /// Through `postings`, the path search takes: a posting run whose first
    /// id has an over-long fifth byte (1 + 2^32 once its dropped bit is
    /// counted) must fail open with no candidates, not name file 1, which
    /// does not contain the gram.
    #[test]
    fn postings_should_fail_open_on_an_id_whose_fifth_byte_overflows() {
        let dir_guard = tempfile::Builder::new()
            .prefix("gpx-shard-varint-")
            .tempdir()
            .unwrap();
        let path = dir_guard.path().join("forged.shard");
        let mut builder = ShardBuilder::new("ex");
        builder.add_file("a.rs", vec![7]);
        builder.add_file("b.rs", vec![8]);
        builder.write(&path).unwrap();
        assert_eq!(Shard::open(&path).unwrap().postings(7), [0]);

        // Point gram 7 (the first lookup record) at a new run appended to
        // the postings section, which is the last one in the file.
        let mut bytes = std::fs::read(&path).unwrap();
        let read_u64 = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let lookup_off = usize::try_from(read_u64(&bytes, 148)).unwrap();
        let postings_len = read_u64(&bytes, 172);
        let run = [0x81, 0x80, 0x80, 0x80, 0x10];
        bytes[lookup_off + 8..lookup_off + 16].copy_from_slice(&postings_len.to_le_bytes());
        bytes[lookup_off + 16..lookup_off + 20].copy_from_slice(&5u32.to_le_bytes());
        bytes[172..180].copy_from_slice(&(postings_len + 5).to_le_bytes());
        bytes.extend_from_slice(&run);
        std::fs::write(&path, &bytes).unwrap();

        let shard = Shard::open(&path).unwrap();
        assert_eq!(shard.postings(7), Vec::<u32>::new());
        assert_eq!(shard.postings(8), [1], "the untouched gram still reads");
    }
}
