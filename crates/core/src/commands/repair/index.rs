//! `repair` index subcommand
use derive_setters::Setters;
use jiff::Timestamp;
use log::{debug, info, warn};

use std::{
    collections::{HashMap, HashSet},
    fmt::{Display, Write},
};

use crate::{
    backend::{
        FileType, ReadBackend,
        decrypt::{DecryptBackend, DecryptReadBackend, DecryptWriteBackend},
    },
    crypto::aespoly1305::Key,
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
    /// stay unindexed. Without this option, `repair index` aborts without modifying the repository
    /// (in dry-run mode, which does not warm up packs, such packs are only reported).
    #[cfg_attr(feature = "clap", clap(long))]
    pub skip_unreadable: bool,

    /// Maximum number of packs which may be removed from the index, i.e. packs which are contained
    /// in the index but missing in the repository or whose header is invalid. If more packs would be
    /// removed, abort without modifying the repository. [default: 0 for hot/cold repositories,
    /// unlimited otherwise]
    #[cfg_attr(feature = "clap", clap(long, value_name = "N"))]
    pub max_remove: Option<usize>,
}

/// Maximum number of ids to show in messages
const MAX_IDS_SHOWN: usize = 10;

/// Format a list of ids for messages, showing at most [`MAX_IDS_SHOWN`] ids
pub(super) fn format_ids<'a, T: Display + 'a>(ids: impl ExactSizeIterator<Item = &'a T>) -> String {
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

    // Find the entries to keep for packs contained in multiple index files. This needs to read the
    // index twice, but avoids keeping the whole index in memory.
    let mut duplicates = DuplicateFinder::default();
    let p = repo.progress_counter("finding duplicate index entries...");
    for index in be.stream_list::<IndexFile>(index_ids.clone(), &p)? {
        duplicates.add(&index?.1);
    }
    p.finish();
    checker.duplicate_entries = duplicates.into_duplicate_entries();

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

    let plan = checker.into_plan();
    check_blocked(&plan.blocked)?;
    if !plan.missing.is_empty() {
        info!(
            "found {} pack(s) in the index which are missing in the repository: {}",
            plan.missing.len(),
            format_ids(plan.missing.iter())
        );
    }
    if plan.duplicates > 0 {
        info!("found {} duplicate index entries", plan.duplicates);
    }
    // Check the limit before warming up and reading packs; this is checked again after reading.
    let max_remove = opts
        .max_remove
        .unwrap_or_else(|| if repo.be_hot.is_some() { 0 } else { usize::MAX });
    check_removals(max_remove, &plan.missing, &[])?;

    let to_read = plan.to_read.len();
    // In dry-run mode, don't warm up as this may be costly (e.g. restoring from archive storage)
    let headers = read_pack_headers(repo, plan.to_read, !dry_run)?;
    check_hot_invalid(&headers.hot_invalid)?;
    let unreadable = headers.unreadable.len();
    headers.report_invalid();

    let mut new_packs = headers.packs;
    handle_unreadable(
        headers.unreadable,
        opts.skip_unreadable,
        dry_run,
        &mut new_packs,
    )?;
    check_removals(max_remove, &plan.missing, &headers.invalid)?;

    info!(
        "{}: {} index file(s) to rewrite, {} pack header(s) read ({} unreadable{}), {} pack(s) removed from the index ({} missing, {} with invalid header), {} duplicate entries removed",
        if dry_run {
            "would repair index"
        } else {
            "repairing index"
        },
        changed_index.len(),
        to_read,
        unreadable,
        if dry_run && unreadable > 0 && !opts.skip_unreadable {
            ", results for these are NOT confirmed"
        } else {
            ""
        },
        plan.missing.len() + headers.invalid.len(),
        plan.missing.len(),
        headers.invalid.len(),
        plan.duplicates,
    );

    if dry_run {
        for (index_id, _) in &changed_index {
            info!("would have modified index file {index_id}");
        }
        return Ok(());
    }

    write_index(repo, &changed_index, new_packs)
}

