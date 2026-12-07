//! deb and rpm packages for a Linux app and the services it declares.
//!
//! The staged app directory installs under `/opt/<bundle id>`, its `share/`
//! tree (desktop entry, icons) under `/usr/share`, a `/usr/bin/<binary>` link
//! points at the app, and each service's systemd unit installs under
//! `/usr/lib/systemd/system`. Installing enables and starts the units, and
//! removing stops and disables them, both only when systemd is running.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use askama::Template as _;
use eyre::{Context as _, bail};
use target_lexicon::Architecture;

pub use crate::platform::LinuxPackageFormat;

/// One path the package installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A file copied from `source`.
    File {
        /// The absolute install path.
        dest: String,
        /// The staged file.
        source: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
    /// A file the packager writes.
    Contents {
        /// The absolute install path.
        dest: String,
        /// The file's bytes.
        bytes: Vec<u8>,
    },
    /// A symbolic link.
    Symlink {
        /// The absolute install path.
        dest: String,
        /// The link's target.
        target: String,
    },
}

impl Entry {
    fn dest(&self) -> &str {
        match self {
            Self::File { dest, .. } | Self::Contents { dest, .. } | Self::Symlink { dest, .. } => {
                dest
            }
        }
    }
}

/// A package's identity and contents.
#[derive(Debug)]
pub struct LinuxPackage {
    /// The package name: the app's bundle identifier.
    pub name: String,
    /// The `[package] version`, with a semver pre-release separator
    /// written as `~`, which both dpkg and rpm sort before the release.
    pub version: String,
    /// The target architecture.
    pub architecture: Architecture,
    /// The first `[package] authors` entry.
    pub maintainer: String,
    /// `[package] license`.
    pub license: String,
    /// `[package] description`.
    pub summary: String,
    /// The installed paths.
    pub entries: Vec<Entry>,
    /// The systemd units installing enables.
    pub units: Vec<String>,
}

/// The installed paths of the staged app directory `runtime_dir` for the
/// app `bundle_id` whose executable is `binary`, plus `units` (unit name,
/// contents) and `policies` (polkit action, policy file).
///
/// # Errors
///
/// Returns an error when the directory cannot be read.
pub fn collect_entries(
    runtime_dir: &Path,
    bundle_id: &str,
    binary: &str,
    units: Vec<(String, String)>,
    policies: Vec<(String, String)>,
) -> eyre::Result<Vec<Entry>> {
    fn walk(dir: &Path, relative: &Path, out: &mut Vec<(PathBuf, PathBuf)>) -> eyre::Result<()> {
        let mut children = std::fs::read_dir(dir)
            .wrap_err_with(|| format!("reading {}", dir.display()))?
            .collect::<Result<Vec<_>, _>>()?;
        children.sort_by_key(std::fs::DirEntry::file_name);
        for child in children {
            let path = child.path();
            let relative = relative.join(child.file_name());
            if child.file_type()?.is_dir() {
                walk(&path, &relative, out)?;
            } else {
                out.push((path, relative));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(runtime_dir, Path::new(""), &mut files)?;
    let app_root = format!("/opt/{bundle_id}");
    let mut entries = Vec::new();
    for (path, relative) in files {
        let relative = relative.to_string_lossy().into_owned();
        let dest = relative.strip_prefix("share/").map_or_else(
            || format!("{app_root}/{relative}"),
            |shared| format!("/usr/share/{shared}"),
        );
        let metadata = std::fs::symlink_metadata(&path)?;
        entries.push(if metadata.file_type().is_symlink() {
            Entry::Symlink {
                dest,
                target: std::fs::read_link(&path)?.to_string_lossy().into_owned(),
            }
        } else {
            // Installed files are root's: executables `0755`, everything
            // else `0644`, whatever umask staged them.
            Entry::File {
                dest,
                source: path,
                mode: if metadata.permissions().mode() & 0o111 == 0 {
                    0o644
                } else {
                    0o755
                },
            }
        });
    }
    entries.push(Entry::Symlink {
        dest: format!("/usr/bin/{binary}"),
        target: format!("{app_root}/{binary}"),
    });
    for (unit, contents) in units {
        entries.push(Entry::Contents {
            dest: format!("/usr/lib/systemd/system/{unit}"),
            bytes: contents.into_bytes(),
        });
    }
    for (action, policy) in policies {
        entries.push(Entry::Contents {
            dest: format!("/usr/share/polkit-1/actions/{action}.policy"),
            bytes: policy.into_bytes(),
        });
    }
    Ok(entries)
}

/// A semver version as dpkg and rpm order it: the pre-release separator
/// `-` becomes `~`, which sorts before the release in both (rpm forbids `-`
/// in a version).
#[must_use]
pub fn package_version(semver: &str) -> String {
    semver.replacen('-', "~", 1)
}

#[derive(askama::Template)]
#[template(path = "linux/control.tpl", escape = "none")]
struct ControlTemplate<'a> {
    name: &'a str,
    version: &'a str,
    arch: &'a str,
    maintainer: &'a str,
    summary: &'a str,
}

#[derive(askama::Template)]
#[template(path = "linux/post_install.sh.tpl", escape = "none")]
struct PostInstallTemplate<'a> {
    units: &'a [String],
}

#[derive(askama::Template)]
#[template(path = "linux/pre_remove.sh.tpl", escape = "none")]
struct PreRemoveTemplate<'a> {
    units: &'a [String],
    /// The shell test for a removal rather than an upgrade: dpkg passes
    /// `remove` to `prerm`, rpm passes the count of remaining installs to
    /// `%preun`.
    removing: &'a str,
}

