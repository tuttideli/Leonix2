//! Submission-time texture updates for a resident, title-filled texture.
//! The direct queue sees immutable copies of changed subresources.
//!
//! Only what changed crosses the PCIe, and only the levels that changed are
//! written: the Xbox moves a texture from its unified memory to the GPU for
//! nothing, and here the same move costs a bus trip of a fifth of that
//! bandwidth (24 GB of DDR4 feeding an 8 GB card). A streamed mip chain is
//! one mip written at a time, and it used to go whole, every frame any byte
//! of it was touched.
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::*;

use super::Staging;
use crate::host::{Host, HostList};
use crate::resource::HostTexture;

#[derive(Clone)]
pub(crate) struct Pending {
    staging: Arc<Staging>,
    copy: Arc<HostTexture>,
}

pub(crate) struct Update {
    pub(crate) copy: Arc<HostTexture>,
    source: ID3D12Resource,
    parts: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
}

/// One subresource an upload carries: `len` bytes from `from` of the detiled
/// staging buffer, laid out at `layout` of the upload buffer, to be copied
/// into `subresource` of the card's copy.
#[derive(Clone, Copy, Debug)]
struct Part {
    subresource: u32,
    layout: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    from: u64,
    len: u64,
}

/// Where the bytes of a subresource begin inside the upload buffer.
const ALIGN: u64 = D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT as u64;

/// Whether a texture is tracked level by level, so that its upload sends only
/// the levels that changed (`VICTORY_PARTIAL_TEXTURE_UPLOADS=0` to turn it
/// off: the first thing to try when a texture looks stale).
///
/// It is on because the alternative was measured in the plays themselves: a
/// frame of run 18 uploaded 5,411 subresources of 1,120 textures, each of them
/// the texture whole, for one of its mips streamed in. A 40 MB texture is 40 MB
/// of PCIe trip and of the card's write bandwidth for a level nobody rewrote,
/// and it is the trip the box cannot afford while the world moves.
///
/// What it costs: a level hash is the only word that a level did not change,
/// and it is taken for the bytes a refresh could read. A texture with a level
/// no refresh has hashed — never read whole, read by runs and missing what the
/// write-watch did not report — is uploaded whole, as it was before this
/// module, and every `VICTORY_TEXTURE_FULL_EVERY`-th refresh reads it whole to
/// catch what the watch misses (`crate::texture::full_every`).
pub(super) fn track_refresh(staging: &Staging) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    crate::toggled!("VICTORY_PARTIAL_TEXTURE_UPLOADS")
        && staging.uploaded.load(Relaxed)
        && !staging.once.load(Relaxed)
        && !staging.on_demand
        && staging.first == 0
        && staging.level0 == 0
        && !staging.source_spans.is_empty()
        && staging.source_spans.iter().all(Option::is_some)
}

pub(super) fn eligible(staging: &Staging, copy: &HostTexture) -> bool {
    track_refresh(staging)
        && copy.flags() & 7 == 0
        && !copy.grown.load(std::sync::atomic::Ordering::Relaxed)
}

pub(super) fn queue(list: &HostList, staging: Arc<Staging>, copy: Arc<HostTexture>) {
    list.defer_texture(staging.clone());
    list.defer_texture_upload(Pending { staging, copy });
}

fn changed<'a>(
    staged: &'a [Option<blake3::Hash>],
    scheduled: &'a [Option<blake3::Hash>],
) -> impl Iterator<Item = usize> + 'a {
    staged.iter().enumerate().filter_map(|(index, version)| {
        let already = version.is_some() && scheduled.get(index) == Some(version);
        (!already).then_some(index)
    })
}

/// The bytes of the staging buffer one subresource takes: its rows at its
/// pitch, cut at the buffer's end, because the last row of the last
/// subresource is not padded to its pitch and a block of the pool goes on
/// there with another texture's (the detiling cuts it the same way).
/// `None` when the footprint begins at or past that end, or says more rows
/// than the buffer holds, which is a map to upload a texture whole by.
fn subresource_bytes(footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT, rows: u32, bytes: u64) -> Option<u64> {
    let whole = u64::from(footprint.Footprint.RowPitch)
        .checked_mul(u64::from(rows))?
        .checked_mul(u64::from(footprint.Footprint.Depth))?;
    (footprint.Offset < bytes).then_some(whole.min(bytes - footprint.Offset))
}

