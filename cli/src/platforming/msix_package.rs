//! MSIX package assembly.
//!
//! An MSIX is an OPC ZIP container, but not the ZIP a general-purpose writer
//! produces: installation requires a ZIP64 end record even for tiny packages,
//! forbids ZIP64 extra fields on the file records themselves, and requires the
//! block map to report the compressed length of every aligned 64 KiB deflate
//! block. `zip` cannot express those constraints, so this module writes the
//! container records explicitly while using `flate2` for deflate compression.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Seek, Write},
    path::Path,
};

use askama::Template as _;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use eyre::{Context as _, bail, ensure};
use flate2::{Compress, Compression, FlushCompress, Status};
use sha2::{Digest, Sha256};
use target_lexicon::{Architecture, Triple, X86_32Architecture};

use crate::assets::services::{WindowsServiceAccount, WindowsStartupType};

const BLOCK_SIZE: usize = 64 * 1024;
const ZIP_UTF8: u16 = 1 << 11;
const DOS_DATE_1980: u16 = 1 << 5 | 1;
const UNSIGNED_PUBLISHER_OID: &str = "OID.2.25.311729368913984317654407730594956997722=1";

/// One payload file in an MSIX package.
#[derive(Debug, Clone)]
pub struct MsixPayloadFile {
    /// Package path, with `/` separators.
    pub(crate) path: String,
    /// The file's complete contents.
    pub(crate) bytes: Vec<u8>,
}

/// One packaged Windows service rendered into the manifest.
#[derive(Debug, Clone)]
pub struct MsixService {
    /// Machine-wide service name.
    pub(crate) name: String,
    /// Package-relative executable path.
    pub(crate) executable: String,
    /// Windows startup type.
    pub(crate) startup_type: WindowsStartupType,
    /// Windows service account.
    pub(crate) start_account: WindowsServiceAccount,
    /// Additional executable arguments.
    pub(crate) arguments: Option<String>,
}

/// An unsigned MSIX package.
///
/// Windows 11 recognizes the unsigned-package OID in the publisher subject.
/// Installing the resulting development package requires explicitly allowing
/// unsigned packages; signing for distribution is a separate concern.
#[derive(Debug, Clone)]
pub struct MsixPackage {
    /// MSIX identity name.
    pub(crate) identity_name: String,
    /// Four-part MSIX version.
    pub(crate) version: String,
    /// MSIX processor architecture.
    pub(crate) architecture: String,
    /// Display name in Start and Settings.
    pub(crate) display_name: String,
    /// Publisher display name in Settings.
    pub(crate) publisher_display_name: String,
    /// Package description.
    pub(crate) description: String,
    /// Package-relative application executable path.
    pub(crate) executable: String,
    /// Services to register.
    pub(crate) services: Vec<MsixService>,
    /// Payload files, including executables, resources, and generated icons.
    pub(crate) payload: Vec<MsixPayloadFile>,
}

impl MsixPackage {
    /// Writes the package beneath `dir`, returning the `.msix` path.
    ///
    /// # Errors
    /// Returns an error when the package metadata or a payload path is invalid,
    /// when a file cannot fit the MSIX container format, or when writing fails.
    pub(crate) fn write(&self, dir: &Path) -> eyre::Result<std::path::PathBuf> {
        self.validate()?;
        std::fs::create_dir_all(dir).wrap_err_with(|| {
            format!("Failed to create MSIX output directory {}", dir.display())
        })?;

        let manifest = self.manifest()?;
        let mut blockmap_inputs = self
            .payload
            .iter()
            .map(|file| PackageInput {
                path: file.path.as_str(),
                bytes: file.bytes.as_slice(),
            })
            .collect::<Vec<_>>();
        blockmap_inputs.push(PackageInput {
            path: "AppxManifest.xml",
            bytes: manifest.as_bytes(),
        });
        blockmap_inputs.sort_by_key(|input| input.path.to_lowercase());

        let mut compressed_payload = Vec::with_capacity(blockmap_inputs.len());
        for input in blockmap_inputs {
            compressed_payload.push(CompressedFile::compress(input, true)?);
        }

        let blockmap_files = compressed_payload
            .iter()
            .map(CompressedFile::blockmap_file)
            .collect::<Vec<_>>();
        let blockmap = AppxBlockMapTemplate {
            files: &blockmap_files,
        }
        .render()
        .wrap_err("Failed to render AppxBlockMap.xml")?;

        let content_types = self.content_types();
        let content_types = ContentTypesTemplate {
            content_types: &content_types.defaults,
            overrides: &content_types.overrides,
        }
        .render()
        .wrap_err("Failed to render [Content_Types].xml")?;

        let mut archive_files = vec![
            CompressedFile::compress(
                PackageInput {
                    path: "[Content_Types].xml",
                    bytes: content_types.as_bytes(),
                },
                false,
            )?,
            CompressedFile::compress(
                PackageInput {
                    path: "AppxBlockMap.xml",
                    bytes: blockmap.as_bytes(),
                },
                false,
            )?,
        ];
        archive_files.extend(compressed_payload);
        archive_files.sort_by_key(|input| input.path.to_lowercase());

        let filename = format!(
            "{}_{}_{}.msix",
            self.identity_name, self.version, self.architecture
        );
        let path = dir.join(filename);
        let mut output = File::create(&path)
            .wrap_err_with(|| format!("Failed to create MSIX package {}", path.display()))?;
        write_zip64_container(&archive_files, &mut output)
            .wrap_err_with(|| format!("Failed to write MSIX package {}", path.display()))?;
        output
            .flush()
            .wrap_err_with(|| format!("Failed to finish MSIX package {}", path.display()))?;
        Ok(path)
    }

