//! Volumes (`-v HOST:CONTAINER:ro`) for Linux containers.
//!
//! A Linux container runs in its own VM, so a host folder can't be bind
//! mounted (Renku's QEMU has no 9p/virtiofs host side). Instead the folder is
//! copied in, read-only: `prepare_volumes` packs each host folder into a
//! plain tar on a raw disk file (no padding: BFS has no sparse files) that the
//! launcher attaches read-only as `/dev/vdc`, `/dev/vdd`, ... in order; the
//! guest unpacks it into a tmpfs and mounts that read-only at the target.
//! Nothing is ever copied back, so the host folder is never written.
//! Read-write volumes are refused (`require_readonly`).
//!
//! API used by the launcher (src/vmrun.rs):
//!
//! ```ignore
//! pub struct VmVolume { pub host, pub target, pub disk, pub dev }
//! impl VmVolume { pub fn config_entry(&self) -> serde_json::Value }
//! pub fn require_readonly(mounts: &[MountSpec]) -> Result<()>
//! pub fn prepare_volumes(work_dir: &Path, mounts: &[MountSpec], first_dev: usize, store_root: &Path) -> Result<Vec<VmVolume>>
//! pub fn dev_name(index: usize) -> String   // 0 -> "vda", 2 -> "vdc"
//! ```

use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tar::{Builder, EntryType, Header};

use crate::container::MountSpec;

#[derive(Clone, Debug)]
pub struct VmVolume {
    /// The host folder (canonical).
    pub host: PathBuf,
    /// Absolute path in the container.
    pub target: String,
    /// Raw disk file holding the tar (attached read-only).
    pub disk: PathBuf,
    /// Guest device name, e.g. "vdc".
    pub dev: String,
}

impl VmVolume {
    pub fn config_entry(&self) -> serde_json::Value {
        serde_json::json!({
            "dev": self.dev,
            "target": self.target,
            "readonly": true,
        })
    }
}

/// Guest device name of the disk at `index` (0 = vda).
pub fn dev_name(index: usize) -> String {
    let letters = b"abcdefghijklmnopqrstuvwxyz";
    if index < 26 {
        format!("vd{}", letters[index] as char)
    } else {
        format!(
            "vd{}{}",
            letters[index / 26 - 1] as char,
            letters[index % 26] as char
        )
    }
}

/// Linux containers only get read-only volumes.
pub fn require_readonly(mounts: &[MountSpec]) -> Result<()> {
    if let Some(mount) = mounts.iter().find(|mount| !mount.readonly) {
        bail!(
            "Linux containers only support read-only volumes (-v {}:{}:ro); \
             changes made in the container stay on its own disk",
            mount.source,
            mount.target
        );
    }
    Ok(())
}

/// Pack each volume's host folder into a disk file below `work_dir`.
/// `first_dev` is the index of the first free virtio disk (2 = vdc).
/// `store_root` (kire's store) is never packed: a volume inside it is
/// refused, and a volume containing it leaves it out.
pub fn prepare_volumes(
    work_dir: &Path,
    mounts: &[MountSpec],
    first_dev: usize,
    store_root: &Path,
) -> Result<Vec<VmVolume>> {
    require_readonly(mounts)?;
    if mounts.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(work_dir).with_context(|| format!("creating {}", work_dir.display()))?;
    let store = fs::canonicalize(store_root).unwrap_or_else(|_| store_root.to_path_buf());
    let mut volumes = Vec::new();
    for (i, mount) in mounts.iter().enumerate() {
        let host = fs::canonicalize(&mount.source)
            .with_context(|| format!("volume source does not exist: {}", mount.source))?;
        if !host.is_dir() {
            bail!(
                "volumes of Linux containers must be directories: {}",
                mount.source
            );
        }
        if host.starts_with(&store) {
            bail!(
                "volume {} is inside kire's store ({})",
                mount.source,
                store.display()
            );
        }
        let disk = work_dir.join(format!("vol{i}.raw"));
        write_volume_disk(&host, &disk, Some(&store))
            .with_context(|| format!("packing volume {}", host.display()))?;
        volumes.push(VmVolume {
            host,
            target: mount.target.clone(),
            disk,
            dev: dev_name(first_dev + i),
        });
    }
    Ok(volumes)
}

/// Write `host` as a tar to `disk`, leaving out `skip`. No padding (BFS has
/// no sparse files: it would all be written); a tar is a whole number of
/// 512-byte blocks, as a disk must be.
fn write_volume_disk(host: &Path, disk: &Path, skip: Option<&Path>) -> Result<()> {
    let file = File::create(disk).with_context(|| format!("creating {}", disk.display()))?;
    let mut builder = Builder::new(BufWriter::new(file));
    builder.follow_symlinks(false);
    pack_dir(&mut builder, host, Path::new(""), skip)?;
    builder
        .into_inner()?
        .into_inner()
        .map_err(|err| err.into_error())?;
    Ok(())
}

