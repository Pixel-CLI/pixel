// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! i8-quantized vector segments with exact brute-force KNN.
//!
//! Same publish discipline as the text shards (magic/version header,
//! tmp + fsync + rename, immutable segments). At corpus scale (≤ a few
//! million chunks) an exact scan with metadata pre-filtering beats an ANN
//! graph: no recall loss, trivial filtering, no extra dependency.
//!
//! Layout (little-endian):
//! ```text
//! header (fixed 96 bytes):
//!   magic  b"GPXVECS1"                8
//!   version u32                       4
//!   dim u32                           4
//!   count u64                         8
//!   model_id [u8; 64] (zero-padded)  64
//!   reserved 8
//! rows (count × (16 + dim)):
//!   chunk_id u64 | scale f32 | reserved u32 | i8[dim]
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use memmap2::Mmap;
use serde::{Deserialize, Serialize};

pub const MAGIC: &[u8; 8] = b"GPXVECS1";
pub const VERSION: u32 = 1;
const HEADER_LEN: usize = 96;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct VectorMeta {
    pub model_id: String,
    /// `crate::embed::embedder_revision` of the model when the vectors were
    /// written: the same model id can embed differently across library
    /// releases, and vectors of two revisions must not be mixed. Absent in
    /// stores written before it existed, which reads as revision 0.
    #[serde(default)]
    pub revision: u32,
    pub dim: usize,
    pub segments: Vec<String>,
    /// Highest chunk_id stored, for append bookkeeping.
    pub last_chunk_id: i64,
}

pub struct VectorStore {
    dir: PathBuf,
    pub meta: VectorMeta,
}

pub struct OpenSegment {
    mmap: Mmap,
    layout: Layout,
}

/// A segment's header, checked against the bytes it was read from: every
/// row `row` is asked for (`i < count`) then lies inside those bytes. The
/// mapping stays with `OpenSegment`, so the check runs (and is proved, see
/// `proofs`) over a plain byte slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    dim: usize,
    count: usize,
}

