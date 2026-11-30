//! `repair` index subcommand
use derive_setters::Setters;
use log::{debug, info, warn};

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
};

use crate::{
    backend::{
        FileType, ReadBackend,
        decrypt::{DecryptReadBackend, DecryptWriteBackend},
    },
    error::{ErrorKind, RusticError, RusticResult},
    index::{GlobalIndex, binarysorted::IndexCollector, indexer::Indexer},
    repofile::{
        IndexFile, IndexId, IndexPack, PackHeader, PackHeaderRef,
        indexfile::IndexMarkType,
        packfile::{PackHeaderReadError, PackId},
    },
    repository::{Open, Repository},
};

#[cfg_attr(feature = "clap", derive(clap::Parser))]
#[derive(Default, Debug, Clone, Copy, Setters)]
#[setters(into)]
#[non_exhaustive]
/// Options for the `repair index` command
pub struct RepairIndexOptions {
    /// Read all data packs, i.e. completely re-create the index
    #[cfg_attr(feature = "clap", clap(long))]
    pub read_all: bool,

    /// Continue if pack headers cannot be read (e.g. packs in cold storage which are not warmed
    /// up). The index entries of these packs are kept unchanged; packs not contained in the index
    /// stay unindexed. Without this option, `repair index` aborts without modifying the repository.
    #[cfg_attr(feature = "clap", clap(long))]
    pub skip_unreadable: bool,
}

/// Maximum number of pack ids to show in messages
const MAX_IDS_SHOWN: usize = 10;

/// Format a list of pack ids for messages, showing at most [`MAX_IDS_SHOWN`] ids
fn format_ids<'a>(ids: impl ExactSizeIterator<Item = &'a PackId>) -> String {
    let len = ids.len();
    let mut s = ids
        .take(MAX_IDS_SHOWN)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if len > MAX_IDS_SHOWN {
        _ = write!(s, ", ... ({} more)", len - MAX_IDS_SHOWN);
    }
    s
}

/// Runs the `repair index` command
///
/// # Type Parameters
///
/// * `P` - The progress bar type
/// * `S` - The state the repository is in
///
/// # Arguments
///
/// * `repo` - The repository to repair
/// * `dry_run` - Whether to actually modify the repository or just print what would be done
pub(crate) fn repair_index<S: Open>(
    repo: &Repository<S>,
    opts: RepairIndexOptions,
    dry_run: bool,
) -> RusticResult<()> {
    if repo.config().append_only == Some(true) {
        return Err(RusticError::new(
            ErrorKind::AppendOnly,
            "Repairing the index is not allowed in append-only repositories. Please disable append-only mode first, if you know what you are doing. Aborting.",
        ));
    }

    let be = repo.dbe();

    // List the index files before listing the packs: A concurrent backup writes its packs before
    // its index file, so all packs contained in the listed index files are also listed.
    let p = repo.progress_spinner("listing index files...");
    let index_ids: Vec<IndexId> = be
        .list(FileType::Index)?
        .into_iter()
        .map(IndexId::from)
        .collect();
    p.finish();

    let mut checker = PackChecker::new(repo, true)?;

    // First compute the complete plan and read all needed pack headers; only modify the
    // repository after everything has been read successfully.
    let mut changed_index = Vec::new();
    let p = repo.progress_counter("reading index...");
    for index in be.stream_list::<IndexFile>(index_ids, &p)? {
        let (index_id, index) = index?;
        let (new_index, changed) = checker.check_pack(index, opts.read_all);
        if changed {
            changed_index.push((index_id, new_index));
        }
    }
    p.finish();

    let (pack_read_header, blocked) = checker.into_pack_to_read();
    if !blocked.is_empty() {
        let details = blocked
            .iter()
            .take(MAX_IDS_SHOWN)
            .map(|pack| format!("{} ({})", pack.id, pack.reason))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(RusticError::new(
            ErrorKind::Repository,
            "`{count}` pack(s) are inconsistent between the hot and the cold part of the repository: {details}. The repository has NOT been modified. For packs missing in the cold part, copy them from the hot part first, e.g. using `rustic init --hot-only`. If the sizes differ, check which copy is correct and fix the repository manually. Then retry.",
        )
        .attach_context("count", blocked.len().to_string())
        .attach_context("details", details));
    }

    // only packs read from the cold part need to be warmed up
    repo.warm_up_wait(
        pack_read_header
            .iter()
            .filter(|pack| !pack.hot)
            .map(|pack| pack.id)
            .collect::<Vec<_>>()
            .into_iter(),
    )?;
    let headers = read_pack_headers(repo, pack_read_header)?;

    let mut new_packs = headers.packs;
    if !headers.unreadable.is_empty() {
        let ids = format_ids(headers.unreadable.iter().map(|pack| &pack.id));
        if !opts.skip_unreadable {
            return Err(RusticError::new(
                ErrorKind::Backend,
                "The headers of `{count}` pack(s) could not be read: {ids}. The repository has NOT been modified. If these packs are in cold or archive storage, warm them up first (e.g. using `--warm-up-command` and `--warm-up-wait-command`) and retry. Use `--skip-unreadable` to keep the current index entries of these packs and continue.",
            )
            .attach_context("count", headers.unreadable.len().to_string())
            .attach_context("ids", ids));
        }
        warn!(
            "keeping the index entries of {} pack(s) whose header could not be read: {ids}",
            headers.unreadable.len(),
        );
        for pack in headers.unreadable {
            match pack.old {
                Some(old) => new_packs.push(old),
                None => warn!("pack {}: not in index, leaving it unindexed", pack.id),
            }
        }
    }

    if !headers.invalid.is_empty() {
        warn!(
            "{} {} pack(s) with invalid header from the index: {}",
            if dry_run { "would remove" } else { "removing" },
            headers.invalid.len(),
            format_ids(headers.invalid.iter())
        );
    }

    if dry_run {
        for (index_id, _) in &changed_index {
            info!("would have modified index file {index_id}");
        }
        return Ok(());
    }

    write_index(repo, &changed_index, new_packs)
}

