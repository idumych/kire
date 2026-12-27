//! Volumes (`-v HOST:CONTAINER[:ro]`) for Linux containers.
//!
//! A Linux container runs in its own VM, so a host folder can't be bind
//! mounted. Instead it is copied in and, for read-write volumes, copied back:
//!
//! - `prepare_volumes` packs each host folder into a plain tar at byte 0 of a
//!   raw disk file (zero padded, with room to grow) that the launcher attaches
//!   as `/dev/vdc`, `/dev/vdd`, ... in order; `VmVolume::config_entry` is the
//!   matching entry for the config's `"volumes"` list.
//! - When the command ends, the guest writes rw volumes back to the start of
//!   the same disk: ASCII `KIREVOL1`, a little-endian u64 length N, then N
//!   bytes of uncompressed tar with paths relative to the volume root.
//! - `finish_volumes` (after QEMU exited) syncs that tar into the host
//!   folder: creates, overwrites and deletes files. Paths that are absolute or
//!   contain `..` make it refuse the whole tar, and it never follows a symlink
//!   while writing, so nothing outside the folder is touched.
//!
//! API used by the launcher (src/vmrun.rs):
//!
//! ```ignore
//! pub struct VmVolume { pub host, pub target, pub readonly, pub disk, pub dev }
//! impl VmVolume { pub fn config_entry(&self) -> serde_json::Value }
//! pub fn prepare_volumes(work_dir: &Path, mounts: &[MountSpec], first_dev: usize) -> Result<Vec<VmVolume>>
//! pub fn finish_volumes(volumes: &[VmVolume]) -> Result<()>
//! // Same, when only the container dir and mounts are at hand:
//! pub fn finish_mounts(work_dir: &Path, mounts: &[MountSpec]) -> Result<()>
//! pub fn dev_name(index: usize) -> String   // 0 -> "vda", 2 -> "vdc"
//! ```

use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header};

use crate::container::MountSpec;

/// Magic the guest writes before a read-write volume's tar.
pub const RETURN_MAGIC: &[u8; 8] = b"KIREVOL1";
const MIB: u64 = 1024 * 1024;
/// Minimum free room on a volume disk for the guest to write the folder back.
const MIN_SLACK: u64 = 64 * MIB;

#[derive(Clone, Debug)]
pub struct VmVolume {
    /// The host folder (canonical).
    pub host: PathBuf,
    /// Absolute path in the container.
    pub target: String,
    pub readonly: bool,
    /// Raw disk file to attach (`format=raw`, read-only when `readonly`).
    pub disk: PathBuf,
    /// Guest device name, e.g. "vdc".
    pub dev: String,
}

