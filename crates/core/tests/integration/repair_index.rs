//! Tests for `repair index`, especially on hot/cold repositories with archive storage
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    str::FromStr,
    sync::Arc,
};

use anyhow::Result;
use pretty_assertions::assert_eq;
use rstest::rstest;

use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, FileType, Id, IndexedIdsStatus,
    KeyOptions, PathList, PruneOptions, ReadBackend, RepairIndexOptions, Repository,
    RepositoryBackends, RepositoryOptions, WriteBackend,
    jiff::{Span, Timestamp},
    repofile::{IndexBlob, IndexFile, PackId, SnapshotFile, SnapshotId},
};
use rustic_testing::backend::in_memory_backend::InMemoryBackend;

use tempfile::tempdir;

use super::{TestSource, tar_gz_testdata};

pub(super) type Repo = Repository<IndexedIdsStatus>;

/// The content of an index entry which is relevant for these tests
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    /// `packs`, `packs_to_delete` or `packs_to_recover`
    list: &'static str,
    time: Option<Timestamp>,
    blobs: Vec<IndexBlob>,
}

/// The state of the index in the repository
#[derive(Debug, PartialEq)]
struct IndexState {
    /// The index files in the cold and the hot repository
    files: (BTreeSet<Id>, BTreeSet<Id>),
    /// All index entries
    entries: BTreeMap<PackId, Vec<Entry>>,
}

pub(super) struct TestRepo {
    pub(super) repo: Repo,
    pub(super) cold: Arc<InMemoryBackend>,
    pub(super) hot: Option<Arc<InMemoryBackend>>,
}

impl TestRepo {
    /// Create a repository and backup the test data
    ///
    /// For hot/cold repositories, `cold` is the cold backend; the hot backend is a normal
    /// `InMemoryBackend`.
    pub(super) fn new(source: &TestSource, cold: InMemoryBackend, hot_cold: bool) -> Result<Self> {
        Self::with_options(
            source,
            cold,
            hot_cold,
            &RepositoryOptions::default().no_cache(true),
        )
    }

    fn with_options(
        source: &TestSource,
        cold: InMemoryBackend,
        hot_cold: bool,
        options: &RepositoryOptions,
    ) -> Result<Self> {
        let cold = Arc::new(cold);
        let hot = hot_cold.then(|| Arc::new(InMemoryBackend::new()));
        let hot_be = hot.clone().map(|hot| -> Arc<dyn WriteBackend> { hot });
        let be = RepositoryBackends::new(cold.clone(), hot_be);
        let repo = Repository::new(options, &be)?
            .init(
                &Credentials::password("test"),
                &KeyOptions::default(),
                &ConfigOptions::default(),
            )?
            .to_indexed_ids()?;
        let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
        let _ = repo.backup(&opts, &source.path_list(), SnapshotFile::default())?;
        Ok(Self { repo, cold, hot })
    }

    /// The ids of the index files in the cold and the hot repository
    fn index_files(&self) -> Result<(BTreeSet<Id>, BTreeSet<Id>)> {
        let cold = self.cold.list(FileType::Index)?.into_iter().collect();
        let hot = match &self.hot {
            Some(hot) => hot.list(FileType::Index)?.into_iter().collect(),
            None => BTreeSet::new(),
        };
        Ok((cold, hot))
    }

    /// All index entries, by pack id
    fn index_entries(&self) -> Result<BTreeMap<PackId, Vec<Entry>>> {
        let mut entries: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for index in self.repo.stream_files::<IndexFile>()? {
            let (_, index) = index?;
            for (list, packs) in [
                ("packs", index.packs),
                ("packs_to_delete", index.packs_to_delete),
                ("packs_to_recover", index.packs_to_recover),
            ] {
                for pack in packs {
                    entries.entry(pack.id).or_default().push(Entry {
                        list,
                        time: pack.time,
                        blobs: pack.blobs,
                    });
                }
            }
        }
        Ok(entries)
    }

    fn index_state(&self) -> Result<IndexState> {
        Ok(IndexState {
            files: self.index_files()?,
            entries: self.index_entries()?,
        })
    }

    pub(super) fn hot(&self) -> &InMemoryBackend {
        self.hot.as_ref().expect("hot/cold repository")
    }

    /// The ids of all tree packs, i.e. the packs in the hot repository
    pub(super) fn tree_packs(&self) -> Result<BTreeSet<Id>> {
        Ok(self.hot().list(FileType::Pack)?.into_iter().collect())
    }

