use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    str::FromStr,
    sync::Arc,
};

use anyhow::Result;
use insta::{Settings, assert_ron_snapshot};
use pretty_assertions::assert_eq;
use rstest::rstest;
use tempfile::tempdir;

use rustic_core::{
    BackupOptions, CheckOptions, Credentials, FileType, Id, LsOptions, OpenStatus, PathList,
    ReadBackend, RepairIndexOptions, RepairSnapshotsOptions, Repository, RepositoryBackends,
    RepositoryOptions, RusticResult, WriteBackend,
    repofile::{BlobType, IndexFile, SnapshotFile},
};
use rustic_testing::backend::in_memory_backend::InMemoryBackend;

use super::{TestSource, repair_index::TestRepo, tar_gz_testdata};
use crate::{insta_node_redaction, repo_from_fixture};

#[rstest]
// #[case("repo-data-missing.tar.gz")]
#[case("repo-index-missing-blob.tar.gz")]
fn test_repair_snapshots(#[case] repo_file: &str, insta_node_redaction: Settings) -> Result<()> {
    // unpack repo
    let dir = tempdir()?;
    let repo = repo_from_fixture(&dir, repo_file)?;

    let check_opts = CheckOptions::default().read_data(true);
    assert!(repo.check(check_opts)?.is_ok().is_err());

    let snapshots = repo.get_all_snapshots()?;
    let repo = repo.to_indexed()?;

    let opts = RepairSnapshotsOptions::default()
        .delete(true)
        .suffix(".repaired");
    repo.repair_snapshots(&opts, snapshots, false)?;

    // reread index
    let repo = repo.to_indexed()?;

    // check should now return no critical error anymore
    assert!(repo.check(check_opts)?.is_ok().is_ok());

    let node = repo.node_from_snapshot_path("latest:home/thinkpad/data", |_sn| true)?;
    let entries: BTreeMap<_, _> = repo
        .ls(&node, &LsOptions::default())?
        .collect::<RusticResult<_>>()?;

    insta_node_redaction.bind(|| {
        assert_ron_snapshot!("repair-snapshots", &entries);
    });

    Ok(())
}

/// A repository with two snapshots: `a` contains all test data, `b` a subdirectory. The root tree
/// of `b` is contained in its own tree pack `b_pack`; all other trees of `b` are also in `a`.
struct TwoSnapshots {
    repo: TestRepo,
    a: SnapshotFile,
    b: SnapshotFile,
    b_pack: Id,
}

/// The ids of all packs of the given type contained in the index
fn index_packs(repo: &TestRepo, tpe: BlobType) -> Result<BTreeSet<Id>> {
    let mut packs = BTreeSet::new();
    for index in repo.repo.stream_files::<IndexFile>()? {
        let (_, index) = index?;
        packs.extend(
            index
                .packs
                .iter()
                .filter(|pack| pack.blob_type() == tpe)
                .map(|pack| *pack.id),
        );
    }
    Ok(packs)
}

/// Snapshot and index files
const SNAPSHOT_INDEX: &[FileType] = &[FileType::Snapshot, FileType::Index];

/// Open the repository again
fn open(repo: &TestRepo) -> RusticResult<Repository<OpenStatus>> {
    let hot = repo.hot.clone().map(|hot| -> Arc<dyn WriteBackend> { hot });
    let be = RepositoryBackends::new(repo.cold.clone(), hot);
    Repository::new(&RepositoryOptions::default().no_cache(true), &be)?
        .open(&Credentials::password("test"))
}

impl TwoSnapshots {
    fn new(source: &TestSource, cold: InMemoryBackend, hot_cold: bool) -> Result<Self> {
        let repo = TestRepo::new(source, cold, hot_cold)?;
        let tree_packs = index_packs(&repo, BlobType::Tree)?;
        let a = repo.repo.get_all_snapshots()?.pop().unwrap();
        let opts = BackupOptions::default().as_path(PathBuf::from_str("test-b")?);
        // use a fresh index, so that `b` reuses the blobs of `a`
        let b = open(&repo)?.to_indexed_ids()?.backup(
            &opts,
            &PathList::from_iter(Some(source.path().join("0"))),
            SnapshotFile::default(),
        )?;
        let new_tree_packs: Vec<_> = index_packs(&repo, BlobType::Tree)?
            .difference(&tree_packs)
            .copied()
            .collect();
        assert_eq!(new_tree_packs.len(), 1);
        Ok(Self {
            repo,
            a,
            b,
            b_pack: new_tree_packs[0],
        })
    }

    /// Remove a data pack and remove it from the index, so `a` needs to be repaired
    fn damage_a(&self) -> Result<()> {
        let pack = *index_packs(&self.repo, BlobType::Data)?.first().unwrap();
        self.repo.cold.remove(FileType::Pack, &pack, false)?;
        self.repo
            .repo
            .repair_index(&RepairIndexOptions::default().max_remove(1), false)?;
        Ok(())
    }

