use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::Result;
use insta::Settings;
use pretty_assertions::assert_eq;
use rstest::rstest;

use rustic_core::{
    BackupOptions, CommandInput, Grouped, ParentOptions, PathList, SnapshotGroupCriterion,
    SnapshotOptions, StringList,
    repofile::{PackId, SnapshotFile},
};

use super::{
    RepoOpen, TestSource, assert_with_win, insta_node_redaction, insta_snapshotfile_redaction,
    set_up_repo, tar_gz_testdata,
};

#[rstest]
fn test_backup_with_tar_gz_passes(
    tar_gz_testdata: Result<TestSource>,
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
    insta_node_redaction: Settings,
) -> Result<()> {
    // uncomment for logging output
    // SimpleLogger::init(log::LevelFilter::Debug, Config::default())?;

    // Fixtures
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);

    // first backup
    let first_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;

    // We can also bind to scope ( https://docs.rs/insta/latest/insta/struct.Settings.html#method.bind_to_scope )
    // But I think that can get messy with a lot of tests, also checking which settings are currently applied
    // will be probably harder
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-first", &first_snapshot);
    });

    assert_eq!(first_snapshot.get_parents(), []);

    // tree of first backup
    // re-read index
    let repo = repo.to_indexed_ids()?;
    let tree = repo.node_from_path(first_snapshot.tree, Path::new("test/0/tests"))?;
    let tree: rustic_core::repofile::Tree = repo.get_tree(&tree.subtree.expect("Sub tree"))?;

    insta_node_redaction.bind(|| {
        assert_with_win("backup-tar-tree", tree);
    });

    // get all snapshots and check them
    let all_snapshots = repo.get_all_snapshots()?;
    assert_eq!(vec![first_snapshot.clone()], all_snapshots);
    // save list of pack files
    let packs1: Vec<PackId> = repo.list()?.collect();

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second backup
    let second_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-second", &second_snapshot);
    });

    assert_eq!(second_snapshot.get_parents(), &[first_snapshot.id]);
    assert_eq!(first_snapshot.tree, second_snapshot.tree);

    // pack files should be unchanged
    let packs2: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs2);

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // third backup with tags and explicitly given parent
    let snap = SnapshotOptions::default()
        .tags([StringList::from_str("a,b")?])
        .to_snapshot()?;
    let opts =
        opts.parent_opts(ParentOptions::default().parents(vec![second_snapshot.id.to_string()]));
    let third_snapshot = repo.backup(&opts, paths, snap)?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-third", &third_snapshot);
    });
    assert_eq!(third_snapshot.get_parents(), &[second_snapshot.id]);
    assert_eq!(third_snapshot.tree, second_snapshot.tree);

    // get all snapshots and check them
    let mut all_snapshots = repo.get_all_snapshots()?;
    all_snapshots.sort_unstable();
    assert_eq!(
        vec![first_snapshot.clone(), second_snapshot, third_snapshot],
        all_snapshots
    );

    // pack files should be unchanged
    let packs2: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs2);
    let packs3: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs3);

    // Check if snapshots can be retrieved
    let mut ids: Vec<_> = all_snapshots.iter().map(|sn| sn.id.to_string()).collect();
    let snaps = repo.get_snapshots(&ids)?;
    assert_eq!(snaps, all_snapshots);

    // reverse order and add duplicate snapshot - test if update_snapshots works as expected
    all_snapshots.reverse();
    all_snapshots.push(first_snapshot.clone());
    ids.reverse();
    ids.push(first_snapshot.id.to_string());
    let snaps = repo.update_snapshots(snaps, &ids)?;
    assert_eq!(snaps, all_snapshots);

    // get snapshot group
    let group_by = SnapshotGroupCriterion::new().tags(true);
    let mut snapshots = repo.get_all_snapshots()?;

    // sort to get unique result
    snapshots.sort();

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win(
            "backup-tar-groups",
            Grouped::from_items(snapshots, group_by).groups,
        );
    });

    // filter snapshots by tag
    let filter = |snap: &SnapshotFile| snap.tags.contains("a");
    let snaps = repo.get_matching_snapshots(filter)?;
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-matching-snaps", &snaps);
    });

    Ok(())
}