/// Abort if there are packs which are inconsistent between the hot and the cold part
fn check_blocked(blocked: &[BlockedPack]) -> RusticResult<()> {
    if blocked.is_empty() {
        return Ok(());
    }
    let details = blocked
        .iter()
        .take(MAX_IDS_SHOWN)
        .map(|pack| format!("{} ({})", pack.id, pack.reason))
        .collect::<Vec<_>>()
        .join(", ");
    Err(RusticError::new(
        ErrorKind::Repository,
        "`{count}` pack(s) are inconsistent between the hot and the cold part of the repository: {details}. The repository has NOT been modified. For packs missing in the cold part, copy them from the hot part first, e.g. using `rustic init --hot-only`. If the sizes differ, check which copy is correct and fix the repository manually. Then retry.",
    )
    .attach_context("count", blocked.len().to_string())
    .attach_context("details", details))
}

/// Abort if there are packs whose copy in the hot part is damaged while the copy in the cold part is valid
fn check_hot_invalid(hot_invalid: &[IndexPack]) -> RusticResult<()> {
    if hot_invalid.is_empty() {
        return Ok(());
    }
    Err(RusticError::new(
        ErrorKind::Repository,
        "The copies of `{count}` pack(s) in the hot part of the repository are damaged, but the copies in the cold part are valid: {ids}. The repository has NOT been modified. Remove the damaged copies from the hot part of the repository and retry. For packs contained in the index, `rustic init --hot-only` copies packs missing in the hot part from the cold part (it does not replace damaged copies which have the correct size).",
    )
    .attach_context("count", hot_invalid.len().to_string())
    .attach_context("ids", format_ids(hot_invalid.iter().map(|pack| &pack.id))))
}

/// Abort if more than `max_remove` packs would be removed from the index
fn check_removals(max_remove: usize, missing: &[PackId], invalid: &[PackId]) -> RusticResult<()> {
    let count = missing.len() + invalid.len();
    if count <= max_remove {
        return Ok(());
    }
    Err(RusticError::new(
        ErrorKind::Repository,
        "Refusing to remove `{count}` pack(s) from the index, the limit is `{max_remove}`. `{missing}` pack(s) are contained in the index, but missing in the repository: {missing_ids}. `{invalid}` pack(s) have an invalid header: {invalid_ids}. The repository has NOT been modified. Packs can wrongly appear to be missing, e.g. if listing the repository was incomplete or a wrong repository location is used. Check that these packs are really missing or damaged, e.g. using the tools of your storage provider. If removing them from the index is intended, retry with `--max-remove {count}`.",
    )
    .attach_context("count", count.to_string())
    .attach_context("max_remove", max_remove.to_string())
    .attach_context("missing", missing.len().to_string())
    .attach_context("missing_ids", format_ids(missing.iter()))
    .attach_context("invalid", invalid.len().to_string())
    .attach_context("invalid_ids", format_ids(invalid.iter())))
}

/// Abort if there are unreadable packs, unless `skip_unreadable` is set. Then keep the existing
/// index entries of the unreadable packs.
///
/// In dry-run mode, packs are not warmed up, so unreadable packs are only reported.
fn handle_unreadable(
    unreadable: Vec<PackToRead>,
    skip_unreadable: bool,
    dry_run: bool,
    new_packs: &mut Vec<IndexPack>,
) -> RusticResult<()> {
    if unreadable.is_empty() {
        return Ok(());
    }
    let ids = format_ids(unreadable.iter().map(|pack| &pack.id));
    if dry_run && !skip_unreadable {
        warn!(
            "The headers of {} pack(s) could not be read: {ids}. Packs are not warmed up in dry-run mode, so the results for these packs are NOT confirmed. Without dry-run, these packs are warmed up first if warm-up is configured or needed by the backend, and repairing the index aborts if they still cannot be read (unless `--skip-unreadable` is used). The following assumes that their index entries are kept.",
            unreadable.len()
        );
    } else if !skip_unreadable {
        return Err(RusticError::new(
            ErrorKind::Backend,
            "The headers of `{count}` pack(s) could not be read: {ids}. The repository has NOT been modified. If these packs are in cold or archive storage, warm them up first (e.g. using `--warm-up-command` and `--warm-up-wait-command`) and retry. Use `--skip-unreadable` to keep the current index entries of these packs and continue.",
        )
        .attach_context("count", unreadable.len().to_string())
        .attach_context("ids", ids));
    }
    warn!(
        "keeping the index entries of {} pack(s) whose header could not be read: {ids}",
        unreadable.len(),
    );
    for pack in unreadable {
        match pack.old {
            Some(old) => new_packs.push(old),
            None => warn!("pack {}: not in index, leaving it unindexed", pack.id),
        }
    }
    Ok(())
}

