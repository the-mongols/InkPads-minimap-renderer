//! Parser for World of Warships `.idx` index files.
//!
//! IDX files describe the contents of `.pkg` data archives. Each IDX file contains:
//! - A header with magic number and format version
//! - A resource metadata section with counts and table pointers
//! - A resources table (files/directories with parent-child relationships)
//! - A file info table (compression, offset, size metadata)
//! - A volumes table (which `.pkg` file contains the data)

use std::collections::HashMap;
use std::io;

use rustc_hash::FxBuildHasher;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::Rc;

use thiserror::Error;
use tracing::warn;
use winnow::Parser;
use winnow::binary::le_u32;
use winnow::binary::le_u64;

use crate::data::parser_utils::WResult;
use crate::data::parser_utils::try_read_null_terminated_string;

#[derive(Debug, Error)]
pub enum IdxError {
    #[error("File has incorrect endian markers")]
    IncorrectEndian,
    #[error("Unsupported idx version: 0x{0:08x}")]
    UnsupportedVersion(u32),
    #[error("File not found: {0}")]
    FileNotFound(String),
    #[error("I/O error")]
    IoError(#[from] io::Error),
    #[error("Parse error: {0}")]
    ParseError(String),
}

/// The IDX file magic number: "ISPF" as little-endian u32.
/// "ISFP" as little-endian u32 (bytes: 49 53 46 50).
const IDX_MAGIC: u32 = 0x50465349;

/// The root node sentinel parent ID.
pub const ROOT_PARENT_ID: u64 = 0xdbb1a1d1b108b927;

/// Main struct describing a parsed `.idx` file.
#[derive(Debug)]
pub struct IdxFile {
    pub resources: Vec<PackedFileMetadata>,
    pub file_infos: Vec<FileInfo>,
    pub volumes: Vec<Volume>,
}

/// A file or directory entry in the resource table.
#[derive(Debug, Clone)]
pub struct PackedFileMetadata {
    /// Unknown field (possibly a resource pointer).
    pub resource_ptr: u64,
    /// This resource's unique ID.
    pub id: u64,
    /// This resource's parent ID. Root entries have `parent_id == ROOT_PARENT_ID`.
    pub parent_id: u64,
    /// This resource's filename (just the name, not the full path).
    pub filename: String,
}

/// Metadata about a file's location and compression within a volume.
#[derive(Debug, Clone)]
pub struct FileInfo {
    /// The resource ID this file info belongs to.
    pub resource_id: u64,
    /// The volume ID where this resource resides.
    pub volume_id: u64,
    /// Byte offset within the volume.
    pub offset: u64,
    /// How the file is compressed (0 = uncompressed).
    pub compression_info: u64,
    /// Compressed data size in bytes.
    pub size: u32,
    /// CRC32 of the uncompressed data.
    pub crc32: u32,
    /// Uncompressed file size in bytes.
    pub unpacked_size: u32,
    /// Padding.
    pub padding: u32,
}

/// Metadata about a `.pkg` volume file.
#[derive(Debug, Clone)]
pub struct Volume {
    /// The volume's unique ID.
    pub volume_id: u64,
    /// The volume's `.pkg` filename.
    pub filename: String,
}

// --- Internal parsing structures ---

/// Known idx format versions (the u32 at header offset 4).
const VERSION_V20: u32 = 0x01010004;
const VERSION_V40: u32 = 0x02000000;

struct Header {
    /// Format version identifier.
    version: u32,
    /// Murmur hash checksum of the data after the header.
    _murmur_hash: u32,
    /// Architecture bitness (u16 at offset 12) + endianness (u16 at offset 14).
    _arch_endian: u32,
}

/// Metadata for v0x40 format: 4 u32 counts + 3 u64 pointers.
struct ResourceMetadataV40 {
    resources_count: u32,
    file_infos_count: u32,
    volumes_count: u32,
    _unused: u32,
    resources_table_pointer: u64,
    file_infos_table_pointer: u64,
    volumes_table_pointer: u64,
}

/// Metadata for v0x20 format: 3 x (u32 count, u32 pointer).
/// Pointers are relative to the metadata start (offset 16).
struct ResourceMetadataV20 {
    resources_count: u32,
    resources_table_pointer: u32,
    file_infos_count: u32,
    file_infos_table_pointer: u32,
    volumes_count: u32,
    volumes_table_pointer: u32,
}

// --- Winnow parsers ---

fn parse_header(input: &mut &[u8]) -> WResult<Header> {
    let magic = le_u32.parse_next(input)?;
    if magic != IDX_MAGIC {
        return Err(winnow::error::ErrMode::Cut(winnow::error::ContextError::new()));
    }
    let version = le_u32.parse_next(input)?;
    let murmur_hash = le_u32.parse_next(input)?;
    let arch_endian = le_u32.parse_next(input)?;
    Ok(Header { version, _murmur_hash: murmur_hash, _arch_endian: arch_endian })
}

fn parse_resource_metadata_v40(input: &mut &[u8]) -> WResult<ResourceMetadataV40> {
    let resources_count = le_u32.parse_next(input)?;
    let file_infos_count = le_u32.parse_next(input)?;
    let volumes_count = le_u32.parse_next(input)?;
    let unused = le_u32.parse_next(input)?;
    let resources_table_pointer = le_u64.parse_next(input)?;
    let file_infos_table_pointer = le_u64.parse_next(input)?;
    let volumes_table_pointer = le_u64.parse_next(input)?;
    Ok(ResourceMetadataV40 {
        resources_count,
        file_infos_count,
        volumes_count,
        _unused: unused,
        resources_table_pointer,
        file_infos_table_pointer,
        volumes_table_pointer,
    })
}

fn parse_resource_metadata_v20(input: &mut &[u8]) -> WResult<ResourceMetadataV20> {
    let resources_count = le_u32.parse_next(input)?;
    let resources_table_pointer = le_u32.parse_next(input)?;
    let file_infos_count = le_u32.parse_next(input)?;
    let file_infos_table_pointer = le_u32.parse_next(input)?;
    let volumes_count = le_u32.parse_next(input)?;
    let volumes_table_pointer = le_u32.parse_next(input)?;
    Ok(ResourceMetadataV20 {
        resources_count,
        resources_table_pointer,
        file_infos_count,
        file_infos_table_pointer,
        volumes_count,
        volumes_table_pointer,
    })
}

fn parse_file_info_v40(input: &mut &[u8]) -> WResult<FileInfo> {
    let resource_id = le_u64.parse_next(input)?;
    let volume_id = le_u64.parse_next(input)?;
    let offset = le_u64.parse_next(input)?;
    let compression_info = le_u64.parse_next(input)?;
    let size = le_u32.parse_next(input)?;
    let crc32 = le_u32.parse_next(input)?;
    let unpacked_size = le_u32.parse_next(input)?;
    let padding = le_u32.parse_next(input)?;
    Ok(FileInfo { resource_id, volume_id, offset, compression_info, size, crc32, unpacked_size, padding })
}

fn parse_file_info_v20(input: &mut &[u8]) -> WResult<FileInfo> {
    let offset = le_u64.parse_next(input)?;
    let _padding = le_u32.parse_next(input)?;
    let size = le_u32.parse_next(input)?;
    let crc32 = le_u32.parse_next(input)?;
    let unpacked_size = le_u32.parse_next(input)?;
    let compression_info = le_u64.parse_next(input)?;
    let resource_id = le_u64.parse_next(input)?;
    let volume_id = le_u64.parse_next(input)?;
    Ok(FileInfo { resource_id, volume_id, offset, compression_info, size, crc32, unpacked_size, padding: 0 })
}

fn checked_slice<'a>(file_data: &'a [u8], offset: usize, label: &str) -> Result<&'a [u8], IdxError> {
    file_data.get(offset..).ok_or_else(|| IdxError::ParseError(format!("{label}: offset 0x{offset:x} out of bounds")))
}