impl VmVolume {
    pub fn config_entry(&self) -> serde_json::Value {
        serde_json::json!({
            "dev": self.dev,
            "target": self.target,
            "readonly": self.readonly,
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

/// Pack each volume's host folder into a disk file below `work_dir`.
/// `first_dev` is the index of the first free virtio disk (2 = vdc).
pub fn prepare_volumes(
    work_dir: &Path,
    mounts: &[MountSpec],
    first_dev: usize,
) -> Result<Vec<VmVolume>> {
    if mounts.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(work_dir).with_context(|| format!("creating {}", work_dir.display()))?;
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
        let disk = work_dir.join(format!("vol{i}.raw"));
        write_volume_disk(&host, &disk)
            .with_context(|| format!("packing volume {}", host.display()))?;
        volumes.push(VmVolume {
            host,
            target: mount.target.clone(),
            readonly: mount.readonly,
            disk,
            dev: dev_name(first_dev + i),
        });
    }
    Ok(volumes)
}

/// `finish_volumes` for the volumes `prepare_volumes(work_dir, mounts, _)`
/// made (the device names don't matter here).
pub fn finish_mounts(work_dir: &Path, mounts: &[MountSpec]) -> Result<()> {
    let volumes: Vec<VmVolume> = mounts
        .iter()
        .enumerate()
        .map(|(i, mount)| VmVolume {
            host: fs::canonicalize(&mount.source).unwrap_or_else(|_| PathBuf::from(&mount.source)),
            target: mount.target.clone(),
            readonly: mount.readonly,
            disk: work_dir.join(format!("vol{i}.raw")),
            dev: String::new(),
        })
        .filter(|volume| volume.disk.is_file())
        .collect();
    finish_volumes(&volumes)
}

/// Sync read-write volumes back into their host folders and delete the disk
/// files. Tries every volume and reports the first error.
pub fn finish_volumes(volumes: &[VmVolume]) -> Result<()> {
    let mut first_err = None;
    for volume in volumes {
        if !volume.readonly {
            if let Err(err) = copy_back(volume) {
                eprintln!(
                    "kire: warning: volume {} was not copied back: {err:#}",
                    volume.host.display()
                );
                first_err.get_or_insert(err);
            }
        }
        let _ = fs::remove_file(&volume.disk);
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn copy_back(volume: &VmVolume) -> Result<()> {
    match read_returned_tar(&volume.disk)? {
        Some(tar) => sync_tar_into(&volume.host, tar),
        None => bail!("the container did not write it back (did the VM stop cleanly?)"),
    }
}

/// Write `host` as a tar at the start of `disk`, padded with room to grow.
pub fn write_volume_disk(host: &Path, disk: &Path) -> Result<()> {
    let file = File::create(disk).with_context(|| format!("creating {}", disk.display()))?;
    let mut builder = Builder::new(BufWriter::new(file));
    builder.follow_symlinks(false);
    pack_dir(&mut builder, host, Path::new(""))?;
    let file = builder
        .into_inner()?
        .into_inner()
        .map_err(|err| err.into_error())?;
    let used = file.metadata()?.len();
    let size = used.div_ceil(MIB) * MIB + used.max(MIN_SLACK).div_ceil(MIB) * MIB;
    file.set_len(size)?;
    Ok(())
}

fn pack_dir<W: Write>(builder: &mut Builder<W>, root: &Path, rel: &Path) -> Result<()> {
    let dir = root.join(rel);
    let mut entries = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let rel = rel.join(entry.file_name());
        let full = root.join(&rel);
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
            pack_dir(builder, root, &rel)?;
        } else if kind.is_file() {
            header.set_entry_type(EntryType::Regular);
            header.set_size(meta.len());
            let file = File::open(&full).with_context(|| format!("opening {}", full.display()))?;
            builder.append_data(&mut header, &rel, file)?;
        } else {
            eprintln!(
                "kire: warning: skipping special file {} in volume",
                full.display()
            );
        }
    }
    Ok(())
}

/// The tar the guest wrote back, or None if the disk has no `KIREVOL1` header.
pub fn read_returned_tar(disk: &Path) -> Result<Option<io::Take<BufReader<File>>>> {
    let mut file = File::open(disk).with_context(|| format!("opening {}", disk.display()))?;
    let total = file.metadata()?.len();
    let mut head = [0u8; 16];
    if total < 16 {
        return Ok(None);
    }
    file.read_exact(&mut head)?;
    if &head[..8] != RETURN_MAGIC {
        return Ok(None);
    }
    let len = u64::from_le_bytes(head[8..16].try_into().unwrap());
    if len > total - 16 {
        bail!("volume disk {} has a bad length {len}", disk.display());
    }
    file.seek(SeekFrom::Start(16))?;
    Ok(Some(BufReader::new(file).take(len)))
}

/// Relative, normalized path of a tar entry, or an error for absolute or
/// `..` paths. None for the root itself (".", "./").
fn entry_rel(raw: &[u8]) -> Result<Option<PathBuf>> {
    let path = Path::new(std::ffi::OsStr::from_bytes(raw));
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => bail!(
                "refusing volume tar with unsafe path {}",
                String::from_utf8_lossy(raw)
            ),
        }
    }
    Ok(if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    })
}