impl VectorStore {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| format!("vectors dir: {e}"))?;
        let meta_path = dir.join("meta.json");
        let meta = match fs::read(&meta_path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("corrupt vector meta: {e}"))?
            }
            Err(_) => VectorMeta::default(),
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            meta,
        })
    }

    /// Refuse to serve or extend a store built with a different model.
    pub fn check_model(&self, model_id: &str, dim: usize) -> Result<(), String> {
        if self.meta.model_id.is_empty() {
            return Ok(());
        }
        if self.meta.model_id != model_id || self.meta.dim != dim {
            return Err(format!(
                "vector store was built with model '{}' ({}d) but the active model is '{}' ({}d) — run `pixel recall embed --rebuild`",
                self.meta.model_id, self.meta.dim, model_id, dim
            ));
        }
        Ok(())
    }

    /// True when the stored vectors were written by an older (or newer)
    /// revision of the model the store is built with: they no longer match
    /// what the model embeds today, so the store must be re-embedded.
    pub fn stale_revision(&self) -> bool {
        !self.meta.model_id.is_empty()
            && self.meta.revision != crate::embed::embedder_revision(&self.meta.model_id)
    }

    /// Drop every segment but keep the model, now at its current revision:
    /// the store stays bound to the model it was built with while the
    /// corpus is embedded again.
    pub fn reset_for_reembed(&mut self) -> Result<(), String> {
        for seg in &self.meta.segments {
            let _ = fs::remove_file(self.dir.join(seg));
        }
        self.meta.segments.clear();
        self.meta.last_chunk_id = 0;
        self.meta.revision = crate::embed::embedder_revision(&self.meta.model_id);
        self.write_meta()
    }

    fn write_meta(&self) -> Result<(), String> {
        let tmp = self.dir.join("meta.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.meta).unwrap())
            .map_err(|e| e.to_string())?;
        fs::rename(&tmp, self.dir.join("meta.json")).map_err(|e| e.to_string())
    }

    /// Write one immutable segment of (chunk_id, f32 vector) rows.
    pub fn append_segment(
        &mut self,
        model_id: &str,
        dim: usize,
        rows: &[(i64, Vec<f32>)],
    ) -> Result<(), String> {
        if rows.is_empty() {
            return Ok(());
        }
        self.check_model(model_id, dim)?;
        // Checked before the temporary file exists: a mismatch found while
        // writing left `seg-*.vec.tmp` behind and `last_chunk_id` already
        // raised by the rows before it (#786).
        if rows.iter().any(|(_, vec)| vec.len() != dim) {
            return Err("vector dim mismatch".to_string());
        }
        let seq = self.meta.segments.len() as u64 + 1;
        let name = format!("seg-{seq:06}.vec");
        let tmp = self.dir.join(format!("{name}.tmp"));
        {
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|e| e.to_string())?;
            let mut w = BufWriter::new(file);
            let mut header = [0u8; HEADER_LEN];
            header[0..8].copy_from_slice(MAGIC);
            header[8..12].copy_from_slice(&VERSION.to_le_bytes());
            header[12..16].copy_from_slice(&(dim as u32).to_le_bytes());
            header[16..24].copy_from_slice(&(rows.len() as u64).to_le_bytes());
            let mid = model_id.as_bytes();
            header[24..24 + mid.len().min(64)].copy_from_slice(&mid[..mid.len().min(64)]);
            w.write_all(&header).map_err(|e| e.to_string())?;
            let mut quantized = vec![0i8; dim];
            for (chunk_id, vec) in rows {
                let max_abs = vec.iter().fold(0f32, |m, v| m.max(v.abs()));
                let scale = if max_abs > 0.0 { max_abs / 127.0 } else { 1.0 };
                for (q, v) in quantized.iter_mut().zip(vec) {
                    *q = (v / scale).round().clamp(-127.0, 127.0) as i8;
                }
                w.write_all(&chunk_id.to_le_bytes())
                    .map_err(|e| e.to_string())?;
                w.write_all(&scale.to_le_bytes())
                    .map_err(|e| e.to_string())?;
                w.write_all(&0u32.to_le_bytes())
                    .map_err(|e| e.to_string())?;
                // SAFETY: `quantized` is a Vec<i8> of exactly `dim` elements; i8 and u8
                // share size and alignment, and the slice does not outlive `quantized`.
                let bytes: &[u8] =
                    unsafe { std::slice::from_raw_parts(quantized.as_ptr().cast::<u8>(), dim) };
                w.write_all(bytes).map_err(|e| e.to_string())?;
                self.meta.last_chunk_id = self.meta.last_chunk_id.max(*chunk_id);
            }
            w.flush().map_err(|e| e.to_string())?;
            w.get_ref().sync_all().map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp, self.dir.join(&name)).map_err(|e| e.to_string())?;
        if self.meta.segments.is_empty() {
            self.meta.revision = crate::embed::embedder_revision(model_id);
        }
        self.meta.model_id = model_id.to_string();
        self.meta.dim = dim;
        self.meta.segments.push(name);
        self.write_meta()
    }

    /// Drop every segment (model change / rebuild).
    pub fn clear(&mut self) -> Result<(), String> {
        for seg in &self.meta.segments {
            let _ = fs::remove_file(self.dir.join(seg));
        }
        self.meta = VectorMeta::default();
        self.write_meta()
    }

    pub fn open_segments(&self) -> Vec<OpenSegment> {
        self.meta
            .segments
            .iter()
            .filter_map(|name| OpenSegment::open(&self.dir.join(name)).ok())
            .collect()
    }

    /// Exact KNN over every segment. `allowed` (when present) is the set of
    /// chunk ids that pass the metadata filters — exact pre-filtering.
    pub fn knn(
        &self,
        query: &[f32],
        k: usize,
        allowed: Option<&rustc_hash::FxHashSet<i64>>,
    ) -> Vec<(i64, f32)> {
        let mut top = TopK::new(k);
        for seg in self.open_segments() {
            seg.scan(query, |chunk_id, score| {
                if let Some(set) = allowed
                    && !set.contains(&chunk_id)
                {
                    return;
                }
                top.offer(chunk_id, score);
            });
        }
        top.into_sorted()
    }
}

/// The `k` best `(chunk_id, score)` pairs offered so far, kept best first.
/// Scores rank by `f32::total_cmp` and a tie keeps the pair offered first.
/// A NaN score is no relevance and is never kept: with `>`, nothing could
/// displace it once it held one of the `k` slots (#1673).
struct TopK {
    k: usize,
    best: Vec<(i64, f32)>,
}

impl TopK {
    fn new(k: usize) -> Self {
        Self {
            k,
            best: Vec::with_capacity(k),
        }
    }

    fn offer(&mut self, chunk_id: i64, score: f32) {
        if score.is_nan() || self.k == 0 {
            return;
        }
        if self.best.len() == self.k {
            // Full: the newcomer must outrank the weakest kept pair, which
            // it replaces at the end before moving up.
            if score.total_cmp(&self.best[self.k - 1].1).is_le() {
                return;
            }
            self.best.pop();
        }
        self.best.push((chunk_id, score));
        // Move it up past every pair it outranks; a tie stops it, so the
        // earlier pair stays ahead.
        for i in (1..self.best.len()).rev() {
            if self.best[i].1.total_cmp(&self.best[i - 1].1).is_le() {
                break;
            }
            self.best.swap(i, i - 1);
        }
    }

