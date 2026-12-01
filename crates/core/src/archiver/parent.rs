use std::{
    cmp::Ordering,
    ffi::{OsStr, OsString},
};

use log::warn;

use crate::{
    archiver::{TreeStackEmptyError, tree::TreeType},
    backend::{decrypt::DecryptReadBackend, node::Node},
    blob::tree::{Tree, TreeId},
    index::ReadGlobalIndex,
};

/// The `ItemWithParent` is a `TreeType` wrapping the result of a parent search and a type `O`.
///
/// # Type Parameters
///
/// * `O` - The type of the `TreeType`.
pub(crate) type ItemWithParent<O> = TreeType<(O, ParentResult<()>), ParentResult<TreeId>>;

/// The `Parent` is responsible for finding the parent tree of a given tree.
#[derive(Debug)]
pub struct Parent {
    /// The tree id of the parent tree.
    tree_ids: Vec<TreeId>,
    /// The parent tree.
    trees: Vec<(Tree, usize)>,
    /// The stack of parent trees.
    stack: Vec<Vec<(Tree, usize)>>,
    /// Ignore ctime when comparing nodes.
    ignore_ctime: bool,
    /// Ignore inode number when comparing nodes.
    ignore_inode: bool,
}

/// The result of a parent search.
///
/// # Type Parameters
///
/// * `T` - The type of the matched parent.
#[derive(Clone, Debug)]
pub(crate) enum ParentResult<T> {
    /// The parent was found and matches.
    Matched(T),
    /// The parent was not found.
    NotFound,
    /// The parent was found but doesn't match.
    NotMatched,
    /// The file was not read because the new-data limit was reached; the node is the
    /// unchanged version taken from the parent.
    Deferred,
}

impl<T> ParentResult<T> {
    /// Maps a `ParentResult<T>` to a `ParentResult<R>` by applying a function to a contained value.
    ///
    /// # Type Parameters
    ///
    /// * `R` - The type of the returned `ParentResult`.
    ///
    /// # Arguments
    ///
    /// * `f` - The function to apply.
    ///
    /// # Returns
    ///
    /// A `ParentResult<R>` with the result of the function for each `ParentResult<T>`.
    fn map<R>(self, f: impl FnOnce(T) -> R) -> ParentResult<R> {
        match self {
            Self::Matched(t) => ParentResult::Matched(f(t)),
            Self::NotFound => ParentResult::NotFound,
            Self::NotMatched => ParentResult::NotMatched,
            Self::Deferred => ParentResult::Deferred,
        }
    }
}

impl Parent {
    /// Creates a new `Parent`.
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The type of the backend.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `tree_id` - The tree id of the parent tree.
    /// * `ignore_ctime` - Ignore ctime when comparing nodes.
    /// * `ignore_inode` - Ignore inode number when comparing nodes.
    pub(crate) fn new(
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        tree_id: impl IntoIterator<Item = TreeId>,
        ignore_ctime: bool,
        ignore_inode: bool,
    ) -> Self {
        // if tree_id is given, try to load tree from backend.
        let (trees, tree_ids) = tree_id
            .into_iter()
            .filter_map(|tree_id| match Tree::from_backend(be, index, tree_id) {
                Ok(tree) => Some(((tree, 0), tree_id)),
                Err(err) => {
                    warn!(
                        "ignoring error when loading parent tree {tree_id:?}: {}",
                        err.display_log()
                    );
                    None
                }
            })
            .unzip();

        Self {
            tree_ids,
            trees,
            stack: Vec::new(),
            ignore_ctime,
            ignore_inode,
        }
    }