/// The result of reading pack headers
#[derive(Debug, Default)]
struct ReadHeaders {
    /// The index entries of the packs whose header was read successfully
    packs: Vec<IndexPack>,
    /// The packs whose header is invalid
    invalid: Vec<PackId>,
    /// The packs whose header could not be read
    unreadable: Vec<PackToRead>,
}

/// Read the headers of the given packs and classify the results
fn read_pack_headers<S: Open>(
    repo: &Repository<S>,
    packs: Vec<PackToRead>,
) -> RusticResult<ReadHeaders> {
    let be = repo.dbe();
    let p = repo.progress_counter("reading pack headers");
    p.set_length(packs.len().try_into().map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to convert `pack_read_header` length `{length}` to u64.",
            err,
        )
        .attach_context("length", packs.len().to_string())
    })?);
    let mut result = ReadHeaders::default();
    for pack in packs {
        let id = pack.id;
        debug!("reading pack {id}...");
        match PackHeader::read_from_file(be, id, pack.size_hint, pack.size, pack.hot) {
            Ok(header) => result.packs.push(pack.into_index_pack(header)),
            Err(PackHeaderReadError::Invalid(err)) => {
                warn!("pack {id}: invalid pack header: {}", err.display_log());
                result.invalid.push(id);
            }
            Err(PackHeaderReadError::Unreadable(err)) => {
                if result.unreadable.len() < MAX_IDS_SHOWN {
                    warn!("pack {id}: cannot read pack header: {}", err.display_log());
                } else {
                    debug!("pack {id}: cannot read pack header: {}", err.display_log());
                }
                result.unreadable.push(pack);
            }
        }
        p.inc(1);
    }
    p.finish();
    Ok(result)
}