/// The result of reading pack headers
#[derive(Debug, Default)]
struct ReadHeaders {
    /// The index entries of the packs whose header was read successfully
    packs: Vec<IndexPack>,
    /// The index entries of the packs whose copy in the hot part is damaged, read from the cold part
    hot_invalid: Vec<IndexPack>,
    /// The packs contained in the index whose header is invalid
    invalid: Vec<PackId>,
    /// The packs not contained in the index whose header is invalid
    invalid_unindexed: Vec<PackId>,
    /// The packs whose header could not be read
    unreadable: Vec<PackToRead>,
    /// The first error for an invalid or unreadable pack
    first_error: Option<Box<RusticError>>,
}

impl ReadHeaders {
    /// Log the packs with invalid header
    fn report_invalid(&self) {
        if !self.invalid.is_empty() {
            warn!(
                "found {} pack(s) in the index with invalid header: {}",
                self.invalid.len(),
                format_ids(self.invalid.iter())
            );
        }
        if !self.invalid_unindexed.is_empty() {
            warn!(
                "{} pack(s) not contained in the index have an invalid header and stay unindexed: {}",
                self.invalid_unindexed.len(),
                format_ids(self.invalid_unindexed.iter())
            );
        }
    }

    fn add_invalid(&mut self, pack: &PackToRead, err: Box<RusticError>) {
        warn!(
            "pack {}: invalid pack header: {}",
            pack.id,
            err.display_log()
        );
        if pack.old.is_some() {
            self.invalid.push(pack.id);
        } else {
            self.invalid_unindexed.push(pack.id);
        }
        _ = self.first_error.get_or_insert(err);
    }

    fn add_unreadable(&mut self, pack: PackToRead, err: Box<RusticError>) {
        if self.unreadable.len() < MAX_IDS_SHOWN {
            warn!(
                "pack {}: cannot read pack header: {}",
                pack.id,
                err.display_log()
            );
        } else {
            debug!(
                "pack {}: cannot read pack header: {}",
                pack.id,
                err.display_log()
            );
        }
        self.unreadable.push(pack);
        _ = self.first_error.get_or_insert(err);
    }
}

