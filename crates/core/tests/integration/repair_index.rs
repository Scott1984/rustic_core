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
    jiff::Timestamp,
    repofile::{IndexBlob, IndexFile, PackId, SnapshotFile},
};
use rustic_testing::backend::in_memory_backend::InMemoryBackend;

use super::{TestSource, tar_gz_testdata};

type Repo = Repository<IndexedIdsStatus>;

/// The content of an index entry which is relevant for these tests
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    /// `packs`, `packs_to_delete` or `packs_to_recover`
    list: &'static str,
    time: Option<Timestamp>,
    blobs: Vec<IndexBlob>,
}

struct TestRepo {
    repo: Repo,
    cold: Arc<InMemoryBackend>,
    hot: Option<Arc<InMemoryBackend>>,
}

impl TestRepo {
    /// Create a repository and backup the test data
    ///
    /// For hot/cold repositories, `cold` is the cold backend; the hot backend is a normal
    /// `InMemoryBackend`.
    fn new(source: &TestSource, cold: InMemoryBackend, hot_cold: bool) -> Result<Self> {
        let cold = Arc::new(cold);
        let hot = hot_cold.then(|| Arc::new(InMemoryBackend::new()));
        let hot_be = hot.clone().map(|hot| -> Arc<dyn WriteBackend> { hot });
        let be = RepositoryBackends::new(cold.clone(), hot_be);
        let options = RepositoryOptions::default().no_cache(true);
        let repo = Repository::new(&options, &be)?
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

    /// All pack ids in the cold repository
    fn packs(&self) -> Result<BTreeSet<Id>> {
        Ok(self.cold.list(FileType::Pack)?.into_iter().collect())
    }

    fn check(&self) -> Result<()> {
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
