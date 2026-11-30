//! `repair` index subcommand
use derive_setters::Setters;
use log::{debug, info, warn};

use std::collections::HashMap;

use crate::{
    backend::{
        FileType, ReadBackend,
        decrypt::{DecryptReadBackend, DecryptWriteBackend},
    },
    error::{ErrorKind, RusticError, RusticResult},
    index::{GlobalIndex, binarysorted::IndexCollector, indexer::Indexer},
    repofile::{
        IndexFile, IndexId, IndexPack, PackHeader, PackHeaderRef, indexfile::IndexMarkType,
        packfile::PackId,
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

    let mut checker = PackChecker::new(repo)?;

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

    let pack_read_header = checker.into_pack_to_read();
    repo.warm_up_wait(pack_read_header.iter().map(|pack| pack.id))?;

    let p = repo.progress_counter("reading pack headers");
    p.set_length(pack_read_header.len().try_into().map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to convert `pack_read_header` length `{length}` to u64.",
            err,
        )
        .attach_context("length", pack_read_header.len().to_string())
    })?);
    let mut new_packs = Vec::new();
    for pack in pack_read_header {
        let id = pack.id;
        debug!("reading pack {id}...");
        match PackHeader::from_file(be, id, pack.size_hint, pack.size) {
            Err(err) => {
                warn!(
                    "error reading pack {id} (-> removing from index): {}",
                    err.display_log()
                );
            }
            Ok(header) => new_packs.push(pack.into_index_pack(header)),
        }
        p.inc(1);
    }
    p.finish();

    if dry_run {
        for (index_id, _) in &changed_index {
            info!("would have modified index file {index_id}");
        }
        return Ok(());
    }

    // Write all new index files before removing the old ones: If we are interrupted, the
    // repository may contain duplicate index entries, but no index entry is lost.
    for (_, new_index) in &changed_index {
        if !new_index.is_empty() {
            _ = be.save_file(new_index)?;
        }
    }
    let indexer = Indexer::new(be.clone()).into_shared();
    for pack in new_packs {
        indexer.write().unwrap().add(pack)?;
    }
    indexer.write().unwrap().finalize()?;

    be.delete_list(
        true,
        changed_index.iter().map(|(index_id, _)| index_id),
        repo.progress_counter("removing old index files..."),
    )?;

    Ok(())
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

struct PackChecker {
    packs: HashMap<PackId, u32>,
    packs_to_read: Vec<PackToRead>,
}

impl PackChecker {
    fn new<S: Open>(repo: &Repository<S>) -> RusticResult<Self> {
        let be = repo.dbe();
        let p = repo.progress_spinner("listing packs...");
        let packs: HashMap<_, _> = be
            .list_with_size(FileType::Pack)?
            .into_iter()
            .map(|(id, size)| (PackId::from(id), size))
            .collect();
        p.finish();

        Ok(Self {
            packs,
            packs_to_read: Vec::new(),
        })
    }

    fn check_pack(&mut self, indexfile: IndexFile, read_all: bool) -> (IndexFile, bool) {
        let mut new_index = IndexFile::default();
        let mut changed = false;
        for p in indexfile.all_packs() {
            let index_size = p.pack_size();
            let id = p.id;
            match self.packs.remove(&id) {
                None => {
                    // this pack either does not exist or was already indexed in another index file => remove from index!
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
                        self.packs_to_read.push(PackToRead {
                            id,
                            size_hint: Some(PackHeaderRef::from_index_pack(&p).size()),
                            size,
                            old: Some(p),
                        });
                        changed = true;
                    } else {
                        new_index.add(p);
                    }
                }
            }
        }
        (new_index, changed)
    }

    fn into_pack_to_read(mut self) -> Vec<PackToRead> {
        // add packs which are listed but not contained in the index
        self.packs_to_read
            .extend(self.packs.into_iter().map(|(id, size)| PackToRead {
                id,
                size_hint: None,
                size,
                old: None,
            }));
        self.packs_to_read
    }
}

pub(crate) fn index_checked_from_collector<S: Open>(
    repo: &Repository<S>,
    mut collector: IndexCollector,
) -> RusticResult<GlobalIndex> {
    let mut checker = PackChecker::new(repo)?;
    let be = repo.dbe();

    let p = repo.progress_counter("reading index...");
    for index in be.stream_all::<IndexFile>(&p)? {
        collector.extend(checker.check_pack(index?.1, false).0.packs);
    }
    p.finish();

    let pack_read_header = checker.into_pack_to_read();
    repo.warm_up_wait(pack_read_header.iter().map(|pack| pack.id))?;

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
            let header = PackHeader::from_file(be, pack.id, pack.size_hint, pack.size)?;
            p.inc(1);
            Ok(pack.into_index_pack(header))
        })
        .collect::<RusticResult<_>>()?;
    p.finish();

    collector.extend(index_packs);
    Ok(GlobalIndex::new_from_index(collector.into_index()))
}