    /// Returns the parent node with the given name.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the parent node.
    ///
    /// # Returns
    ///
    /// The parent node with the given name, or `None` if the parent node is not found.
    fn p_node(&mut self, name: &OsStr) -> impl Iterator<Item = &Node> {
        self.trees.iter_mut().filter_map(|(tree, idx)| {
            let p_nodes = &tree.nodes;
            loop {
                match p_nodes.get(*idx) {
                    None => break None,
                    Some(p_node) => match (*p_node.name()).cmp(name) {
                        Ordering::Less => *idx += 1,
                        Ordering::Equal => {
                            break Some(p_node);
                        }
                        Ordering::Greater => {
                            break None;
                        }
                    },
                }
            }
        })
    }

    /// Returns whether the given node is the parent of the given tree.
    ///
    /// # Arguments
    ///
    /// * `node` - The node to check.
    /// * `name` - The name of the tree.
    ///
    /// # Returns
    ///
    /// Whether the given node is the parent of the given tree.
    ///
    /// # Note
    ///
    /// TODO: This function does not check whether the given node is a directory.
    fn is_parent(&mut self, node: &Node, name: &OsStr) -> ParentResult<&Node> {
        // use new variables as the mutable borrow is used later
        let ignore_ctime = self.ignore_ctime;
        let ignore_inode = self.ignore_inode;

        let mut p_node = self.p_node(name).peekable();
        if p_node.peek().is_none() {
            return ParentResult::NotFound;
        }

        p_node
            .find(|p_node| {
                let p_meta = &p_node.meta;
                let meta = &node.meta;

                let match_ctime =
                    ignore_ctime || p_meta.ctime.zip(meta.ctime).is_none_or(|(x, y)| x == y);
                let match_inode = ignore_inode
                    || p_meta.inode == 0
                    || meta.inode == 0
                    || p_meta.inode == meta.inode;

                p_node.node_type == node.node_type
                    && p_meta.size == meta.size
                    && p_meta.mtime == meta.mtime
                    && match_ctime
                    && match_inode
            })
            .map_or(ParentResult::NotMatched, ParentResult::Matched)
    }

    // TODO: add documentation!
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The type of the backend.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `name` - The name of the parent node.
    fn set_dir(
        &mut self,
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        name: &OsStr,
    ) {
        let mut new_ids: Vec<_> = self
            .p_node(name)
            .filter_map(|p_node| {
                p_node.subtree.or_else(|| {
                    warn!("ignoring parent node {}: is no tree!", p_node.name);
                    None
                })
            })
            .collect();

        // remove potentially identical trees
        new_ids.sort();
        new_ids.dedup();

        let new_tree = new_ids
            .into_iter()
            .filter_map(|tree_id| match Tree::from_backend(be, index, tree_id) {
                Ok(tree) => Some((tree, 0)),
                Err(err) => {
                    warn!(
                        "ignoring error when loading parent tree {tree_id}: {}",
                        err.display_log()
                    );
                    None
                }
            })
            .collect();
        let old_tree = std::mem::replace(&mut self.trees, new_tree);
        self.stack.push(old_tree);
    }

    // TODO: add documentation!
    ///
    /// # Errors
    ///
    /// * If the tree stack is empty.
    fn finish_dir(&mut self) -> Result<(), TreeStackEmptyError> {
        let tree = self.stack.pop().ok_or(TreeStackEmptyError)?;
        self.trees = tree;

        Ok(())
    }

    /// Returns the number of distinct parent trees in use.
    pub(crate) fn distinct_tree_count(&self) -> usize {
        let mut ids = self.tree_ids.clone();
        ids.sort();
        ids.dedup();
        ids.len()
    }

    // TODO: add documentation!
    pub(crate) fn tree_id(&self) -> Option<TreeId> {
        self.tree_ids.first().copied()
    }