    /// The kept pairs, best first.
    fn into_sorted(self) -> Vec<(i64, f32)> {
        self.best
    }
}

impl OpenSegment {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        // SAFETY: segments are written to a temp path and renamed into place
        // (`append` above) and never modified afterwards, so the mapping cannot
        // change under us; the header and every offset are validated below.
        let mmap = unsafe { Mmap::map(&file).map_err(|e| e.to_string())? };
        let layout = Layout::read(&mmap).map_err(|e| e.to_string())?;
        Ok(Self { mmap, layout })
    }

    /// Visit every row with its cosine-proportional score (dot product of
    /// the normalized query against the quantized vector).
    fn scan(&self, query: &[f32], mut visit: impl FnMut(i64, f32)) {
        if query.len() != self.layout.dim {
            return;
        }
        for i in 0..self.layout.count {
            let (chunk_id, scale, vec_bytes) = self.layout.row(&self.mmap, i);
            let mut dot = 0f32;
            for (q, b) in query.iter().zip(vec_bytes) {
                dot += q * (*b as i8 as f32);
            }
            visit(chunk_id, dot * scale);
        }
    }
}

/// Why a segment's header was refused. A value, not a formatted string,
/// so the check allocates nothing (and its Kani proof explores no
/// formatting code); `OpenSegment::open` renders it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutError {
    Header,
    Version(u32),
    Truncated,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Header => f.write_str("bad vector segment header"),
            Self::Version(version) => write!(f, "vector segment version {version}"),
            Self::Truncated => f.write_str("truncated vector segment"),
        }
    }
}

impl Layout {
    /// Validate the header of `bytes`, a whole segment file.
    fn read(bytes: &[u8]) -> Result<Self, LayoutError> {
        if bytes.len() < HEADER_LEN || &bytes[0..8] != MAGIC {
            return Err(LayoutError::Header);
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != VERSION {
            return Err(LayoutError::Version(version));
        }
        let dim = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        let count = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        let row = 16 + dim;
        // The header is read from disk: an overflowing size wrapped past this
        // check in release and left `scan` slicing outside the map (#785).
        let size = count
            .checked_mul(row)
            .and_then(|rows| rows.checked_add(HEADER_LEN));
        if size.is_none_or(|size| size > bytes.len()) {
            return Err(LayoutError::Truncated);
        }
        Ok(Self { dim, count })
    }

    /// Row `i` (`i < count`) of the segment `bytes` this layout was read
    /// from: its chunk id, its scale and its quantized vector.
    fn row(self, bytes: &[u8], i: usize) -> (i64, f32, &[u8]) {
        let off = HEADER_LEN + i * (16 + self.dim);
        let chunk_id = i64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
        let scale = f32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap());
        (chunk_id, scale, &bytes[off + 16..off + 16 + self.dim])
    }
}

/// Kani proof (`cargo kani -p pixel-recall`): whatever header a segment
/// file carries, `scan` never reads outside it. Compiled only by Kani,
/// never into a release binary (#1669).
#[cfg(kani)]
mod proofs {
    use super::{HEADER_LEN, Layout, MAGIC, TopK, VERSION};

    /// Room for a few rows after the header: the overflow of #785 needs no
    /// more, since its wrapped size was a few bytes.
    const FILE: usize = HEADER_LEN + 40;

    /// Any dimension, any row count, any file length up to `FILE`: once
    /// `Layout::read` accepts the header, every row `scan` can ask for is
    /// inside the file, with no arithmetic overflow on the way. The magic
    /// and version are fixed: other values are refused before any size is
    /// computed.
    #[kani::proof]
    #[kani::unwind(10)]
    fn an_accepted_header_keeps_every_row_inside_the_file() {
        let mut bytes: [u8; FILE] = kani::any();
        bytes[0..8].copy_from_slice(MAGIC);
        bytes[8..12].copy_from_slice(&VERSION.to_le_bytes());
        let len: usize = kani::any_where(|&len| len <= FILE);
        if let Ok(layout) = Layout::read(&bytes[..len]) {
            let i: usize = kani::any_where(|&i| i < layout.count);
            let (_, _, vector) = layout.row(&bytes[..len], i);
            assert_eq!(vector.len(), layout.dim);
        }
    }