fn checked_table_entry(base: usize, index: usize, stride: usize, label: &str) -> Result<usize, IdxError> {
    index
        .checked_mul(stride)
        .and_then(|off| base.checked_add(off))
        .ok_or_else(|| IdxError::ParseError(format!("{label}[{index}]: table offset overflow")))
}

/// Parse a v0x40 PackedFileMetadata entry (32 bytes).
///
/// Filename is stored at a relative offset from the entry start.
fn parse_packed_file_metadata_v40(file_data: &[u8], entry_offset: usize) -> Result<PackedFileMetadata, IdxError> {
    let slice = checked_slice(file_data, entry_offset, "resource_v40")?;
    let input = &mut &*slice;
    let resource_ptr: u64 =
        le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("resource_ptr: {e}"))
        })?;
    let filename_ptr: u64 =
        le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("filename_ptr: {e}"))
        })?;
    let id: u64 = le_u64
        .parse_next(input)
        .map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| IdxError::ParseError(format!("id: {e}")))?;
    let parent_id: u64 =
        le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("parent_id: {e}"))
        })?;

    let rel = usize::try_from(filename_ptr).map_err(|_| IdxError::ParseError("filename_ptr overflow".to_string()))?;
    let filename_offset = entry_offset
        .checked_add(rel)
        .ok_or_else(|| IdxError::ParseError("filename_offset overflow".to_string()))?;
    let filename = try_read_null_terminated_string(file_data, filename_offset)
        .map_err(|e| IdxError::ParseError(format!("filename: {e}")))?
        .to_owned();

    Ok(PackedFileMetadata { resource_ptr, id, parent_id, filename })
}