    // TODO: add documentation!
    ///
    /// # Type Parameters
    ///
    /// * `BE` - The type of the backend.
    /// * `O` - The type of the tree item.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to read from.
    /// * `item` - The item to process.
    /// * `defer` - Whether files that would need to be read are deferred (new-data limit reached).
    ///
    /// # Errors
    ///
    /// * If the tree stack is empty.
    ///
    /// # Returns
    ///
    /// The item together with its parent result, or `None` if the item is a deferred file
    /// which has no usable version in the parent and is therefore left out.
    pub(crate) fn process<O>(
        &mut self,
        be: &impl DecryptReadBackend,
        index: &impl ReadGlobalIndex,
        item: TreeType<O, OsString>,
        defer: bool,
    ) -> Result<Option<ItemWithParent<O>>, TreeStackEmptyError> {
        let result = match item {
            TreeType::NewTree((path, node, tree)) => {
                let parent_result = self
                    .is_parent(&node, &tree)
                    .map(|node| node.subtree.unwrap());
                self.set_dir(be, index, &tree);
                TreeType::NewTree((path, node, parent_result))
            }
            TreeType::EndTree => {
                self.finish_dir()?;
                TreeType::EndTree
            }
            TreeType::Other((path, mut node, open)) => {
                let parent = self.is_parent(&node, &node.name());
                let mut parent = match parent {
                    ParentResult::Matched(p_node) => {
                        if p_node.content.iter().flatten().all(|id| index.has_data(id)) {
                            node.content.clone_from(&p_node.content);
                            ParentResult::Matched(())
                        } else {
                            // Repairing missing blobs takes precedence over deferring.
                            warn!(
                                "missing blobs in index for unchanged file {}; re-reading file",
                                path.display()
                            );
                            return Ok(Some(TreeType::Other((
                                path,
                                node,
                                (open, ParentResult::NotFound),
                            ))));
                        }
                    }
                    parent_result => parent_result.map(|_| ()),
                };
                if defer && node.is_file() && !matches!(parent, ParentResult::Matched(())) {
                    match self.deferred_node(index, &node.name()) {
                        Some(p_node) => {
                            node = p_node;
                            parent = ParentResult::Deferred;
                        }
                        None => return Ok(None),
                    }
                }
                TreeType::Other((path, node, (open, parent)))
            }
        };
        Ok(Some(result))
    }

