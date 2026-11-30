/// In-memory backend to be used for testing
pub mod in_memory_backend {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::RwLock,
    };

    use bytes::{Bytes, BytesMut};
    use enum_map::EnumMap;

    use rustic_core::{
        BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult, WriteBackend,
    };

    type IdSets = RwLock<EnumMap<FileType, BTreeSet<Id>>>;

    fn new_id_sets() -> IdSets {
        RwLock::new(EnumMap::from_fn(|_| BTreeSet::new()))
    }

    fn clone_id_sets(sets: &IdSets) -> IdSets {
        let inner = sets.read().unwrap();
        RwLock::new(EnumMap::from_fn(|tpe| inner[tpe].clone()))
    }

    #[derive(Debug)]
    /// In-Memory backend to be used for testing
    pub struct InMemoryBackend {
        map: RwLock<EnumMap<FileType, BTreeMap<Id, Bytes>>>,
        is_cold: bool,
        /// whether `warm_up` makes files readable immediately
        auto_warm_up: bool,
        warm: IdSets,
        /// all ids `warm_up` was called for
        warm_up_requests: IdSets,
        /// all ids `read_full` or `read_partial` was called for
        reads: IdSets,
        /// ids for which reading fails
        fail_reads: IdSets,
        /// if set, listing only returns the first n files of the given type
        list_limit: RwLock<EnumMap<FileType, Option<usize>>>,
        /// if set, only the given number of further writes of the given type succeed
        writes_left: RwLock<EnumMap<FileType, Option<usize>>>,
        /// if set, only the given number of further removals of the given type succeed
        removes_left: RwLock<EnumMap<FileType, Option<usize>>>,
    }

    impl Clone for InMemoryBackend {
        fn clone(&self) -> Self {
            let inner_map = self.map.read().unwrap();
            Self {
                map: RwLock::new(EnumMap::from_fn(|tpe| inner_map[tpe].clone())),
                is_cold: self.is_cold,
                auto_warm_up: self.auto_warm_up,
                warm: clone_id_sets(&self.warm),
                warm_up_requests: clone_id_sets(&self.warm_up_requests),
                reads: clone_id_sets(&self.reads),
                fail_reads: clone_id_sets(&self.fail_reads),
                list_limit: RwLock::new(*self.list_limit.read().unwrap()),
                writes_left: RwLock::new(*self.writes_left.read().unwrap()),
                removes_left: RwLock::new(*self.removes_left.read().unwrap()),
            }
        }
    }

    // All methods only panic if a lock is poisoned.
    #[allow(clippy::missing_panics_doc)]
    impl InMemoryBackend {
        fn with_cold(is_cold: bool, auto_warm_up: bool) -> Self {
            Self {
                map: RwLock::new(EnumMap::from_fn(|_| BTreeMap::new())),
                is_cold,
                auto_warm_up,
                warm: new_id_sets(),
                warm_up_requests: new_id_sets(),
                reads: new_id_sets(),
                fail_reads: new_id_sets(),
                list_limit: RwLock::new(EnumMap::from_fn(|_| None)),
                writes_left: RwLock::new(EnumMap::from_fn(|_| None)),
                removes_left: RwLock::new(EnumMap::from_fn(|_| None)),
            }
        }

        /// Create a new (empty) `InMemoryBackend`
        #[must_use]
        pub fn new() -> Self {
            Self::with_cold(false, false)
        }

        /// Create a new (empty) cold `InMemoryBackend`
        ///
        /// Files can only be read after they have been warmed up; warming up makes them
        /// readable immediately.
        #[must_use]
        pub fn new_cold() -> Self {
            Self::with_cold(true, true)
        }

        /// Create a new (empty) archive `InMemoryBackend`
        ///
        /// This simulates an archive storage class like S3 Glacier Deep Archive: Files can only
        /// be read after they have been warmed up, but warming up only records the request and
        /// does not make files readable. Use [`Self::set_warm`] to simulate a finished restore.
        #[must_use]
        pub fn new_archive() -> Self {
            Self::with_cold(true, false)
        }

        /// Mark the given file as warm, i.e. readable
        pub fn set_warm(&self, tpe: FileType, id: &Id) {
            _ = self.warm.write().unwrap()[tpe].insert(*id);
        }

        /// Mark all files of the given type as warm, i.e. readable
        pub fn set_all_warm(&self, tpe: FileType) {
            let ids: Vec<_> = self.map.read().unwrap()[tpe].keys().copied().collect();
            self.warm.write().unwrap()[tpe].extend(ids);
        }

        /// Get all ids of the given type `warm_up` was called for
        #[must_use]
        pub fn warm_up_requests(&self, tpe: FileType) -> BTreeSet<Id> {
            self.warm_up_requests.read().unwrap()[tpe].clone()
        }

        /// Get all ids of the given type which were tried to read
        #[must_use]
        pub fn reads(&self, tpe: FileType) -> BTreeSet<Id> {
            self.reads.read().unwrap()[tpe].clone()
        }

        /// Clear the recorded `warm_up` requests and reads
        pub fn clear_requests(&self) {
            *self.warm_up_requests.write().unwrap() = EnumMap::from_fn(|_| BTreeSet::new());
            *self.reads.write().unwrap() = EnumMap::from_fn(|_| BTreeSet::new());
        }

        /// Let all reads of the given file fail
        pub fn fail_reads_of(&self, tpe: FileType, id: &Id) {
            _ = self.fail_reads.write().unwrap()[tpe].insert(*id);
        }

        /// Truncate listing files of the given type to the first `limit` files (or don't truncate if `None`)
        pub fn truncate_list(&self, tpe: FileType, limit: Option<usize>) {
            self.list_limit.write().unwrap()[tpe] = limit;
        }

        /// Let writes of the given type fail after `count` further successful writes (or never fail if `None`)
        pub fn fail_writes_after(&self, tpe: FileType, count: Option<usize>) {
            self.writes_left.write().unwrap()[tpe] = count;
        }

        /// Let removals of the given type fail after `count` further successful removals (or never fail if `None`)
        pub fn fail_removes_after(&self, tpe: FileType, count: Option<usize>) {
            self.removes_left.write().unwrap()[tpe] = count;
        }

        /// Returns an error if the counter is exhausted, otherwise decrements it
        fn take(
            counter: &RwLock<EnumMap<FileType, Option<usize>>>,
            tpe: FileType,
            id: &Id,
        ) -> RusticResult<()> {
            let mut counter = counter.write().unwrap();
            match counter[tpe].as_mut() {
                None => Ok(()),
                Some(0) => Err(RusticError::new(
                    ErrorKind::Backend,
                    "tpe {tpe} id `{id}`: injected write/remove error",
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string())),
                Some(n) => {
                    *n -= 1;
                    Ok(())
                }
            }
        }

        fn check_read(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
            _ = self.reads.write().unwrap()[tpe].insert(*id);
            if self.fail_reads.read().unwrap()[tpe].contains(id) {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "tpe {tpe} id `{id}`: injected read error",
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string()));
            }
            if self.is_cold && !self.warm.read().unwrap()[tpe].contains(id) {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "tpe {tpe} id `{id}` is not warmed-up",
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string()));
            }
            Ok(())
        }

        fn get(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
            self.map.read().unwrap()[tpe]
                .get(id)
                .cloned()
                .ok_or_else(|| {
                    RusticError::new(
                        ErrorKind::Backend,
                        "Element tpe: {tpe}, id: {id} does not exist in backend",
                    )
                    .attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string())
                })
        }
    }

    impl Default for InMemoryBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ReadBackend for InMemoryBackend {
        fn location(&self) -> String {
            "test".to_string()
        }

        fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            let limit = self.list_limit.read().unwrap()[tpe].unwrap_or(usize::MAX);
            Ok(self.map.read().unwrap()[tpe]
                .iter()
                .take(limit)
                .map(|(id, byte)| {
                    (
                        *id,
                        u32::try_from(byte.len()).expect("byte length is too large"),
                    )
                })
                .collect())
        }

        fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
            self.check_read(tpe, id)?;
            self.get(tpe, id)
        }

        fn read_partial(
            &self,
            tpe: FileType,
            id: &Id,
            _cacheable: bool,
            offset: u32,
            length: u32,
        ) -> RusticResult<Bytes> {
            self.check_read(tpe, id)?;
            let data = self.get(tpe, id)?;
            let range = offset as usize..offset as usize + length as usize;
            if range.end > data.len() {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "tpe {tpe} id `{id}`: range {offset}+{length} exceeds file size {size}",
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_string())
                .attach_context("offset", offset.to_string())
                .attach_context("length", length.to_string())
                .attach_context("size", data.len().to_string()));
            }
            Ok(data.slice(range))
        }

        fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
            // For in-memory backend, return a simple identifier
            // Since this is a testing backend, we can return a formatted path
            let hex_id = id.to_hex();
            match tpe {
                FileType::Config => "config".to_string(),
                FileType::Pack => format!("data/{}/{}", &hex_id[0..2], hex_id.as_str()),
                _ => format!("{}/{}", tpe.dirname(), hex_id.as_str()),
            }
        }

        fn needs_warm_up(&self) -> bool {
            self.is_cold
        }

        fn warm_up(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
            _ = self.warm_up_requests.write().unwrap()[tpe].insert(*id);
            if self.is_cold && self.auto_warm_up {
                _ = self.warm.write().unwrap()[tpe].insert(*id);
            }
            Ok(())
        }
    }

    impl WriteBackend for InMemoryBackend {
        fn create(&self) -> RusticResult<()> {
            Ok(())
        }

        fn write_bytes(
            &self,
            tpe: FileType,
            id: &Id,
            _cacheable: bool,
            content: BytesList,
        ) -> RusticResult<()> {
            Self::take(&self.writes_left, tpe, id)?;
            let mut bytes = BytesMut::new();
            for input in content.slice() {
                bytes.extend_from_slice(input);
            }
            let bytes = bytes.freeze();
            if self.map.write().unwrap()[tpe].insert(*id, bytes).is_some() {
                return Err(
                    RusticError::new(ErrorKind::Backend, "ID `{id}` already exists.")
                        .attach_context("id", id.to_string()),
                );
            }

            Ok(())
        }

        fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
            Self::take(&self.removes_left, tpe, id)?;
            if self.map.write().unwrap()[tpe].remove(id).is_none() {
                return Err(
                    RusticError::new(ErrorKind::Backend, "ID `{id}` does not exist.")
                        .attach_context("id", id.to_string()),
                );
            }
            Ok(())
        }
    }
}