    /// The ids of all data packs, i.e. the packs only in the cold repository
    pub(super) fn data_packs(&self) -> Result<BTreeSet<Id>> {
        let tree_packs = self.tree_packs()?;
        Ok(self.packs()?.difference(&tree_packs).copied().collect())
    }

    /// Replace the content of the given pack in the given backend
    pub(super) fn replace_pack(be: &InMemoryBackend, id: &Id, content: Vec<u8>) -> Result<()> {
        be.remove(FileType::Pack, id, false)?;
        be.write_bytes(FileType::Pack, id, false, content.into())?;
        Ok(())
    }

    /// All pack ids in the cold repository
    pub(super) fn packs(&self) -> Result<BTreeSet<Id>> {
        Ok(self.cold.list(FileType::Pack)?.into_iter().collect())
    }

    /// The blobs of all index entries, by pack id
    fn index_blobs(&self) -> Result<BTreeMap<PackId, Vec<Vec<IndexBlob>>>> {
        Ok(self
            .index_entries()?
            .into_iter()
            .map(|(id, entries)| (id, entries.into_iter().map(|e| e.blobs).collect()))
            .collect())
    }

    /// Remove all index files from the cold and the hot repository
    fn remove_index_files(&self) -> Result<()> {
        let (cold, hot) = self.index_files()?;
        for id in cold {
            self.cold.remove(FileType::Index, &id, true)?;
        }
        for id in hot {
            self.hot().remove(FileType::Index, &id, true)?;
        }
        Ok(())
    }

    pub(super) fn check(&self) -> Result<()> {
        self.repo.check(CheckOptions::default())?.is_ok()?;
        Ok(())
    }
}

#[rstest]
fn repair_index_removes_missing_pack(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), false)?;
    let entries = repo.index_entries()?;
    let pack = *repo.packs()?.first().unwrap();
    repo.cold.remove(FileType::Pack, &pack, false)?;

    repo.repo
        .repair_index(&RepairIndexOptions::default(), false)?;

    let mut expected = entries;
    assert!(expected.remove(&PackId::from(pack)).is_some());
    assert_eq!(repo.index_entries()?, expected);
    Ok(())
}

#[rstest]
fn repair_index_keeps_mark_and_time(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] hot_cold: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let cold = if hot_cold {
        InMemoryBackend::new_cold()
    } else {
        InMemoryBackend::new()
    };
    let repo = TestRepo::new(&source, cold, hot_cold)?;

    // second backup with other data, then remove the first snapshot and prune to mark packs
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = PathList::from_iter(Some(source.path().join("0/0/9/2")));
    let snap = repo.repo.backup(&opts, &paths, SnapshotFile::default())?;
    let first: Vec<_> = repo
        .repo
        .get_all_snapshots()?
        .into_iter()
        .filter(|s| s.id != snap.id)
        .map(|s| s.id)
        .collect();
    repo.repo.delete_snapshots(&first)?;
    let prune_opts = PruneOptions::default();
    let plan = repo.repo.prune_plan(&prune_opts)?;
    repo.repo.prune(&prune_opts, plan)?;

    let entries = repo.index_entries()?;
    assert!(
        entries
            .values()
            .any(|e| e[0].list == "packs_to_delete" && e[0].time.is_some()),
        "precondition: prune should have marked packs for deletion"
    );

    repo.repo
        .repair_index(&RepairIndexOptions::default().read_all(true), false)?;

    assert_eq!(repo.index_entries()?, entries);
    if hot_cold {
        let (cold, hot) = repo.index_files()?;
        assert_eq!(cold, hot);
    }
    repo.check()?;
    Ok(())
}

/// Replace a data pack in a frozen archive by some content with another size
fn hot_cold_with_size_mismatch(source: &TestSource) -> Result<(TestRepo, Id)> {
    let repo = TestRepo::new(source, InMemoryBackend::new_archive(), true)?;
    let pack = *repo.data_packs()?.first().unwrap();
    let (_, size) = repo
        .cold
        .list_with_size(FileType::Pack)?
        .into_iter()
        .find(|(id, _)| id == &pack)
        .unwrap();
    TestRepo::replace_pack(&repo.cold, &pack, vec![0; size as usize + 10])?;
    Ok((repo, pack))
}

#[rstest]
fn repair_index_aborts_if_pack_is_not_warm(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let (repo, pack) = hot_cold_with_size_mismatch(&source)?;
    let state = repo.index_state()?;

    let err = repo
        .repo
        .repair_index(&RepairIndexOptions::default(), false)
        .unwrap_err();
    assert!(err.to_string().contains("--skip-unreadable"), "{err}");
    assert_eq!(repo.index_state()?, state);
    // the pack was warmed up (but is still not readable)
    assert!(repo.cold.warm_up_requests(FileType::Pack).contains(&pack));
    Ok(())
}