/// Warm up the packs to read from the cold part (if `warm_up` is set), read the headers of the given packs and classify the results
///
/// Packs to be read from the hot part of a hot/cold repository are read directly from the hot
/// backend (bypassing the local cache). If this fails, they are read from the cold part. If the
/// copy in the cold part is valid while the copy in the hot part is invalid, the pack is reported
/// in [`ReadHeaders::hot_invalid`].
fn read_pack_headers<S: Open>(
    repo: &Repository<S>,
    packs: Vec<PackToRead>,
    warm_up: bool,
) -> RusticResult<ReadHeaders> {
    let be = repo.dbe();
    let be_hot = repo
        .be_hot
        .as_ref()
        .map(|be_hot| DecryptBackend::new(be_hot.clone(), *be.key()));

    // only packs read from the cold part need to be warmed up
    if warm_up {
        repo.warm_up_wait(
            packs
                .iter()
                .filter(|pack| !pack.hot)
                .map(|pack| pack.id)
                .collect::<Vec<_>>()
                .into_iter(),
        )?;
    }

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
    let mut retry_cold = Vec::new();
    for pack in packs {
        let id = pack.id;
        debug!("reading pack {id}...");
        let header = match (&be_hot, pack.hot) {
            (Some(be_hot), true) => {
                PackHeader::read_from_file(be_hot, id, pack.size_hint, pack.size)
            }
            _ => PackHeader::read_from_file(be, id, pack.size_hint, pack.size),
        };
        match header {
            Ok(header) => result.packs.push(pack.into_index_pack(header)),
            Err(err) if pack.hot => {
                warn!(
                    "pack {id}: cannot read pack header from hot part, trying cold part: {}",
                    err.as_inner().display_log()
                );
                retry_cold.push((pack, err));
            }
            Err(PackHeaderReadError::Invalid(err)) => result.add_invalid(&pack, err),
            Err(PackHeaderReadError::Unreadable(err)) => result.add_unreadable(pack, err),
        }
        p.inc(1);
    }
    p.finish();

    if !retry_cold.is_empty() {
        if warm_up {
            repo.warm_up_wait(
                retry_cold
                    .iter()
                    .map(|(pack, _)| pack.id)
                    .collect::<Vec<_>>()
                    .into_iter(),
            )?;
        }
        let p = repo.progress_counter("reading pack headers from cold part");
        p.set_length(retry_cold.len() as u64);
        for (pack, hot_err) in retry_cold {
            match (
                PackHeader::read_from_file(be, pack.id, pack.size_hint, pack.size),
                hot_err,
            ) {
                (Ok(header), PackHeaderReadError::Invalid(err)) => {
                    warn!(
                        "pack {}: copy in hot part is damaged, copy in cold part is valid: {}",
                        pack.id,
                        err.display_log()
                    );
                    result.hot_invalid.push(pack.into_index_pack(header));
                }
                (Ok(header), PackHeaderReadError::Unreadable(_)) => {
                    result.packs.push(pack.into_index_pack(header));
                }
                (Err(PackHeaderReadError::Invalid(err)), PackHeaderReadError::Invalid(_)) => {
                    result.add_invalid(&pack, err);
                }
                // the copy in the hot part may be valid, so don't consider the pack as invalid
                (Err(PackHeaderReadError::Invalid(_)), PackHeaderReadError::Unreadable(err))
                | (Err(PackHeaderReadError::Unreadable(err)), _) => {
                    result.add_unreadable(pack, err);
                }
            }
            p.inc(1);
        }
        p.finish();
    }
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
    write_new_index(be, changed_index, packs).map_err(|err| {
        add_hot_only_guidance(
            repo,
            err.append_guidance_line(
                "Writing the repaired index failed. The old index files have not been removed, so no index entry is lost, but the index may contain duplicate entries. Run `repair index` again to remove them.",
            ),
        )
    })?;

    be.delete_list(
        true,
        changed_index.iter().map(|(index_id, _)| index_id),
        repo.progress_counter("removing old index files..."),
    )
    .map_err(|err| {
        add_hot_only_guidance(
            repo,
            err.append_guidance_line(
                "Removing the old index files failed. No index entry is lost, but the index may contain duplicate entries. Run `repair index` again to remove them.",
            ),
        )
    })
}

/// Write the changed index files and the index entries of the given packs
fn write_new_index(
    be: &DecryptBackend<Key>,
    changed_index: &[(IndexId, IndexFile)],
    packs: Vec<IndexPack>,
) -> RusticResult<()> {
    for (_, new_index) in changed_index {
        if !new_index.is_empty() {
            _ = be.save_file(new_index)?;
        }
    }
    let indexer = Indexer::new(be.clone()).into_shared();
    for pack in packs {
        indexer.write().unwrap().add(pack)?;
    }
    indexer.write().unwrap().finalize()
}