    /// Returns the parent version of a file whose changes are deferred.
    ///
    /// # Arguments
    ///
    /// * `index` - The index to check the file contents against.
    /// * `name` - The name of the file.
    ///
    /// # Returns
    ///
    /// The first parent node with the given name which is a file and whose contents are all
    /// present in the index, or `None` if there is no such node.
    ///
    /// # Note
    ///
    /// With several parents, the order of the parent trees is not kept in subdirectories, so
    /// deferring is only supported with a single parent.
    fn deferred_node(&mut self, index: &impl ReadGlobalIndex, name: &OsStr) -> Option<Node> {
        self.p_node(name)
            .find(|p_node| {
                p_node.is_file()
                    && p_node
                        .content
                        .as_ref()
                        .is_some_and(|content| content.iter().all(|id| index.has_data(id)))
            })
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

    use rstest::rstest;

    use super::*;
    use crate::{
        BlobId, Id,
        backend::{
            MockBackend,
            decrypt::DecryptBackend,
            node::{Metadata, NodeType},
        },
        blob::{BlobType, DataId},
        crypto::aespoly1305::Key,
        index::{IndexEntry, ReadIndex},
    };

    /// An index which only knows whether a blob is present.
    #[derive(Clone, Debug)]
    struct PresenceIndex(BTreeSet<BlobId>);

    impl ReadIndex for PresenceIndex {
        fn get_id(&self, _tpe: BlobType, _id: &BlobId) -> Option<IndexEntry> {
            None
        }

        fn total_size(&self, _tpe: BlobType) -> u64 {
            0
        }

        fn has(&self, _tpe: BlobType, id: &BlobId) -> bool {
            self.0.contains(id)
        }
    }

    impl ReadGlobalIndex for PresenceIndex {}

    fn file(name: &str, size: u64, content: &[DataId]) -> Node {
        let meta = Metadata {
            size,
            ..Metadata::default()
        };
        let mut node = Node::new_node(OsStr::new(name), NodeType::File, meta);
        node.content = Some(content.to_vec());
        node
    }

    fn symlink(name: &str, target: &str) -> Node {
        Node::new_node(
            OsStr::new(name),
            NodeType::from_link(std::path::Path::new(target)),
            Metadata::default(),
        )
    }

    fn other(node: Node) -> TreeType<(), OsString> {
        TreeType::Other((PathBuf::from("dir"), node, ()))
    }

    /// Processes `items` in order with one `Parent` and returns the resulting nodes and results.
    fn process_all(defer: bool, items: Vec<Node>) -> Vec<Option<(Node, ParentResult<()>)>> {
        let present = DataId::from(Id::random());
        let missing = DataId::from(Id::random());

        // names must be sorted
        let parent_tree = Tree {
            nodes: vec![
                file("changed", 1, &[present]),
                file("changed_missing_blob", 1, &[missing]),
                symlink("link", "old-target"),
                file("matched", 2, &[present]),
                file("matched_missing_blob", 3, &[missing]),
                Node::new_node(OsStr::new("was_dir"), NodeType::Dir, Metadata::default()),
            ],
        };
        process_with_parent(parent_tree, &[present], defer, items)
    }

    /// Processes `items` in order with a `Parent` using `parent_tree` and an index containing
    /// `present`.
    fn process_with_parent(
        parent_tree: Tree,
        present: &[DataId],
        defer: bool,
        items: Vec<Node>,
    ) -> Vec<Option<(Node, ParentResult<()>)>> {
        let index = PresenceIndex(present.iter().map(|id| BlobId::from(**id)).collect());
        let be = DecryptBackend::new(Arc::new(MockBackend::new()), Key::new());
        let mut parent = Parent {
            tree_ids: Vec::new(),
            trees: vec![(parent_tree, 0)],
            stack: Vec::new(),
            ignore_ctime: false,
            ignore_inode: false,
        };

        items
            .into_iter()
            .map(|node| {
                parent
                    .process(&be, &index, other(node), defer)
                    .unwrap()
                    .map(|item| match item {
                        TreeType::Other((_, node, ((), result))) => (node, result),
                        _ => panic!("expected a file item"),
                    })
            })
            .collect()
    }

    fn source_items() -> Vec<Node> {
        let new_content = DataId::from(Id::random());
        vec![
            file("changed", 10, &[new_content]),
            file("changed_missing_blob", 10, &[new_content]),
            symlink("link", "new-target"),
            file("matched", 2, &[]),
            file("matched_missing_blob", 3, &[]),
            file("new", 10, &[new_content]),
            file("was_dir", 10, &[new_content]),
        ]
    }

    #[test]
    fn process_without_defer_keeps_current_behavior() {
        let results = process_all(false, source_items());
        let results: Vec<_> = results
            .into_iter()
            .map(|r| r.expect("nothing is left out without defer"))
            .collect();

        assert!(matches!(results[0].1, ParentResult::NotMatched));
        assert_eq!(results[0].0.meta.size, 10);
        assert!(matches!(results[1].1, ParentResult::NotMatched));
        assert!(matches!(results[2].1, ParentResult::NotMatched));
        assert!(matches!(results[3].1, ParentResult::Matched(())));
        assert!(matches!(results[4].1, ParentResult::NotFound));
        assert!(matches!(results[5].1, ParentResult::NotFound));
        assert!(matches!(results[6].1, ParentResult::NotMatched));
    }

    #[test]
    fn process_with_defer_handles_files() {
        let results = process_all(true, source_items());

        // changed, old content present: the whole parent node is reused
        let (node, result) = results[0].as_ref().expect("changed file is kept");
        assert!(matches!(result, ParentResult::Deferred));
        assert_eq!(node.name(), OsStr::new("changed"));
        assert_eq!(node.meta.size, 1);
        assert_eq!(node.content.as_ref().map(Vec::len), Some(1));

        // changed, but old content not in index: left out
        assert!(results[1].is_none());

        // non-file nodes are processed as usual
        let (node, result) = results[2].as_ref().expect("symlink is kept");
        assert!(matches!(result, ParentResult::NotMatched));
        assert_eq!(
            node.node_type,
            NodeType::from_link(std::path::Path::new("new-target"))
        );

        // matched: unchanged behavior, content from parent
        let (node, result) = results[3].as_ref().expect("matched file is kept");
        assert!(matches!(result, ParentResult::Matched(())));
        assert_eq!(node.content.as_ref().map(Vec::len), Some(1));

        // unchanged, but old content not in index: re-read as without defer
        let (node, result) = results[4].as_ref().expect("file is re-read");
        assert!(matches!(result, ParentResult::NotFound));
        assert_eq!(node.meta.size, 3);

        // new file: left out
        assert!(results[5].is_none());

        // parent node is not a file: left out
        assert!(results[6].is_none());
    }

    #[test]
    fn process_with_defer_keeps_parent_cursor() {
        // Lookups for deferred files (found or not) must neither skip nor reuse parent nodes,
        // so the following items are still matched against the right parent node.
        let present = DataId::from(Id::random());
        let parent_tree = Tree {
            nodes: vec![
                file("a", 1, &[present]),
                file("c", 1, &[present]),
                file("e", 1, &[present]),
                file("g", 1, &[present]),
            ],
        };
        let new_content = DataId::from(Id::random());
        let items = vec![
            file("a", 10, &[new_content]), // changed -> parent version
            file("b", 10, &[new_content]), // new -> left out; lookup stops at "c"
            file("c", 1, &[]),             // unchanged -> matched
            file("d", 10, &[new_content]), // new -> left out; lookup stops at "e"
            file("e", 10, &[new_content]), // changed -> parent version
            file("f", 10, &[new_content]), // new -> left out
            file("g", 1, &[]),             // unchanged -> matched
            file("h", 10, &[new_content]), // new, after all parent nodes -> left out
        ];
        let results: Vec<_> = process_with_parent(parent_tree, &[present], true, items)
            .into_iter()
            .map(|r| r.map(|(node, result)| (node.name().to_string_lossy().to_string(), result)))
            .collect();

        let expect_deferred = |i: usize, name: &str| {
            let (n, r) = results[i].as_ref().expect("item is kept");
            assert_eq!(n, name);
            assert!(matches!(r, ParentResult::Deferred), "{name}: {r:?}");
        };
        let expect_matched = |i: usize, name: &str| {
            let (n, r) = results[i].as_ref().expect("item is kept");
            assert_eq!(n, name);
            assert!(matches!(r, ParentResult::Matched(())), "{name}: {r:?}");
        };
        expect_deferred(0, "a");
        assert!(results[1].is_none());
        expect_matched(2, "c");
        assert!(results[3].is_none());
        expect_deferred(4, "e");
        assert!(results[5].is_none());
        expect_matched(6, "g");
        assert!(results[7].is_none());
    }

    fn file_with_inode(inode: u64) -> Node {
        let meta = Metadata {
            inode,
            ..Metadata::default()
        };
        Node::new_node(OsStr::new("file"), NodeType::File, meta)
    }

    #[rstest]
    #[case::compared(false, false)]
    #[case::ignored(true, true)]
    fn is_parent_compares_inodes_unless_ignored(
        #[case] ignore_inode: bool,
        #[case] expected_match: bool,
    ) {
        let parent_tree = Tree {
            nodes: vec![file_with_inode(1)],
        };
        let mut parent = Parent {
            tree_ids: Vec::new(),
            trees: vec![(parent_tree, 0)],
            stack: Vec::new(),
            ignore_ctime: false,
            ignore_inode,
        };

        let result = parent.is_parent(&file_with_inode(2), OsStr::new("file"));

        assert_eq!(matches!(result, ParentResult::Matched(_)), expected_match);
    }
}