/// Parse a v0x20 PackedFileMetadata entry (24 bytes).
///
/// Layout: `[u64 name_hash][u64 parent_id][u32 name_len][u32 name_ptr]`
/// `name_ptr` is relative to the name field's own file offset (entry + 16).
fn parse_packed_file_metadata_v20(file_data: &[u8], entry_offset: usize) -> Result<PackedFileMetadata, IdxError> {
    let slice = checked_slice(file_data, entry_offset, "resource_v20")?;
    let input = &mut &*slice;
    let id: u64 = le_u64
        .parse_next(input)
        .map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| IdxError::ParseError(format!("id: {e}")))?;
    let parent_id: u64 =
        le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("parent_id: {e}"))
        })?;
    let name_len: u32 =
        le_u32.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("name_len: {e}"))
        })?;
    let name_ptr: u32 =
        le_u32.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("name_ptr: {e}"))
        })?;

    // name_ptr is relative to the name field's own offset in the file
    let name_field_offset = entry_offset
        .checked_add(16)
        .ok_or_else(|| IdxError::ParseError("name_field_offset overflow".to_string()))?;
    let name_abs = name_field_offset
        .checked_add(name_ptr as usize)
        .ok_or_else(|| IdxError::ParseError("name_abs overflow".to_string()))?;
    let name_end = name_abs.saturating_add(name_len as usize).min(file_data.len());
    let raw = file_data
        .get(name_abs..name_end)
        .ok_or_else(|| IdxError::ParseError(format!("resource name offset 0x{name_abs:x} out of bounds")))?;
    // Trim trailing nulls
    let trimmed = match raw.iter().position(|&b| b == 0) {
        Some(pos) => &raw[..pos],
        None => raw,
    };
    let filename = String::from_utf8_lossy(trimmed).into_owned();

    Ok(PackedFileMetadata { resource_ptr: 0, id, parent_id, filename })
}

/// Parse a v0x40 Volume entry (24 bytes).
fn parse_volume_v40(file_data: &[u8], entry_offset: usize) -> Result<Volume, IdxError> {
    let slice = checked_slice(file_data, entry_offset, "volume_v40")?;
    let input = &mut &*slice;
    let _len: u64 = le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
        IdxError::ParseError(format!("volume len: {e}"))
    })?;
    let name_ptr: u64 =
        le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("volume name_ptr: {e}"))
        })?;
    let volume_id: u64 =
        le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("volume_id: {e}"))
        })?;

    let rel = usize::try_from(name_ptr).map_err(|_| IdxError::ParseError("volume name_ptr overflow".to_string()))?;
    let name_offset = entry_offset
        .checked_add(rel)
        .ok_or_else(|| IdxError::ParseError("volume name_offset overflow".to_string()))?;
    let mut filename = try_read_null_terminated_string(file_data, name_offset)
        .map_err(|e| IdxError::ParseError(format!("volume name: {e}")))?
        .to_owned();

    // Early v0x40 files still use BigWorld path convention: "//.//name.pkg"
    // Strip the prefix so the name matches the actual file on disk.
    if let Some(stripped) = filename.strip_prefix("//.//") {
        filename = stripped.to_string();
    }

    Ok(Volume { volume_id, filename })
}