#[rstest]
fn repair_index_dry_run_does_not_warm_up(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] read_all: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let (repo, _) = hot_cold_with_size_mismatch(&source)?;
    let state = repo.index_state()?;
    repo.cold.clear_requests();

    // unreadable packs are only reported in dry-run mode
    repo.repo
        .repair_index(&RepairIndexOptions::default().read_all(read_all), true)?;
    assert_eq!(repo.index_state()?, state);
    assert!(repo.cold.warm_up_requests(FileType::Pack).is_empty());
    Ok(())
}

#[rstest]
fn repair_index_skip_unreadable_keeps_entries(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let (repo, _) = hot_cold_with_size_mismatch(&source)?;
    let entries = repo.index_entries()?;

    repo.repo
        .repair_index(&RepairIndexOptions::default().skip_unreadable(true), false)?;

    assert_eq!(repo.index_entries()?, entries);
    let (cold, hot) = repo.index_files()?;
    assert_eq!(cold, hot);
    Ok(())
}

#[rstest]
fn repair_index_read_all_aborts_if_not_warm(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let state = repo.index_state()?;

    let err = repo
        .repo
        .repair_index(&RepairIndexOptions::default().read_all(true), false)
        .unwrap_err();
    assert!(err.to_string().contains("--skip-unreadable"), "{err}");
    assert_eq!(repo.index_state()?, state);
    Ok(())
}

#[rstest]
fn repair_index_aborts_on_read_error(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), false)?;
    let pack = *repo.packs()?.first().unwrap();
    let mut content = repo.cold.read_full(FileType::Pack, &pack)?.to_vec();
    content.extend_from_slice(&[0; 10]);
    TestRepo::replace_pack(&repo.cold, &pack, content)?;
    repo.cold.fail_reads_of(FileType::Pack, &pack);
    let state = repo.index_state()?;

    let err = repo
        .repo
        .repair_index(&RepairIndexOptions::default(), false)
        .unwrap_err();
    assert!(err.to_string().contains("--skip-unreadable"), "{err}");
    assert_eq!(repo.index_state()?, state);
    Ok(())
}

#[rstest]
fn repair_index_removes_invalid_pack(
    tar_gz_testdata: Result<TestSource>,
    #[values(10, 1000)] truncate_to: usize,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), false)?;
    let pack = *repo.packs()?.first().unwrap();
    // truncate the pack, i.e. its size is smaller than the header size given by the index or the
    // header length field is invalid
    let mut content = repo.cold.read_full(FileType::Pack, &pack)?.to_vec();
    content.truncate(truncate_to);
    TestRepo::replace_pack(&repo.cold, &pack, content)?;
    let mut expected = repo.index_entries()?;

    repo.repo
        .repair_index(&RepairIndexOptions::default(), false)?;

    assert!(expected.remove(&PackId::from(pack)).is_some());
    assert_eq!(repo.index_entries()?, expected);
    Ok(())
}

#[rstest]
fn repair_index_reads_tree_packs_from_hot(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] use_cache: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let cache = tempdir()?;
    let options = if use_cache {
        RepositoryOptions::default().cache_dir(cache.path())
    } else {
        RepositoryOptions::default().no_cache(true)
    };
    let repo = TestRepo::with_options(&source, InMemoryBackend::new_archive(), true, &options)?;
    let blobs = repo.index_blobs()?;
    let tree_packs = repo.tree_packs()?;
    let data_packs = repo.data_packs()?;
    assert!(!tree_packs.is_empty() && !data_packs.is_empty());

    // all packs are unindexed now; only data packs are warm in the cold part
    repo.remove_index_files()?;
    for id in &data_packs {
        repo.cold.set_warm(FileType::Pack, id);
    }
    repo.cold.clear_requests();

    repo.repo
        .repair_index(&RepairIndexOptions::default(), false)?;

    assert_eq!(repo.index_blobs()?, blobs);
    assert_eq!(repo.cold.warm_up_requests(FileType::Pack), data_packs);
    assert!(repo.cold.reads(FileType::Pack).is_disjoint(&tree_packs));
    let (cold, hot) = repo.index_files()?;
    assert_eq!(cold, hot);
    repo.check()?;

    // --read-all also reads tree packs from the hot part
    let entries = repo.index_entries()?;
    repo.cold.clear_requests();
    repo.repo
        .repair_index(&RepairIndexOptions::default().read_all(true), false)?;
    assert_eq!(repo.index_entries()?, entries);
    assert_eq!(repo.cold.warm_up_requests(FileType::Pack), data_packs);
    assert!(repo.cold.reads(FileType::Pack).is_disjoint(&tree_packs));
    Ok(())
}

