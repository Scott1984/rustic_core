use std::num::NonZeroU32;

use binrw::{BinRead, BinWrite, io::Cursor};
use log::trace;

use crate::{
    backend::{FileType, decrypt::DecryptReadBackend},
    blob::{BlobLocation, BlobType},
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    impl_repoid,
    repofile::indexfile::{IndexBlob, IndexPack},
};

/// [`PackFileErrorKind`] describes the errors that can be returned for `PackFile`s
#[derive(thiserror::Error, Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum PackFileErrorKind {
    /// Failed reading binary representation of the pack header: `{0:?}`
    ReadingBinaryRepresentationFailed(binrw::Error),
    /// Failed writing binary representation of the pack header: `{0:?}`
    WritingBinaryRepresentationFailed(binrw::Error),
}

pub(crate) type PackFileResult<T> = Result<T, PackFileErrorKind>;

/// Error when reading a [`PackHeader`] from a pack file, see [`PackHeader::read_from_file`]
#[derive(Debug)]
pub(crate) enum PackHeaderReadError {
    /// The pack file could not be read from the backend, e.g. because it is not warmed up, access
    /// is denied or there was a network error. The pack file itself may be fine.
    Unreadable(Box<RusticError>),
    /// The pack file was read, but it does not contain a valid pack header, e.g. because it is
    /// truncated or its contents are corrupted.
    Invalid(Box<RusticError>),
}

impl PackHeaderReadError {
    /// Returns the underlying error
    pub(crate) fn into_inner(self) -> Box<RusticError> {
        match self {
            Self::Unreadable(err) | Self::Invalid(err) => err,
        }
    }
}

impl_repoid!(PackId, FileType::Pack);

pub(super) mod constants {
    // 32 equals the size of the crypto overhead
    // TODO: use from crypto mod
    /// The overhead of compression and encryption
    pub(super) const COMP_OVERHEAD: u32 = 32;
    /// The length of the length field within the pack header
    pub(super) const LENGTH_LEN: u32 = 4;
}

/// The length field within the pack header (which is the total length of the pack header)
#[derive(BinWrite, BinRead, Debug, Clone, Copy)]
#[brw(little)]
pub struct PackHeaderLength(pub u32);

impl PackHeaderLength {
    /// Create a new [`PackHeaderLength`] from a [`u32`]
    ///
    /// # Arguments
    ///
    /// * `len` - The length of the pack header
    #[must_use]
    pub(crate) const fn from_u32(len: u32) -> Self {
        Self(len)
    }

    /// Convert this pack header length into a [`u32`]
    #[must_use]
    pub(crate) const fn to_u32(self) -> u32 {
        self.0
    }

    /// Read pack header length from binary representation
    ///
    /// # Arguments
    ///
    /// * `data` - The binary representation of the pack header length
    ///
    /// # Errors
    ///
    /// * If reading the binary representation failed
    pub(crate) fn from_binary(data: &[u8]) -> PackFileResult<Self> {
        let mut reader = Cursor::new(data);
        Self::read(&mut reader).map_err(PackFileErrorKind::ReadingBinaryRepresentationFailed)
    }

    /// Generate the binary representation of the pack header length
    ///
    /// # Errors
    ///
    /// * If writing the binary representation failed
    pub(crate) fn to_binary(self) -> PackFileResult<Vec<u8>> {
        let mut writer = Cursor::new(Vec::with_capacity(4));
        self.write(&mut writer)
            .map_err(PackFileErrorKind::WritingBinaryRepresentationFailed)?;
        Ok(writer.into_inner())
    }
}

/// An entry in the pack header
#[derive(BinRead, BinWrite, Debug, Clone, Copy)]
#[brw(little)]
pub enum HeaderEntry {
    /// Entry for an uncompressed data blob
    #[brw(magic(0u8))]
    Data {
        /// Lengths within a packfile
        len: u32,
        /// Id of data blob
        id: Id,
    },

    /// Entry for an uncompressed tree blob
    #[brw(magic(1u8))]
    Tree {
        /// Lengths within a packfile
        len: u32,
        /// Id of tree blob
        id: Id,
    },

    /// Entry for a compressed data blob
    #[brw(magic(2u8))]
    CompData {
        /// Lengths within a packfile
        len: u32,
        /// Raw blob length without compression/encryption
        len_data: u32,
        /// Id of compressed data blob
        id: Id,
    },

    /// Entry for a compressed tree blob
    #[brw(magic(3u8))]
    CompTree {
        /// Lengths within a packfile
        len: u32,
        /// Raw blob length without compression/encryption
        len_data: u32,
        /// Id of compressed tree blob
        id: Id,
    },
}