    fn validate(&self) -> eyre::Result<()> {
        validate_identity_name(&self.identity_name)?;
        validate_msix_version(&self.version)?;
        ensure!(
            matches!(self.architecture.as_str(), "x86" | "x64" | "arm64"),
            "MSIX architecture `{}` is invalid",
            self.architecture
        );
        ensure!(
            !self.display_name.trim().is_empty()
                && !self.publisher_display_name.trim().is_empty()
                && !self.description.trim().is_empty(),
            "MSIX display name, publisher display name, and description cannot be empty"
        );
        validate_package_path(&self.executable)?;
        for service in &self.services {
            validate_package_path(&service.executable)?;
        }
        let mut names = BTreeSet::new();
        for file in &self.payload {
            validate_package_path(&file.path)?;
            ensure!(
                !matches!(
                    file.path.to_lowercase().as_str(),
                    "[content_types].xml" | "appxblockmap.xml" | "appxmanifest.xml"
                ),
                "MSIX payload path `{}` collides with a generated package footprint",
                file.path
            );
            ensure!(
                names.insert(file.path.to_lowercase()),
                "MSIX payload contains `{}` twice",
                file.path
            );
        }
        Ok(())
    }

    fn manifest(&self) -> eyre::Result<String> {
        let services = self
            .services
            .iter()
            .map(|service| ManifestService {
                name: &service.name,
                executable: service.executable.replace('/', "\\").into(),
                startup_type: service.startup_type.msix_value(),
                start_account: service.start_account.msix_value(),
                arguments: service.arguments.as_deref(),
            })
            .collect::<Vec<_>>();
        AppxManifestTemplate {
            identity_name: &self.identity_name,
            publisher: &unsigned_publisher(&self.identity_name),
            version: &self.version,
            architecture: &self.architecture,
            display_name: &self.display_name,
            publisher_display_name: &self.publisher_display_name,
            description: &self.description,
            executable: &self.executable.replace('/', "\\"),
            services: &services,
            has_services: !services.is_empty(),
            has_local_system_services: self
                .services
                .iter()
                .any(|service| service.start_account == WindowsServiceAccount::LocalSystem),
        }
        .render()
        .wrap_err("Failed to render AppxManifest.xml")
    }

    fn content_types(&self) -> ContentTypes {
        let mut defaults =
            BTreeMap::from([("xml".to_owned(), "application/vnd.ms-appx.manifest+xml")]);
        let mut overrides = Vec::new();
        for file in &self.payload {
            if let Some((_, extension)) = file.path.rsplit_once('.') {
                let extension = extension.to_lowercase();
                defaults
                    .entry(extension.clone())
                    .or_insert_with(|| content_type_for_extension(&extension));
            } else {
                overrides.push(ContentTypeOverride {
                    part_name: format!("/{}", opc_zip_path(&file.path)),
                    content_type: "application/octet-stream",
                });
            }
        }
        ContentTypes {
            defaults: defaults
                .into_iter()
                .map(|(extension, content_type)| ContentType {
                    extension,
                    content_type,
                })
                .collect(),
            overrides,
        }
    }
}