fn pack_dir<W: Write>(
    builder: &mut Builder<W>,
    root: &Path,
    rel: &Path,
    skip: Option<&Path>,
) -> Result<()> {
    let dir = root.join(rel);
    let mut entries = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let rel = rel.join(entry.file_name());
        let full = root.join(&rel);
        if skip == Some(full.as_path()) {
            eprintln!(
                "kire: note: leaving kire's store ({}) out of the volume",
                full.display()
            );
            continue;
        }
        let meta =
            fs::symlink_metadata(&full).with_context(|| format!("stat {}", full.display()))?;
        let mut header = Header::new_gnu();
        header.set_mode(meta.permissions().mode() & 0o7777);
        header.set_uid(meta.uid() as u64);
        header.set_gid(meta.gid() as u64);
        header.set_mtime(meta.mtime().max(0) as u64);
        let kind = meta.file_type();
        if kind.is_symlink() {
            header.set_entry_type(EntryType::Symlink);
            header.set_size(0);
            let target = fs::read_link(&full)?;
            builder.append_link(&mut header, &rel, &target)?;
        } else if kind.is_dir() {
            header.set_entry_type(EntryType::Directory);
            header.set_size(0);
            builder.append_data(&mut header, &rel, io::empty())?;
            pack_dir(builder, root, &rel, skip)?;
        } else if kind.is_file() {
            header.set_entry_type(EntryType::Regular);
            header.set_size(meta.len());
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&full)
                .with_context(|| format!("opening {}", full.display()))?;
            // Exactly the size in the header, even if the file grows or
            // shrinks while it is read.
            let data = file.take(meta.len()).chain(io::repeat(0)).take(meta.len());
            builder.append_data(&mut header, &rel, data)?;
        } else {
            eprintln!(
                "kire: warning: skipping special file {} in volume",
                full.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tar::Archive;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kire-vmvol-{name}-{}", crate::util::random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn entry_names(disk: &Path) -> Vec<(String, EntryType, u32)> {
        let mut archive = Archive::new(File::open(disk).unwrap());
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    String::from_utf8_lossy(&entry.path_bytes()).to_string(),
                    entry.header().entry_type(),
                    entry.header().mode().unwrap(),
                )
            })
            .collect()
    }

    fn mount(source: &Path, target: &str, readonly: bool) -> MountSpec {
        MountSpec {
            source: source.to_string_lossy().to_string(),
            target: target.into(),
            readonly,
        }
    }

    #[test]
    fn dev_names() {
        assert_eq!(dev_name(0), "vda");
        assert_eq!(dev_name(2), "vdc");
        assert_eq!(dev_name(25), "vdz");
        assert_eq!(dev_name(26), "vdaa");
    }

    #[test]
    fn packs_files_dirs_symlinks_and_modes() {
        let src = temp_dir("pack");
        fs::create_dir(src.join("sub")).unwrap();
        fs::write(src.join("sub/run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("sub/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();
        let work = temp_dir("packwork");
        let mounts = vec![mount(&src, "/work", true)];
        let vols = prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent")).unwrap();
        assert_eq!(vols[0].dev, "vdc");
        assert_eq!(
            vols[0].config_entry(),
            serde_json::json!({"dev":"vdc","target":"/work","readonly":true})
        );
        let names = entry_names(&vols[0].disk);
        assert!(names.contains(&("a.txt".into(), EntryType::Regular, 0o644)));
        assert!(names.contains(&("sub/run.sh".into(), EntryType::Regular, 0o755)));
        assert!(names
            .iter()
            .any(|(n, k, _)| n == "link" && *k == EntryType::Symlink));
        // No padding (BFS would write it all).
        let len = fs::metadata(&vols[0].disk).unwrap().len();
        assert!(len % 512 == 0 && len < 16 * 1024, "{len}");
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&work).ok();
    }

    #[test]
    fn read_write_volumes_are_refused() {
        let src = temp_dir("rw");
        let work = temp_dir("rwwork");
        let mounts = vec![mount(&src, "/a", true), mount(&src, "/data", false)];
        let err = prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("only support read-only volumes"), "{msg}");
        assert!(msg.contains(":/data:ro"), "{msg}");
        assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&work).ok();
    }

    #[test]
    fn store_inside_a_volume_is_left_out() {
        let home = temp_dir("home");
        fs::write(home.join("notes.txt"), b"x").unwrap();
        let store = home.join("store");
        let work = store.join("containers/c1/vol");
        fs::create_dir_all(&work).unwrap();
        let vols = prepare_volumes(&work, &[mount(&home, "/root", true)], 2, &store).unwrap();
        let names: Vec<String> = entry_names(&vols[0].disk)
            .into_iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(names, vec!["notes.txt"]);
        // A volume inside the store is refused.
        let inside = [mount(&store.join("containers"), "/x", true)];
        let err = prepare_volumes(&work, &inside, 2, &store).unwrap_err();
        assert!(
            format!("{err:#}").contains("inside kire's store"),
            "{err:#}"
        );
        fs::remove_dir_all(&home).ok();
    }
}