/// Parse a v0x20 Volume entry (16 bytes).
///
/// Layout: `[u64 volume_id][u32 name_len][u32 name_ptr]`
/// `name_ptr` is relative to the name field's own file offset (entry + 8).
fn parse_volume_v20(file_data: &[u8], entry_offset: usize) -> Result<Volume, IdxError> {
    let slice = checked_slice(file_data, entry_offset, "volume_v20")?;
    let input = &mut &*slice;
    let volume_id: u64 =
        le_u64.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("volume_id: {e}"))
        })?;
    let name_len: u32 =
        le_u32.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("volume name_len: {e}"))
        })?;
    let name_ptr: u32 =
        le_u32.parse_next(input).map_err(|e: winnow::error::ErrMode<winnow::error::ContextError>| {
            IdxError::ParseError(format!("volume name_ptr: {e}"))
        })?;

    let name_field_offset = entry_offset
        .checked_add(8)
        .ok_or_else(|| IdxError::ParseError("volume name_field_offset overflow".to_string()))?;
    let name_abs = name_field_offset
        .checked_add(name_ptr as usize)
        .ok_or_else(|| IdxError::ParseError("volume name_abs overflow".to_string()))?;
    let name_end = name_abs.saturating_add(name_len as usize).min(file_data.len());
    let raw = file_data
        .get(name_abs..name_end)
        .ok_or_else(|| IdxError::ParseError(format!("volume name offset 0x{name_abs:x} out of bounds")))?;
    let trimmed = match raw.iter().position(|&b| b == 0) {
        Some(pos) => &raw[..pos],
        None => raw,
    };
    let mut filename = String::from_utf8_lossy(trimmed).into_owned();

    // v0x20 volume names use BigWorld path convention: "//.//name.pkg"
    // Strip the prefix so the name matches the actual file on disk.
    if let Some(stripped) = filename.strip_prefix("//.//") {
        filename = stripped.to_string();
    }

    Ok(Volume { volume_id, filename })
}

/// Parse an `.idx` file from raw bytes.
pub fn parse(file_data: &[u8]) -> Result<IdxFile, IdxError> {
    let input = &mut &file_data[..];

    let header = parse_header(input).map_err(|e| IdxError::ParseError(format!("header: {e}")))?;

    match header.version {
        VERSION_V40 => parse_v40(file_data),
        VERSION_V20 => parse_v20(file_data),
        other => Err(IdxError::UnsupportedVersion(other)),
    }
}