#[derive(askama::Template)]
#[template(path = "linux/post_remove.sh.tpl", escape = "none")]
struct PostRemoveTemplate;

/// The install and removal scripts: none without units.
struct Scripts {
    post_install: String,
    pre_remove: String,
    post_remove: String,
}

fn scripts(units: &[String], removing: &str) -> eyre::Result<Option<Scripts>> {
    if units.is_empty() {
        return Ok(None);
    }
    Ok(Some(Scripts {
        post_install: PostInstallTemplate { units }.render()?,
        pre_remove: PreRemoveTemplate { units, removing }.render()?,
        post_remove: PostRemoveTemplate.render()?,
    }))
}

impl LinuxPackage {
    /// Writes the package as `format` into `dir`, returning its path.
    ///
    /// # Errors
    ///
    /// Returns an error for [`LinuxPackageFormat::Dir`], an architecture the
    /// format has no name for, or a write failure.
    pub fn write(&self, format: LinuxPackageFormat, dir: &Path) -> eyre::Result<PathBuf> {
        match format {
            LinuxPackageFormat::Deb => self.write_deb(dir),
            LinuxPackageFormat::Rpm => self.write_rpm(dir),
            LinuxPackageFormat::Dir => bail!("a directory output is not a package"),
        }
    }

    /// The Debian architecture name (`dpkg-architecture -L`).
    fn deb_arch(&self) -> eyre::Result<&'static str> {
        Ok(match self.architecture {
            Architecture::X86_64 => "amd64",
            Architecture::Aarch64(_) => "arm64",
            other => bail!("no Debian architecture name for {other}"),
        })
    }

    /// The RPM architecture name (`rpm --eval %_arch`).
    fn rpm_arch(&self) -> eyre::Result<&'static str> {
        Ok(match self.architecture {
            Architecture::X86_64 => "x86_64",
            Architecture::Aarch64(_) => "aarch64",
            other => bail!("no RPM architecture name for {other}"),
        })
    }

    fn write_deb(&self, dir: &Path) -> eyre::Result<PathBuf> {
        let arch = self.deb_arch()?;
        let control = ControlTemplate {
            name: &self.name,
            version: &self.version,
            arch,
            maintainer: &self.maintainer,
            summary: &self.summary,
        }
        .render()?;
        let mut control_files = vec![("control", control.into_bytes(), 0o644)];
        if let Some(scripts) = scripts(&self.units, "[ \"$1\" = remove ]")? {
            control_files.push(("postinst", scripts.post_install.into_bytes(), 0o755));
            control_files.push(("prerm", scripts.pre_remove.into_bytes(), 0o755));
            control_files.push(("postrm", scripts.post_remove.into_bytes(), 0o755));
        }
        let mut control_tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (name, bytes, mode) in control_files {
            append_bytes(&mut control_tar, &format!("./{name}"), &bytes, mode)?;
        }
        let control_tar = control_tar.into_inner()?.finish()?;

        let mut data_tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let mut directories = std::collections::BTreeSet::new();
        for entry in &self.entries {
            let mut parent = Path::new(entry.dest()).parent();
            let mut missing = Vec::new();
            while let Some(directory) = parent.filter(|p| *p != Path::new("/")) {
                if directories.insert(directory.to_path_buf()) {
                    missing.push(directory.to_path_buf());
                }
                parent = directory.parent();
            }
            for directory in missing.into_iter().rev() {
                let mut header = tar_header(tar::EntryType::Directory, 0o755, 0);
                data_tar.append_data(
                    &mut header,
                    format!(".{}/", directory.display()),
                    std::io::empty(),
                )?;
            }
            match entry {
                Entry::File { dest, source, mode } => {
                    let bytes = std::fs::read(source)
                        .wrap_err_with(|| format!("reading {}", source.display()))?;
                    append_bytes(&mut data_tar, &format!(".{dest}"), &bytes, *mode)?;
                }
                Entry::Contents { dest, bytes } => {
                    append_bytes(&mut data_tar, &format!(".{dest}"), bytes, 0o644)?;
                }
                Entry::Symlink { dest, target } => {
                    let mut header = tar_header(tar::EntryType::Symlink, 0o777, 0);
                    data_tar.append_link(&mut header, format!(".{dest}"), target)?;
                }
            }
        }
        let data_tar = data_tar.into_inner()?.finish()?;

        let path = dir.join(format!("{}_{}_{arch}.deb", self.name, self.version));
        let mut archive = ar::Builder::new(std::fs::File::create(&path)?);
        for (name, bytes) in [
            ("debian-binary", b"2.0\n".to_vec()),
            ("control.tar.gz", control_tar),
            ("data.tar.gz", data_tar),
        ] {
            let mut header = ar::Header::new(name.as_bytes().to_vec(), bytes.len() as u64);
            header.set_mode(0o100_644);
            archive.append(&header, bytes.as_slice())?;
        }
        archive.into_inner()?.flush()?;
        Ok(path)
    }

    fn write_rpm(&self, dir: &Path) -> eyre::Result<PathBuf> {
        let arch = self.rpm_arch()?;
        let mut builder = rpm::PackageBuilder::new(
            &self.name,
            &self.version,
            &self.license,
            arch,
            &self.summary,
        );
        builder
            .description(self.summary.clone())
            .packager(self.maintainer.clone())
            .using_config(
                rpm::BuildConfig::default().compression(rpm::CompressionWithLevel::Gzip(9)),
            );
        for entry in &self.entries {
            match entry {
                Entry::File { dest, source, mode } => {
                    builder.with_file(
                        source,
                        rpm::FileOptions::new(dest.clone())
                            .permissions(u16::try_from(*mode).wrap_err("file mode")?),
                    )?;
                }
                Entry::Contents { dest, bytes } => {
                    builder.with_file_contents(
                        bytes.clone(),
                        rpm::FileOptions::new(dest.clone()).permissions(0o644),
                    )?;
                }
                Entry::Symlink { dest, target } => {
                    builder
                        .with_symlink(rpm::FileOptions::symlink(dest.clone(), target.clone()))?;
                }
            }
        }
        // rpm removes only the paths a package lists: the package owns the
        // app's directory tree under `/opt`, never a shared system directory.
        let app_root = format!("/opt/{}", self.name);
        let owned: std::collections::BTreeSet<&Path> = self
            .entries
            .iter()
            .flat_map(|entry| Path::new(entry.dest()).ancestors().skip(1))
            .filter(|directory| directory.starts_with(&app_root))
            .collect();
        for directory in owned {
            builder.with_dir_entry(
                rpm::FileOptions::dir(directory.to_string_lossy().into_owned()).permissions(0o755),
            )?;
        }
        if let Some(scripts) = scripts(&self.units, "[ \"$1\" -eq 0 ]")? {
            builder
                .post_install_script(scripts.post_install)
                .pre_uninstall_script(scripts.pre_remove)
                .post_uninstall_script(scripts.post_remove);
        }
        let path = dir.join(format!("{}-{}-1.{arch}.rpm", self.name, self.version));
        builder.build()?.write_file(&path)?;
        Ok(path)
    }
}