/// Add guidance about index files which exist only in the hot part of a hot/cold repository
///
/// Files are written to the hot part first and removed from the cold part first. So if writing to
/// the cold part or removing from the hot part fails, the hot part may contain index files which
/// are missing in the cold part. We don't remove them automatically, as they could also belong to
/// a concurrent operation.
fn add_hot_only_guidance<S>(repo: &Repository<S>, err: Box<RusticError>) -> Box<RusticError> {
    let Some(be_hot) = &repo.be_hot else {
        return err;
    };
    let (Ok(hot), Ok(cold)) = (
        be_hot.list(FileType::Index),
        repo.be_cold.list(FileType::Index),
    ) else {
        return err;
    };
    let cold: HashSet<_> = cold.into_iter().collect();
    let only_hot: Vec<_> = hot
        .into_iter()
        .filter(|id| !cold.contains(id))
        .map(|id| id.to_string())
        .collect();
    if only_hot.is_empty() {
        return err;
    }
    err.append_guidance_line(format!(
        "These index files exist only in the hot part of the repository, probably left over by this run: {}. They make `rustic check` fail and are not removed by `repair index`. If no other rustic process which writes to the repository (e.g. backup, prune, forget, copy or repair) is running, remove them from the hot part of the repository, then run `repair index` again.",
        only_hot.join(", ")
    ))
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

/// The precedence of an index entry if a pack is contained multiple times in the index
type Precedence = (u8, Option<Timestamp>);

/// The precedence of an index entry if a pack is contained multiple times in the index: Only the
/// entry with the smallest precedence is kept.
///
/// Entries are ordered first by mark (none -> to-recover -> to-delete), then by the earliest time.
///
/// Note that this differs from prune, which prefers to-recover over none (to not recover too
/// early). For `repair index`, duplicates are left over from an interrupted operation and:
/// - none and to-delete: a parallel backup may use the data, so we have to ignore the to-delete
/// - none and to-recover: prune already decided to recover the pack (after `keep-marked`), so take
///   none. Keeping to-recover would hide the blobs from all commands using the index until the
///   next prune after `keep-marked`.
/// - to-recover and to-delete: prune decided to recover the pack, so take to-recover
fn duplicate_precedence(mark: IndexMarkType, time: Option<Timestamp>) -> Precedence {
    let mark = match mark {
        IndexMarkType::None => 0,
        IndexMarkType::Recover => 1,
        IndexMarkType::Delete => 2,
    };
    (mark, time)
}

/// The entry to keep for a pack contained multiple times in the index
#[derive(Debug)]
struct DuplicateEntry {
    /// The precedence of the entry to keep, see [`duplicate_precedence`]
    precedence: Precedence,
    /// Whether the entry to keep was already found
    taken: bool,
}

/// Finds the entries to keep for packs contained multiple times in the index
///
/// This is independent of the order in which the index files are read.
#[derive(Debug, Default)]
struct DuplicateFinder {
    /// The best precedence and the number of entries for each pack
    packs: HashMap<PackId, (Precedence, usize)>,
}

impl DuplicateFinder {
    fn add(&mut self, index: &IndexFile) {
        let entries = index
            .packs
            .iter()
            .map(|p| (p, IndexMarkType::None))
            .chain(
                index
                    .packs_to_delete
                    .iter()
                    .map(|p| (p, IndexMarkType::Delete)),
            )
            .chain(
                index
                    .packs_to_recover
                    .iter()
                    .map(|p| (p, IndexMarkType::Recover)),
            );
        for (p, mark) in entries {
            let precedence = duplicate_precedence(mark, p.time);
            _ = self
                .packs
                .entry(p.id)
                .and_modify(|(best, count)| {
                    *best = (*best).min(precedence);
                    *count += 1;
                })
                .or_insert((precedence, 1));
        }
    }

    fn into_duplicate_entries(self) -> HashMap<PackId, DuplicateEntry> {
        self.packs
            .into_iter()
            .filter(|(_, (_, count))| *count > 1)
            .map(|(id, (precedence, _))| {
                (
                    id,
                    DuplicateEntry {
                        precedence,
                        taken: false,
                    },
                )
            })
            .collect()
    }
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
    /// For packs contained multiple times in the index: the precedence of the entry to keep and
    /// whether it was already taken. If not given, the first entry found is kept.
    duplicate_entries: HashMap<PackId, DuplicateEntry>,
    packs_to_read: Vec<PackToRead>,
    blocked: Vec<BlockedPack>,
    /// The packs contained in the index, but missing in the repository
    missing: Vec<PackId>,
    /// The number of duplicate index entries
    duplicates: usize,
}

/// What to do to repair the index
#[derive(Debug)]
struct RepairPlan {
    /// The packs whose header needs to be read
    to_read: Vec<PackToRead>,
    /// The packs which cannot be handled safely
    blocked: Vec<BlockedPack>,
    /// The packs contained in the index, but missing in the repository
    missing: Vec<PackId>,
    /// The number of duplicate index entries
    duplicates: usize,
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
            duplicate_entries: HashMap::new(),
            packs_to_read: Vec::new(),
            blocked: Vec::new(),
            missing: Vec::new(),
            duplicates: 0,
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
            if let Some(dup) = self.duplicate_entries.get_mut(&id) {
                if dup.taken || dup.precedence != duplicate_precedence(p.mark, p.time) {
                    // another entry of this pack takes precedence => remove from index!
                    debug!("removing duplicate pack {id} from index");
                    self.duplicates += 1;
                    changed = true;
                    continue;
                }
                dup.taken = true;
            }
            if !self.seen.insert(id) {
                // this pack was already indexed in another index file => remove from index!
                debug!("removing duplicate pack {id} from index");
                self.duplicates += 1;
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
                    self.missing.push(id);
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

    /// Returns the plan to repair the index
    fn into_plan(mut self) -> RepairPlan {
        // add packs which are listed but not contained in the index
        let unindexed: Vec<_> = self.packs.drain().collect();
        for (id, size) in unindexed {
            self.read_pack(id, size, None);
        }
        RepairPlan {
            to_read: self.packs_to_read,
            blocked: self.blocked,
            missing: self.missing,
            duplicates: self.duplicates,
        }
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

    let headers = read_pack_headers(repo, checker.into_plan().to_read, true)?;
    if let Some(err) = headers.first_error {
        return Err(err);
    }
    let index_packs = headers.packs.into_iter().chain(headers.hot_invalid);

    collector.extend(index_packs);
    Ok(GlobalIndex::new_from_index(collector.into_index()))
}

#[cfg(test)]
mod tests {
    use super::*;

    use rstest::rstest;

    fn pack_checker(packs: &[(PackId, u32)]) -> PackChecker {
        PackChecker {
            packs: packs.iter().copied().collect(),
            hot_packs: None,
            block_hot_cold: true,
            seen: HashSet::new(),
            duplicate_entries: HashMap::new(),
            packs_to_read: Vec::new(),
            blocked: Vec::new(),
            missing: Vec::new(),
            duplicates: 0,
        }
    }

    fn index_file(id: PackId, mark: IndexMarkType, time: Option<i64>) -> IndexFile {
        let mut index = IndexFile::default();
        index.add(IndexPack {
            id,
            time: time.map(|t| Timestamp::from_second(t).unwrap()),
            mark,
            ..Default::default()
        });
        index
    }

    /// returns the mark and time of the entries kept in the given index files
    fn kept(indexes: &[IndexFile]) -> Vec<(IndexMarkType, Option<i64>)> {
        indexes
            .iter()
            .cloned()
            .flat_map(IndexFile::all_packs)
            .map(|p| (p.mark, p.time.map(Timestamp::as_second)))
            .collect()
    }

    #[rstest]
    #[case((IndexMarkType::None, Some(2)), (IndexMarkType::Delete, Some(1)), (IndexMarkType::None, Some(2)))]
    #[case((IndexMarkType::Recover, Some(1)), (IndexMarkType::None, Some(2)), (IndexMarkType::None, Some(2)))]
    #[case((IndexMarkType::Recover, Some(2)), (IndexMarkType::Delete, Some(1)), (IndexMarkType::Recover, Some(2)))]
    #[case((IndexMarkType::None, Some(2)), (IndexMarkType::None, Some(1)), (IndexMarkType::None, Some(1)))]
    #[case((IndexMarkType::Delete, Some(2)), (IndexMarkType::Delete, Some(1)), (IndexMarkType::Delete, Some(1)))]
    #[case((IndexMarkType::None, Some(1)), (IndexMarkType::None, None), (IndexMarkType::None, None))]
    fn duplicates_are_resolved_independent_of_order(
        #[case] first: (IndexMarkType, Option<i64>),
        #[case] second: (IndexMarkType, Option<i64>),
        #[case] expected: (IndexMarkType, Option<i64>),
        #[values(false, true)] reversed: bool,
        #[values(false, true)] read_all: bool,
    ) {
        let id = PackId::default();
        let size = IndexPack::default().pack_size();
        let mut indexes = vec![
            index_file(id, first.0, first.1),
            index_file(id, second.0, second.1),
        ];
        if reversed {
            indexes.reverse();
        }

        let mut finder = DuplicateFinder::default();
        for index in &indexes {
            finder.add(index);
        }
        let mut checker = pack_checker(&[(id, size)]);
        checker.duplicate_entries = finder.into_duplicate_entries();

        let new_indexes: Vec<_> = indexes
            .into_iter()
            .map(|index| checker.check_pack(index, read_all).0)
            .collect();
        let plan = checker.into_plan();
        assert_eq!(plan.duplicates, 1);
        assert!(plan.missing.is_empty());
        if read_all {
            // the kept entry is re-read and keeps its mark and time
            assert!(kept(&new_indexes).is_empty());
            assert_eq!(plan.to_read.len(), 1);
            let old = plan.to_read[0].old.as_ref().unwrap();
            assert_eq!((old.mark, old.time.map(Timestamp::as_second)), expected);
        } else {
            assert_eq!(kept(&new_indexes), vec![expected]);
            assert!(plan.to_read.is_empty());
        }
    }
}
