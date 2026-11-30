//! Tests for the guidance given by errors of `prune` and `check`, especially on hot/cold repositories
use anyhow::Result;
use rstest::rstest;

use rustic_core::{
    CheckOptions, FileType, Id, PruneOptions, ReadBackend, RepairIndexOptions, WriteBackend,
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
            msg.contains("replace it by the copy in the hot part"),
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
    // lost index files are handled first, as backup would upload existing data again
    let reindex = msg.find("adds these packs to the index again").expect(&msg);
    assert!(reindex < msg.find("run backup again").unwrap(), "{msg}");
    Ok(())
}

/// The findings of `check`: the debug representation (starting with the name of the `CheckError`
/// variant) and the message
fn check_messages(repo: &TestRepo) -> Result<Vec<(String, String)>> {
    Ok(repo
        .repo
        .check(CheckOptions::default())?
        .0
        .into_iter()
        .map(|(_, err)| (format!("{err:?}"), err.to_string()))
        .collect())
}

/// The message of the finding of `check` with the given variant name for the given pack
fn finding<'a>(findings: &'a [(String, String)], variant: &str, pack: &Id) -> &'a str {
    let pack = pack.to_hex();
    &findings
        .iter()
        .find(|(debug, _)| {
            debug.starts_with(&format!("{variant} ")) && debug.contains(pack.as_str())
        })
        .unwrap_or_else(|| panic!("no {variant} for pack {}: {findings:?}", pack.as_str()))
        .1
}

/// Assert that no finding of check advises to run `repair index` without further explanation
fn assert_no_plain_repair_index(findings: &[(String, String)]) {
    for (_, msg) in findings {
        assert!(!msg.contains("To repair: 'rustic repair index'."), "{msg}");
    }
}

#[rstest]
fn check_tree_pack_only_in_hot(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), true)?;
    let pack = first_pack(&repo, BlobType::Tree)?;
    repo.cold.remove(FileType::Pack, &pack, false)?;

    // this is an error, so check fails
    assert!(repo.check().is_err());
    let findings = check_messages(&repo)?;
    assert_no_plain_repair_index(&findings);
    assert!(
        !findings
            .iter()
            .any(|(debug, _)| debug.starts_with("NoPack ")),
        "{findings:?}"
    );
    let msg = finding(&findings, "NoColdPackButHot", &pack);
    assert!(msg.contains("only present in the hot part"), "{msg}");
    assert!(msg.contains("rustic init --hot-only"), "{msg}");
    assert!(msg.contains("Don't remove it from the index"), "{msg}");

    // the advice works
    repo.repo.repair_hotcold_packs(false)?;
    repo.check()?;
    Ok(())
}

#[rstest]
fn check_tree_pack_only_in_cold(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), true)?;
    let pack = first_pack(&repo, BlobType::Tree)?;
    repo.hot().remove(FileType::Pack, &pack, false)?;

    let findings = check_messages(&repo)?;
    assert_no_plain_repair_index(&findings);
    let msg = finding(&findings, "NoHotPack", &pack);
    assert!(msg.contains("rustic init --hot-only"), "{msg}");
    assert!(
        msg.contains("'rustic repair index' does not repair this"),
        "{msg}"
    );
    assert!(msg.contains("Don't run 'rustic repair snapshots'"), "{msg}");

    // the advice works
    repo.repo.repair_hotcold_packs(false)?;
    repo.check()?;
    Ok(())
}

#[rstest]
fn check_data_pack_missing(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] hot_cold: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), hot_cold)?;
    let pack = first_pack(&repo, BlobType::Data)?;
    repo.cold.remove(FileType::Pack, &pack, false)?;

    let findings = check_messages(&repo)?;
    assert_no_plain_repair_index(&findings);
    let msg = finding(&findings, "NoPack", &pack);
    assert!(msg.contains("Check that it is really missing"), "{msg}");
    assert!(msg.contains("rustic repair index"), "{msg}");
    assert!(msg.contains("run backup again"), "{msg}");
    assert!(!msg.contains("init --hot-only"), "{msg}");
    Ok(())
}

#[rstest]
fn check_pack_size_mismatch(
    tar_gz_testdata: Result<TestSource>,
    #[values(false, true)] hot_cold: bool,
) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), hot_cold)?;
    let pack = first_pack(&repo, BlobType::Data)?;
    let mut content = repo.cold.read_full(FileType::Pack, &pack)?.to_vec();
    content.extend_from_slice(&[0; 10]);
    TestRepo::replace_pack(&repo.cold, &pack, content)?;

    let findings = check_messages(&repo)?;
    assert_no_plain_repair_index(&findings);
    let msg = finding(&findings, "PackSizeMismatchIndex", &pack);
    assert!(msg.contains("re-reads the pack header"), "{msg}");
    assert!(msg.contains("run backup again"), "{msg}");
    Ok(())
}

#[rstest]
fn check_hot_pack_size_mismatch(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;
    let repo = TestRepo::new(&source, InMemoryBackend::new(), true)?;
    let pack = first_pack(&repo, BlobType::Tree)?;
    let mut damaged = repo.cold.read_full(FileType::Pack, &pack)?.to_vec();
    damaged.extend_from_slice(&[0; 10]);
    TestRepo::replace_pack(repo.hot(), &pack, damaged)?;

    let findings = check_messages(&repo)?;
    assert_no_plain_repair_index(&findings);
    let msg = finding(&findings, "HotPackSizeMismatchIndex", &pack);
    // only the copy in the hot part is wrong: replace it by the copy in the cold part
    assert!(
        msg.contains("only the copy in the hot part is wrong"),
        "{msg}"
    );
    assert!(msg.contains("copy the pack from the cold part"), "{msg}");
    // both copies have the same size: the index entry is wrong
    assert!(
        msg.contains("If both copies have the same size, 'rustic repair index' re-reads"),
        "{msg}"
    );
    assert!(
        msg.contains("Don't use 'rustic init --hot-only' while the sizes of both copies differ"),
        "{msg}"
    );

    Ok(())
}