impl HeaderEntry {
    /// The length of an uncompressed header entry
    const ENTRY_LEN: u32 = 37;

    /// The length of a compressed header entry
    pub(crate) const ENTRY_LEN_COMPRESSED: u32 = 41;

    /// Read a [`HeaderEntry`] from an [`IndexBlob`]
    ///
    /// # Arguments
    ///
    /// * `blob` - The [`IndexBlob`] to read from
    fn from_blob(blob: &IndexBlob) -> Self {
        let len = blob.location.length;
        let id = *blob.id;
        match (blob.location.uncompressed_length, blob.tpe) {
            (None, BlobType::Data) => Self::Data { len, id },
            (None, BlobType::Tree) => Self::Tree { len, id },
            (Some(len_data), BlobType::Data) => Self::CompData {
                len,
                len_data: len_data.get(),
                id,
            },
            (Some(len_data), BlobType::Tree) => Self::CompTree {
                len,
                len_data: len_data.get(),
                id,
            },
        }
    }

    /// The length of this header entry
    const fn length(&self) -> u32 {
        match &self {
            Self::Data { .. } | Self::Tree { .. } => Self::ENTRY_LEN,
            Self::CompData { .. } | Self::CompTree { .. } => Self::ENTRY_LEN_COMPRESSED,
        }
    }

    /// Convert this header entry into a [`BlobLocation`]
    ///
    /// # Arguments
    ///
    /// * `offset` - The offset of the blob
    fn into_location(self, offset: u32) -> BlobLocation {
        match self {
            Self::Data { len, .. } | Self::Tree { len, .. } => BlobLocation {
                offset,
                length: len,
                uncompressed_length: None,
            },
            Self::CompData { len, len_data, .. } | Self::CompTree { len, len_data, .. } => {
                BlobLocation {
                    offset,
                    length: len,
                    uncompressed_length: NonZeroU32::new(len_data),
                }
            }
        }
    }

    /// Convert this header entry into a [`IndexBlob`]
    ///
    /// # Arguments
    ///
    /// * `offset` - The offset of the blob
    fn into_blob(self, offset: u32) -> IndexBlob {
        match self {
            Self::Tree { id, .. } | Self::CompTree { id, .. } => IndexBlob {
                id: id.into(),
                tpe: BlobType::Tree,
                location: self.into_location(offset),
            },
            Self::Data { id, .. } | Self::CompData { id, .. } => IndexBlob {
                id: id.into(),
                tpe: BlobType::Data,
                location: self.into_location(offset),
            },
        }
    }
}

/// Header of the pack file
#[derive(Debug, Clone)]
pub struct PackHeader(pub Vec<IndexBlob>);

impl PackHeader {
    /// Create a new [`PackHeader`] from a [`IndexPack`]
    ///
    /// # Arguments
    ///
    /// * `pack` - The binary representation of the pack header
    ///
    /// # Errors
    ///
    /// * If reading the binary representation failed
    pub(crate) fn from_binary(pack: &[u8]) -> PackFileResult<Self> {
        let mut reader = Cursor::new(pack);
        let mut offset = 0;
        let mut blobs = Vec::new();
        loop {
            let blob = match HeaderEntry::read(&mut reader) {
                Ok(entry) => entry.into_blob(offset),
                Err(err) if err.is_eof() => break,
                Err(err) => return Err(PackFileErrorKind::ReadingBinaryRepresentationFailed(err)),
            };
            offset += blob.location.length;
            blobs.push(blob);
        }
        Ok(Self(blobs))
    }

    /// Read the pack header directly from a packfile using the backend
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to use
    /// * `id` - The id of the packfile
    /// * `size_hint` - The size hint for the pack header
    /// * `pack_size` - The size of the packfile
    /// * `cacheable` - Whether the pack is cacheable, i.e. read from the hot part of a hot/cold repository
    ///
    /// # Errors
    ///
    /// * If the pack file could not be read from the backend
    /// * If reading the binary representation failed
    /// * If the header length is too large
    /// * If the header length does not match the header contents
    /// * If the pack size computed from the header does not match the real pack file size
    pub(crate) fn from_file(
        be: &impl DecryptReadBackend,
        id: PackId,
        size_hint: Option<u32>,
        pack_size: u32,
        cacheable: bool,
    ) -> RusticResult<Self> {
        Self::read_from_file(be, id, size_hint, pack_size, cacheable)
            .map_err(PackHeaderReadError::into_inner)
    }