/// Make `dest` (a host folder) match the tar: entries are created or
/// overwritten, anything not in the tar is deleted. All paths are checked
/// before anything is changed.
pub fn sync_tar_into<R: Read>(dest: &Path, tar: R) -> Result<()> {
    // Spool to a temp file first: two passes (check, then apply).
    let mut spool = tempfile_in(dest.parent().unwrap_or(dest))?;
    let mut tar = tar;
    io::copy(&mut tar, &mut spool.1)?;
    let result = sync_spooled(dest, &mut spool.1);
    let _ = fs::remove_file(&spool.0);
    result
}

fn tempfile_in(dir: &Path) -> Result<(PathBuf, File)> {
    let name = format!(".kire-vol-{}.tar", crate::util::random_hex(6));
    let open = |path: PathBuf| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map(|file| (path, file))
    };
    // The parent may not be writable; fall back to the system temp dir.
    open(dir.join(&name))
        .or_else(|_| open(std::env::temp_dir().join(&name)))
        .with_context(|| format!("creating a temp file for {}", dir.display()))
}

fn sync_spooled(dest: &Path, spool: &mut File) -> Result<()> {
    // Pass 1: validate paths, collect what the tar holds.
    spool.seek(SeekFrom::Start(0))?;
    let mut keep: BTreeSet<PathBuf> = BTreeSet::new();
    {
        let mut archive = Archive::new(&mut *spool);
        for entry in archive.entries()? {
            let entry = entry?;
            let Some(rel) = entry_rel(&entry.path_bytes())? else {
                continue;
            };
            if let Some(link) = entry.link_name_bytes() {
                if entry.header().entry_type() == EntryType::Link {
                    let Some(_) = entry_rel(&link)? else {
                        bail!("refusing volume tar with a hard link to its root");
                    };
                }
            }
            for ancestor in rel.ancestors() {
                if ancestor.as_os_str().is_empty() {
                    break;
                }
                keep.insert(ancestor.to_path_buf());
            }
        }
    }

    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    // Pass 2: apply.
    spool.seek(SeekFrom::Start(0))?;
    let mut archive = Archive::new(&mut *spool);
    let mut dir_modes: Vec<(PathBuf, u32, i64)> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let Some(rel) = entry_rel(&entry.path_bytes())? else {
            continue;
        };
        let parent = ensure_parent(dest, &rel)?;
        let full = parent.join(rel.file_name().unwrap());
        let header = entry.header();
        let mode = header.mode().unwrap_or(0o644) & 0o7777;
        let mtime = header.mtime().unwrap_or(0) as i64;
        let kind = header.entry_type();
        let existing = fs::symlink_metadata(&full).ok();
        match kind {
            EntryType::Directory => {
                match existing {
                    Some(meta) if meta.is_dir() => {}
                    Some(_) => {
                        fs::remove_file(&full)?;
                        fs::create_dir(&full)?;
                    }
                    None => fs::create_dir(&full)?,
                }
                // Keep it writable while filling it; final mode set at the end.
                fs::set_permissions(&full, fs::Permissions::from_mode(0o700 | mode))?;
                dir_modes.push((full, mode, mtime));
            }
            EntryType::Symlink => {
                remove_existing(&full, existing)?;
                let target = entry
                    .link_name()?
                    .context("symlink without a target")?
                    .into_owned();
                std::os::unix::fs::symlink(&target, &full)
                    .with_context(|| format!("creating symlink {}", full.display()))?;
            }
            EntryType::Link => {
                let link = entry_rel(&entry.link_name_bytes().unwrap_or_default())?
                    .context("hard link without a target")?;
                let source_parent = ensure_parent(dest, &link)?;
                let source = source_parent.join(link.file_name().unwrap());
                let meta = fs::symlink_metadata(&source)
                    .with_context(|| format!("hard link target {} missing", link.display()))?;
                if !meta.is_file() {
                    bail!("hard link target {} is not a file", link.display());
                }
                remove_existing(&full, existing)?;
                fs::copy(&source, &full)?;
            }
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                remove_existing(&full, existing.filter(|meta| !meta.is_file()))?;
                // Write through a temp name, so a symlink placed at `full`
                // between check and write can't redirect us.
                let tmp = parent.join(format!(".kire-tmp-{}", crate::util::random_hex(6)));
                let mut out = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)
                    .with_context(|| format!("creating {}", tmp.display()))?;
                io::copy(&mut entry, &mut out)?;
                drop(out);
                fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
                set_mtime(&tmp, mtime);
                fs::rename(&tmp, &full).with_context(|| format!("writing {}", full.display()))?;
            }
            _ => {
                // Devices, fifos: not meaningful in a host folder.
                continue;
            }
        }
    }

    // Delete what the container removed.
    delete_missing(dest, Path::new(""), &keep)?;

    for (dir, mode, mtime) in dir_modes.into_iter().rev() {
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode))?;
        set_mtime(&dir, mtime);
    }
    Ok(())
}