/// What has to cross the PCIe to bring the card's copy of a texture up to
/// date: the subresources whose detiled bytes have a hash the last upload did
/// not queue ([`changed`]), packed into one buffer `ALIGN` bytes apart, with
/// the upload buffer's bytes and the staging bytes of the levels that stay
/// home.
///
/// `None` when there is nothing to send, or when the staging buffer cannot be
/// trusted level by level — a level no refresh has hashed, a footprint without
/// its row count, a footprint past the buffer's end. That is the answer that
/// uploads the texture whole: this module never sends what the buffer does not
/// know, because the card's copy of a level it is not given keeps what it had,
/// and a run that turns a streamed texture into the picture its predecessor
/// left there is what this whole path exists to avoid.
#[allow(clippy::too_many_arguments)]
fn plan(
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    rows: &[u32],
    staged: &[Option<blake3::Hash>],
    scheduled: &[Option<blake3::Hash>],
    first: u32,
    level0: u32,
    bytes: u64,
) -> Option<(Vec<Part>, u64, u64)> {
    if staged.len() != footprints.len() || staged.iter().any(Option::is_none) {
        return None;
    }
    // Every footprint is measured, not only the changed ones: a map that is
    // wrong anywhere is too wrong to pick parts of it out of.
    let mut sizes = Vec::with_capacity(footprints.len());
    for (footprint, &rows) in footprints.iter().zip(rows) {
        sizes.push(subresource_bytes(footprint, rows, bytes)?);
    }
    let mut parts = Vec::new();
    let mut total = 0u64;
    let mut sent = 0u64;
    for index in changed(staged, scheduled) {
        let size = *sizes.get(index)?;
        let start = total.next_multiple_of(ALIGN);
        total = start.checked_add(size)?;
        sent += size;
        let footprint = footprints[index];
        parts.push(Part {
            // The footprints cover the mips that were read, of one slice
            // (`track_refresh` asks for textures whose chain starts at the
            // first of both): the card's subresource of the `index`th of them
            // is that far past the copy's first level.
            subresource: first.saturating_sub(level0) + index as u32,
            layout: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: start, ..footprint },
            from: footprint.Offset,
            len: size,
        });
    }
    (!parts.is_empty()).then(|| {
        let spared = sizes.iter().sum::<u64>().saturating_sub(sent);
        (parts, total, spared)
    })
}

impl Pending {
    pub(crate) fn prepare(&self, host: &Host, list: &HostList) -> Option<Update> {
        use std::sync::atomic::Ordering::Relaxed;
        let staging = &self.staging;
        let mut last = staging.last.lock().unwrap_or_else(|e| e.into_inner());
        let (parts, bytes, spared) = plan(
            &staging.footprints,
            &staging.rows,
            &last.staged_versions,
            &last.scheduled_versions,
            staging.first,
            staging.level0,
            staging.bytes,
        )?;
        let (source, base, data) = list.texture_upload(host, bytes)?;
        for part in &parts {
            // SAFETY: both mappings are live and distinct, and `plan` kept
            // every range inside the staging buffer's bytes and inside the
            // upload buffer whose size it counted.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    staging.data.add(part.from as usize),
                    data.add(part.layout.Offset as usize),
                    part.len as usize,
                );
            }
        }
        // Prelude and consumer are recorded on the same queue under the
        // submission lock. The immutable source is held by the consumer.
        // [`HostList::prelude`] records every update it is given and is asked
        // for whenever there is one, so what is scheduled here is what the
        // card is being told: an upload that fails to allocate is never
        // scheduled at all, and the next submission sends the level again.
        last.scheduled_versions = last.staged_versions.clone();
        drop(last);
        staging.note_held();
        staging.dirty.store(false, Relaxed);
        COPIES[0].fetch_add(parts.len() as u64, Relaxed);
        COPIES[1].fetch_add(bytes, Relaxed);
        COPIES[2].fetch_add(spared, Relaxed);
        Some(Update {
            copy: self.copy.clone(),
            source,
            parts: parts
                .into_iter()
                .map(|part| {
                    let mut layout = part.layout;
                    layout.Offset += base;
                    (part.subresource, layout)
                })
                .collect(),
        })
    }
}

impl Update {
    pub(crate) fn record(&self, list: &ID3D12GraphicsCommandList) {
        record_parts(list, &self.copy.texture, &self.source, &self.parts);
    }
}