#[rstest]
fn test_backup_dry_run_with_tar_gz_passes(
    tar_gz_testdata: Result<TestSource>,
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
    insta_node_redaction: Settings,
) -> Result<()> {
    // Fixtures
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default()
        .as_path(PathBuf::from_str("test")?)
        .dry_run(true);

    // dry-run backup
    let snap_dry_run = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("dryrun-tar-summary-first", &snap_dry_run);
    });

    // check that repo is still empty
    let snaps = repo.get_all_snapshots()?;
    assert_eq!(snaps.len(), 0);
    assert_eq!(repo.list::<PackId>()?.count(), 0);
    assert_eq!(repo.list::<PackId>()?.count(), 0);

    // first real backup
    let opts = opts.dry_run(false);
    let first_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;
    assert_eq!(snap_dry_run.tree, first_snapshot.tree);
    let packs: Vec<_> = repo.list::<PackId>()?.collect();

    // tree of first backup
    // re-read index
    let repo = repo.to_indexed_ids()?;
    let tree = repo.node_from_path(first_snapshot.tree, Path::new("test/0/tests"))?;
    let tree = repo.get_tree(&tree.subtree.expect("Sub tree"))?;

    insta_node_redaction.bind(|| {
        assert_with_win("dryrun-tar-tree", tree);
    });

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second dry-run backup
    let opts = opts.dry_run(true);
    let snap_dry_run = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("dryrun-tar-summary-second", &snap_dry_run);
    });

    // check that no data has been added
    let snaps = repo.get_all_snapshots()?;
    assert_eq!(snaps, vec![first_snapshot]);
    let packs_dry_run: Vec<PackId> = repo.list()?.collect();
    assert_eq!(packs_dry_run, packs);

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second real backup
    let opts = opts.dry_run(false);
    let second_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;
    assert_eq!(snap_dry_run.tree, second_snapshot.tree);
    Ok(())
}

#[rstest]
fn test_backup_stdin_command(
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
) -> Result<()> {
    // Fixtures
    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_string("-")?;

    let cmd: CommandInput = "echo test".parse()?;
    let opts = BackupOptions::default()
        .stdin_filename("test")
        .stdin_command(cmd);
    // backup data from cmd
    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("stdin-command-summary", &snapshot);
    });

    // re-read index
    let repo = repo.to_indexed()?;

    // check content
    let node = repo.node_from_snapshot_path("latest:test", |_| true)?;
    let mut content = Vec::new();
    repo.dump(&node, &mut content)?;
    assert_eq!(content, b"test\n");
    Ok(())
}

#[cfg(not(any(windows, target_os = "openbsd")))]
#[rstest]
fn test_backup_excludes_xattr_entries(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::ffi::OsStr;
    use std::fs;

    use rustic_core::{
        LocalSourceFilterOptions, LsOptions, RusticResult,
        repofile::{Metadata, Node, NodeType},
    };

    if !xattr::SUPPORTED_PLATFORM {
        return Ok(());
    }

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();

    fs::write(base.join("keep.txt"), "keep")?;
    fs::create_dir(base.join("keep-dir"))?;
    fs::write(base.join("keep-dir").join("nested.txt"), "nested")?;

    let exclude_file = base.join("exclude.txt");
    fs::write(&exclude_file, "excluded")?;
    xattr::set(&exclude_file, "user.rustic_test_exclude", b"")?;

    let exclude_dir = base.join("exclude-dir");
    fs::create_dir(&exclude_dir)?;
    fs::write(exclude_dir.join("nested.txt"), "nested-excluded")?;
    xattr::set(&exclude_dir, "user.rustic_test_exclude", b"")?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));

    let filter_opts = LocalSourceFilterOptions::default()
        .exclude_if_xattr(vec!["user.rustic_test_exclude".to_string()]);
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("test"))
        .ignore_filter_opts(filter_opts);

    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed_ids()?;
    let mut root_node = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
    root_node.subtree = Some(snapshot.tree);

    let mut paths: Vec<PathBuf> = repo
        .ls(&root_node, &LsOptions::default())?
        .collect::<RusticResult<Vec<_>>>()?
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    paths.sort();

    assert_with_win("backup-exclude-xattr", &paths);

    Ok(())
}