/// Make sure every ancestor of `rel` below `root` is a real directory (never
/// a symlink: a symlink or file there is replaced by a directory). Returns
/// the host path of the parent.
fn ensure_parent(root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut current = root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for component in parent.components() {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    fs::remove_file(&current)?;
                    fs::create_dir(&current)?;
                }
                Err(_) => fs::create_dir(&current)
                    .with_context(|| format!("creating {}", current.display()))?,
            }
        }
    }
    Ok(current)
}

fn remove_existing(path: &Path, existing: Option<fs::Metadata>) -> Result<()> {
    match existing {
        Some(meta) if meta.is_dir() => {
            fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?
        }
        Some(_) => fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?,
        None => {}
    }
    Ok(())
}

fn delete_missing(root: &Path, rel: &Path, keep: &BTreeSet<PathBuf>) -> Result<()> {
    let dir = root.join(rel);
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let child = rel.join(entry.file_name());
        let full = root.join(&child);
        let meta = fs::symlink_metadata(&full)?;
        if !keep.contains(&child) {
            remove_existing(&full, Some(meta))?;
        } else if meta.is_dir() {
            delete_missing(root, &child, keep)?;
        }
    }
    Ok(())
}

fn set_mtime(path: &Path, mtime: i64) {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let time = libc::timespec {
        tv_sec: mtime as libc::time_t,
        tv_nsec: 0,
    };
    let times = [time, time];
    unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kire-vmvol-{name}-{}", crate::util::random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry_names(disk: &Path) -> Vec<(String, EntryType, u32)> {
        let mut archive = Archive::new(File::open(disk).unwrap());
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.path().unwrap().to_string_lossy().to_string(),
                    entry.header().entry_type(),
                    entry.header().mode().unwrap(),
                )
            })
            .collect()
    }

    /// Write a returned-volume disk holding `tar_bytes`.
    fn returned_disk(path: &Path, tar_bytes: &[u8]) {
        let mut file = File::create(path).unwrap();
        file.write_all(RETURN_MAGIC).unwrap();
        file.write_all(&(tar_bytes.len() as u64).to_le_bytes())
            .unwrap();
        file.write_all(tar_bytes).unwrap();
        file.write_all(&[0u8; 4096]).unwrap();
    }

    /// A tar header with a raw name (Builder refuses `..` and absolute names).
    fn raw_entry(out: &mut Vec<u8>, name: &[u8], kind: EntryType, data: &[u8], link: &[u8]) {
        let mut header = Header::new_old();
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.as_old_mut().linkname[..link.len()].copy_from_slice(link);
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        header.set_cksum();
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
    }

    #[test]
    fn dev_names() {
        assert_eq!(dev_name(0), "vda");
        assert_eq!(dev_name(2), "vdc");
        assert_eq!(dev_name(25), "vdz");
        assert_eq!(dev_name(26), "vdaa");
    }

    #[test]
    fn packs_files_dirs_symlinks_and_modes_with_slack() {
        let src = temp_dir("pack");
        fs::create_dir(src.join("sub")).unwrap();
        fs::write(src.join("sub/run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("sub/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();
        let disk = temp_dir("packdisk").join("vol0.raw");
        write_volume_disk(&src, &disk).unwrap();

        let names = entry_names(&disk);
        assert!(names.contains(&("a.txt".into(), EntryType::Regular, 0o644)));
        assert!(names
            .iter()
            .any(|(n, k, _)| n == "sub" && *k == EntryType::Directory));
        assert!(names.contains(&("sub/run.sh".into(), EntryType::Regular, 0o755)));
        assert!(names
            .iter()
            .any(|(n, k, _)| n == "link" && *k == EntryType::Symlink));
        let size = fs::metadata(&disk).unwrap().len();
        assert_eq!(size % MIB, 0);
        assert!(size >= MIN_SLACK);
        // No KIREVOL1 header on a fresh disk: nothing to copy back.
        assert!(read_returned_tar(&disk).unwrap().is_none());

        let mounts = vec![MountSpec {
            source: src.to_string_lossy().to_string(),
            target: "/work".into(),
            readonly: true,
        }];
        let work = temp_dir("work");
        let vols = prepare_volumes(&work, &mounts, 2).unwrap();
        assert_eq!(vols[0].dev, "vdc");
        assert_eq!(
            vols[0].config_entry(),
            serde_json::json!({"dev":"vdc","target":"/work","readonly":true})
        );
        finish_mounts(&work, &mounts).unwrap();
        assert!(!vols[0].disk.exists());
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&work).ok();
        fs::remove_dir_all(disk.parent().unwrap()).ok();
    }

    #[test]
    fn syncs_back_creates_overwrites_and_deletes() {
        let host = temp_dir("sync");
        fs::create_dir_all(host.join("keep/deeper")).unwrap();
        fs::write(host.join("keep/old.txt"), b"old").unwrap();
        fs::write(host.join("gone.txt"), b"x").unwrap();
        fs::create_dir_all(host.join("gonedir/inner")).unwrap();
        fs::write(host.join("gonedir/inner/f"), b"x").unwrap();
        fs::write(host.join("becomes_dir"), b"x").unwrap();

        // What the guest wrote back.
        let mut builder = Builder::new(Vec::new());
        let mut add = |path: &str, kind: EntryType, mode: u32, data: &[u8]| {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(mode);
            header.set_size(data.len() as u64);
            header.set_mtime(1_000_000);
            builder.append_data(&mut header, path, data).unwrap();
        };
        add("./", EntryType::Directory, 0o755, b"");
        add("./keep", EntryType::Directory, 0o755, b"");
        add("./keep/deeper", EntryType::Directory, 0o700, b"");
        add("./keep/old.txt", EntryType::Regular, 0o600, b"new contents");
        add("./keep/new.sh", EntryType::Regular, 0o755, b"#!/bin/sh\n");
        add("./becomes_dir", EntryType::Directory, 0o755, b"");
        add("./becomes_dir/f", EntryType::Regular, 0o644, b"f");
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, "./keep/ln", "/etc/shadow")
            .unwrap();
        let tar_bytes = builder.into_inner().unwrap();
        let disk = host.parent().unwrap().join(format!(
            "{}.raw",
            host.file_name().unwrap().to_string_lossy()
        ));
        returned_disk(&disk, &tar_bytes);

        let vols = vec![VmVolume {
            host: host.clone(),
            target: "/data".into(),
            readonly: false,
            disk: disk.clone(),
            dev: "vdc".into(),
        }];
        finish_volumes(&vols).unwrap();

        assert_eq!(
            fs::read(host.join("keep/old.txt")).unwrap(),
            b"new contents"
        );
        let mode = |p: &str| {
            fs::symlink_metadata(host.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("keep/old.txt"), 0o600);
        assert_eq!(mode("keep/new.sh"), 0o755);
        assert_eq!(mode("keep/deeper"), 0o700);
        assert_eq!(
            fs::read_link(host.join("keep/ln")).unwrap(),
            Path::new("/etc/shadow")
        );
        assert_eq!(fs::read(host.join("becomes_dir/f")).unwrap(), b"f");
        assert_eq!(
            fs::metadata(host.join("keep/old.txt")).unwrap().mtime(),
            1_000_000
        );
        assert!(!host.join("gone.txt").exists());
        assert!(!host.join("gonedir").exists());
        assert!(!disk.exists());
        let mut left: Vec<_> = fs::read_dir(&host)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(left, vec!["becomes_dir", "keep"]);
        fs::remove_dir_all(&host).ok();
    }

    #[test]
    fn empty_tar_empties_the_folder() {
        let host = temp_dir("empty");
        fs::write(host.join("f"), b"x").unwrap();
        let tar_bytes = Builder::new(Vec::new()).into_inner().unwrap();
        sync_tar_into(&host, &tar_bytes[..]).unwrap();
        assert_eq!(fs::read_dir(&host).unwrap().count(), 0);
        fs::remove_dir_all(&host).ok();
    }

    #[test]
    fn refuses_traversal_and_absolute_paths_and_changes_nothing() {
        let outside = temp_dir("outside");
        let host = temp_dir("trav");
        fs::write(host.join("existing"), b"keep me").unwrap();
        for (name, kind, link) in [
            (&b"../escape"[..], EntryType::Regular, &b""[..]),
            (b"a/../../escape", EntryType::Regular, b""),
            (b"/tmp/escape", EntryType::Regular, b""),
            (b"hl", EntryType::Link, b"../outside-file"),
        ] {
            let mut tar_bytes = Vec::new();
            raw_entry(&mut tar_bytes, b"fine.txt", EntryType::Regular, b"ok", b"");
            raw_entry(&mut tar_bytes, name, kind, b"evil", link);
            tar_bytes.extend_from_slice(&[0u8; 1024]);
            let err = sync_tar_into(&host, &tar_bytes[..]).unwrap_err();
            assert!(format!("{err:#}").contains("unsafe path"), "{err:#}");
            // Nothing applied, not even the safe entry before it.
            assert!(!host.join("fine.txt").exists());
            assert_eq!(fs::read(host.join("existing")).unwrap(), b"keep me");
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn never_writes_through_host_symlinks() {
        let outside = temp_dir("outside2");
        let host = temp_dir("symlinks");
        // Host folder has symlinks pointing out; the tar writes "through" them.
        std::os::unix::fs::symlink(&outside, host.join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("target"), host.join("file")).unwrap();
        let mut builder = Builder::new(Vec::new());
        let mut add = |path: &str, kind: EntryType, data: &[u8]| {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(0o644);
            header.set_size(data.len() as u64);
            builder.append_data(&mut header, path, data).unwrap();
        };
        add("dir/inner.txt", EntryType::Regular, b"inside");
        add("file", EntryType::Regular, b"inside");
        let tar_bytes = builder.into_inner().unwrap();
        sync_tar_into(&host, &tar_bytes[..]).unwrap();

        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert!(fs::symlink_metadata(host.join("dir")).unwrap().is_dir());
        assert_eq!(fs::read(host.join("dir/inner.txt")).unwrap(), b"inside");
        assert!(fs::symlink_metadata(host.join("file")).unwrap().is_file());
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn missing_or_bad_header_leaves_folder_alone() {
        let host = temp_dir("nohdr");
        fs::write(host.join("f"), b"x").unwrap();
        let disk = host
            .parent()
            .unwrap()
            .join(format!("nohdr-{}.raw", crate::util::random_hex(4)));
        fs::write(&disk, vec![0u8; 8192]).unwrap();
        let vols = vec![VmVolume {
            host: host.clone(),
            target: "/d".into(),
            readonly: false,
            disk: disk.clone(),
            dev: "vdc".into(),
        }];
        assert!(finish_volumes(&vols).is_err());
        assert_eq!(fs::read(host.join("f")).unwrap(), b"x");

        let mut bad = RETURN_MAGIC.to_vec();
        bad.extend_from_slice(&u64::MAX.to_le_bytes());
        bad.extend_from_slice(&[0u8; 100]);
        fs::write(&disk, bad).unwrap();
        assert!(read_returned_tar(&disk).is_err());
        fs::remove_file(&disk).ok();
        fs::remove_dir_all(&host).ok();
    }
}