/// A root-owned header with a fixed modification time, so the package is
/// reproducible.
fn tar_header(kind: tar::EntryType, mode: u32, size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(size);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header
}

fn append_bytes<W: std::io::Write>(
    archive: &mut tar::Builder<W>,
    path: &str,
    bytes: &[u8],
    mode: u32,
) -> eyre::Result<()> {
    let mut header = tar_header(tar::EntryType::Regular, mode, bytes.len() as u64);
    archive.append_data(&mut header, path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use super::*;

    fn package(dir: &Path) -> LinuxPackage {
        let staged = dir.join("staged");
        std::fs::create_dir_all(staged.join("share/applications")).expect("staged dir");
        std::fs::write(staged.join("acme"), b"\x7fELF app").expect("app");
        std::fs::set_permissions(staged.join("acme"), std::fs::Permissions::from_mode(0o755))
            .expect("mode");
        std::fs::write(
            staged.join("share/applications/dev.acme.app.desktop"),
            b"[Desktop Entry]\n",
        )
        .expect("desktop entry");
        let units = vec![(
            "dev.acme.app.tunnel.service".to_owned(),
            "[Unit]\nDescription=VPN tunnel\n".to_owned(),
        )];
        LinuxPackage {
            name: "dev.acme.app".to_owned(),
            version: package_version("1.2.0-beta.1"),
            architecture: Architecture::X86_64,
            maintainer: "Acme <dev@acme.dev>".to_owned(),
            license: "MIT".to_owned(),
            summary: "Acme VPN".to_owned(),
            entries: collect_entries(
                &staged,
                "dev.acme.app",
                "acme",
                units,
                vec![(
                    "dev.acme.app.tunnel".to_owned(),
                    "<policyconfig/>\n".to_owned(),
                )],
            )
            .expect("entries"),
            units: vec!["dev.acme.app.tunnel.service".to_owned()],
        }
    }

    #[test]
    fn entries_place_the_app_share_link_and_units() {
        let dir = tempfile::tempdir().expect("dir");
        let dests: Vec<String> = package(dir.path())
            .entries
            .iter()
            .map(|entry| entry.dest().to_owned())
            .collect();
        assert_eq!(
            dests,
            [
                "/opt/dev.acme.app/acme",
                "/usr/share/applications/dev.acme.app.desktop",
                "/usr/bin/acme",
                "/usr/lib/systemd/system/dev.acme.app.tunnel.service",
                "/usr/share/polkit-1/actions/dev.acme.app.tunnel.policy",
            ]
        );
    }

    #[test]
    fn the_deb_carries_control_scripts_and_data() {
        let dir = tempfile::tempdir().expect("dir");
        let path = package(dir.path())
            .write(LinuxPackageFormat::Deb, dir.path())
            .expect("deb");
        assert!(
            path.ends_with("dev.acme.app_1.2.0~beta.1_amd64.deb"),
            "{}",
            path.display()
        );
        let mut archive = ar::Archive::new(std::fs::File::open(&path).expect("open"));
        let mut members = Vec::new();
        while let Some(member) = archive.next_entry() {
            let mut member = member.expect("member");
            let name = String::from_utf8(member.header().identifier().to_vec()).expect("name");
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes).expect("read");
            members.push((name, bytes));
        }
        assert_eq!(members[0], ("debian-binary".to_owned(), b"2.0\n".to_vec()));
        let paths = |bytes: &[u8]| -> Vec<(String, String)> {
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
            archive
                .entries()
                .expect("entries")
                .map(|entry| {
                    let mut entry = entry.expect("entry");
                    let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
                    let mut text = String::new();
                    let _ = entry.read_to_string(&mut text);
                    (path, text)
                })
                .collect()
        };
        let control = paths(&members[1].1);
        assert_eq!(control[0].0, "control");
        assert!(
            control[0].1.contains("Version: 1.2.0~beta.1\n"),
            "{}",
            control[0].1
        );
        assert!(
            control[0].1.contains("Architecture: amd64\n"),
            "{}",
            control[0].1
        );
        let postinst = &control
            .iter()
            .find(|(path, _)| path == "postinst")
            .expect("postinst")
            .1;
        assert!(
            postinst.contains("systemctl enable --now dev.acme.app.tunnel.service"),
            "{postinst}"
        );
        let prerm = &control
            .iter()
            .find(|(path, _)| path == "prerm")
            .expect("prerm")
            .1;
        assert!(prerm.contains("[ \"$1\" = remove ]"), "{prerm}");
        let data: Vec<String> = paths(&members[2].1)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        for expected in [
            "opt/dev.acme.app/acme",
            "usr/bin/acme",
            "usr/lib/systemd/system/dev.acme.app.tunnel.service",
        ] {
            assert!(
                data.iter().any(|path| path == expected),
                "{expected}: {data:?}"
            );
        }
    }

    #[test]
    fn the_rpm_carries_files_and_scripts() {
        let dir = tempfile::tempdir().expect("dir");
        let path = package(dir.path())
            .write(LinuxPackageFormat::Rpm, dir.path())
            .expect("rpm");
        assert!(
            path.ends_with("dev.acme.app-1.2.0~beta.1-1.x86_64.rpm"),
            "{}",
            path.display()
        );
        let rpm = rpm::Package::open(&path).expect("the rpm reads back");
        let paths: Vec<String> = rpm
            .metadata
            .get_file_paths()
            .expect("paths")
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        assert!(
            paths.contains(&"/opt/dev.acme.app/acme".to_owned()),
            "{paths:?}"
        );
        assert!(paths.contains(&"/usr/bin/acme".to_owned()), "{paths:?}");
        assert!(paths.contains(&"/opt/dev.acme.app".to_owned()), "{paths:?}");
        assert!(
            !paths.contains(&"/usr/share/applications".to_owned()),
            "{paths:?}"
        );
        let post = rpm.metadata.get_post_install_script().expect("%post");
        assert!(
            post.script
                .contains("systemctl enable --now dev.acme.app.tunnel.service")
        );
        let preun = rpm.metadata.get_pre_uninstall_script().expect("%preun");
        assert!(preun.script.contains("[ \"$1\" -eq 0 ]"));
    }
}