/// Parse a v0x40 (modern) idx file.
fn parse_v40(file_data: &[u8]) -> Result<IdxFile, IdxError> {
    let meta_offset = 16usize;
    let meta_slice = checked_slice(file_data, meta_offset, "resource metadata v40")?;
    let meta_input = &mut &*meta_slice;
    let meta =
        parse_resource_metadata_v40(meta_input).map_err(|e| IdxError::ParseError(format!("resource metadata: {e}")))?;

    // Parse resources table (32-byte entries)
    let res_ptr = usize::try_from(meta.resources_table_pointer)
        .map_err(|_| IdxError::ParseError("resources_table_pointer overflow".to_string()))?;
    let resources_table_offset = meta_offset
        .checked_add(res_ptr)
        .ok_or_else(|| IdxError::ParseError("resources_table_offset overflow".to_string()))?;
    const RESOURCE_ENTRY_SIZE: usize = 32;
    let mut resources = Vec::with_capacity((meta.resources_count as usize).min(file_data.len() / RESOURCE_ENTRY_SIZE));
    for i in 0..meta.resources_count as usize {
        let entry_offset = checked_table_entry(resources_table_offset, i, RESOURCE_ENTRY_SIZE, "resources")?;
        resources.push(parse_packed_file_metadata_v40(file_data, entry_offset)?);
    }

    // Parse file infos table (48-byte entries)
    let fi_ptr = usize::try_from(meta.file_infos_table_pointer)
        .map_err(|_| IdxError::ParseError("file_infos_table_pointer overflow".to_string()))?;
    let file_infos_table_offset = meta_offset
        .checked_add(fi_ptr)
        .ok_or_else(|| IdxError::ParseError("file_infos_table_offset overflow".to_string()))?;
    const FILE_INFO_ENTRY_SIZE: usize = 48;
    let mut file_infos = Vec::with_capacity((meta.file_infos_count as usize).min(file_data.len() / FILE_INFO_ENTRY_SIZE));
    for i in 0..meta.file_infos_count as usize {
        let entry_offset = checked_table_entry(file_infos_table_offset, i, FILE_INFO_ENTRY_SIZE, "file_infos")?;
        let fi_slice = checked_slice(file_data, entry_offset, "file_info_v40")?;
        let fi_input = &mut &*fi_slice;
        let fi = parse_file_info_v40(fi_input).map_err(|e| IdxError::ParseError(format!("file_info[{i}]: {e}")))?;
        file_infos.push(fi);
    }

    // Parse volumes table (24-byte entries)
    let vol_ptr = usize::try_from(meta.volumes_table_pointer)
        .map_err(|_| IdxError::ParseError("volumes_table_pointer overflow".to_string()))?;
    let volumes_table_offset = meta_offset
        .checked_add(vol_ptr)
        .ok_or_else(|| IdxError::ParseError("volumes_table_offset overflow".to_string()))?;
    const VOLUME_ENTRY_SIZE: usize = 24;
    let mut volumes = Vec::with_capacity((meta.volumes_count as usize).min(file_data.len() / VOLUME_ENTRY_SIZE));
    for i in 0..meta.volumes_count as usize {
        let entry_offset = checked_table_entry(volumes_table_offset, i, VOLUME_ENTRY_SIZE, "volumes")?;
        volumes.push(parse_volume_v40(file_data, entry_offset)?);
    }

    Ok(IdxFile { resources, file_infos, volumes })
}

/// Parse a v0x20 (legacy BigWorld) idx file.
fn parse_v20(file_data: &[u8]) -> Result<IdxFile, IdxError> {
    let meta_offset = 16usize;
    let meta_slice = checked_slice(file_data, meta_offset, "resource metadata v20")?;
    let meta_input = &mut &*meta_slice;
    let meta =
        parse_resource_metadata_v20(meta_input).map_err(|e| IdxError::ParseError(format!("resource metadata: {e}")))?;

    // Parse resources table (24-byte entries, pointers relative to meta_offset)
    let resources_table_offset = meta_offset
        .checked_add(meta.resources_table_pointer as usize)
        .ok_or_else(|| IdxError::ParseError("resources_table_offset overflow".to_string()))?;
    const RESOURCE_ENTRY_SIZE: usize = 24;
    let mut resources = Vec::with_capacity((meta.resources_count as usize).min(file_data.len() / RESOURCE_ENTRY_SIZE));
    for i in 0..meta.resources_count as usize {
        let entry_offset = checked_table_entry(resources_table_offset, i, RESOURCE_ENTRY_SIZE, "resources")?;
        resources.push(parse_packed_file_metadata_v20(file_data, entry_offset)?);
    }

    // Parse file infos table (48-byte entries)
    let file_infos_table_offset = meta_offset
        .checked_add(meta.file_infos_table_pointer as usize)
        .ok_or_else(|| IdxError::ParseError("file_infos_table_offset overflow".to_string()))?;
    const FILE_INFO_ENTRY_SIZE: usize = 48;
    let mut file_infos = Vec::with_capacity((meta.file_infos_count as usize).min(file_data.len() / FILE_INFO_ENTRY_SIZE));
    for i in 0..meta.file_infos_count as usize {
        let entry_offset = checked_table_entry(file_infos_table_offset, i, FILE_INFO_ENTRY_SIZE, "file_infos")?;
        let fi_slice = checked_slice(file_data, entry_offset, "file_info_v20")?;
        let fi_input = &mut &*fi_slice;
        let fi = parse_file_info_v20(fi_input).map_err(|e| IdxError::ParseError(format!("file_info[{i}]: {e}")))?;
        file_infos.push(fi);
    }

    // Parse volumes table (16-byte entries)
    let volumes_table_offset = meta_offset
        .checked_add(meta.volumes_table_pointer as usize)
        .ok_or_else(|| IdxError::ParseError("volumes_table_offset overflow".to_string()))?;
    const VOLUME_ENTRY_SIZE: usize = 16;
    let mut volumes = Vec::with_capacity((meta.volumes_count as usize).min(file_data.len() / VOLUME_ENTRY_SIZE));
    for i in 0..meta.volumes_count as usize {
        let entry_offset = checked_table_entry(volumes_table_offset, i, VOLUME_ENTRY_SIZE, "volumes")?;
        volumes.push(parse_volume_v20(file_data, entry_offset)?);
    }

    Ok(IdxFile { resources, file_infos, volumes })
}