fn content_type_for_extension(extension: &str) -> &'static str {
    match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "json" => "application/json",
        "xml" => "application/vnd.ms-appx.manifest+xml",
        "txt" => "text/plain",
        "html" => "text/html",
        "css" => "text/css",
        "exe" | "dll" => "application/x-msdownload",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn unsigned_publisher(identity_name: &str) -> String {
    format!("CN={identity_name}, {UNSIGNED_PUBLISHER_OID}")
}

fn validate_identity_name(name: &str) -> eyre::Result<()> {
    ensure!(
        (3..=50).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'),
        "MSIX identity name `{name}` is invalid; use 3-50 ASCII alphanumeric, period, or dash characters"
    );
    Ok(())
}

/// The URI-encoded ASCII name an OPC part carries in the ZIP records.
///
/// MSIX follows the OPC part-name URI rules: non-ASCII bytes and ASCII
/// characters outside the RFC 3986 unreserved set are percent-encoded, while
/// the block map keeps the logical package path. `/` remains the package
/// directory separator rather than being encoded.
fn opc_zip_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    // OPC reserves this one bracketed fixed part name; brackets in regular
    // payload paths are still percent-encoded.
    if path == "[Content_Types].xml" {
        return path.to_owned();
    }
    let mut encoded = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '/') {
            encoded.push(c);
        } else {
            let mut utf8 = [0; 4];
            for byte in c.encode_utf8(&mut utf8).as_bytes() {
                encoded.push('%');
                encoded.push(char::from(HEX[usize::from(byte >> 4)]));
                encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    encoded
}

fn validate_package_path(path: &str) -> eyre::Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= 260
            && !path.starts_with('/')
            && !path.ends_with('/')
            && !path.contains('\\')
            && path
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
            && !path.chars().any(char::is_control),
        "MSIX package path `{path}` is invalid"
    );
    Ok(())
}

/// Converts Cargo semantic versioning to the four-part MSIX identity version.
///
/// MSIX cannot represent a pre-release or build metadata. It is better to
/// reject those versions than silently install them as a different identity.
///
/// # Errors
/// Returns an error when `version` is not `major.minor.patch` with numeric
/// parts in the MSIX `u16` range and no pre-release/build suffix.
pub fn msix_version(version: &str) -> eyre::Result<String> {
    ensure!(
        !version.contains('-') && !version.contains('+'),
        "MSIX cannot represent Cargo pre-release or build-metadata version `{version}`"
    );
    let parts = version.split('.').collect::<Vec<_>>();
    ensure!(
        parts.len() == 3 && numeric_msix_version_parts(&parts),
        "MSIX version `{version}` is invalid; use numeric major.minor.patch components"
    );
    Ok(format!("{version}.0"))
}

fn numeric_msix_version_parts(parts: &[&str]) -> bool {
    parts.iter().all(|part| {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) && part.parse::<u16>().is_ok()
    })
}

fn validate_msix_version(version: &str) -> eyre::Result<()> {
    let parts = version.split('.').collect::<Vec<_>>();
    ensure!(
        parts.len() == 4 && numeric_msix_version_parts(&parts),
        "MSIX identity version `{version}` is invalid; use four numeric components"
    );
    Ok(())
}

/// The MSIX processor architecture for a target triple.
///
/// # Errors
/// Returns an error when the target architecture has no MSIX value.
pub fn msix_architecture(triple: &Triple) -> eyre::Result<&'static str> {
    match triple.architecture {
        Architecture::X86_64 => Ok("x64"),
        Architecture::Aarch64(_) => Ok("arm64"),
        Architecture::X86_32(X86_32Architecture::I686 | X86_32Architecture::I586) => Ok("x86"),
        architecture => bail!("MSIX does not support target architecture `{architecture}`"),
    }
}

#[derive(Debug)]
struct ManifestService<'a> {
    name: &'a str,
    executable: Cow<'a, str>,
    startup_type: &'a str,
    start_account: &'a str,
    arguments: Option<&'a str>,
}

#[derive(askama::Template)]
#[template(path = "windows/AppxManifest.xml.tpl", escape = "xml")]
struct AppxManifestTemplate<'a> {
    identity_name: &'a str,
    publisher: &'a str,
    version: &'a str,
    architecture: &'a str,
    display_name: &'a str,
    publisher_display_name: &'a str,
    description: &'a str,
    executable: &'a str,
    services: &'a [ManifestService<'a>],
    has_services: bool,
    has_local_system_services: bool,
}