#[rstest]
fn repair_index_aborts_if_tree_pack_is_only_hot(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let pack = *repo.tree_packs()?.first().unwrap();
    repo.cold.remove(FileType::Pack, &pack, false)?;
    let state = repo.index_state()?;

    for read_all in [false, true] {
        let err = repo
            .repo
            .repair_index(
                &RepairIndexOptions::default()
                    .read_all(read_all)
                    .skip_unreadable(true),
                false,
            )
            .unwrap_err();
        assert!(err.to_string().contains("init --hot-only"), "{err}");
        assert_eq!(repo.index_state()?, state);
    }
    // nothing was warmed up
    assert!(repo.cold.warm_up_requests(FileType::Pack).is_empty());

    // copying the pack from hot to cold fixes the repository
    repo.repo.repair_hotcold_packs(false)?;
    repo.check()?;
    Ok(())
}

#[rstest]
fn repair_index_aborts_if_hot_and_cold_tree_pack_differ(
    tar_gz_testdata: Result<TestSource>,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let pack = *repo.tree_packs()?.first().unwrap();
    let mut content = repo.hot().read_full(FileType::Pack, &pack)?.to_vec();
    content.extend_from_slice(&[0; 10]);
    TestRepo::replace_pack(&repo.cold, &pack, content)?;
    let state = repo.index_state()?;

    let err = repo
        .repo
        .repair_index(&RepairIndexOptions::default(), false)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("sizes in hot and cold part differ"),
        "{err}"
    );
    assert_eq!(repo.index_state()?, state);
    Ok(())
}

#[rstest]
fn check_index_reads_tree_packs_from_hot(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let tree_packs = repo.tree_packs()?;
    let data_packs = repo.data_packs()?;
    repo.remove_index_files()?;
    for id in &data_packs {
        repo.cold.set_warm(FileType::Pack, id);
    }
    repo.cold.clear_requests();

    let TestRepo { repo, cold, .. } = repo;
    // the index is only built in memory, the index files stay missing
    let repo = repo.drop_index().to_indexed_checked()?;
    let snap = repo.get_all_snapshots()?.pop().unwrap();
    _ = repo.node_from_snapshot_path(&format!("{}:test", snap.id), |_| true)?;
    assert_eq!(cold.warm_up_requests(FileType::Pack), data_packs);
    assert!(cold.reads(FileType::Pack).is_disjoint(&tree_packs));
    Ok(())
}

#[rstest]
fn repair_index_limits_removal_of_missing_packs(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] hot_cold: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let cold = if hot_cold {
        InMemoryBackend::new_archive()
    } else {
        InMemoryBackend::new()
    };
    let repo = TestRepo::new(&source, cold, hot_cold)?;
    let packs = if hot_cold {
        repo.data_packs()?
    } else {
        repo.packs()?
    };
    let pack = *packs.first().unwrap();
    repo.cold.remove(FileType::Pack, &pack, false)?;
    let state = repo.index_state()?;

    // the default limit is 0 for hot/cold repositories, unlimited otherwise
    let limits = if hot_cold {
        vec![None, Some(0)]
    } else {
        vec![Some(0)]
    };
    for limit in limits {
        let opts = RepairIndexOptions::default().max_remove(limit);
        let err = repo.repo.repair_index(&opts, false).unwrap_err();
        assert!(err.to_string().contains("--max-remove 1"), "{err}");
        assert!(err.to_string().contains(&pack.to_string()), "{err}");
        assert_eq!(repo.index_state()?, state);
    }

    let opts = RepairIndexOptions::default().max_remove(Some(1));
    repo.repo.repair_index(&opts, true)?;
    assert_eq!(repo.index_state()?, state);
    repo.repo.repair_index(&opts, false)?;
    let mut expected = state.entries;
    assert!(expected.remove(&PackId::from(pack)).is_some());
    assert_eq!(repo.index_entries()?, expected);
    Ok(())
}