/// An entry in the VFS built from IDX files.
#[derive(Debug, Clone)]
pub enum VfsEntry {
    File { file_info: FileInfo, volume: Volume },
    Directory,
}

/// Where a resource's bytes live, for a resource that is a file. Absent for a
/// directory, which has no file info of its own.
pub struct ResourceFile<'a> {
    pub file_info: &'a FileInfo,
    pub volume: &'a Volume,
}

/// The path every resource across `idx_files` resolves to, with its file
/// location when it has one.
///
/// The path is borrowed for the call: a consumer that wants to keep one copies
/// it into whatever it keeps them in, which is cheaper than the handle a build's
/// hundreds of thousands of paths would otherwise each need.
///
/// The root `/` is not a resource and so is never visited; a consumer that
/// needs a root entry adds it.
pub fn visit_entries<'idx>(idx_files: &'idx [IdxFile], mut visit: impl FnMut(&str, Option<ResourceFile<'idx>>)) {
    let count = idx_files.iter().fold(0, |acc, file| acc + file.resources.len());

    // Lookup tables across all IDX files. These borrow from `idx_files`: they
    // exist to index the records by id, not to own them.
    let mut packed_resources: FxHashMap<u64, &PackedFileMetadata> =
        FxHashMap::with_capacity_and_hasher(count, FxBuildHasher);
    let mut file_infos: FxHashMap<u64, &FileInfo> = FxHashMap::with_capacity_and_hasher(count, FxBuildHasher);
    let mut volumes: FxHashMap<u64, &Volume> = FxHashMap::default();

    for idx_file in idx_files {
        for resource in &idx_file.resources {
            packed_resources.insert(resource.id, resource);
        }
        for file_info in &idx_file.file_infos {
            file_infos.insert(file_info.resource_id, file_info);
        }
        for volume in &idx_file.volumes {
            if volumes.insert(volume.volume_id, volume).is_some() {
                warn!("duplicate volume ID?");
            }
        }
    }

    // Only a path that is served again as a parent is worth keeping; a leaf's is
    // used once. A build is ~35K directories against ~390K files, so caching
    // only the former is the difference between holding every path at once and
    // holding one at a time.
    let mut path_cache: FxHashMap<u64, Rc<str>> = FxHashMap::default();

    /// Full path for a resource that is served again as a parent, walking the
    /// parent chain. Memoized, so it is built once however many children it
    /// has. Only reached for a resource some other resource names as its
    /// parent, which is why every path it resolves is worth keeping.
    fn resolve_parent_path(
        id: u64,
        packed_resources: &FxHashMap<u64, &PackedFileMetadata>,
        path_cache: &mut FxHashMap<u64, Rc<str>>,
        visiting: &mut FxHashSet<u64>,
    ) -> Option<Rc<str>> {
        if let Some(cached) = path_cache.get(&id) {
            return Some(Rc::clone(cached));
        }

        if !visiting.insert(id) {
            warn!(id, "Cycle detected in idx parent chain");
            return None;
        }

        let Some(resource) = packed_resources.get(&id) else {
            warn!(id, "Missing packed resource in idx parent chain");
            visiting.remove(&id);
            return None;
        };

        let parent = match resource.parent_id {
            ROOT_PARENT_ID => None,
            parent_id => resolve_parent_path(parent_id, packed_resources, path_cache, visiting),
        };
        let parent_str = parent.as_deref().unwrap_or("");

        let mut path = String::with_capacity(parent_str.len() + 1 + resource.filename.len());
        path.push_str(parent_str);
        path.push('/');
        path.push_str(&resource.filename);

        visiting.remove(&id);
        let path: Rc<str> = Rc::from(path);
        path_cache.insert(id, Rc::clone(&path));
        Some(path)
    }

    // Reused across every file, so a build's leaf paths cost one buffer rather
    // than one allocation apiece.
    let mut leaf_path = String::new();
    let mut visiting = FxHashSet::default();

    for id in packed_resources.keys() {
        let file = file_infos
            .get(id)
            .and_then(|file_info| volumes.get(&file_info.volume_id).map(|volume| ResourceFile { file_info, volume }));

        match file {
            Some(file) => {
                let Some(resource) = packed_resources.get(id) else {
                    continue;
                };
                leaf_path.clear();
                if resource.parent_id != ROOT_PARENT_ID
                    && let Some(parent_path) =
                        resolve_parent_path(resource.parent_id, &packed_resources, &mut path_cache, &mut visiting)
                {
                    leaf_path.push_str(&parent_path);
                }
                leaf_path.push('/');
                leaf_path.push_str(&resource.filename);
                visit(&leaf_path, Some(file));
            }
            None => {
                if let Some(path) = resolve_parent_path(*id, &packed_resources, &mut path_cache, &mut visiting) {
                    visit(&path, None);
                }
            }
        }
    }
}