#[cfg(unix)]
#[rstest]
fn test_backup_unreadable_file_sets_error_count(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    fs::write(base.join("ok.txt"), "ok")?;
    let secret = base.join("secret.txt");
    fs::write(&secret, "secret")?;
    fs::set_permissions(&secret, Permissions::from_mode(0o000))?;

    if File::open(&secret).is_ok() {
        // e.g. running as root; mode bits are not enforced
        return Ok(());
    }

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));
    let opts = BackupOptions::default().as_path(PathBuf::from("test"));
    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let summary = snapshot.summary.as_ref().expect("backup sets a summary");
    assert!(
        summary.error_count >= 1,
        "expected at least one source-file error, got {}",
        summary.error_count
    );
    assert_ne!(snapshot.id, SnapshotFile::default().id);
    assert!(summary.total_files_processed >= 1);

    let loaded = repo.get_snapshot_from_str(&snapshot.id.to_string(), |_| true)?;
    assert_eq!(
        loaded.summary.as_ref().map(|s| s.error_count),
        Some(summary.error_count),
        "error_count should be persisted in the snapshot file when non-zero"
    );

    Ok(())
}

mod max_new_data {
    use std::{collections::BTreeMap, ffi::OsStr, fs, path::Path, path::PathBuf};

    use anyhow::Result;
    use bytesize::ByteSize;
    use rstest::rstest;

    use rustic_core::{
        BackupOptions, CheckOptions, IndexedTree, LsOptions, ParentOptions, PathList, Repository,
        RusticResult,
        repofile::{Metadata, Node, NodeType, SnapshotFile},
    };

    use super::super::{RepoOpen, set_up_repo};

    /// Writes `len` pseudo-random bytes derived from `seed`, so every file has distinct content.
    fn write_file(path: &Path, seed: u64, len: usize) -> Result<()> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let data: Vec<u8> = (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        fs::write(path, data)?;
        Ok(())
    }