#[rstest]
fn repair_index_aborts_on_truncated_list(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let packs: Vec<_> = repo.packs()?.into_iter().collect();
    assert!(packs.len() >= 2);
    // the listings omit all packs from `cutoff` on
    let limit = packs.len() / 2;
    let cutoff = packs[limit];
    let hot_limit = repo.tree_packs()?.iter().filter(|id| **id < cutoff).count();
    repo.cold.truncate_list(FileType::Pack, Some(limit));
    repo.hot().truncate_list(FileType::Pack, Some(hot_limit));
    let state = repo.index_state()?;

    let err = repo
        .repo
        .repair_index(&RepairIndexOptions::default(), false)
        .unwrap_err();
    let count = packs.len() - limit;
    assert!(
        err.to_string().contains(&format!("--max-remove {count}")),
        "{err}"
    );
    assert_eq!(repo.index_state()?, state);
    // nothing was warmed up or read
    assert!(repo.cold.warm_up_requests(FileType::Pack).is_empty());
    assert!(repo.cold.reads(FileType::Pack).is_empty());
    Ok(())
}

#[rstest]
fn repair_index_limits_removal_of_invalid_packs(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let pack = *repo.data_packs()?.first().unwrap();
    repo.cold.set_warm(FileType::Pack, &pack);
    let mut content = repo.cold.read_full(FileType::Pack, &pack)?.to_vec();
    content.truncate(10);
    TestRepo::replace_pack(&repo.cold, &pack, content)?;
    let state = repo.index_state()?;

    let err = repo
        .repo
        .repair_index(&RepairIndexOptions::default(), false)
        .unwrap_err();
    assert!(err.to_string().contains("--max-remove 1"), "{err}");
    assert_eq!(repo.index_state()?, state);

    let opts = RepairIndexOptions::default().max_remove(Some(1));
    repo.repo.repair_index(&opts, false)?;
    let mut expected = state.entries;
    assert!(expected.remove(&PackId::from(pack)).is_some());
    assert_eq!(repo.index_entries()?, expected);
    Ok(())
}

#[rstest]
fn repair_index_removes_duplicates(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] dry_run: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let state = repo.index_state()?;

    // copy an index file (to another id) to get duplicate index entries
    let index = *state.files.0.first().unwrap();
    let content = repo.hot().read_full(FileType::Index, &index)?;
    let copy = Id::random();
    for be in [repo.cold.as_ref(), repo.hot()] {
        be.write_bytes(FileType::Index, &copy, true, content.to_vec().into())?;
    }
    let duplicated = repo.index_state()?;
    assert!(duplicated.entries.values().any(|e| e.len() > 1));

    // duplicates are not counted as removed packs
    repo.repo
        .repair_index(&RepairIndexOptions::default(), dry_run)?;
    if dry_run {
        assert_eq!(repo.index_state()?, duplicated);
    } else {
        assert_eq!(repo.index_entries()?, state.entries);
        let (cold, hot) = repo.index_files()?;
        assert_eq!(cold, hot);
        assert_eq!(cold.len(), state.files.0.len());
    }
    Ok(())
}

#[rstest]
fn repair_index_dry_run_does_not_modify(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), false)?;
    let packs: Vec<_> = repo.packs()?.into_iter().collect();
    assert!(packs.len() >= 2);
    // one missing and one invalid pack
    repo.cold.remove(FileType::Pack, &packs[0], false)?;
    TestRepo::replace_pack(&repo.cold, &packs[1], vec![0; 10])?;
    let state = repo.index_state()?;
    let pack_list = repo.cold.list_with_size(FileType::Pack)?;

    for read_all in [false, true] {
        repo.repo
            .repair_index(&RepairIndexOptions::default().read_all(read_all), true)?;
        assert_eq!(repo.index_state()?, state);
        assert_eq!(repo.cold.list_with_size(FileType::Pack)?, pack_list);
    }
    Ok(())
}