/// Write the changed index files and the index entries of the given packs, then remove the old index files
///
/// All new index files are written before the old ones are removed: If we are interrupted, the
/// repository may contain duplicate index entries, but no index entry is lost.
fn write_index<S: Open>(
    repo: &Repository<S>,
    changed_index: &[(IndexId, IndexFile)],
    packs: Vec<IndexPack>,
) -> RusticResult<()> {
    let be = repo.dbe();
    for (_, new_index) in changed_index {
        if !new_index.is_empty() {
            _ = be.save_file(new_index)?;
        }
    }
    let indexer = Indexer::new(be.clone()).into_shared();
    for pack in packs {
        indexer.write().unwrap().add(pack)?;
    }
    indexer.write().unwrap().finalize()?;

    be.delete_list(
        true,
        changed_index.iter().map(|(index_id, _)| index_id),
        repo.progress_counter("removing old index files..."),
    )
}

/// A pack file whose header needs to be read
#[derive(Debug)]
struct PackToRead {
    /// The pack id
    id: PackId,
    /// The header size given by the index, if the pack is contained in the index
    size_hint: Option<u32>,
    /// The size of the pack file
    size: u32,
    /// Whether to read the pack from the hot part of a hot/cold repository
    hot: bool,
    /// The index entry of the pack, if it is contained in the index
    old: Option<IndexPack>,
}

impl PackToRead {
    /// Create the index entry from the read pack header, keeping the mark and time of the old entry
    fn into_index_pack(self, header: PackHeader) -> IndexPack {
        let (time, mark) = self
            .old
            .map_or((None, IndexMarkType::None), |old| (old.time, old.mark));
        IndexPack {
            id: self.id,
            blobs: header.into_blobs(),
            time,
            mark,
            ..Default::default()
        }
    }
}

/// A pack which cannot be handled safely because its copies in the hot and the cold part of the
/// repository are inconsistent
#[derive(Debug)]
struct BlockedPack {
    /// The pack id
    id: PackId,
    /// The reason
    reason: &'static str,
}

struct PackChecker {
    /// The packs (in the cold part for hot/cold repositories) and their sizes; packs found in the
    /// index are removed
    packs: HashMap<PackId, u32>,
    /// The packs in the hot part and their sizes, only for hot/cold repositories
    hot_packs: Option<HashMap<PackId, u32>>,
    /// Whether inconsistent hot/cold packs are blocked (`repair index`) or handled like in non
    /// hot/cold repositories (checking the index when reading it)
    block_hot_cold: bool,
    /// The packs found in the index
    seen: HashSet<PackId>,
    packs_to_read: Vec<PackToRead>,
    blocked: Vec<BlockedPack>,
}

impl PackChecker {
    fn new<S: Open>(repo: &Repository<S>, block_hot_cold: bool) -> RusticResult<Self> {
        let be = repo.dbe();
        let p = repo.progress_spinner("listing packs...");
        let packs: HashMap<_, _> = be
            .list_with_size(FileType::Pack)?
            .into_iter()
            .map(|(id, size)| (PackId::from(id), size))
            .collect();
        let hot_packs = repo
            .be_hot
            .as_ref()
            .map(|be_hot| -> RusticResult<HashMap<_, _>> {
                Ok(be_hot
                    .list_with_size(FileType::Pack)?
                    .into_iter()
                    .map(|(id, size)| (PackId::from(id), size))
                    .collect())
            })
            .transpose()?;
        p.finish();

        Ok(Self {
            packs,
            hot_packs,
            block_hot_cold,
            seen: HashSet::new(),
            packs_to_read: Vec::new(),
            blocked: Vec::new(),
        })
    }

    /// The size of the pack in the hot part, if this is a hot/cold repository and the pack exists there
    fn hot_size(&self, id: &PackId) -> Option<u32> {
        self.hot_packs.as_ref()?.get(id).copied()
    }