#[derive(Debug)]
struct BlockMapFile {
    name: String,
    size: u64,
    lfh_size: u64,
    blocks: Vec<BlockMapBlock>,
}

#[derive(Debug, Clone)]
struct BlockMapBlock {
    hash: String,
    size: u32,
}

#[derive(askama::Template)]
#[template(path = "windows/AppxBlockMap.xml.tpl", escape = "xml")]
struct AppxBlockMapTemplate<'a> {
    files: &'a [BlockMapFile],
}

#[derive(Debug)]
struct ContentTypes {
    defaults: Vec<ContentType>,
    overrides: Vec<ContentTypeOverride>,
}

#[derive(Debug)]
struct ContentType {
    extension: String,
    content_type: &'static str,
}

#[derive(Debug)]
struct ContentTypeOverride {
    part_name: String,
    content_type: &'static str,
}

#[derive(askama::Template)]
#[template(path = "windows/Content_Types.xml.tpl", escape = "xml")]
struct ContentTypesTemplate<'a> {
    content_types: &'a [ContentType],
    overrides: &'a [ContentTypeOverride],
}

#[derive(Clone, Copy)]
struct PackageInput<'a> {
    path: &'a str,
    bytes: &'a [u8],
}

struct CompressedFile<'a> {
    path: &'a str,
    zip_path: String,
    uncompressed_size: u64,
    compressed: Vec<u8>,
    crc32: u32,
    lfh_size: u64,
    blocks: Option<Vec<BlockMapBlock>>,
}

impl<'a> CompressedFile<'a> {
    fn compress(input: PackageInput<'a>, include_blocks: bool) -> eyre::Result<Self> {
        validate_package_path(input.path)?;
        let (compressed, block_sizes) = deflate_msix_blocks(input.bytes)?;
        let blocks = include_blocks.then(|| {
            input
                .bytes
                .chunks(BLOCK_SIZE)
                .zip(block_sizes)
                .map(|(block, size)| BlockMapBlock {
                    hash: BASE64.encode(Sha256::digest(block)),
                    size,
                })
                .collect()
        });
        let zip_path = opc_zip_path(input.path);
        let lfh_size = 30 + zip_path.len() as u64;
        Ok(Self {
            path: input.path,
            zip_path,
            uncompressed_size: input.bytes.len() as u64,
            compressed,
            crc32: crc32fast::hash(input.bytes),
            lfh_size,
            blocks,
        })
    }

    fn blockmap_file(&self) -> BlockMapFile {
        BlockMapFile {
            name: self.path.replace('/', "\\"),
            size: self.uncompressed_size,
            lfh_size: self.lfh_size,
            blocks: self.blocks.clone().unwrap_or_default(),
        }
    }
}

fn deflate_msix_blocks(bytes: &[u8]) -> eyre::Result<(Vec<u8>, Vec<u32>)> {
    let mut compressor = Compress::new(Compression::default(), false);
    let mut compressed = Vec::new();
    let mut block_sizes = Vec::new();

    for block in bytes.chunks(BLOCK_SIZE) {
        let before_out = compressor.total_out();
        let before_in = compressor.total_in();
        let mut output = Vec::with_capacity(block.len() + 1024);
        compressor
            .compress_vec(block, &mut output, FlushCompress::Full)
            .wrap_err("Failed to deflate an MSIX block")?;
        ensure!(
            compressor.total_in() - before_in == block.len() as u64,
            "deflate did not consume a complete MSIX block"
        );
        ensure!(
            output.ends_with(&[0, 0, 0xff, 0xff]),
            "deflate did not align an MSIX block with a full flush"
        );
        let compressed_len = compressor.total_out() - before_out;
        ensure!(
            compressed_len == output.len() as u64 && u32::try_from(compressed_len).is_ok(),
            "deflate MSIX block length is inconsistent"
        );
        block_sizes.push(u32::try_from(compressed_len)?);
        compressed.extend_from_slice(&output);
    }

    let mut tail = Vec::with_capacity(1024);
    let status = compressor
        .compress_vec(&[], &mut tail, FlushCompress::Finish)
        .wrap_err("Failed to finish the MSIX deflate stream")?;
    ensure!(
        status == Status::StreamEnd && tail.len() == 2,
        "deflate did not finish an MSIX stream with its two-byte final block"
    );
    compressed.extend_from_slice(&tail);
    Ok((compressed, block_sizes))
}