#[rstest]
fn repair_index_resolves_duplicates_like_prune(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] read_all: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    // The order in which index files are read is random, so repeat a few times
    for _ in 0..8 {
        let repo = TestRepo::new(&source, InMemoryBackend::new(), false)?;
        let read_files = |tpe| -> Result<Vec<(Id, Vec<u8>)>> {
            repo.cold
                .list(tpe)?
                .into_iter()
                .map(|id| Ok((id, repo.cold.read_full(tpe, &id)?.to_vec())))
                .collect()
        };
        let old_index = read_files(FileType::Index)?;
        let old_snapshots = read_files(FileType::Snapshot)?;

        // second backup, then remove the first snapshot and prune to mark its packs for deletion
        let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
        let paths = PathList::from_iter(Some(source.path().join("0/0/9/2")));
        let _ = repo.repo.backup(&opts, &paths, SnapshotFile::default())?;
        let ids: Vec<_> = old_snapshots
            .iter()
            .map(|(id, _)| SnapshotId::from(*id))
            .collect();
        repo.repo.delete_snapshots(&ids)?;
        let prune_opts = PruneOptions::default();
        let plan = repo.repo.prune_plan(&prune_opts)?;
        repo.repo.prune(&prune_opts, plan)?;

        // simulate an interrupted prune (old index files still exist) together with a parallel
        // backup (using the first snapshot): packs are now contained unmarked and marked for deletion.
        for (tpe, files) in [
            (FileType::Index, &old_index),
            (FileType::Snapshot, &old_snapshots),
        ] {
            for (id, content) in files {
                repo.cold
                    .write_bytes(tpe, id, true, content.clone().into())?;
            }
        }
        let entries = repo.index_entries()?;
        assert!(entries.values().any(|e| {
            e.iter().any(|e| e.list == "packs") && e.iter().any(|e| e.list == "packs_to_delete")
        }));
        repo.check()?;

        repo.repo
            .repair_index(&RepairIndexOptions::default().read_all(read_all), false)?;

        for (id, entry) in repo.index_entries()? {
            assert_eq!(entry.len(), 1, "duplicate entries for pack {id}");
            let unmarked = entries[&id].iter().any(|e| e.list == "packs");
            assert_eq!(entry[0].list == "packs", unmarked, "pack {id}");
        }
        repo.check()?;
    }
    Ok(())
}

/// Flip a byte within the pack header of the given pack in the given backend
fn damage_pack_header(be: &InMemoryBackend, id: &Id) -> Result<()> {
    let mut content = be.read_full(FileType::Pack, id)?.to_vec();
    let len = content.len();
    content[len - 10] ^= 0xff;
    TestRepo::replace_pack(be, id, content)
}