    /// Plan reading the header of the given pack with the given size
    ///
    /// For hot/cold repositories, packs which are also contained in the hot part (i.e. tree packs)
    /// are read from the hot part. If the sizes in the hot and the cold part differ, the pack is blocked.
    fn read_pack(&mut self, id: PackId, size: u32, old: Option<IndexPack>) {
        let size_hint = old
            .as_ref()
            .map(|p| PackHeaderRef::from_index_pack(p).size());
        let hot = match self.hot_size(&id) {
            None => false,
            Some(hot_size) if hot_size == size => true,
            Some(hot_size) => {
                if self.block_hot_cold {
                    warn!(
                        "pack {id}: size in cold part: {size}, size in hot part: {hot_size}, not repairing"
                    );
                    self.blocked.push(BlockedPack {
                        id,
                        reason: "sizes in hot and cold part differ",
                    });
                    return;
                }
                false
            }
        };
        self.packs_to_read.push(PackToRead {
            id,
            size_hint,
            size,
            hot,
            old,
        });
    }

    fn check_pack(&mut self, indexfile: IndexFile, read_all: bool) -> (IndexFile, bool) {
        let mut new_index = IndexFile::default();
        let mut changed = false;
        for p in indexfile.all_packs() {
            let index_size = p.pack_size();
            let id = p.id;
            if !self.seen.insert(id) {
                // this pack was already indexed in another index file => remove from index!
                debug!("removing duplicate pack {id} from index");
                changed = true;
                continue;
            }
            match self.packs.remove(&id) {
                None if self.block_hot_cold && self.hot_size(&id).is_some() => {
                    warn!(
                        "pack {id}: missing in cold part, but present in hot part, not repairing"
                    );
                    self.blocked.push(BlockedPack {
                        id,
                        reason: "missing in cold part, but present in hot part",
                    });
                    new_index.add(p);
                }
                None => {
                    // this pack does not exist => remove from index!
                    debug!("removing non-existing pack {id} from index");
                    changed = true;
                }
                Some(size) => {
                    if index_size != size {
                        info!(
                            "pack {id}: size computed by index: {index_size}, actual size: {size}, will re-read header"
                        );
                    }

                    if index_size != size || read_all {
                        // pack exists, but sizes do not match or we want to read all pack files
                        self.read_pack(id, size, Some(p));
                        changed = true;
                    } else {
                        new_index.add(p);
                    }
                }
            }
        }
        (new_index, changed)
    }

    /// Returns the packs whose header needs to be read and the blocked packs
    fn into_pack_to_read(mut self) -> (Vec<PackToRead>, Vec<BlockedPack>) {
        // add packs which are listed but not contained in the index
        let unindexed: Vec<_> = self.packs.drain().collect();
        for (id, size) in unindexed {
            self.read_pack(id, size, None);
        }
        (self.packs_to_read, self.blocked)
    }
}

pub(crate) fn index_checked_from_collector<S: Open>(
    repo: &Repository<S>,
    mut collector: IndexCollector,
) -> RusticResult<GlobalIndex> {
    let mut checker = PackChecker::new(repo, false)?;
    let be = repo.dbe();

    let p = repo.progress_counter("reading index...");
    for index in be.stream_all::<IndexFile>(&p)? {
        collector.extend(checker.check_pack(index?.1, false).0.packs);
    }
    p.finish();

    let (pack_read_header, _) = checker.into_pack_to_read();
    // only packs read from the cold part need to be warmed up
    repo.warm_up_wait(
        pack_read_header
            .iter()
            .filter(|pack| !pack.hot)
            .map(|pack| pack.id)
            .collect::<Vec<_>>()
            .into_iter(),
    )?;

    let p = repo.progress_counter("reading pack headers");

    p.set_length(pack_read_header.len().try_into().map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to convert `pack_read_header` length `{length}`  to u64.",
            err,
        )
        .attach_context("length", pack_read_header.len().to_string())
    })?);

    let index_packs: Vec<_> = pack_read_header
        .into_iter()
        .map(|pack| {
            debug!("reading pack {}...", pack.id);
            let header = PackHeader::from_file(be, pack.id, pack.size_hint, pack.size, pack.hot)?;
            p.inc(1);
            Ok(pack.into_index_pack(header))
        })
        .collect::<RusticResult<_>>()?;
    p.finish();

    collector.extend(index_packs);
    Ok(GlobalIndex::new_from_index(collector.into_index()))
}