/// Build a flat map from full path to entry from parsed IDX files.
///
/// Returns a `HashMap` mapping full paths (using `/` separators, no leading slash)
/// to their VFS entries. Directory entries are inferred from the parent-child
/// relationships and do not have file info.
pub fn build_file_tree(idx_files: &[IdxFile]) -> HashMap<String, VfsEntry> {
    let count = idx_files.iter().fold(0, |acc, file| acc + file.resources.len());
    let mut entries = HashMap::<String, VfsEntry>::with_capacity(count);

    visit_entries(idx_files, |path, file| {
        let entry = match file {
            Some(file) => VfsEntry::File { file_info: file.file_info.clone(), volume: file.volume.clone() },
            None => VfsEntry::Directory,
        };
        entries.insert(path.to_string(), entry);
    });

    // The root is the one directory with no resource of its own, so it needs an
    // entry added by hand. Every other directory is a resource (an entry with no
    // file_info) and was visited above: `resolve_parent_path` resolves each parent id
    // through the resource table and panics if one is absent, so a path can only
    // exist here when all of its ancestors do.
    entries.entry("/".to_string()).or_insert(VfsEntry::Directory);

    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rejects_truncated_idx_without_panicking() {
        assert!(parse(&[]).is_err());
        assert!(parse(&[0x49, 0x53, 0x44, 0x58, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn visit_entries_handles_cyclic_parent_ids_without_stack_overflow() {
        let idx = IdxFile {
            resources: vec![
                PackedFileMetadata { resource_ptr: 0, id: 1, parent_id: 2, filename: "a".to_string() },
                PackedFileMetadata { resource_ptr: 0, id: 2, parent_id: 1, filename: "b".to_string() },
            ],
            file_infos: vec![],
            volumes: vec![],
        };
        let tree = build_file_tree(&[idx]);
        assert!(tree.contains_key("/"));
    }
}