    /// More files than the archiver can have in flight, so the limit always defers some of them.
    fn many() -> usize {
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get) * 4 + 16
    }

    /// All nodes of a snapshot tree, keyed by path.
    fn nodes<S: IndexedTree>(
        repo: &Repository<S>,
        snap: &SnapshotFile,
    ) -> Result<BTreeMap<PathBuf, Node>> {
        let mut root = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
        root.subtree = Some(snap.tree);
        Ok(repo
            .ls(&root, &LsOptions::default())?
            .collect::<RusticResult<BTreeMap<_, _>>>()?)
    }

    /// All file nodes of a snapshot tree, keyed by path.
    fn files<S: IndexedTree>(
        repo: &Repository<S>,
        snap: &SnapshotFile,
    ) -> Result<BTreeMap<PathBuf, Node>> {
        let mut nodes = nodes(repo, snap)?;
        nodes.retain(|_, node| node.is_file());
        Ok(nodes)
    }

    fn opts(limit: Option<u64>) -> BackupOptions {
        BackupOptions::default()
            .as_path(PathBuf::from("test"))
            .max_new_data(limit.map(ByteSize))
    }

    #[rstest]
    fn test_backup_max_new_data_converges(set_up_repo: Result<RepoOpen>) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path();
        let n = many();
        for dir in ["a", "b/c", "d"] {
            fs::create_dir_all(base.join(dir))?;
        }
        // one file larger than the limit
        write_file(&base.join("a/big"), 0, 512 * 1024)?;
        for i in 0..n {
            let dir = ["a", "b", "b/c", "d"][i % 4];
            write_file(
                &base.join(dir).join(format!("f{i:04}")),
                i as u64 + 1,
                8 * 1024,
            )?;
        }
        fs::create_dir(base.join("empty"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("a/big", base.join("link"))?;

        let paths = PathList::from_iter(Some(base.to_path_buf()));
        let limit = 4 * 1024;
        let mut repo = set_up_repo?.to_indexed_ids()?;
        let mut runs = 0;
        let mut last_files = 0;
        let last = loop {
            runs += 1;
            assert!(runs <= n + 2, "backup with limit does not converge");
            let snap = repo.backup(&opts(Some(limit)), &paths, SnapshotFile::default())?;
            repo = repo.to_indexed_ids()?;
            let summary = snap.summary.clone().expect("backup sets a summary");
            assert_eq!(summary.data_limit_reached, summary.files_deferred > 0);

            // every intermediate snapshot is consistent
            let check = repo.check(CheckOptions::default().read_data(true))?;
            assert!(check.0.is_empty(), "check failed: {:?}", check.0);

            let count = files(&repo, &snap)?.len();
            if !summary.data_limit_reached {
                break snap;
            }
            // each run makes progress
            assert!(summary.data_added > 0);
            assert!(count > last_files);
            last_files = count;
        };
        assert!(
            runs > 2,
            "limit should have needed several runs, got {runs}"
        );
        assert_eq!(files(&repo, &last)?.len(), n + 1);

        // a full backup without parent and without limit gives the same tree
        let full = repo.backup(
            &opts(None).parent_opts(ParentOptions::default().force(true)),
            &paths,
            SnapshotFile::default(),
        )?;
        assert_eq!(full.tree, last.tree);
        let summary = full.summary.expect("backup sets a summary");
        assert_eq!(summary.files_deferred, 0);
        assert!(!summary.data_limit_reached);

        Ok(())
    }

    #[rstest]
    fn test_backup_max_new_data_keeps_old_and_omits_new(
        set_up_repo: Result<RepoOpen>,
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path();
        let n = many();
        for i in 0..n {
            write_file(&base.join(format!("f{i:04}")), i as u64 + 1, 4 * 1024)?;
        }

        let paths = PathList::from_iter(Some(base.to_path_buf()));
        let repo = set_up_repo?.to_indexed_ids()?;
        let first = repo.backup(&opts(None), &paths, SnapshotFile::default())?;
        let repo = repo.to_indexed_ids()?;
        let old = files(&repo, &first)?;
        assert_eq!(old.len(), n);

        // change all existing files (different size) and add new ones sorting after them
        for i in 0..n {
            write_file(&base.join(format!("f{i:04}")), 1000 + i as u64, 5 * 1024)?;
            write_file(&base.join(format!("g{i:04}")), 2000 + i as u64, 5 * 1024)?;
        }

        let snap = repo.backup(&opts(Some(1)), &paths, SnapshotFile::default())?;
        let repo = repo.to_indexed_ids()?;
        let summary = snap.summary.clone().expect("backup sets a summary");
        assert!(summary.data_limit_reached);
        assert_eq!(snap.parent, Some(first.id));

        let new = files(&repo, &snap)?;
        let mut kept_old = 0;
        let mut updated = 0;
        for (path, node) in &new {
            let name = path.file_name().unwrap().to_string_lossy();
            if name.starts_with('f') {
                if node == &old[path] {
                    kept_old += 1;
                } else {
                    assert_eq!(node.meta.size, 5 * 1024, "{path:?} neither old nor new");
                    updated += 1;
                }
            } else {
                // new files come after all changed files, beyond what can be in flight
                panic!("new file {path:?} should have been left out");
            }
        }
        // changed files are never dropped
        assert_eq!(kept_old + updated, n);
        assert!(updated >= 1, "at least the first changed file is backed up");
        assert!(
            kept_old >= 1,
            "the limit should have deferred changed files"
        );
        assert_eq!(summary.files_deferred, (kept_old + n) as u64);
        assert_eq!(summary.files_changed, updated as u64);
        assert_eq!(summary.files_unmodified, 0);

        let check = repo.check(CheckOptions::default().read_data(true))?;
        assert!(check.0.is_empty(), "check failed: {:?}", check.0);

        Ok(())
    }

    #[rstest]
    fn test_backup_max_new_data_rejects_multiple_parents(
        set_up_repo: Result<RepoOpen>,
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path();
        write_file(&base.join("a"), 1, 1024)?;
        let paths = PathList::from_iter(Some(base.to_path_buf()));

        let repo = set_up_repo?.to_indexed_ids()?;
        let first = repo.backup(&opts(None), &paths, SnapshotFile::default())?;
        let repo = repo.to_indexed_ids()?;
        write_file(&base.join("a"), 2, 2048)?;
        let second = repo.backup(&opts(None), &paths, SnapshotFile::default())?;
        let repo = repo.to_indexed_ids()?;
        assert_ne!(first.tree, second.tree);

        let parents =
            ParentOptions::default().parents(vec![second.id.to_string(), first.id.to_string()]);

        // with a limit, several parents are rejected before anything is backed up
        let err = repo
            .backup(
                &opts(Some(1)).parent_opts(parents.clone()),
                &paths,
                SnapshotFile::default(),
            )
            .expect_err("several parents with max-new-data must fail");
        assert!(err.to_string().contains("max-new-data"), "{err}");
        assert_eq!(repo.get_all_snapshots()?.len(), 2);

        // without a limit, several parents work as before
        let snap = repo.backup(
            &opts(None).parent_opts(parents),
            &paths,
            SnapshotFile::default(),
        )?;
        assert_eq!(snap.get_parents(), &[second.id, first.id]);
        assert_eq!(snap.tree, second.tree);

        // a single parent works with a limit
        let repo = repo.to_indexed_ids()?;
        let snap = repo.backup(
            &opts(Some(1))
                .parent_opts(ParentOptions::default().parents(vec![first.id.to_string()])),
            &paths,
            SnapshotFile::default(),
        )?;
        assert_eq!(snap.get_parents(), &[first.id]);

        Ok(())
    }

    #[rstest]
    fn test_backup_max_new_data_unchanged_after_limit(set_up_repo: Result<RepoOpen>) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path();
        let n = many();
        for i in 0..n {
            write_file(&base.join(format!("f{i:04}")), i as u64 + 1, 4 * 1024)?;
        }
        let paths = PathList::from_iter(Some(base.to_path_buf()));
        let repo = set_up_repo?.to_indexed_ids()?;
        let _ = repo.backup(&opts(None), &paths, SnapshotFile::default())?;
        let repo = repo.to_indexed_ids()?;

        // new data before all other files, which are unchanged
        write_file(&base.join("a_new"), 9999, 64 * 1024)?;
        let snap = repo.backup(&opts(Some(1)), &paths, SnapshotFile::default())?;
        let summary = snap.summary.expect("backup sets a summary");
        assert!(summary.data_added > 0);
        assert_eq!(summary.files_new, 1);
        assert_eq!(summary.files_unmodified, n as u64);
        assert_eq!(summary.files_deferred, 0);
        assert!(!summary.data_limit_reached);

        Ok(())
    }

    /// Node kind, to compare snapshot nodes with the backup source.
    #[cfg(unix)]
    fn kind_of_node(node: &Node) -> &'static str {
        if node.is_dir() {
            "dir"
        } else if node.is_file() {
            "file"
        } else if node.is_symlink() {
            "symlink"
        } else {
            "other"
        }
    }

    #[cfg(unix)]
    fn kind_of_source(path: &Path) -> Result<(&'static str, u64)> {
        let meta = fs::symlink_metadata(path)?;
        let kind = if meta.is_dir() {
            "dir"
        } else if meta.is_file() {
            "file"
        } else if meta.file_type().is_symlink() {
            "symlink"
        } else {
            "other"
        };
        Ok((kind, meta.len()))
    }

    #[cfg(unix)]
    #[rstest]
    fn test_backup_max_new_data_type_changes(set_up_repo: Result<RepoOpen>) -> Result<()> {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir()?;
        let base = tmp.path();
        let mut seed = 0;
        let mut write = |rel: &str, len: usize| -> Result<()> {
            seed += 1;
            write_file(&base.join(rel), seed, len)
        };

        // files that never change, in several (nested) directories
        let mut keep = Vec::new();
        for dir in ["m/n/o", "t", "z"] {
            fs::create_dir_all(base.join(dir))?;
            for i in 0..5 {
                let rel = format!("{dir}/keep{i}");
                write(&rel, 3000)?;
                keep.push(rel);
            }
        }
        fs::create_dir_all(base.join("t/dir2file"))?;
        write("t/dir2file/x", 1000)?;
        write("t/deleted", 1000)?;
        write("t/file2dir", 1000)?;
        write("t/file2link", 1000)?;
        write("t/mtime_only", 1000)?;

        let paths = PathList::from_iter(Some(base.to_path_buf()));
        let mut repo = set_up_repo?.to_indexed_ids()?;
        let mut prev = repo.backup(&opts(None), &paths, SnapshotFile::default())?;
        repo = repo.to_indexed_ids()?;

        // more new data in front than the limit and than can be in flight
        fs::create_dir(base.join("a_bulk"))?;
        for i in 0..many() {
            write(&format!("a_bulk/f{i:04}"), 8 * 1024)?;
        }
        fs::remove_dir_all(base.join("t/dir2file"))?;
        write("t/dir2file", 1500)?;
        fs::remove_file(base.join("t/file2dir"))?;
        fs::create_dir(base.join("t/file2dir"))?;
        write("t/file2dir/inner", 1500)?;
        fs::remove_file(base.join("t/file2link"))?;
        std::os::unix::fs::symlink("keep0", base.join("t/file2link"))?;
        fs::remove_file(base.join("t/deleted"))?;
        fs::File::options()
            .write(true)
            .open(base.join("t/mtime_only"))?
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))?;
        _ = fs::File::create(base.join("t/new_empty"))?;
        fs::create_dir(base.join("t/newdir"))?;
        for i in 0..3 {
            write(&format!("t/newdir/inner{i}"), 1500)?;
        }

        let rel = |path: &Path| -> PathBuf { path.strip_prefix("test").unwrap().to_path_buf() };
        let mut runs = 0;
        let last = loop {
            runs += 1;
            assert!(runs <= 2 * many(), "backup with limit does not converge");
            let snap = repo.backup(&opts(Some(4 * 1024)), &paths, SnapshotFile::default())?;
            repo = repo.to_indexed_ids()?;
            let summary = snap.summary.clone().expect("backup sets a summary");
            assert_eq!(snap.parent, Some(prev.id));

            let check = repo.check(CheckOptions::default().read_data(true))?;
            assert!(check.0.is_empty(), "check failed: {:?}", check.0);

            let old = nodes(&repo, &prev)?;
            let new = nodes(&repo, &snap)?;
            for (path, node) in &new {
                let rel = rel(path);
                assert_ne!(rel, Path::new("t/deleted"), "deleted file in snapshot");
                if rel.as_os_str().is_empty() {
                    continue;
                }
                let (kind, size) = kind_of_source(&base.join(&rel))?;
                let old_node = old.get(path);
                if kind_of_node(node) == kind {
                    if node.is_file() {
                        assert!(
                            node.meta.size == size || old_node == Some(node),
                            "{rel:?} is neither the current nor the parent version"
                        );
                    }
                } else {
                    // only a deferred file may differ from the source: it is the parent version
                    assert_eq!(old_node, Some(node), "{rel:?} has a wrong type");
                    assert!(node.is_file(), "{rel:?} has a wrong type");
                }
            }
            // unchanged files are always matched with the parent
            for rel in &keep {
                let path = Path::new("test").join(rel);
                let node = new.get(&path).expect("unchanged file is kept");
                assert_eq!(old.get(&path), Some(node), "{rel} changed");
            }

            if runs == 1 {
                // the limit is reached within a_bulk, so all changes in t/ are deferred
                assert!(summary.data_limit_reached);
                let t = |name: &str| new.get(&Path::new("test/t").join(name));
                assert_eq!(t("mtime_only"), old.get(Path::new("test/t/mtime_only")));
                assert!(t("dir2file").is_none());
                assert!(t("file2dir").is_some_and(Node::is_dir));
                assert!(t("file2dir/inner").is_none());
                assert!(t("file2link").is_some_and(Node::is_symlink));
                assert!(t("new_empty").is_none());
                assert!(t("newdir").is_some_and(Node::is_dir));
                assert!(t("newdir/inner0").is_none());
            }

            prev = snap;
            if !summary.data_limit_reached {
                break prev;
            }
        };
        assert!(runs > 1);

        let full = repo.backup(
            &opts(None).parent_opts(ParentOptions::default().force(true)),
            &paths,
            SnapshotFile::default(),
        )?;
        assert_eq!(full.tree, last.tree);

        Ok(())
    }
}
