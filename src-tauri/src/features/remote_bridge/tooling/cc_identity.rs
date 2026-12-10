//! CC Switch host installation and running process identity verification (D01).
//!
//! Security & privacy boundaries:
//! - Read-only inspection only; never installs, upgrades, launches, or runs
//!   side-effect `--version` commands against CC Switch binaries.
//! - Rejects symlinks and Windows reparse points, bounds all file reads, and
//!   never reads CC Switch databases, provider secrets, OAuth tokens, or full
//!   user configuration files.
//! - Computes deterministic redacted hashes for `install_identity` (path-bound)
//!   and `instance_id` (path + PID + process start time) so raw local paths are
//!   never leaked into IPC summaries, diagnostics, or logs.

use crate::features::proxy::processes::RunningProcess;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_VERSION_RESOURCE_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_BYTES: u64 = 16 * 1024;
const MAX_PE_SECTIONS: usize = 96;
const MAX_RESOURCE_ENTRIES: usize = 64;
const RT_VERSION: u32 = 16;
const VS_FFI_SIGNATURE: u32 = 0xFEEF_04BD;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub enum HostPlatform {
    Windows,
    Linux,
    MacOs,
    Other,
}

impl HostPlatform {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            Self::Other
        }
    }

    pub fn cc_discovery_supported(self) -> bool {
        matches!(self, Self::Windows)
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcVersionSource {
    BinaryMetadata,
    VerifiedManifest,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcInstallKind {
    Installed,
    Portable,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcIdentityStatus {
    Verified,
    UnknownVersion,
    UntrustedSource,
    UnsupportedPlatform,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcBinaryMetadata {
    pub version: Option<String>,
    pub version_source: CcVersionSource,
    pub product_name: Option<String>,
    pub original_filename: Option<String>,
    pub brand_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcProcessIdentity {
    pub pid: u32,
    pub start_time: u64,
    /// Path-anchored installation fingerprint (same across restarts of the exact
    /// same binary installation, distinct for another installation/portable copy).
    pub install_identity: Option<String>,
    /// Running-instance fingerprint (changes on restart or PID reuse).
    pub instance_id: Option<String>,
    pub install_kind: CcInstallKind,
    pub version: Option<String>,
    pub version_source: CcVersionSource,
    pub status: CcIdentityStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcInstalledBinary {
    pub install_identity: String,
    pub install_kind: CcInstallKind,
    pub version: Option<String>,
    pub version_source: CcVersionSource,
    pub status: CcIdentityStatus,
}

pub fn is_cc_switch_process_name(name: &str) -> bool {
    let normalized = name
        .to_ascii_lowercase()
        .trim_end_matches(".exe")
        .replace(['-', '_', ' '], "");
    normalized == "ccswitch"
}

fn brand_matches_cc_switch(value: &str) -> bool {
    let normalized = value
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches(".exe")
        .replace(['-', '_', ' ', '.'], "");
    normalized == "ccswitch" || normalized.starts_with("ccswitch")
}

pub fn parse_semver_triplet(raw: &str) -> Option<(u16, u16, u16)> {
    let trimmed = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let core = trimmed.split(['-', '+', ' ']).next().unwrap_or_default();
    let parts: Vec<_> = core.split('.').collect();
    if parts.len() < 3 || parts.len() > 4 {
        return None;
    }
    let major = parse_numeric_part(parts[0])?;
    let minor = parse_numeric_part(parts[1])?;
    let patch = parse_numeric_part(parts[2])?;
    if parts.len() == 4 {
        let _build = parse_numeric_part(parts[3])?;
    }
    Some((major, minor, patch))
}

fn parse_numeric_part(part: &str) -> Option<u16> {
    if part.is_empty()
        || part.len() > 5
        || !part.bytes().all(|b| b.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return None;
    }
    part.parse::<u16>().ok()
}

pub fn format_semver((major, minor, patch): (u16, u16, u16)) -> String {
    format!("{major}.{minor}.{patch}")
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_: &fs::Metadata) -> bool {
    false
}

fn reject_symlink_or_reparse(path: &Path) -> Option<fs::Metadata> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file()
        || metadata.file_type().is_symlink()
        || is_reparse_point(&metadata)
    {
        return None;
    }
    Some(metadata)
}

fn canonical_install_key(path: &Path) -> Option<(PathBuf, String)> {
    let canonical = fs::canonicalize(path).ok()?;
    let normalized = canonical
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let digest = hex::encode(Sha256::digest(normalized.as_bytes()));
    Some((canonical, format!("ccinst:{}", &digest[..16])))
}

pub fn make_instance_id(install_identity: &str, pid: u32, start_time: u64) -> String {
    let material = format!("{install_identity}:{pid}:{start_time}");
    let digest = hex::encode(Sha256::digest(material.as_bytes()));
    format!("ccrun:{}", &digest[..16])
}

fn classify_install_kind(path: &Path) -> CcInstallKind {
    let lower = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    if lower.contains("\\program files\\")
        || lower.contains("\\program files (x86)\\")
        || lower.contains("\\appdata\\local\\programs\\")
    {
        CcInstallKind::Installed
    } else if !lower.is_empty() {
        CcInstallKind::Portable
    } else {
        CcInstallKind::Unknown
    }
}

pub fn verify_running_process(process: &RunningProcess, host: HostPlatform) -> CcProcessIdentity {
    if !host.cc_discovery_supported() {
        return CcProcessIdentity {
            pid: process.pid,
            start_time: process.start_time,
            install_identity: None,
            instance_id: None,
            install_kind: CcInstallKind::Unknown,
            version: None,
            version_source: CcVersionSource::Unknown,
            status: CcIdentityStatus::UnsupportedPlatform,
        };
    }
    if !is_cc_switch_process_name(&process.name) {
        return CcProcessIdentity {
            pid: process.pid,
            start_time: process.start_time,
            install_identity: None,
            instance_id: None,
            install_kind: CcInstallKind::Unknown,
            version: None,
            version_source: CcVersionSource::Unknown,
            status: CcIdentityStatus::UntrustedSource,
        };
    }
    let Some(exe_path) = process.exe_path.as_deref() else {
        return CcProcessIdentity {
            pid: process.pid,
            start_time: process.start_time,
            install_identity: None,
            instance_id: None,
            install_kind: CcInstallKind::Unknown,
            version: None,
            version_source: CcVersionSource::Unknown,
            status: CcIdentityStatus::UntrustedSource,
        };
    };
    if process.start_time == 0 {
        return CcProcessIdentity {
            pid: process.pid,
            start_time: 0,
            install_identity: None,
            instance_id: None,
            install_kind: CcInstallKind::Unknown,
            version: None,
            version_source: CcVersionSource::Unknown,
            status: CcIdentityStatus::UntrustedSource,
        };
    }
    if reject_symlink_or_reparse(exe_path).is_none() {
        return CcProcessIdentity {
            pid: process.pid,
            start_time: process.start_time,
            install_identity: None,
            instance_id: None,
            install_kind: CcInstallKind::Unknown,
            version: None,
            version_source: CcVersionSource::Unknown,
            status: CcIdentityStatus::UntrustedSource,
        };
    }
    let Some((canonical, install_identity)) = canonical_install_key(exe_path) else {
        return CcProcessIdentity {
            pid: process.pid,
            start_time: process.start_time,
            install_identity: None,
            instance_id: None,
            install_kind: CcInstallKind::Unknown,
            version: None,
            version_source: CcVersionSource::Unknown,
            status: CcIdentityStatus::UntrustedSource,
        };
    };
    let install_kind = classify_install_kind(&canonical);
    let instance_id = make_instance_id(&install_identity, process.pid, process.start_time);
    let metadata = inspect_binary_identity(&canonical);
    if !metadata.brand_verified {
        return CcProcessIdentity {
            pid: process.pid,
            start_time: process.start_time,
            install_identity: Some(install_identity),
            instance_id: Some(instance_id),
            install_kind,
            version: None,
            version_source: CcVersionSource::Unknown,
            status: CcIdentityStatus::UntrustedSource,
        };
    }
    let status = if metadata.version.is_some() {
        CcIdentityStatus::Verified
    } else {
        CcIdentityStatus::UnknownVersion
    };
    CcProcessIdentity {
        pid: process.pid,
        start_time: process.start_time,
        install_identity: Some(install_identity),
        instance_id: Some(instance_id),
        install_kind,
        version: metadata.version,
        version_source: metadata.version_source,
        status,
    }
}

pub fn discover_installed_binary(host: HostPlatform) -> Option<CcInstalledBinary> {
    if !host.cc_discovery_supported() {
        return None;
    }
    let mut candidates = Vec::new();
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local_app_data);
        for rel in [
            "Programs\\CC Switch\\cc-switch.exe",
            "Programs\\CC Switch\\CC Switch.exe",
            "Programs\\cc-switch\\cc-switch.exe",
            "CC Switch\\cc-switch.exe",
            "CC Switch\\CC Switch.exe",
        ] {
            candidates.push(base.join(rel));
        }
    }
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = std::env::var_os(env_key) {
            let base = PathBuf::from(root);
            for rel in [
                "CC Switch\\cc-switch.exe",
                "CC Switch\\CC Switch.exe",
                "cc-switch\\cc-switch.exe",
            ] {
                candidates.push(base.join(rel));
            }
        }
    }
    discover_installed_binary_in(&candidates)
}

pub fn discover_installed_binary_in(candidates: &[PathBuf]) -> Option<CcInstalledBinary> {
    for candidate in candidates.iter().take(16) {
        if reject_symlink_or_reparse(candidate).is_none() {
            continue;
        }
        let Some((canonical, install_identity)) = canonical_install_key(candidate) else {
            continue;
        };
        let meta = inspect_binary_identity(&canonical);
        if !meta.brand_verified {
            continue;
        }
        let status = if meta.version.is_some() {
            CcIdentityStatus::Verified
        } else {
            CcIdentityStatus::UnknownVersion
        };
        return Some(CcInstalledBinary {
            install_identity,
            install_kind: classify_install_kind(&canonical),
            version: meta.version,
            version_source: meta.version_source,
            status,
        });
    }
    None
}

/// Inspects a local executable for verified CC Switch brand & version evidence.
/// Prefers PE `RT_VERSION` binary metadata; falls back to an adjacent bounded
/// verified manifest (`cc-switch.manifest.json`) only when PE version metadata
/// is absent. Never executes the binary and never reads CC Switch databases or
/// secret/config files.
pub fn inspect_binary_identity(exe_path: &Path) -> CcBinaryMetadata {
    if let Some(pe) = inspect_pe_version_info(exe_path) {
        return pe;
    }
    if let Some(manifest) = inspect_verified_manifest(exe_path) {
        return manifest;
    }
    CcBinaryMetadata {
        version: None,
        version_source: CcVersionSource::Unknown,
        product_name: None,
        original_filename: None,
        brand_verified: false,
    }
}

fn inspect_verified_manifest(exe_path: &Path) -> Option<CcBinaryMetadata> {
    let parent = exe_path.parent()?;
    let manifest_path = parent.join("cc-switch.manifest.json");
    let meta = reject_symlink_or_reparse(&manifest_path)?;
    if meta.len() == 0 || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let file = File::open(&manifest_path).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_MANIFEST_BYTES {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&buf).ok()?;
    let obj = value.as_object()?;
    let product = obj
        .get("productName")
        .or_else(|| obj.get("name"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let original_filename = obj
        .get("binaryName")
        .or_else(|| obj.get("originalFilename"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let brand_verified = product.as_deref().is_some_and(brand_matches_cc_switch)
        || original_filename
            .as_deref()
            .is_some_and(brand_matches_cc_switch);
    let version = obj
        .get("version")
        .and_then(serde_json::Value::as_str)
        .and_then(parse_semver_triplet)
        .map(format_semver);
    Some(CcBinaryMetadata {
        version_source: if version.is_some() {
            CcVersionSource::VerifiedManifest
        } else {
            CcVersionSource::Unknown
        },
        version,
        product_name: product,
        original_filename,
        brand_verified,
    })
}

#[derive(Clone, Copy)]
struct PeSection {
    virtual_address: u32,
    virtual_size: u32,
    raw_offset: u32,
    raw_size: u32,
}

impl PeSection {
    fn rva_to_file_offset(&self, rva: u32) -> Option<u64> {
        let span = self.virtual_size.max(self.raw_size);
        if rva < self.virtual_address {
            return None;
        }
        let delta = rva - self.virtual_address;
        if delta >= span || delta >= self.raw_size {
            return None;
        }
        Some(u64::from(self.raw_offset) + u64::from(delta))
    }
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

fn read_exact_at(file: &mut File, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len > MAX_VERSION_RESOURCE_BYTES {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn rva_to_offset(sections: &[PeSection], rva: u32) -> Option<u64> {
    sections.iter().find_map(|s| s.rva_to_file_offset(rva))
}

/// Pure safe Rust PE `RT_VERSION` (`VS_VERSIONINFO`) reader.
/// Reads ONLY PE headers, resource directory entries for `RT_VERSION` (16), and
/// the bounded version resource payload (`<= 64 KiB`).
pub fn inspect_pe_version_info(exe_path: &Path) -> Option<CcBinaryMetadata> {
    let file_meta = reject_symlink_or_reparse(exe_path)?;
    if file_meta.len() < 128 || file_meta.len() > MAX_BINARY_BYTES {
        return None;
    }
    let mut file = File::open(exe_path).ok()?;
    let dos = read_exact_at(&mut file, 0, 64)?;
    if &dos[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u64::from(read_u32_le(&dos, 0x3c)?);
    if pe_offset + 24 > file_meta.len() {
        return None;
    }
    let coff = read_exact_at(&mut file, pe_offset, 24)?;
    if &coff[0..4] != b"PE\0\0" {
        return None;
    }
    let section_count = usize::from(read_u16_le(&coff, 6)?);
    let opt_size = usize::from(read_u16_le(&coff, 20)?);
    if section_count == 0 || section_count > MAX_PE_SECTIONS || !(112..=4096).contains(&opt_size) {
        return None;
    }
    let opt_offset = pe_offset + 24;
    let opt = read_exact_at(&mut file, opt_offset, opt_size)?;
    let magic = read_u16_le(&opt, 0)?;
    let data_dir_offset = match magic {
        0x10b => 96,  // PE32
        0x20b => 112, // PE32+
        _ => return None,
    };
    let num_rva_sizes = read_u32_le(&opt, data_dir_offset - 4)?;
    if num_rva_sizes <= 2 {
        return None;
    }
    // Resource table is Data Directory index 2 (each entry is 8 bytes).
    let rsrc_dir_rva = read_u32_le(&opt, data_dir_offset + 16)?;
    let rsrc_dir_size = read_u32_le(&opt, data_dir_offset + 20)?;
    if rsrc_dir_rva == 0 || rsrc_dir_size < 16 {
        return None;
    }
    let sec_table_offset = opt_offset + opt_size as u64;
    let sec_bytes = read_exact_at(&mut file, sec_table_offset, section_count * 40)?;
    let mut sections = Vec::with_capacity(section_count);
    for i in 0..section_count {
        let base = i * 40;
        sections.push(PeSection {
            virtual_size: read_u32_le(&sec_bytes, base + 8)?,
            virtual_address: read_u32_le(&sec_bytes, base + 12)?,
            raw_size: read_u32_le(&sec_bytes, base + 16)?,
            raw_offset: read_u32_le(&sec_bytes, base + 20)?,
        });
    }
    let rsrc_base_offset = rva_to_offset(&sections, rsrc_dir_rva)?;
    let data_entry_offset = find_version_resource_data_entry(&mut file, rsrc_base_offset)?;
    let data_entry = read_exact_at(&mut file, data_entry_offset, 16)?;
    let data_rva = read_u32_le(&data_entry, 0)?;
    let data_size = usize::try_from(read_u32_le(&data_entry, 4)?).ok()?;
    if !(40..=MAX_VERSION_RESOURCE_BYTES).contains(&data_size) {
        return None;
    }
    let data_file_offset = rva_to_offset(&sections, data_rva)?;
    let resource_bytes = read_exact_at(&mut file, data_file_offset, data_size)?;
    parse_vs_version_info(&resource_bytes)
}

fn find_version_resource_data_entry(file: &mut File, rsrc_base: u64) -> Option<u64> {
    let type_dir = read_resource_dir_entries(file, rsrc_base, 0)?;
    let id_subdir_rel = type_dir
        .into_iter()
        .find_map(|(id_or_name, offset_to_data)| {
            let is_id = (id_or_name & 0x8000_0000) == 0;
            let is_dir = (offset_to_data & 0x8000_0000) != 0;
            (is_id && is_dir && id_or_name == RT_VERSION).then_some(offset_to_data & 0x7FFF_FFFF)
        })?;
    let id_dir = read_resource_dir_entries(file, rsrc_base, u64::from(id_subdir_rel))?;
    let lang_subdir_rel = id_dir.into_iter().find_map(|(_, offset_to_data)| {
        ((offset_to_data & 0x8000_0000) != 0).then_some(offset_to_data & 0x7FFF_FFFF)
    })?;
    let lang_dir = read_resource_dir_entries(file, rsrc_base, u64::from(lang_subdir_rel))?;
    let data_rel = lang_dir.into_iter().find_map(|(_, offset_to_data)| {
        ((offset_to_data & 0x8000_0000) == 0).then_some(offset_to_data)
    })?;
    Some(rsrc_base + u64::from(data_rel))
}

fn read_resource_dir_entries(
    file: &mut File,
    rsrc_base: u64,
    dir_rel: u64,
) -> Option<Vec<(u32, u32)>> {
    let header = read_exact_at(file, rsrc_base.checked_add(dir_rel)?, 16)?;
    let named = usize::from(read_u16_le(&header, 12)?);
    let ids = usize::from(read_u16_le(&header, 14)?);
    let total = named.checked_add(ids)?.min(MAX_RESOURCE_ENTRIES);
    let raw = read_exact_at(file, rsrc_base.checked_add(dir_rel + 16)?, total * 8)?;
    let mut entries = Vec::with_capacity(total);
    for i in 0..total {
        entries.push((read_u32_le(&raw, i * 8)?, read_u32_le(&raw, i * 8 + 4)?));
    }
    Some(entries)
}

fn align4(offset: usize) -> usize {
    (offset + 3) & !3
}

fn read_utf16le_nul(buf: &[u8], start: usize) -> Option<(String, usize)> {
    let mut units = Vec::new();
    let mut pos = start;
    while pos + 2 <= buf.len() {
        let unit = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
        pos += 2;
        if unit == 0 {
            return Some((String::from_utf16_lossy(&units), pos));
        }
        units.push(unit);
        if units.len() > 256 {
            return None;
        }
    }
    None
}

fn parse_vs_version_info(buf: &[u8]) -> Option<CcBinaryMetadata> {
    let total_len = usize::from(read_u16_le(buf, 0)?).min(buf.len());
    let value_len = usize::from(read_u16_le(buf, 2)?);
    let slice = buf.get(..total_len)?;
    let (key, mut pos) = read_utf16le_nul(slice, 6)?;
    if key != "VS_VERSION_INFO" {
        return None;
    }
    pos = align4(pos);
    let mut fixed_version: Option<String> = None;
    if value_len >= 52 && pos + value_len <= slice.len() {
        let sig = read_u32_le(slice, pos)?;
        if sig == VS_FFI_SIGNATURE {
            let prod_ms = read_u32_le(slice, pos + 16)?;
            let prod_ls = read_u32_le(slice, pos + 20)?;
            let file_ms = read_u32_le(slice, pos + 8)?;
            let file_ls = read_u32_le(slice, pos + 12)?;
            let (ms, ls) = if prod_ms != 0 || prod_ls != 0 {
                (prod_ms, prod_ls)
            } else {
                (file_ms, file_ls)
            };
            let major = (ms >> 16) as u16;
            let minor = (ms & 0xFFFF) as u16;
            let patch = (ls >> 16) as u16;
            if major > 0 || minor > 0 || patch > 0 {
                fixed_version = Some(format_semver((major, minor, patch)));
            }
        }
        pos = align4(pos + value_len);
    }

    let mut string_product_version: Option<String> = None;
    let mut string_file_version: Option<String> = None;
    let mut product_name: Option<String> = None;
    let mut original_filename: Option<String> = None;
    let mut file_description: Option<String> = None;

    // Walk child blocks (StringFileInfo / VarFileInfo).
    let mut child_pos = pos;
    while child_pos + 6 <= slice.len() {
        let block_len = usize::from(read_u16_le(slice, child_pos)?);
        if block_len < 6 || child_pos + block_len > slice.len() {
            break;
        }
        let block = &slice[child_pos..child_pos + block_len];
        if let Some((block_key, mut after_key)) = read_utf16le_nul(block, 6) {
            after_key = align4(after_key);
            if block_key == "StringFileInfo" {
                let mut table_pos = after_key;
                while table_pos + 6 <= block.len() {
                    let table_len = usize::from(read_u16_le(block, table_pos)?);
                    if table_len < 6 || table_pos + table_len > block.len() {
                        break;
                    }
                    let table = &block[table_pos..table_pos + table_len];
                    if let Some((_, mut entry_pos)) = read_utf16le_nul(table, 6) {
                        entry_pos = align4(entry_pos);
                        while entry_pos + 6 <= table.len() {
                            let entry_len = usize::from(read_u16_le(table, entry_pos)?);
                            let entry_val_words = usize::from(read_u16_le(table, entry_pos + 2)?);
                            let entry_type = read_u16_le(table, entry_pos + 4)?;
                            if entry_len < 6 || entry_pos + entry_len > table.len() {
                                break;
                            }
                            let entry = &table[entry_pos..entry_pos + entry_len];
                            if entry_type == 1 {
                                if let Some((str_key, val_start)) = read_utf16le_nul(entry, 6) {
                                    let val_start = align4(val_start);
                                    let val = if entry_val_words > 0 && val_start < entry.len() {
                                        read_utf16le_nul(entry, val_start).map(|(v, _)| v)
                                    } else {
                                        None
                                    };
                                    if let Some(val) = val {
                                        let trimmed = val.trim().to_owned();
                                        if !trimmed.is_empty() {
                                            match str_key.as_str() {
                                                "ProductVersion" => {
                                                    string_product_version = Some(trimmed)
                                                }
                                                "FileVersion" => {
                                                    string_file_version = Some(trimmed)
                                                }
                                                "ProductName" => product_name = Some(trimmed),
                                                "OriginalFilename" => {
                                                    original_filename = Some(trimmed)
                                                }
                                                "FileDescription" => {
                                                    file_description = Some(trimmed)
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                            }
                            entry_pos = align4(entry_pos + entry_len);
                        }
                    }
                    table_pos = align4(table_pos + table_len);
                }
            }
        }
        child_pos = align4(child_pos + block_len);
    }

    let version = string_product_version
        .as_deref()
        .and_then(parse_semver_triplet)
        .or_else(|| {
            string_file_version
                .as_deref()
                .and_then(parse_semver_triplet)
        })
        .map(format_semver)
        .or(fixed_version);
    let brand_verified = product_name.as_deref().is_some_and(brand_matches_cc_switch)
        || original_filename
            .as_deref()
            .is_some_and(brand_matches_cc_switch)
        || file_description
            .as_deref()
            .is_some_and(brand_matches_cc_switch);

    Some(CcBinaryMetadata {
        version_source: if version.is_some() {
            CcVersionSource::BinaryMetadata
        } else {
            CcVersionSource::Unknown
        },
        version,
        product_name,
        original_filename,
        brand_verified,
    })
}

/// Test-only synthetic PE32+ `RT_VERSION` binary fixture generator so behavioral
/// tests exercise the exact production PE parser over real files on disk.
#[cfg(test)]
pub(in crate::features::remote_bridge) fn build_test_pe_with_version(
    fixed_version: Option<(u16, u16, u16)>,
    strings: &[(&str, &str)],
) -> Vec<u8> {
    fn encode_utf16z(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
    fn pad4(buf: &mut Vec<u8>) {
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }
    fn wrap_block(
        key: &str,
        value_len: u16,
        block_type: u16,
        payload: &[u8],
        children: &[u8],
    ) -> Vec<u8> {
        let mut out = vec![0u8; 6];
        out.extend_from_slice(&encode_utf16z(key));
        pad4(&mut out);
        out.extend_from_slice(payload);
        if !payload.is_empty() {
            pad4(&mut out);
        }
        out.extend_from_slice(children);
        let len = u16::try_from(out.len()).expect("version block fits u16");
        out[0..2].copy_from_slice(&len.to_le_bytes());
        out[2..4].copy_from_slice(&value_len.to_le_bytes());
        out[4..6].copy_from_slice(&block_type.to_le_bytes());
        out
    }

    let mut string_entries = Vec::new();
    for (k, v) in strings {
        let val_bytes = encode_utf16z(v);
        let val_words = u16::try_from(val_bytes.len() / 2).unwrap();
        let entry = wrap_block(k, val_words, 1, &val_bytes, &[]);
        string_entries.extend_from_slice(&entry);
        pad4(&mut string_entries);
    }
    let string_table = wrap_block("040904b0", 0, 1, &[], &string_entries);
    let string_file_info = wrap_block("StringFileInfo", 0, 1, &[], &string_table);

    let mut ffi = Vec::new();
    let ffi_len = if let Some((maj, min, pat)) = fixed_version {
        ffi.extend_from_slice(&VS_FFI_SIGNATURE.to_le_bytes());
        ffi.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        let ms = (u32::from(maj) << 16) | u32::from(min);
        let ls = u32::from(pat) << 16;
        ffi.extend_from_slice(&ms.to_le_bytes()); // file MS
        ffi.extend_from_slice(&ls.to_le_bytes()); // file LS
        ffi.extend_from_slice(&ms.to_le_bytes()); // product MS
        ffi.extend_from_slice(&ls.to_le_bytes()); // product LS
        ffi.resize(52, 0);
        52u16
    } else {
        0u16
    };
    let vs_version_info = wrap_block("VS_VERSION_INFO", ffi_len, 0, &ffi, &string_file_info);

    // Build minimal PE32+ image with a single `.rsrc` section at RVA 0x1000, raw offset 0x200.
    let mut rsrc = Vec::new();
    // Level 1 directory (offset 0): 1 ID entry -> RT_VERSION (16) -> subdir at 24
    rsrc.extend_from_slice(&[0u8; 12]);
    rsrc.extend_from_slice(&0u16.to_le_bytes()); // named
    rsrc.extend_from_slice(&1u16.to_le_bytes()); // ids
    rsrc.extend_from_slice(&RT_VERSION.to_le_bytes());
    rsrc.extend_from_slice(&(0x8000_0000u32 | 24u32).to_le_bytes());
    // Level 2 directory (offset 24): 1 ID entry -> 1 -> subdir at 48
    rsrc.extend_from_slice(&[0u8; 12]);
    rsrc.extend_from_slice(&0u16.to_le_bytes());
    rsrc.extend_from_slice(&1u16.to_le_bytes());
    rsrc.extend_from_slice(&1u32.to_le_bytes());
    rsrc.extend_from_slice(&(0x8000_0000u32 | 48u32).to_le_bytes());
    // Level 3 directory (offset 48): 1 lang entry -> 0x0409 -> data entry at 72
    rsrc.extend_from_slice(&[0u8; 12]);
    rsrc.extend_from_slice(&0u16.to_le_bytes());
    rsrc.extend_from_slice(&1u16.to_le_bytes());
    rsrc.extend_from_slice(&0x0409u32.to_le_bytes());
    rsrc.extend_from_slice(&72u32.to_le_bytes());
    // Data entry (offset 72): data RVA = 0x1000 + 88, size = vs_version_info.len()
    rsrc.extend_from_slice(&(0x1000u32 + 88u32).to_le_bytes());
    rsrc.extend_from_slice(&u32::try_from(vs_version_info.len()).unwrap().to_le_bytes());
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(rsrc.len(), 88);
    rsrc.extend_from_slice(&vs_version_info);
    let rsrc_size = u32::try_from(rsrc.len()).unwrap();

    let mut image = vec![0u8; 0x200];
    image[0..2].copy_from_slice(b"MZ");
    image[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    let pe = 0x80usize;
    image[pe..pe + 4].copy_from_slice(b"PE\0\0");
    image[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes()); // 1 section
    let opt_size: u16 = 240; // PE32+ optional header size
    image[pe + 20..pe + 22].copy_from_slice(&opt_size.to_le_bytes());
    let opt = pe + 24;
    image[opt..opt + 2].copy_from_slice(&0x020bu16.to_le_bytes()); // PE32+
    image[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
                                                                       // DataDirectory[2] (Resource) at opt + 112 + 16
    image[opt + 128..opt + 132].copy_from_slice(&0x1000u32.to_le_bytes());
    image[opt + 132..opt + 136].copy_from_slice(&rsrc_size.to_le_bytes());
    let sec = opt + usize::from(opt_size);
    image[sec..sec + 5].copy_from_slice(b".rsrc");
    image[sec + 8..sec + 12].copy_from_slice(&rsrc_size.to_le_bytes());
    image[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
    image[sec + 16..sec + 20].copy_from_slice(&rsrc_size.to_le_bytes());
    image[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());
    image.extend_from_slice(&rsrc);
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "routespan-cc-id-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn d_t02_reads_pe_version_across_unicode_space_and_portable_paths() {
        let root = temp_dir("中文 路径 portable");
        let exe = root.join("CC Switch 便携版").join("cc-switch.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(
            &exe,
            build_test_pe_with_version(
                Some((4, 0, 51)),
                &[
                    ("ProductName", "CC Switch"),
                    ("ProductVersion", "4.0.51"),
                    ("OriginalFilename", "cc-switch.exe"),
                ],
            ),
        )
        .unwrap();

        let proc = RunningProcess {
            pid: 4100,
            name: "cc-switch.exe".into(),
            start_time: 1_700_000_001,
            parent_pid: None,
            exe_path: Some(exe.clone()),
        };
        let id = verify_running_process(&proc, HostPlatform::Windows);
        assert_eq!(id.status, CcIdentityStatus::Verified);
        assert_eq!(id.version.as_deref(), Some("4.0.51"));
        assert_eq!(id.version_source, CcVersionSource::BinaryMetadata);
        assert_eq!(id.install_kind, CcInstallKind::Portable);
        assert!(id
            .install_identity
            .as_deref()
            .unwrap()
            .starts_with("ccinst:"));
        assert!(id.instance_id.as_deref().unwrap().starts_with("ccrun:"));
        // Redaction check: raw path must not appear in identity hashes.
        assert!(!id.install_identity.as_deref().unwrap().contains("中文"));

        // Unknown version PE (brand present, version missing/0.0.0) must never fabricate a version.
        let unknown_exe = root.join("unknown").join("cc-switch.exe");
        fs::create_dir_all(unknown_exe.parent().unwrap()).unwrap();
        fs::write(
            &unknown_exe,
            build_test_pe_with_version(None, &[("ProductName", "CC Switch")]),
        )
        .unwrap();
        let unknown_id = verify_running_process(
            &RunningProcess {
                pid: 4101,
                name: "cc-switch.exe".into(),
                start_time: 1_700_000_002,
                parent_pid: None,
                exe_path: Some(unknown_exe),
            },
            HostPlatform::Windows,
        );
        assert_eq!(unknown_id.status, CcIdentityStatus::UnknownVersion);
        assert_eq!(unknown_id.version, None);
        assert_eq!(unknown_id.version_source, CcVersionSource::Unknown);

        // Non-Windows host explicitly returns UnsupportedPlatform without guessing.
        let unsupported = verify_running_process(&proc, HostPlatform::MacOs);
        assert_eq!(unsupported.status, CcIdentityStatus::UnsupportedPlatform);
        assert_eq!(unsupported.version, None);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn d_t03_rejects_spoofed_same_name_binary_and_pid_reuse_changes_instance_id() {
        let root = temp_dir("spoof");
        let fake_exe = root.join("cc-switch.exe");
        fs::write(
            &fake_exe,
            build_test_pe_with_version(
                Some((4, 0, 51)),
                &[
                    ("ProductName", "Totally Unrelated Tool"),
                    ("OriginalFilename", "rogue.exe"),
                ],
            ),
        )
        .unwrap();
        let fake = verify_running_process(
            &RunningProcess {
                pid: 99,
                name: "cc-switch.exe".into(),
                start_time: 100,
                parent_pid: None,
                exe_path: Some(fake_exe),
            },
            HostPlatform::Windows,
        );
        assert_eq!(fake.status, CcIdentityStatus::UntrustedSource);

        let real_exe = root.join("real").join("cc-switch.exe");
        fs::create_dir_all(real_exe.parent().unwrap()).unwrap();
        fs::write(
            &real_exe,
            build_test_pe_with_version(
                Some((4, 0, 18)),
                &[("ProductName", "CC Switch"), ("ProductVersion", "4.0.18")],
            ),
        )
        .unwrap();
        let first = verify_running_process(
            &RunningProcess {
                pid: 500,
                name: "cc-switch.exe".into(),
                start_time: 1_000,
                parent_pid: None,
                exe_path: Some(real_exe.clone()),
            },
            HostPlatform::Windows,
        );
        // Same PID reused at a different start_time produces a DIFFERENT instance_id
        // while keeping the same install_identity.
        let reused = verify_running_process(
            &RunningProcess {
                pid: 500,
                name: "cc-switch.exe".into(),
                start_time: 2_000,
                parent_pid: None,
                exe_path: Some(real_exe),
            },
            HostPlatform::Windows,
        );
        assert_eq!(first.install_identity, reused.install_identity);
        assert_ne!(first.instance_id, reused.instance_id);

        // Missing start_time (0) is rejected as untrusted.
        let no_start = verify_running_process(
            &RunningProcess {
                pid: 500,
                name: "cc-switch.exe".into(),
                start_time: 0,
                parent_pid: None,
                exe_path: Some(root.join("real").join("cc-switch.exe")),
            },
            HostPlatform::Windows,
        );
        assert_eq!(no_start.status, CcIdentityStatus::UntrustedSource);

        fs::remove_dir_all(root).unwrap();
    }
}