    /// Read the pack header directly from a packfile using the backend and classify errors
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to use
    /// * `id` - The id of the packfile
    /// * `size_hint` - The size hint for the pack header
    /// * `pack_size` - The size of the packfile
    /// * `cacheable` - Whether the pack is cacheable, i.e. read from the hot part of a hot/cold repository
    ///
    /// # Errors
    ///
    /// * [`PackHeaderReadError::Unreadable`] if the pack file could not be read from the backend
    /// * [`PackHeaderReadError::Invalid`] if the pack file was read, but does not contain a valid
    ///   pack header, e.g. it is truncated or its contents are corrupted
    pub(crate) fn read_from_file(
        be: &impl DecryptReadBackend,
        id: PackId,
        size_hint: Option<u32>,
        pack_size: u32,
        cacheable: bool,
    ) -> Result<Self, PackHeaderReadError> {
        use PackHeaderReadError::{Invalid, Unreadable};

        let read = |offset: u32, length: u32| {
            let data = be
                .read_partial(FileType::Pack, &id, cacheable, offset, length)
                .map_err(Unreadable)?;
            if data.len() != length as usize {
                // the backend returned less (or more) data than requested; this is not a
                // problem of the pack file.
                return Err(Unreadable(
                    RusticError::new(
                        ErrorKind::Backend,
                        "Reading `{length}` bytes at offset `{offset}` of pack `{id}` returned `{returned}` bytes.",
                    )
                    .attach_context("id", id.to_string())
                    .attach_context("offset", offset.to_string())
                    .attach_context("length", length.to_string())
                    .attach_context("returned", data.len().to_string()),
                ));
            }
            Ok(data)
        };

        let too_small = || {
            Invalid(
                RusticError::new(
                    ErrorKind::Internal,
                    "Pack `{id}` with size `{pack_size}` is too small to contain its header. Is the pack file truncated?",
                )
                .attach_context("id", id.to_string())
                .attach_context("pack_size", pack_size.to_string()),
            )
        };

        // guess the header size from size_hint and pack_size
        // If the guess is too small, we have to re-read. If the guess is too large, we have to have read too much
        // but this should normally not matter too much. So we try to overguess here...
        let size_guess = size_hint.unwrap_or(0);

        // read (guessed) header + length field
        let read_size = size_guess
            .checked_add(constants::LENGTH_LEN)
            .ok_or_else(too_small)?;
        let offset = pack_size.checked_sub(read_size).ok_or_else(too_small)?;
        let mut data = read(offset, read_size)?;

        // get header length from the file
        let size_real = PackHeaderLength::from_binary(&data.split_off(size_guess as usize))
            .map_err(|err| {
                Invalid(RusticError::with_source(
                    ErrorKind::Internal,
                    "Reading pack header length failed",
                    err,
                ))
            })?
            .to_u32();
        trace!("header size: {size_real}");

        let Some(offset) = size_real
            .checked_add(constants::LENGTH_LEN)
            .and_then(|len| pack_size.checked_sub(len))
        else {
            return Err(Invalid(
                RusticError::new(
                    ErrorKind::Internal,
                    "Read header length `{size_real}` + `{length}` is larger than `{pack_size}`!",
                )
                .attach_context("size_real", size_real.to_string())
                .attach_context("pack_size", pack_size.to_string())
                .attach_context("length", constants::LENGTH_LEN.to_string()),
            ));
        };

        // now read the header
        let data = if size_real <= size_guess {
            // header was already read
            data.split_off((size_guess - size_real) as usize)
        } else {
            // size_guess was too small; we have to read again
            read(offset, size_real)?
        };

        let header = Self::from_binary(&be.decrypt(&data).map_err(Invalid)?).map_err(|err| {
            Invalid(RusticError::with_source(
                ErrorKind::Internal,
                "Reading pack header failed.",
                err,
            ))
        })?;

        if header.size() != size_real {
            return Err(Invalid(
                RusticError::new(
                    ErrorKind::Internal,
                    "Read header length doesn't match header contents!",
                )
                .attach_context("size_real", size_real.to_string())
                .attach_context("size_computed", header.size().to_string()),
            ));
        }

        if header.pack_size() != pack_size {
            return Err(Invalid(
                RusticError::new(
                    ErrorKind::Internal,
                    "pack size `{size_computed}` computed from header doesn't match real pack file size `{size_real}`!",
                )
                .attach_context("size_real", pack_size.to_string())
                .attach_context("size_computed", header.pack_size().to_string()),
            ));
        }

        Ok(header)
    }

    /// Convert this [`PackHeader`] into a [`Vec`] of [`IndexBlob`]s
    // Clippy lint: Destructor for [`PackHeader`] cannot be evaluated at compile time
    #[allow(clippy::missing_const_for_fn)]
    #[must_use]
    pub(crate) fn into_blobs(self) -> Vec<IndexBlob> {
        self.0
    }