struct CentralRecord<'a> {
    path: &'a str,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

fn write_zip64_container(files: &[CompressedFile<'_>], output: &mut File) -> eyre::Result<()> {
    let mut records = Vec::with_capacity(files.len());
    for file in files {
        let path = file.zip_path.as_bytes();
        ensure!(
            u16::try_from(path.len()).is_ok(),
            "MSIX path `{}` is too long for a ZIP record",
            file.path
        );
        ensure!(
            u32::try_from(file.compressed.len()).is_ok()
                && u32::try_from(file.uncompressed_size).is_ok(),
            "MSIX file `{}` exceeds the 4 GiB record limit",
            file.path
        );

        let local_header_offset = output.stream_position()?;
        let local_header_offset = u32::try_from(local_header_offset)
            .map_err(|_| eyre::eyre!("MSIX package exceeds the 4 GiB record-offset limit"))?;
        write_u32(output, 0x0403_4b50)?;
        write_u16(output, 45)?;
        write_u16(output, ZIP_UTF8)?;
        write_u16(output, 8)?;
        write_u16(output, 0)?;
        write_u16(output, DOS_DATE_1980)?;
        let compressed_size = u32::try_from(file.compressed.len())?;
        let uncompressed_size = u32::try_from(file.uncompressed_size)?;
        let path_len = u16::try_from(path.len())?;
        write_u32(output, file.crc32)?;
        write_u32(output, compressed_size)?;
        write_u32(output, uncompressed_size)?;
        write_u16(output, path_len)?;
        write_u16(output, 0)?;
        output.write_all(path)?;
        output.write_all(&file.compressed)?;

        records.push(CentralRecord {
            path: file.zip_path.as_str(),
            crc32: file.crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
    }

    let central_start = output.stream_position()?;
    for record in &records {
        let path = record.path.as_bytes();
        write_u32(output, 0x0201_4b50)?;
        write_u16(output, 45)?;
        write_u16(output, 45)?;
        write_u16(output, ZIP_UTF8)?;
        write_u16(output, 8)?;
        write_u16(output, 0)?;
        write_u16(output, DOS_DATE_1980)?;
        write_u32(output, record.crc32)?;
        write_u32(output, record.compressed_size)?;
        write_u32(output, record.uncompressed_size)?;
        write_u16(output, u16::try_from(path.len())?)?;
        write_u16(output, 0)?;
        write_u16(output, 0)?;
        write_u16(output, 0)?;
        write_u16(output, 0)?;
        write_u32(output, 0)?;
        write_u32(output, record.local_header_offset)?;
        output.write_all(path)?;
    }
    let central_end = output.stream_position()?;
    let central_size = central_end - central_start;
    let zip64_eocd_offset = central_end;

    write_u32(output, 0x0606_4b50)?;
    write_u64(output, 44)?;
    write_u16(output, 45)?;
    write_u16(output, 45)?;
    write_u32(output, 0)?;
    write_u32(output, 0)?;
    write_u64(output, records.len() as u64)?;
    write_u64(output, records.len() as u64)?;
    write_u64(output, central_size)?;
    write_u64(output, central_start)?;

    write_u32(output, 0x0706_4b50)?;
    write_u32(output, 0)?;
    write_u64(output, zip64_eocd_offset)?;
    write_u32(output, 1)?;

    write_u32(output, 0x0605_4b50)?;
    write_u16(output, u16::MAX)?;
    write_u16(output, u16::MAX)?;
    write_u16(output, u16::MAX)?;
    write_u16(output, u16::MAX)?;
    write_u32(output, u32::MAX)?;
    write_u32(output, u32::MAX)?;
    write_u16(output, 0)?;
    Ok(())
}

fn write_u16(output: &mut File, value: u16) -> std::io::Result<()> {
    output.write_all(&value.to_le_bytes())
}

fn write_u32(output: &mut File, value: u32) -> std::io::Result<()> {
    output.write_all(&value.to_le_bytes())
}

fn write_u64(output: &mut File, value: u64) -> std::io::Result<()> {
    output.write_all(&value.to_le_bytes())
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::path::PathBuf;

    use super::*;

    fn package(payload: Vec<MsixPayloadFile>, services: Vec<MsixService>) -> MsixPackage {
        MsixPackage {
            identity_name: "dev.acme.app".to_owned(),
            version: "1.2.3.0".to_owned(),
            architecture: "x64".to_owned(),
            display_name: "Acme".to_owned(),
            publisher_display_name: "Acme <apps@acme.example>".to_owned(),
            description: "Acme <test> app".to_owned(),
            executable: "acme.exe".to_owned(),
            services,
            payload,
        }
    }

    fn payload(path: &str, bytes: Vec<u8>) -> MsixPayloadFile {
        MsixPayloadFile {
            path: path.to_owned(),
            bytes,
        }
    }

    fn service() -> MsixService {
        MsixService {
            name: "dev.acme.app.tunnel".to_owned(),
            executable: "acme-tunnel.exe".to_owned(),
            startup_type: WindowsStartupType::Auto,
            start_account: WindowsServiceAccount::LocalSystem,
            arguments: Some("--config tunnel".to_owned()),
        }
    }

    #[test]
    fn version_is_four_numeric_parts_without_semver_suffixes() {
        assert_eq!(msix_version("1.2.3").expect("version"), "1.2.3.0");
        for version in ["1.2", "1.2.3.4", "1.2.3-beta", "1.2.3+build", "1.2.65536"] {
            assert!(msix_version(version).is_err(), "{version}");
        }
    }

    #[test]
    fn architecture_maps_the_windows_triples() {
        for (triple, architecture) in [
            ("x86_64-pc-windows-msvc", "x64"),
            ("i686-pc-windows-msvc", "x86"),
            ("aarch64-pc-windows-msvc", "arm64"),
        ] {
            assert_eq!(
                msix_architecture(&triple.parse().expect("triple")).expect("architecture"),
                architecture
            );
        }
    }

    #[test]
    fn manifest_has_packaged_services_and_full_trust_capabilities() {
        let package = package(Vec::new(), vec![service()]);
        let manifest = package.manifest().expect("manifest");
        let document = roxmltree::Document::parse(&manifest).expect("valid XML");
        assert!(manifest.contains(
            "xmlns:desktop6=\"http://schemas.microsoft.com/appx/manifest/desktop/windows10/6\""
        ));
        assert!(manifest.contains(
            "xmlns:rescap=\"http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities\""
        ));
        assert!(manifest.contains("<rescap:Capability Name=\"runFullTrust\" />"));
        assert!(manifest.contains("<rescap:Capability Name=\"packagedServices\" />"));
        assert!(manifest.contains("<rescap:Capability Name=\"localSystemServices\" />"));
        assert!(
            manifest
                .contains("CN=dev.acme.app, OID.2.25.311729368913984317654407730594956997722=1")
        );

        let application = document
            .descendants()
            .find(|node| node.tag_name().name() == "Application")
            .expect("application");
        assert_eq!(application.attribute("Executable"), Some("acme.exe"));
        assert_eq!(
            application.attribute("EntryPoint"),
            Some("Windows.FullTrustApplication")
        );

        let extension = document
            .descendants()
            .find(|node| {
                node.tag_name().name() == "Extension"
                    && node.attribute("Category") == Some("windows.service")
            })
            .expect("service extension");
        assert_eq!(extension.attribute("Executable"), Some("acme-tunnel.exe"));
        let extensions = extension.parent().expect("application extensions");
        assert_eq!(extensions.tag_name().name(), "Extensions");
        assert_eq!(
            extensions.parent().map(|node| node.tag_name().name()),
            Some("Application")
        );
        let service_node = extension
            .children()
            .find(|node| node.tag_name().name() == "Service")
            .expect("desktop6 service");
        assert_eq!(service_node.attribute("Name"), Some("dev.acme.app.tunnel"));
        assert_eq!(service_node.attribute("StartupType"), Some("auto"));
        assert_eq!(service_node.attribute("StartAccount"), Some("localSystem"));
        assert_eq!(service_node.attribute("Arguments"), Some("--config tunnel"));
    }

    #[test]
    fn manifest_without_services_omits_their_extension_and_capability() {
        let manifest = package(Vec::new(), Vec::new())
            .manifest()
            .expect("manifest");
        roxmltree::Document::parse(&manifest).expect("valid XML");
        assert!(!manifest.contains("windows.service"));
        assert!(!manifest.contains("packagedServices"));
        assert!(!manifest.contains("localSystemServices"));
        assert!(manifest.contains("runFullTrust"));
    }

    fn write_large_archive() -> (tempfile::TempDir, PathBuf, Vec<u8>) {
        let large = (0..70_000)
            .map(|index| u8::try_from(index % 251).expect("modulo keeps the byte in range"))
            .collect::<Vec<_>>();
        let files = vec![
            payload("acme.exe", large.clone()),
            payload("acme-tunnel.exe", b"service".to_vec()),
            payload("Assets/Square44x44Logo.png", b"png".to_vec()),
            payload("Assets/Square150x150Logo.png", b"png".to_vec()),
            payload("resources/empty.bin", Vec::new()),
            payload("resources/città-日本.bin", b"unicode".to_vec()),
        ];
        let dir = tempfile::tempdir().expect("tempdir");
        let path = package(files, vec![service()])
            .write(dir.path())
            .expect("write");
        (dir, path, large)
    }

    #[test]
    fn archive_roundtrips_with_zip64_sentinels_and_no_record_extras() {
        let (_dir, path, large) = write_large_archive();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("dev.acme.app_1.2.3.0_x64.msix")
        );

        let bytes = std::fs::read(&path).expect("package bytes");
        assert_eq!(&bytes[..4], &0x0403_4b50_u32.to_le_bytes());
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), 45);
        let name_len = u16::from_le_bytes([bytes[26], bytes[27]]);
        let extra_len = u16::from_le_bytes([bytes[28], bytes[29]]);
        assert!(name_len > 0);
        assert_eq!(extra_len, 0, "file records must not carry ZIP64 extras");

        let eocd = bytes.len() - 22;
        assert_eq!(&bytes[eocd..eocd + 4], &0x0605_4b50_u32.to_le_bytes());
        assert_eq!(&bytes[eocd + 4..eocd + 20], &[0xff; 16]);
        assert_eq!(
            &bytes[eocd - 20..eocd - 16],
            &0x0706_4b50_u32.to_le_bytes(),
            "ZIP64 locator immediately precedes the sentinel EOCD"
        );
        assert_eq!(
            &bytes[eocd - 76..eocd - 72],
            &0x0606_4b50_u32.to_le_bytes(),
            "ZIP64 EOCD immediately precedes its locator"
        );

        let mut archive =
            zip::ZipArchive::new(File::open(&path).expect("open")).expect("zip reads");
        for name in [
            "[Content_Types].xml",
            "AppxBlockMap.xml",
            "AppxManifest.xml",
            "acme.exe",
            "acme-tunnel.exe",
            "Assets/Square44x44Logo.png",
            "Assets/Square150x150Logo.png",
            "resources/empty.bin",
            "resources/citt%C3%A0-%E6%97%A5%E6%9C%AC.bin",
        ] {
            assert!(archive.by_name(name).is_ok(), "{name}");
        }
        let mut readback = Vec::new();
        archive
            .by_name("acme.exe")
            .expect("exe")
            .read_to_end(&mut readback)
            .expect("read exe");
        assert_eq!(readback, large);
    }

    #[test]
    fn content_types_carry_the_msix_xml_default_and_generated_overrides() {
        let (_dir, path, _) = write_large_archive();
        let mut archive =
            zip::ZipArchive::new(File::open(&path).expect("open")).expect("zip reads");
        let mut content_types = String::new();
        archive
            .by_name("[Content_Types].xml")
            .expect("content types entry")
            .read_to_string(&mut content_types)
            .expect("read content types");
        roxmltree::Document::parse(&content_types).expect("valid content-types XML");
        assert!(content_types.contains(
            "<Default Extension=\"xml\" ContentType=\"application/vnd.ms-appx.manifest+xml\" />"
        ));
        assert!(
            content_types
                .contains("<Default Extension=\"exe\" ContentType=\"application/x-msdownload\" />")
        );
        assert!(!content_types.contains("PartName=\"/AppxManifest.xml\""));
        assert!(content_types.contains(
            "<Override PartName=\"/AppxBlockMap.xml\" ContentType=\"application/vnd.ms-appx.blockmap+xml\" />"
        ));
    }

    #[test]
    fn blockmap_hashes_sizes_and_empty_files_match_the_archive() {
        let (_dir, path, _) = write_large_archive();
        let mut archive =
            zip::ZipArchive::new(File::open(&path).expect("open")).expect("zip reads");
        let mut blockmap = String::new();
        archive
            .by_name("AppxBlockMap.xml")
            .expect("blockmap entry")
            .read_to_string(&mut blockmap)
            .expect("read blockmap");
        let document = roxmltree::Document::parse(&blockmap).expect("valid blockmap XML");
        let entries = document
            .descendants()
            .filter(|node| node.tag_name().name() == "File")
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 7, "manifest plus six payload files");
        assert!(entries.iter().all(|node| {
            node.attribute("Name") != Some("[Content_Types].xml")
                && node.attribute("Name") != Some("AppxBlockMap.xml")
        }));

        for node in &entries {
            let name = node.attribute("Name").expect("file name");
            let zip_name = opc_zip_path(&name.replace('\\', "/"));
            let mut zipped = archive.by_name(&zip_name).expect("blockmap file in zip");
            let mut contents = Vec::new();
            zipped.read_to_end(&mut contents).expect("read file");
            assert_eq!(
                node.attribute("Size")
                    .and_then(|size| size.parse::<u64>().ok()),
                Some(contents.len() as u64),
                "{name} size"
            );
            assert_eq!(
                node.attribute("LfhSize")
                    .and_then(|size| size.parse::<u64>().ok()),
                Some(30 + zip_name.len() as u64),
                "{name} local header size"
            );
            let blocks = node
                .children()
                .filter(|child| child.tag_name().name() == "Block")
                .collect::<Vec<_>>();
            assert_eq!(
                blocks.len(),
                contents.chunks(BLOCK_SIZE).len(),
                "{name} blocks"
            );
            for (block, chunk) in blocks.iter().zip(contents.chunks(BLOCK_SIZE)) {
                assert_eq!(
                    block.attribute("Hash"),
                    Some(BASE64.encode(Sha256::digest(chunk)).as_str()),
                    "{name} block hash"
                );
                assert!(block.attribute("Size").is_some(), "{name} compressed size");
            }
            let compressed_sizes = blocks
                .iter()
                .filter_map(|block| block.attribute("Size"))
                .map(|size| size.parse::<u64>().expect("compressed size"))
                .sum::<u64>();
            assert_eq!(
                compressed_sizes + 2,
                zipped.compressed_size(),
                "{name} compressed blocks leave only the final deflate marker outside the block map"
            );
        }

        let empty = entries
            .iter()
            .find(|node| node.attribute("Name") == Some("resources\\empty.bin"))
            .expect("empty file");
        assert!(
            !empty
                .children()
                .any(|node| node.tag_name().name() == "Block")
        );
    }

    #[cfg(windows)]
    fn makeappx_path() -> Option<PathBuf> {
        let bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
        std::fs::read_dir(bin)
            .ok()?
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path().join("x64").join("makeappx.exe"))
            .filter(|path| path.is_file())
            .max()
    }

    #[cfg(windows)]
    #[test]
    fn makeappx_validates_and_unpacks_the_generated_package() {
        let Some(tool) = makeappx_path() else {
            return;
        };
        let (dir, path, _) = write_large_archive();
        let output_dir = dir.path().join("unpacked");
        let output = crate::toolchain::Host::current()
            .std_command(&tool)
            .expect("makeappx command")
            .arg("unpack")
            .arg("/p")
            .arg(&path)
            .arg("/d")
            .arg(&output_dir)
            .arg("/o")
            .output()
            .expect("makeappx runs");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "makeappx unpack failed\nstdout: {stdout}\nstderr: {stderr}"
        );
        assert!(output_dir.join("AppxManifest.xml").is_file());
        assert!(output_dir.join("AppxBlockMap.xml").is_file());
        assert!(output_dir.join("acme.exe").is_file());
    }

    #[test]
    fn opc_zip_paths_percent_encode_uri_characters() {
        assert_eq!(
            opc_zip_path("resources/città-日本+%.bin"),
            "resources/citt%C3%A0-%E6%97%A5%E6%9C%AC%2B%25.bin"
        );
        assert_eq!(
            opc_zip_path("space name/under_score~ok.txt"),
            "space%20name/under_score~ok.txt"
        );
    }

    #[test]
    fn duplicate_or_reserved_payload_paths_fail_fast() {
        for payload_files in [
            vec![payload("AppxManifest.xml", Vec::new())],
            vec![payload("a.bin", Vec::new()), payload("A.bin", Vec::new())],
            vec![payload("../escape.bin", Vec::new())],
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            assert!(
                package(payload_files, Vec::new())
                    .write(dir.path())
                    .is_err()
            );
        }
    }
}