    /// `TopK` keeps exactly what ranking every non-NaN score by
    /// `total_cmp` and cutting at `k` keeps, ties in arrival order, for
    /// every sequence of up to three scores (NaN, infinities and signed
    /// zeros included) and every `k` up to three (#1673). The reference
    /// places each score at its rank, counted pair by pair, so it shares no
    /// code with `TopK`.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::solver(cadical)]
    fn top_k_keeps_what_ranking_every_real_score_keeps() {
        const N: usize = 3;
        let scores: [f32; N] = kani::any();
        let n: usize = kani::any_where(|&n| n <= N);
        let k: usize = kani::any_where(|&k| k <= N);
        let mut top = TopK::new(k);
        for (id, &score) in (0i64..).zip(&scores[..n]) {
            top.offer(id, score);
        }
        let mut expected: [Option<(i64, u32)>; N] = [None; N];
        let mut real = 0;
        for i in 0..n {
            if scores[i].is_nan() {
                continue;
            }
            real += 1;
            let mut rank = 0;
            for j in 0..n {
                if j == i || scores[j].is_nan() {
                    continue;
                }
                let order = scores[j].total_cmp(&scores[i]);
                if order.is_gt() || (order.is_eq() && j < i) {
                    rank += 1;
                }
            }
            if rank < k {
                expected[rank] = Some((i as i64, scores[i].to_bits()));
            }
        }
        let kept = top.into_sorted();
        assert_eq!(kept.len(), real.min(k));
        for (slot, &(id, score)) in kept.iter().enumerate() {
            assert_eq!(expected[slot], Some((id, score.to_bits())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_knn() {
        let scratch = tempfile::Builder::new()
            .prefix("gpx-vec-test-")
            .tempdir()
            .unwrap();
        let dir = scratch.path().to_path_buf();
        let mut store = VectorStore::open(&dir).unwrap();
        let rows = vec![
            (1i64, vec![1.0, 0.0, 0.0]),
            (2, vec![0.0, 1.0, 0.0]),
            (3, vec![0.7, 0.7, 0.0]),
        ];
        store.append_segment("test-model", 3, &rows).unwrap();
        let hits = store.knn(&[1.0, 0.0, 0.0], 2, None);
        assert_eq!(hits[0].0, 1);
        assert_eq!(hits[1].0, 3);
        // Filtering excludes the best hit.
        let allowed: rustc_hash::FxHashSet<i64> = [2, 3].into_iter().collect();
        let hits = store.knn(&[1.0, 0.0, 0.0], 2, Some(&allowed));
        assert_eq!(hits[0].0, 3);
        // Model mismatch is a loud error.
        assert!(store.check_model("other-model", 3).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store is stale only when bound to a model whose revision moved
    /// since it was written; a reset keeps the model and takes the current
    /// revision.
    #[test]
    fn stale_revision_and_reset_for_reembed_track_the_model_revision() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = VectorStore::open(dir.path()).unwrap();
        assert!(!store.stale_revision(), "an empty store is never stale");
        let potion = crate::embed::POTION_REPO;
        store
            .append_segment(potion, 3, &[(7i64, vec![1.0, 0.0, 0.0])])
            .unwrap();
        assert_eq!(store.meta.revision, crate::embed::MODEL2VEC_REVISION);
        assert!(!store.stale_revision());
        let segment = dir.path().join(&store.meta.segments[0]);
        assert!(segment.exists());

        store.meta.revision = 0;
        assert!(store.stale_revision());
        store.reset_for_reembed().unwrap();
        assert!(store.meta.segments.is_empty());
        assert!(!segment.exists(), "old segment files removed");
        assert_eq!(store.meta.last_chunk_id, 0);
        assert_eq!(store.meta.model_id, potion);
        assert_eq!(store.meta.revision, crate::embed::MODEL2VEC_REVISION);
        let reread = VectorStore::open(dir.path()).unwrap();
        assert!(!reread.stale_revision(), "the reset is on disk");

        let mut other = VectorStore::open(&dir.path().join("other")).unwrap();
        other
            .append_segment(crate::embed::E5_MODEL_ID, 3, &[(1i64, vec![0.0, 1.0, 0.0])])
            .unwrap();
        assert_eq!(other.meta.revision, 0);
        assert!(
            !other.stale_revision(),
            "a model at revision 0 written at 0"
        );
    }

    /// A segment of `rows` rows of dimension `dim` (each row is `16 + dim`
    /// bytes after the 96-byte header) whose header announces `count` rows.
    fn segment_with_count(dir: &Path, dim: usize, rows: i64, count: u64) -> std::path::PathBuf {
        let mut store = VectorStore::open(dir).unwrap();
        let data: Vec<(i64, Vec<f32>)> = (1..=rows).map(|id| (id, vec![1.0; dim])).collect();
        store.append_segment("test-model", dim, &data).unwrap();
        let path = dir.join(&store.meta.segments[0]);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[16..24].copy_from_slice(&count.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    #[test]
    fn open_should_refuse_a_row_count_whose_size_overflows() {
        // 19 × (u64::MAX / 19 + 1) wraps to a few bytes: the size check
        // passed and `scan` then sliced past the mapping (#785).
        let dir = tempfile::tempdir().unwrap();
        let path = segment_with_count(dir.path(), 3, 1, u64::MAX / 19 + 1);
        let err = OpenSegment::open(&path).err();
        assert_eq!(err.as_deref(), Some("truncated vector segment"));
    }

    #[test]
    fn open_should_refuse_a_row_count_whose_size_overflows_only_with_the_header() {
        // 19 × (usize::MAX / 19) fits a usize (it is within 18 of the max);
        // adding the 96-byte header is what overflows.
        let dir = tempfile::tempdir().unwrap();
        let count = u64::try_from(usize::MAX / 19).unwrap();
        let path = segment_with_count(dir.path(), 3, 1, count);
        let err = OpenSegment::open(&path).err();
        assert_eq!(err.as_deref(), Some("truncated vector segment"));
    }

    #[test]
    fn open_should_measure_rows_of_sixteen_bytes_plus_dim_and_accept_the_true_count() {
        // Two rows of dimension 8 fill 96 + 2 × 24 = 144 bytes. A count of 6
        // only fits if a row were 8 bytes, so it is refused; a count of 3 is
        // one row past the end.
        let dir = tempfile::tempdir().unwrap();
        for (sub, count) in [("six", 6u64), ("three", 3)] {
            let path = segment_with_count(&dir.path().join(sub), 8, 2, count);
            let err = OpenSegment::open(&path).err();
            assert_eq!(err.as_deref(), Some("truncated vector segment"), "{count}");
        }
        let path = segment_with_count(&dir.path().join("ok"), 8, 2, 2);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 144);
        let segment = OpenSegment::open(&path).unwrap();
        assert_eq!(segment.layout, Layout { dim: 8, count: 2 });
    }

    /// The header alone is a valid empty segment; anything shorter, or with
    /// another magic, is refused before a field is read.
    #[test]
    fn open_should_check_the_header_length_and_the_magic() {
        let dir = tempfile::tempdir().unwrap();
        let path = segment_with_count(dir.path(), 3, 1, 0);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..HEADER_LEN]).unwrap();
        let empty = OpenSegment::open(&path).unwrap();
        assert_eq!(empty.layout, Layout { dim: 3, count: 0 });
        std::fs::write(&path, &bytes[..10]).unwrap();
        assert_eq!(
            OpenSegment::open(&path).err().as_deref(),
            Some("bad vector segment header")
        );
        let mut wrong_magic = bytes.clone();
        wrong_magic[0] ^= 0xff;
        std::fs::write(&path, &wrong_magic).unwrap();
        assert_eq!(
            OpenSegment::open(&path).err().as_deref(),
            Some("bad vector segment header")
        );
    }

    /// Rows are quantized against their own largest component, so a small
    /// component keeps its share of the score.
    #[test]
    fn append_segment_should_scale_each_row_by_its_largest_component() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = VectorStore::open(dir.path()).unwrap();
        store
            .append_segment("test-model", 3, &[(1, vec![0.5, 0.2, 0.0])])
            .unwrap();
        let hits = store.knn(&[0.0, 1.0, 0.0], 1, None);
        assert_eq!(hits[0].0, 1);
        assert!((hits[0].1 - 0.2).abs() < 0.01, "{hits:?}");
    }

    /// A later row tying the best one does not overtake it.
    #[test]
    fn knn_should_keep_the_first_of_tied_rows_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = VectorStore::open(dir.path()).unwrap();
        store
            .append_segment(
                "test-model",
                2,
                &[
                    (1, vec![0.5, 0.5]),
                    (2, vec![1.0, 0.0]),
                    (3, vec![1.0, 0.0]),
                    // Ties rows 2 and 3 at the cutoff: it must not displace them.
                    (4, vec![1.0, 0.0]),
                ],
            )
            .unwrap();
        let ids: Vec<i64> = store
            .knn(&[1.0, 0.0], 2, None)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, vec![2, 3]);
    }
}

#[cfg(test)]
mod contract_tests;