    /// Calculate the pack header size from the contained blobs
    fn size(&self) -> u32 {
        PackHeaderRef(&self.0).size()
    }

    /// Calculate the pack size from the contained blobs
    fn pack_size(&self) -> u32 {
        PackHeaderRef(&self.0).pack_size()
    }
}

/// As [`PackHeader`], but utilizing a reference instead
#[derive(Debug, Clone)]
pub struct PackHeaderRef<'a>(pub &'a [IndexBlob]);

impl<'a> PackHeaderRef<'a> {
    /// Create a new [`PackHeaderRef`] from a [`IndexPack`]
    ///
    /// # Arguments
    ///
    /// * `pack` - The [`IndexPack`] to create the [`PackHeaderRef`] from
    #[must_use]
    pub(crate) fn from_index_pack(pack: &'a IndexPack) -> Self {
        Self(&pack.blobs)
    }

    /// Calculate the pack header size from the contained blobs
    #[must_use]
    pub(crate) fn size(&self) -> u32 {
        self.0.iter().fold(constants::COMP_OVERHEAD, |acc, blob| {
            acc + HeaderEntry::from_blob(blob).length()
        })
    }

    /// Calculate the pack size from the contained blobs
    #[must_use]
    pub(crate) fn pack_size(&self) -> u32 {
        self.0.iter().fold(
            constants::COMP_OVERHEAD + constants::LENGTH_LEN,
            |acc, blob| acc + blob.location.length + HeaderEntry::from_blob(blob).length(),
        )
    }

    /// Generate the binary representation of the pack header
    ///
    /// # Errors
    ///
    /// * If writing the binary representation failed
    pub(crate) fn to_binary(&self) -> PackFileResult<Vec<u8>> {
        let mut writer = Cursor::new(Vec::with_capacity(self.size() as usize));
        // collect header entries
        for blob in self.0 {
            HeaderEntry::from_blob(blob)
                .write(&mut writer)
                .map_err(PackFileErrorKind::WritingBinaryRepresentationFailed)?;
        }
        Ok(writer.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::{
        backend::{MockBackend, decrypt::DecryptBackend},
        crypto::aespoly1305::Key,
    };

    fn read_header(be: MockBackend, size_hint: Option<u32>, pack_size: u32) -> PackHeaderReadError {
        let be = DecryptBackend::new(Arc::new(be), Key::new());
        PackHeader::read_from_file(&be, PackId::default(), size_hint, pack_size, false)
            .expect_err("reading the header should fail")
    }

    #[test]
    fn truncated_pack_is_invalid_and_not_read() {
        // no expectations: any read would panic
        let be = MockBackend::new();
        assert!(matches!(
            read_header(be, Some(100), 50),
            PackHeaderReadError::Invalid(_)
        ));
        let be = MockBackend::new();
        assert!(matches!(
            read_header(be, None, 3),
            PackHeaderReadError::Invalid(_)
        ));
    }

    #[test]
    fn backend_error_is_unreadable() {
        let mut be = MockBackend::new();
        _ = be
            .expect_read_partial()
            .returning(|_, _, _, _, _| Err(RusticError::new(ErrorKind::Backend, "not warm")));
        assert!(matches!(
            read_header(be, Some(10), 100),
            PackHeaderReadError::Unreadable(_)
        ));
    }

    #[test]
    fn short_read_is_unreadable() {
        let mut be = MockBackend::new();
        _ = be
            .expect_read_partial()
            .returning(|_, _, _, _, _| Ok(Bytes::from_static(&[0; 3])));
        assert!(matches!(
            read_header(be, Some(10), 100),
            PackHeaderReadError::Unreadable(_)
        ));
    }

    #[test]
    fn too_large_header_length_is_invalid() {
        let mut be = MockBackend::new();
        _ = be
            .expect_read_partial()
            .returning(|_, _, _, _, _| Ok(Bytes::from_static(&[0xff; 4])));
        assert!(matches!(
            read_header(be, None, 100),
            PackHeaderReadError::Invalid(_)
        ));
    }

    #[test]
    fn undecryptable_header_is_invalid() {
        let mut be = MockBackend::new();
        // header length 40, followed by garbage
        _ = be.expect_read_partial().returning(|_, _, _, _, length| {
            let mut data = vec![0x42; length as usize - 4];
            data.extend_from_slice(&40_u32.to_le_bytes());
            Ok(data.into())
        });
        assert!(matches!(
            read_header(be, Some(40), 100),
            PackHeaderReadError::Invalid(_)
        ));
    }
}