/// All files in the given directory and its subdirectories
fn files_in(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(files_in(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[rstest]
fn repair_index_aborts_if_hot_copy_is_damaged(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    repo.cold.set_all_warm(FileType::Pack);
    let pack = *repo.tree_packs()?.first().unwrap();
    damage_pack_header(repo.hot(), &pack)?;
    let state = repo.index_state()?;

    for max_remove in [None, Some(100)] {
        let opts = RepairIndexOptions::default()
            .read_all(true)
            .max_remove(max_remove);
        let err = repo.repo.repair_index(&opts, false).unwrap_err();
        assert!(err.to_string().contains("in the hot part"), "{err}");
        assert!(err.to_string().contains(&pack.to_string()), "{err}");
        assert_eq!(repo.index_state()?, state);
    }
    Ok(())
}

#[rstest]
fn repair_index_removes_pack_if_hot_and_cold_copies_are_damaged(
    tar_gz_testdata: Result<TestSource>,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    repo.cold.set_all_warm(FileType::Pack);
    let pack = *repo.tree_packs()?.first().unwrap();
    damage_pack_header(repo.hot(), &pack)?;
    damage_pack_header(&repo.cold, &pack)?;
    repo.cold.set_warm(FileType::Pack, &pack);
    let state = repo.index_state()?;

    let opts = RepairIndexOptions::default().read_all(true);
    let err = repo.repo.repair_index(&opts, false).unwrap_err();
    assert!(err.to_string().contains("--max-remove 1"), "{err}");
    assert_eq!(repo.index_state()?, state);

    repo.repo.repair_index(&opts.max_remove(Some(1)), false)?;
    let mut expected = state.entries;
    assert!(expected.remove(&PackId::from(pack)).is_some());
    assert_eq!(repo.index_entries()?, expected);
    Ok(())
}

#[rstest]
fn repair_index_ignores_damaged_cache(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let cache = tempdir()?;
    let options = RepositoryOptions::default().cache_dir(cache.path());
    let repo = TestRepo::with_options(&source, InMemoryBackend::new_archive(), true, &options)?;
    repo.cold.set_all_warm(FileType::Pack);
    let tree_packs: BTreeSet<_> = repo
        .tree_packs()?
        .into_iter()
        .map(|id| id.to_hex().to_string())
        .collect();
    let mut damaged = 0;
    for file in files_in(cache.path()) {
        if tree_packs.contains(&file.file_name().unwrap().to_string_lossy().to_string()) {
            let mut content = std::fs::read(&file)?;
            let len = content.len();
            content[len - 10] ^= 0xff;
            std::fs::write(&file, content)?;
            damaged += 1;
        }
    }
    assert!(damaged > 0, "precondition: tree packs should be cached");
    let entries = repo.index_entries()?;

    repo.repo
        .repair_index(&RepairIndexOptions::default().read_all(true), false)?;
    assert_eq!(repo.index_entries()?, entries);
    Ok(())
}

#[rstest]
fn check_index_falls_back_to_cold_if_hot_copy_is_damaged(
    tar_gz_testdata: Result<TestSource>,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    repo.cold.set_all_warm(FileType::Pack);
    let pack = *repo.tree_packs()?.first().unwrap();
    damage_pack_header(repo.hot(), &pack)?;
    repo.remove_index_files()?;

    let TestRepo { repo, .. } = repo;
    let repo = repo.drop_index().to_indexed_checked()?;
    let snap = repo.get_all_snapshots()?.pop().unwrap();
    _ = repo.node_from_snapshot_path(&format!("{}:test", snap.id), |_| true)?;
    Ok(())
}

/// Where writing the repaired index fails
#[derive(Debug, Clone, Copy)]
enum WriteFailure {
    /// writing the first index file (the modified index file)
    FirstWrite,
    /// writing the second index file (the index file containing the re-read packs)
    SecondWrite,
    /// removing the old index file
    Remove,
}

#[rstest]
fn repair_index_does_not_lose_entries_if_writing_fails(
    tar_gz_testdata: Result<TestSource>,
    #[values(
        WriteFailure::FirstWrite,
        WriteFailure::SecondWrite,
        WriteFailure::Remove
    )]
    failure: WriteFailure,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), false)?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);

    // mark packs for deletion, so that the index contains marked and unmarked packs
    let paths = PathList::from_iter(Some(source.path().join("0/0/9/2")));
    let snap = repo.repo.backup(&opts, &paths, SnapshotFile::default())?;
    let first: Vec<_> = repo
        .repo
        .get_all_snapshots()?
        .into_iter()
        .filter(|s| s.id != snap.id)
        .map(|s| s.id)
        .collect();
    repo.repo.delete_snapshots(&first)?;
    let prune_opts = PruneOptions::default();
    let plan = repo.repo.prune_plan(&prune_opts)?;
    repo.repo.prune(&prune_opts, plan)?;
    let marked = *repo
        .index_entries()?
        .iter()
        .find(|(_, e)| e[0].list == "packs_to_delete")
        .expect("precondition: prune should have marked packs for deletion")
        .0;
    let index_files = repo.index_files()?.0;

    // another backup with an index file which we remove => its packs are unindexed
    let paths = PathList::from_iter(Some(source.path().join("0/0/9/3")));
    let _ = repo.repo.backup(&opts, &paths, SnapshotFile::default())?;
    let mut expected = repo.index_blobs()?;
    for id in repo.index_files()?.0.difference(&index_files) {
        repo.cold.remove(FileType::Index, id, true)?;
    }
    // remove a marked pack => the index file containing it is modified
    repo.cold.remove(FileType::Pack, &marked, false)?;
    assert!(expected.remove(&marked).is_some());
    let entries = repo.index_entries()?;

    match failure {
        WriteFailure::FirstWrite => repo.cold.fail_writes_after(FileType::Index, Some(0)),
        WriteFailure::SecondWrite => repo.cold.fail_writes_after(FileType::Index, Some(1)),
        WriteFailure::Remove => repo.cold.fail_removes_after(FileType::Index, Some(0)),
    }
    assert!(
        repo.repo
            .repair_index(&RepairIndexOptions::default(), false)
            .is_err()
    );
    // no index entry was lost
    let after_failure = repo.index_entries()?;
    for id in entries.keys() {
        assert!(after_failure.contains_key(id), "entry for pack {id} lost");
    }

    // repairing again converges
    repo.cold.fail_writes_after(FileType::Index, None);
    repo.cold.fail_removes_after(FileType::Index, None);
    repo.repo
        .repair_index(&RepairIndexOptions::default(), false)?;
    let blobs = repo.index_blobs()?;
    assert!(blobs.values().all(|e| e.len() == 1));
    assert_eq!(blobs, expected);
    repo.check()?;
    Ok(())
}

#[rstest]
fn repair_index_reports_hot_only_index_files_if_writing_fails(
    tar_gz_testdata: Result<TestSource>,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_cold(), true)?;
    let entries = repo.index_entries()?;
    // writing index files to the cold part fails, the hot part is written before
    repo.cold.fail_writes_after(FileType::Index, Some(0));

    let opts = RepairIndexOptions::default().read_all(true);
    let err = repo.repo.repair_index(&opts, false).unwrap_err();
    let (cold, hot) = repo.index_files()?;
    let only_hot: Vec<_> = hot.difference(&cold).collect();
    assert_eq!(only_hot.len(), 1);
    let msg = err.to_string();
    assert!(msg.contains("exist only in the hot part"), "{err}");
    assert!(msg.contains(&only_hot[0].to_string()), "{err}");
    assert_eq!(repo.index_entries()?, entries);

    // following the guidance repairs the repository
    repo.cold.fail_writes_after(FileType::Index, None);
    repo.hot().remove(FileType::Index, only_hot[0], true)?;
    repo.repo.repair_index(&opts, false)?;
    assert_eq!(repo.index_entries()?, entries);
    let (cold, hot) = repo.index_files()?;
    assert_eq!(cold, hot);
    repo.check()?;
    Ok(())
}

