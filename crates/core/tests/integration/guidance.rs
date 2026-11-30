//! Tests for the guidance given by errors of `prune` and `check`, especially on hot/cold repositories
use anyhow::Result;
use rstest::rstest;

use rustic_core::{
    FileType, Id, PruneOptions, ReadBackend, RepairIndexOptions, WriteBackend,
    repofile::{BlobType, IndexFile},
};
use rustic_testing::backend::in_memory_backend::InMemoryBackend;

use super::{TestSource, repair_index::TestRepo, tar_gz_testdata};

/// The first pack of the given type contained in the index
fn first_pack(repo: &TestRepo, tpe: BlobType) -> Result<Id> {
    let mut packs = Vec::new();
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
    packs.sort();
    Ok(*packs.first().expect("pack of given type"))
}

/// The message of the error returned when creating a prune plan
fn prune_error(repo: &TestRepo) -> String {
    repo.repo
        .prune_plan(&PruneOptions::default())
        .unwrap_err()
        .to_string()
}

/// Assert that the error is classified as repository error and does not ask to report a bug
fn assert_repository_error(msg: &str) {
    assert!(msg.contains("related to `the repository`"), "{msg}");
    assert!(!msg.contains("bug"), "{msg}");
    assert!(msg.contains("NOT been modified"), "{msg}");
}

#[rstest]
fn prune_missing_tree_pack_in_hot_cold(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new_archive(), true)?;
    let pack = first_pack(&repo, BlobType::Tree)?;
    repo.cold.remove(FileType::Pack, &pack, false)?;

    let msg = prune_error(&repo);
    assert_repository_error(&msg);
    assert!(
        msg.contains(&format!("Pack `{pack}` does not exist")),
        "{msg}"
    );
    assert!(msg.contains("hot part may still contain a copy"), "{msg}");
    assert!(msg.contains("rustic init --hot-only"), "{msg}");
    assert!(!msg.contains("repair index"), "{msg}");
    Ok(())
}

// Note: Without hot/cold, a missing tree pack makes prune fail when reading the trees.
#[rstest]
#[case(false, BlobType::Data)]
#[case(true, BlobType::Data)]
fn prune_missing_pack(
    tar_gz_testdata: Result<TestSource>,
    #[case] hot_cold: bool,
    #[case] tpe: BlobType,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), hot_cold)?;
    let pack = first_pack(&repo, tpe)?;
    repo.cold.remove(FileType::Pack, &pack, false)?;

    let msg = prune_error(&repo);
    assert_repository_error(&msg);
    assert!(
        msg.contains(&format!("Pack `{pack}` does not exist")),
        "{msg}"
    );
    assert!(
        msg.contains("Check that the pack is really missing"),
        "{msg}"
    );
    assert!(msg.contains("rustic repair index"), "{msg}");
    assert!(msg.contains("run backup again"), "{msg}");
    assert!(!msg.contains("init --hot-only"), "{msg}");
    Ok(())
}

#[rstest]
#[case(false, BlobType::Tree)]
#[case(false, BlobType::Data)]
#[case(true, BlobType::Tree)]
#[case(true, BlobType::Data)]
fn prune_pack_size_mismatch(
    tar_gz_testdata: Result<TestSource>,
    #[case] hot_cold: bool,
    #[case] tpe: BlobType,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), hot_cold)?;
    let pack = first_pack(&repo, tpe)?;
    let mut content = repo.cold.read_full(FileType::Pack, &pack)?.to_vec();
    content.extend_from_slice(&[0; 10]);
    TestRepo::replace_pack(&repo.cold, &pack, content)?;

    let msg = prune_error(&repo);
    assert_repository_error(&msg);
    assert!(
        msg.contains(&format!("of id `{pack}` does not match")),
        "{msg}"
    );
    if hot_cold && tpe == BlobType::Tree {
        assert!(
            msg.contains("compare it with the copy in the hot part"),
            "{msg}"
        );
        assert!(
            msg.contains("`rustic init --hot-only` does not handle"),
            "{msg}"
        );
    } else {
        assert!(msg.contains("re-reads the pack header"), "{msg}");
        assert!(!msg.contains("init --hot-only"), "{msg}");
    }
    Ok(())
}

#[rstest]
fn prune_blob_missing_in_index(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] hot_cold: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), hot_cold)?;
    let pack = first_pack(&repo, BlobType::Data)?;
    repo.cold.remove(FileType::Pack, &pack, false)?;
    repo.repo
        .repair_index(&RepairIndexOptions::default().max_remove(1), false)?;

    let msg = prune_error(&repo);
    assert_repository_error(&msg);
    assert!(msg.contains("is missing in index files"), "{msg}");
    assert!(msg.contains("without `--delete`"), "{msg}");
    assert!(msg.contains("run backup again"), "{msg}");
    assert!(msg.contains("rustic forget"), "{msg}");
    Ok(())
}