    /// The ids of the files of the given types in the cold and the hot part
    fn files(&self, types: &[FileType]) -> Result<Vec<(FileType, bool, BTreeSet<Id>)>> {
        let mut files = Vec::new();
        for &tpe in types {
            files.push((tpe, false, self.repo.cold.list(tpe)?.into_iter().collect()));
            if let Some(hot) = &self.repo.hot {
                files.push((tpe, true, hot.list(tpe)?.into_iter().collect()));
            }
        }
        Ok(files)
    }

    /// Run `repair snapshots` for `a` and `b` (in this order)
    fn repair(&self, delete: bool, dry_run: bool) -> RusticResult<()> {
        let opts = RepairSnapshotsOptions::default().delete(delete);
        open(&self.repo)?.to_indexed()?.repair_snapshots(
            &opts,
            vec![self.a.clone(), self.b.clone()],
            dry_run,
        )
    }
}

/// `repair snapshots` aborts without modifying anything if a tree which is contained in the index
/// cannot be read, here because the tree pack is missing in the hot part (issue-2011 B3)
#[rstest]
fn repair_snapshots_aborts_if_tree_pack_is_missing_in_hot(
    tar_gz_testdata: Result<TestSource>,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let snaps = TwoSnapshots::new(&source, InMemoryBackend::new_archive(), true)?;
    snaps.damage_a()?;
    snaps
        .repo
        .hot()
        .remove(FileType::Pack, &snaps.b_pack, false)?;
    let files = snaps.files(SNAPSHOT_INDEX)?;
    let packs = snaps.files(&[FileType::Pack])?;

    for (delete, dry_run) in [(true, true), (false, true), (true, false), (false, false)] {
        let err = snaps.repair(delete, dry_run).unwrap_err().to_string();
        assert!(err.contains(&snaps.b.tree.to_string()), "{err}");
        assert!(err.contains("could not be read"), "{err}");
        assert!(err.contains("No snapshot has been modified"), "{err}");
        assert!(err.contains("rustic init --hot-only"), "{err}");
        assert_eq!(snaps.files(SNAPSHOT_INDEX)?, files);
        // Dropping the tree packer writes the new trees of `a`, but they are not in the index
        if dry_run {
            assert_eq!(snaps.files(&[FileType::Pack])?, packs);
        }
    }

    // after copying the tree pack from the cold part, the snapshots can be repaired
    snaps.repo.cold.set_warm(FileType::Pack, &snaps.b_pack);
    snaps.repo.repo.repair_hotcold_packs(false)?;
    snaps.repair(true, false)?;
    snaps.repo.check()?;
    let snapshots = snaps.repo.repo.get_all_snapshots()?;
    assert!(snapshots.iter().all(|sn| sn.id != snaps.a.id));
    assert!(
        snapshots
            .iter()
            .any(|sn| sn.id != snaps.a.id && sn.original == Some(snaps.a.id))
    );
    Ok(())
}

/// `repair snapshots` aborts without modifying anything on backend errors
#[rstest]
fn repair_snapshots_aborts_on_read_error(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let snaps = TwoSnapshots::new(&source, InMemoryBackend::new(), false)?;
    snaps.damage_a()?;
    snaps.repo.cold.fail_reads_of(FileType::Pack, &snaps.b_pack);
    let files = snaps.files(SNAPSHOT_INDEX)?;

    for (delete, dry_run) in [(true, false), (false, false), (true, true)] {
        let err = snaps.repair(delete, dry_run).unwrap_err().to_string();
        assert!(err.contains(&snaps.b.tree.to_string()), "{err}");
        assert!(err.contains("injected read error"), "{err}");
        assert!(err.contains("No snapshot has been modified"), "{err}");
        assert_eq!(snaps.files(SNAPSHOT_INDEX)?, files);
    }
    Ok(())
}

/// `repair snapshots` still repairs trees which are missing in the index
#[rstest]
fn repair_snapshots_repairs_tree_missing_in_index(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] hot_cold: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let cold = if hot_cold {
        InMemoryBackend::new_archive()
    } else {
        InMemoryBackend::new()
    };
    let snaps = TwoSnapshots::new(&source, cold, hot_cold)?;
    snaps
        .repo
        .cold
        .remove(FileType::Pack, &snaps.b_pack, false)?;
    if let Some(hot) = &snaps.repo.hot {
        hot.remove(FileType::Pack, &snaps.b_pack, false)?;
    }
    snaps
        .repo
        .repo
        .repair_index(&RepairIndexOptions::default().max_remove(1), false)?;

    // dry-run does not modify anything
    let all = [FileType::Snapshot, FileType::Index, FileType::Pack];
    let files = snaps.files(&all)?;
    snaps.repair(true, true)?;
    assert_eq!(snaps.files(&all)?, files);

    snaps.repair(true, false)?;
    let snapshots = snaps.repo.repo.get_all_snapshots()?;
    assert_eq!(snapshots.len(), 2);
    assert!(snapshots.iter().any(|sn| sn.id == snaps.a.id));
    let repaired = snapshots.iter().find(|sn| sn.id != snaps.a.id).unwrap();
    assert_eq!(repaired.original, Some(snaps.b.id));
    assert_ne!(repaired.tree, snaps.b.tree);
    snaps.repo.check()?;
    Ok(())
}