#[rstest]
fn repair_index_prefers_unmarked_over_to_recover(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] read_all: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    // The order in which index files are read is random, so repeat a few times
    for _ in 0..8 {
        let repo = TestRepo::new(&source, InMemoryBackend::new(), false)?;
        let read_files = |tpe| -> Result<Vec<(Id, Vec<u8>)>> {
            repo.cold
                .list(tpe)?
                .into_iter()
                .map(|id| Ok((id, repo.cold.read_full(tpe, &id)?.to_vec())))
                .collect()
        };
        let write_files = |tpe, files: &[(Id, Vec<u8>)]| -> Result<()> {
            for (id, content) in files {
                repo.cold
                    .write_bytes(tpe, id, true, content.clone().into())?;
            }
            Ok(())
        };
        let prune = |opts: &PruneOptions| -> Result<()> {
            let plan = repo.repo.prune_plan(opts)?;
            repo.repo.prune(opts, plan)?;
            Ok(())
        };
        let snapshots = read_files(FileType::Snapshot)?;

        // mark packs for deletion, then use them again so that prune marks them for recovery
        let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
        let paths = PathList::from_iter(Some(source.path().join("0/0/9/2")));
        let _ = repo.repo.backup(&opts, &paths, SnapshotFile::default())?;
        let ids: Vec<_> = snapshots
            .iter()
            .map(|(id, _)| SnapshotId::from(*id))
            .collect();
        repo.repo.delete_snapshots(&ids)?;
        prune(&PruneOptions::default())?;
        write_files(FileType::Snapshot, &snapshots)?;
        prune(&PruneOptions::default())?;
        let recover_index = read_files(FileType::Index)?;
        assert!(
            repo.index_entries()?
                .values()
                .any(|e| e[0].list == "packs_to_recover")
        );

        // prune recovers the packs, but is interrupted before removing the old index files
        prune(&PruneOptions::default().keep_marked(Span::new()))?;
        write_files(FileType::Index, &recover_index)?;
        let entries = repo.index_entries()?;
        let duplicated: Vec<_> = entries
            .iter()
            .filter(|(_, e)| {
                e.iter().any(|e| e.list == "packs")
                    && e.iter().any(|e| e.list == "packs_to_recover")
            })
            .map(|(id, _)| *id)
            .collect();
        assert!(!duplicated.is_empty());

        repo.repo
            .repair_index(&RepairIndexOptions::default().read_all(read_all), false)?;

        let entries = repo.index_entries()?;
        for id in duplicated {
            assert_eq!(entries[&id].len(), 1, "pack {id}");
            assert_eq!(entries[&id][0].list, "packs", "pack {id}");
        }
        repo.check()?;
    }
    Ok(())
}

#[rstest]
fn repair_index_reports_hot_only_index_files_if_removing_fails(
    tar_gz_testdata: Result<TestSource>,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_cold(), true)?;
    let entries = repo.index_entries()?;
    // removing index files from the hot part fails, the cold part is removed before
    repo.hot().fail_removes_after(FileType::Index, Some(0));

    let opts = RepairIndexOptions::default().read_all(true);
    let err = repo.repo.repair_index(&opts, false).unwrap_err();
    let (cold, hot) = repo.index_files()?;
    let only_hot: Vec<_> = hot.difference(&cold).collect();
    assert_eq!(only_hot.len(), 1);
    let msg = err.to_string();
    assert!(msg.contains("exist only in the hot part"), "{err}");
    assert!(msg.contains(&only_hot[0].to_string()), "{err}");
    assert_eq!(repo.index_entries()?, entries);

    // following the guidance repairs the repository
    repo.hot().fail_removes_after(FileType::Index, None);
    repo.hot().remove(FileType::Index, only_hot[0], true)?;
    repo.repo.repair_index(&opts, false)?;
    assert_eq!(repo.index_entries()?, entries);
    let (cold, hot) = repo.index_files()?;
    assert_eq!(cold, hot);
    repo.check()?;
    Ok(())
}