pub(crate) fn record_parts(
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    source: &ID3D12Resource,
    parts: &[(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)],
) {
    for &(index, footprint) in parts {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed COM references owned by this update.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: index,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(source) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        // SAFETY: the prelude transitioned the resource to COPY_DEST.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
}

/// Subresources sent, bytes of the upload buffer they filled, and staging
/// bytes of the levels that stayed home: what the PCIe did not carry, as
/// `copystat`'s `incremental_texture_upload_*` lines of the resource log.
pub(crate) static COPIES: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Refreshes the level tracking let go because the title was writing the
/// texture's memory at the time: it is streaming the texture in, and reading
/// bytes as they land is not a hash of anything. Nothing is lost — the level
/// hashes stay what they were, the write-watch keeps its marks, and the next
/// list that samples the texture asks again. It is what to look at when a
/// texture seems slow to come in, and what says the wait is rare.
pub(crate) static SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::{ALIGN, changed, plan, subresource_bytes};
    use windows::Win32::Graphics::Direct3D12::{D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_SUBRESOURCE_FOOTPRINT};

    #[test]
    fn only_unscheduled_versions_are_copied() {
        let a = Some(blake3::hash(b"before"));
        let b = Some(blake3::hash(b"after"));
        assert_eq!(
            super::changed(&[a, b, a, None], &[a, a, a, None]).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(super::changed(&[a, b], &[]).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(super::changed(&[b, a], &[b, a]).count(), 0);
    }

    fn footprint(offset: u64, pitch: u32, height: u32, depth: u32) -> D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: offset,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Width: pitch / 4,
                Height: height,
                Depth: depth,
                RowPitch: pitch,
                ..Default::default()
            },
        }
    }

    /// Four mips of a texture whose rows are 64 bytes: 16, 8, 3 and 2 rows of
    /// a slice each, one after the other in a buffer rounded up to an
    /// alignment — so that the last two levels are not a whole number of
    /// alignments apiece, and a plan that sends them both pays for the room
    /// between them. Its bytes, hashed, are `a` to `d`.
    fn chain() -> (Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>, Vec<u32>, u64) {
        let mut footprints = Vec::new();
        let mut rows = Vec::new();
        let mut offset = 0u64;
        for height in [16u32, 8, 3, 2] {
            footprints.push(footprint(offset, 64, height, 1));
            rows.push(height);
            offset += 64 * u64::from(height);
        }
        let bytes = offset.next_multiple_of(ALIGN);
        (footprints, rows, bytes)
    }

    fn hashed(names: &[&[u8]]) -> Vec<Option<blake3::Hash>> {
        names.iter().map(|name| Some(blake3::hash(name))).collect()
    }

    #[test]
    fn a_texture_nothing_changed_in_sends_nothing() {
        let (footprints, rows, bytes) = chain();
        let staged = hashed(&[b"a", b"b", b"c", b"d"]);
        assert!(plan(&footprints, &rows, &staged, &staged, 0, 0, bytes).is_none());
        assert!(plan(&footprints, &rows, &staged, &[], 0, 0, bytes).is_some());
    }

    #[test]
    fn one_changed_mip_crosses_and_the_others_stay_home() {
        let (footprints, rows, bytes) = chain();
        let staged = hashed(&[b"a", b"b", b"c", b"d"]);
        let scheduled = hashed(&[b"a", b"gone", b"c", b"d"]);
        let (parts, sent, spared) = plan(&footprints, &rows, &staged, &scheduled, 0, 0, bytes).unwrap();
        assert_eq!(parts.len(), 1, "{parts:?}");
        assert_eq!(parts[0].subresource, 1);
        // The second mip's 8 rows of 64 bytes, and nothing else: the 1,024
        // bytes below it and the 320 above it are where the card has them.
        assert_eq!(parts[0].len, 512);
        assert_eq!((parts[0].from, parts[0].layout.Offset), (1024, 0));
        assert_eq!((sent, spared), (512, 1344));
    }

    #[test]
    fn every_part_starts_where_the_card_wants_it() {
        let (footprints, rows, bytes) = chain();
        let staged = hashed(&[b"a", b"b", b"new", b"newer"]);
        let scheduled = hashed(&[b"a", b"b", b"c", b"d"]);
        let (parts, sent, spared) = plan(&footprints, &rows, &staged, &scheduled, 0, 0, bytes).unwrap();
        assert_eq!(parts.len(), 2);
        // The levels go in as the texture holds them, and the second does not
        // follow the first byte for byte: it starts again on an alignment, and
        // the upload buffer is bigger than what the two levels are made of.
        assert_eq!(parts[0].len, 192);
        assert_eq!(parts[1].len, 128);
        assert_eq!(parts[1].layout.Offset, 192u64.next_multiple_of(ALIGN));
        assert!(parts[1].layout.Offset > parts[0].layout.Offset + parts[0].len);
        assert_eq!(sent, parts[1].layout.Offset + 128);
        assert!(sent > 192 + 128, "{sent}");
        assert_eq!(spared, 1024 + 512);
        for part in &parts {
            assert_eq!(part.layout.Offset % ALIGN, 0, "{part:?}");
            assert!(part.from + part.len <= bytes, "{part:?}");
        }
    }

    #[test]
    fn a_level_the_staging_buffer_never_hashed_is_uploaded_whole() {
        let (footprints, rows, bytes) = chain();
        let staged = hashed(&[b"a", b"b", b"c", b"d"]);
        for index in 0..4 {
            let mut unhashed = staged.clone();
            unhashed[index] = None;
            assert!(
                plan(&footprints, &rows, &unhashed, &[], 0, 0, bytes).is_none(),
                "level {index} of an unhashed texture must not be sent in parts"
            );
        }
    }

    #[test]
    fn a_map_that_does_not_fit_the_buffer_uploads_whole() {
        let staged = hashed(&[b"a"]);
        // A subresource beginning at the buffer's end: it has no bytes to
        // copy, and `bytes - offset` is not a length to ask for. (The plan
        // used to subtract it, and a debug build panicked there.)
        let past = footprint(2048, 64, 16, 1);
        assert!(subresource_bytes(&past, 16, 2048).is_none());
        assert!(plan(&[past], &[16], &staged, &[], 0, 0, 2048).is_none());
        // A footprint without its row count.
        assert!(plan(&[footprint(0, 64, 16, 1)], &[], &staged, &[], 0, 0, 2048).is_none());
        // A footprint whose rows come to more than the buffer's bytes: the
        // copy is cut at the end, as the detiling cuts it.
        let last = footprint(1920, 64, 16, 1);
        assert_eq!(subresource_bytes(&last, 16, 2048), Some(128));
        let (parts, sent, _) = plan(&[last], &[16], &staged, &[], 0, 0, 2048).unwrap();
        assert_eq!((parts[0].len, sent), (128, 128));
    }

    #[test]
    fn an_absurd_footprint_does_not_wrap_into_a_short_copy() {
        let staged = hashed(&[b"a", b"b"]);
        // A pitch and a row count whose product passes a 64-bit number: the
        // multiplying used to wrap in a release build and to panic in a debug
        // one, and either way the level went to the card short of its bytes.
        let big = footprint(0, u32::MAX, u32::MAX, u32::MAX);
        assert!(subresource_bytes(&big, u32::MAX, 4096).is_none());
        assert!(plan(&[big, footprint(0, 64, 4, 1)], &[u32::MAX, 4], &staged, &[], 0, 0, 4096).is_none());
        // One that passes a 64-bit number is cut at the buffer as any other.
        let wide = footprint(0, 1 << 30, 1 << 20, 1 << 10);
        assert_eq!(subresource_bytes(&wide, 1 << 20, 4096), Some(4096));
    }

    #[test]
    fn the_subresource_of_a_level_counted_from_the_copy_it_feeds() {
        let (footprints, rows, bytes) = chain();
        let staged = hashed(&[b"a", b"b", b"c", b"d"]);
        let scheduled = hashed(&[b"a", b"b", b"c", b"old"]);
        // The card's copy beginning one level before the mips that were read
        // moves every subresource index by that much.
        let (parts, _, spared) = plan(&footprints, &rows, &staged, &scheduled, 2, 1, bytes).unwrap();
        assert_eq!(parts[0].subresource, 4);
        assert_eq!(spared, 1024 + 512 + 192);
        // And a copy that begins past them numbers its levels from its own
        // first: never an index below 0.
        let (again, _, _) = plan(&footprints, &rows, &staged, &scheduled, 0, 3, bytes).unwrap();
        assert_eq!(again[0].subresource, 3);
    }

    #[test]
    fn a_whole_texture_changed_spares_nothing() {
        let (footprints, rows, bytes) = chain();
        let staged = hashed(&[b"a", b"b", b"c", b"d"]);
        let scheduled = hashed(&[b"w", b"x", b"y", b"z"]);
        let (parts, sent, spared) = plan(&footprints, &rows, &staged, &scheduled, 0, 0, bytes).unwrap();
        assert_eq!(parts.len(), 4);
        assert_eq!(spared, 0);
        // Aligned, and with the room between the parts the card asks for: more
        // than the 1,856 bytes of the texture itself.
        assert!((1856..1856 + 4 * ALIGN).contains(&sent), "{sent}");
        assert_eq!(changed(&staged, &scheduled).collect::<Vec<_>>(), [0, 1, 2, 3]);
    }
}
