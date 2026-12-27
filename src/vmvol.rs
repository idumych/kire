//! Volumes (`-v HOST:CONTAINER[:ro]`) for Linux containers.
//!
//! A Linux container runs in its own VM, so a host folder can't be bind
//! mounted. Instead it is copied in and, for read-write volumes, copied back:
//!
//! - `prepare_volumes` packs each host folder into a plain tar on a raw disk
//!   file (no padding: BFS has no sparse files), attached read-only. Its
//!   first entry is always `./`. A rw volume also gets an empty qcow2 output
//!   disk (64 GiB virtual, grows only as the guest writes) and a manifest of
//!   what the folder held (type, mode, size, mtime, inode, symlink target per
//!   path). The launcher attaches the disks in the order `VmVolume::drives`
//!   lists them; `VmVolume::config_entry` is the matching entry for the
//!   config's `"volumes"` list.
//! - When the command ends, the guest writes each rw volume to its output
//!   disk: ASCII `KIREVOL1`, a little-endian u64 length N, then N bytes of
//!   uncompressed tar with paths relative to the volume root.
//! - `finish_volumes` (after QEMU exited, and only if the guest reported
//!   `exit`) copies that out of the qcow2 into a raw file and applies what
//!   the guest changed relative to the manifest: see `apply_changes`.
//!   Host-side changes made during the run are kept. Paths that are absolute
//!   or contain `..`, duplicates and entries before their folder make it
//!   refuse the whole tar; it never follows a symlink while writing, so
//!   nothing outside the folder is touched.
//!
//! API used by the launcher (src/vmrun.rs):
//!
//! ```ignore
//! pub struct VmVolume { pub host, pub target, pub readonly, pub disk, pub dev, pub out, pub out_dev }
//! impl VmVolume { pub fn config_entry(&self) -> serde_json::Value; pub fn drives(&self) -> Vec<(PathBuf, &str, bool)> }
//! pub fn prepare_volumes(work_dir: &Path, mounts: &[MountSpec], first_dev: usize, store_root: &Path) -> Result<Vec<VmVolume>>
//! // After QEMU exited; `guest_exited`: the guest sent `exit`.
//! pub fn finish_mounts(work_dir: &Path, mounts: &[MountSpec], guest_exited: bool) -> Result<()>
//! pub fn copyback_pending(work_dir: &Path) -> bool
//! pub fn dev_name(index: usize) -> String   // 0 -> "vda", 2 -> "vdc"
//! ```

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header};

use crate::container::MountSpec;

/// Magic the guest writes before a read-write volume's tar.
pub const RETURN_MAGIC: &[u8; 8] = b"KIREVOL1";
const MIB: u64 = 1024 * 1024;
/// Virtual size of a rw volume's output disk (qcow2: costs nothing until
/// written; the guest's tmpfs, i.e. its memory, is the real limit).
const OUT_DISK_SIZE: u64 = 64 << 30;
/// In the volumes dir: the guest exited and the rw volumes' write-backs were
/// not fully applied (retried at the next start).
const PENDING: &str = "copyback-pending";
/// How many "kept the host's version" lines to print per volume.
const KEPT_SHOWN: usize = 20;
/// Guest modes are masked with this: no setuid/setgid onto the host.
const MODE_MASK: u32 = 0o1777;

#[derive(Clone, Debug)]
pub struct VmVolume {
    /// The host folder (canonical).
    pub host: PathBuf,
    /// Absolute path in the container.
    pub target: String,
    pub readonly: bool,
    /// Raw disk file holding the input tar (attached read-only).
    pub disk: PathBuf,
    /// Guest device name of `disk`, e.g. "vdc".
    pub dev: String,
    /// rw volumes: the qcow2 output disk the guest writes back to.
    pub out: Option<PathBuf>,
    pub out_dev: Option<String>,
}

impl VmVolume {
    fn new(work_dir: &Path, i: usize, host: PathBuf, mount: &MountSpec) -> VmVolume {
        VmVolume {
            host,
            target: mount.target.clone(),
            readonly: mount.readonly,
            disk: work_dir.join(format!("vol{i}.raw")),
            dev: String::new(),
            out: (!mount.readonly).then(|| work_dir.join(format!("vol{i}.out.qcow2"))),
            out_dev: None,
        }
    }

    pub fn config_entry(&self) -> serde_json::Value {
        let mut entry = serde_json::json!({
            "dev": self.dev,
            "target": self.target,
            "readonly": self.readonly,
        });
        if let Some(out) = &self.out_dev {
            entry["out"] = out.clone().into();
        }
        entry
    }

    /// (path, format, readonly) of the disks to attach, in device order.
    pub fn drives(&self) -> Vec<(PathBuf, &'static str, bool)> {
        let mut out = vec![(self.disk.clone(), "raw", true)];
        if let Some(disk) = &self.out {
            out.push((disk.clone(), "qcow2", false));
        }
        out
    }

    fn manifest(&self) -> PathBuf {
        self.disk.with_extension("manifest")
    }

    fn journal(&self) -> PathBuf {
        self.disk.with_extension("journal")
    }

    /// The write-back copied out of the qcow2: header and tar, raw.
    fn returned(&self) -> PathBuf {
        self.disk.with_extension("ret")
    }

    fn remove_files(&self) {
        let _ = fs::remove_file(&self.disk);
        if let Some(out) = &self.out {
            let _ = fs::remove_file(out);
        }
        let _ = fs::remove_file(self.returned());
        let _ = fs::remove_file(self.manifest());
        let _ = fs::remove_file(self.journal());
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

/// A copy-back of the last run is unfinished: the container dir holds the
/// only copy of those changes (don't auto-remove it).
pub fn copyback_pending(work_dir: &Path) -> bool {
    work_dir.join(PENDING).exists()
}

/// Pack each volume's host folder into disk files below `work_dir`.
/// `first_dev` is the index of the first free virtio disk (2 = vdc).
/// `store_root` (kire's store) is never packed: a volume inside it is
/// refused, and a volume containing it leaves it out.
pub fn prepare_volumes(
    work_dir: &Path,
    mounts: &[MountSpec],
    first_dev: usize,
    store_root: &Path,
) -> Result<Vec<VmVolume>> {
    if copyback_pending(work_dir) {
        // The last run's changes were not fully applied (kire was killed
        // while copying back, or it failed): try once more before the disks
        // are overwritten.
        eprintln!("kire: copying back the volumes of the last run first");
        let _ = finish_mounts(work_dir, mounts, true);
        if copyback_pending(work_dir) {
            eprintln!(
                "kire: warning: giving up on the last run's volume changes that could not be copied back"
            );
            let _ = fs::remove_file(work_dir.join(PENDING));
        }
    }
    if mounts.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(work_dir).with_context(|| format!("creating {}", work_dir.display()))?;
    let store = fs::canonicalize(store_root).unwrap_or_else(|_| store_root.to_path_buf());
    let mut volumes = Vec::new();
    let mut next_dev = first_dev;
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
        let mut volume = VmVolume::new(work_dir, i, host, mount);
        volume.remove_files();
        volume.dev = dev_name(next_dev);
        next_dev += 1;
        let manifest = volume.out.is_some().then(|| volume.manifest());
        write_volume_disk(
            &volume.host,
            &volume.disk,
            manifest.as_deref(),
            Some(&store),
        )
        .with_context(|| format!("packing volume {}", volume.host.display()))?;
        if let Some(out) = &volume.out {
            crate::vm::create_qcow2(out, OUT_DISK_SIZE, None)?;
            volume.out_dev = Some(dev_name(next_dev));
            next_dev += 1;
        }
        volumes.push(volume);
    }
    Ok(volumes)
}

/// `finish_volumes` for the volumes `prepare_volumes(work_dir, mounts, ..)`
/// made (the device names don't matter here).
pub fn finish_mounts(work_dir: &Path, mounts: &[MountSpec], guest_exited: bool) -> Result<()> {
    let volumes: Vec<VmVolume> = mounts
        .iter()
        .enumerate()
        .map(|(i, mount)| {
            let host =
                fs::canonicalize(&mount.source).unwrap_or_else(|_| PathBuf::from(&mount.source));
            VmVolume::new(work_dir, i, host, mount)
        })
        .filter(|volume| volume.disk.is_file() || volume.returned().is_file())
        .collect();
    finish_volumes(work_dir, &volumes, guest_exited)
}

/// After QEMU exited. If the guest reported `exit` (it sends that only after
/// writing rw volumes back and syncing), apply each rw volume's changes to
/// its host folder; otherwise leave every folder alone. Disk files are
/// deleted, except those whose changes could not be fully applied: they are
/// kept and retried at the next start. Reports the first error.
pub fn finish_volumes(work_dir: &Path, volumes: &[VmVolume], guest_exited: bool) -> Result<()> {
    let pending = work_dir.join(PENDING);
    if guest_exited && volumes.iter().any(|v| !v.readonly) {
        File::create(&pending)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("creating {}", pending.display()))?;
    }
    let mut first_err = None;
    for volume in volumes {
        if !volume.readonly {
            if !guest_exited {
                eprintln!(
                    "kire: warning: volume {} was not copied back: the container did not finish cleanly",
                    volume.host.display()
                );
            } else if let Err(err) = copy_back(volume) {
                eprintln!(
                    "kire: warning: volume {} was not fully copied back: {err:#}",
                    volume.host.display()
                );
                first_err.get_or_insert(err);
                continue;
            }
        }
        volume.remove_files();
    }
    match first_err {
        Some(err) => Err(err),
        None => {
            let _ = fs::remove_file(&pending);
            Ok(())
        }
    }
}

/// Copy the guest's write-back out of the qcow2 output disk into
/// `returned` (header + tar, raw). False if the guest wrote none.
fn spool_returned(out: &Path, returned: &Path) -> Result<bool> {
    let file = File::open(out).with_context(|| format!("opening {}", out.display()))?;
    let reader = crate::vmbuild::Qcow2Reader::open(file)?;
    let total = reader.size();
    let mut reader = BufReader::with_capacity(MIB as usize, reader);
    let mut head = [0u8; 16];
    reader.read_exact(&mut head)?;
    if &head[..8] != RETURN_MAGIC {
        return Ok(false);
    }
    let len = u64::from_le_bytes(head[8..16].try_into().unwrap());
    if len > total - 16 {
        bail!("volume disk {} has a bad length {len}", out.display());
    }
    let tmp = returned.with_extension("ret-tmp");
    let mut spool = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    spool.write_all(&head)?;
    if io::copy(&mut (&mut reader).take(len), &mut spool)? != len {
        bail!("volume disk {} is truncated", out.display());
    }
    spool.sync_all()?;
    fs::rename(&tmp, returned)?;
    Ok(true)
}

fn copy_back(volume: &VmVolume) -> Result<()> {
    let returned = volume.returned();
    // An interrupted copy-back already has it.
    if !returned.is_file() {
        let written = match &volume.out {
            Some(out) => spool_returned(out, &returned)?,
            None => false,
        };
        if !written {
            // Permanent: the guest said why on the console (vm.log).
            eprintln!(
                "kire: warning: volume {} was not copied back: the container did not write it back (see the container's vm.log)",
                volume.host.display()
            );
            return Ok(());
        }
    }
    if let Some(out) = &volume.out {
        let _ = fs::remove_file(out);
    }
    let guest = read_guest_tar(&returned)?.context("the copied-out write-back has no header")?;
    let (recorded, excluded) = load_manifest(&volume.manifest())?;
    let data = File::open(&returned)?;
    let mut journal = Journal::open(&volume.journal())?;
    let outcome = apply_changes(
        &volume.host,
        &data,
        &guest,
        &recorded,
        &excluded,
        &mut journal,
    )?;
    if !outcome.kept.is_empty() {
        eprintln!(
            "kire: warning: volume {}: kept the host's version of {} path(s):",
            volume.host.display(),
            outcome.kept.len()
        );
        for (rel, why) in outcome.kept.iter().take(KEPT_SHOWN) {
            eprintln!("kire:   {} ({why})", rel.display());
        }
        if outcome.kept.len() > KEPT_SHOWN {
            eprintln!("kire:   ...");
        }
    }
    if let Some(first) = outcome.failed.first() {
        bail!(
            "{} path(s) failed, first: {first} (`kire start` tries again, `kire rm` drops them)",
            outcome.failed.len()
        );
    }
    Ok(())
}

// ----- copy-in -----

/// What a path held: the manifest records this for each path at copy-in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Snap {
    /// 'f' regular file, 'd' directory, 'l' symlink; 'x' left out (manifest only).
    k: char,
    /// Permission bits (& 0o7777).
    m: u32,
    /// Size (files; 0 otherwise).
    s: u64,
    /// mtime seconds and nanoseconds.
    t: i64,
    n: i64,
    i: u64,
    /// Symlink target, hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l: Option<String>,
    /// SHA-256 of the contents (hex), for files whose mtime is too recent to
    /// tell a guest edit in the same second (as git's "racily clean").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    h: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct ManifestLine {
    /// Path relative to the volume root, hex.
    p: String,
    #[serde(flatten)]
    snap: Snap,
}

impl Snap {
    /// Manifest marker of a path left out of the volume ('x').
    fn excluded() -> Snap {
        Snap {
            k: 'x',
            m: 0,
            s: 0,
            t: 0,
            n: 0,
            i: 0,
            l: None,
            h: None,
        }
    }
}

fn snap_of(path: &Path, meta: &fs::Metadata) -> Option<Snap> {
    let kind = meta.file_type();
    let k = if kind.is_file() {
        'f'
    } else if kind.is_dir() {
        'd'
    } else if kind.is_symlink() {
        'l'
    } else {
        return None;
    };
    let l = if k == 'l' {
        Some(hex::encode(
            fs::read_link(path).ok()?.as_os_str().as_bytes(),
        ))
    } else {
        None
    };
    Some(Snap {
        k,
        m: meta.permissions().mode() & 0o7777,
        s: if k == 'f' { meta.len() } else { 0 },
        t: meta.mtime(),
        n: meta.mtime_nsec(),
        i: meta.ino(),
        l,
        h: None,
    })
}

/// Write `host` as a tar at the start of `disk`, padded (rw volumes: with
/// room to grow). With `manifest`, record every packed path in it.
fn write_volume_disk(
    host: &Path,
    disk: &Path,
    manifest: Option<&Path>,
    skip: Option<&Path>,
) -> Result<()> {
    let file = File::create(disk).with_context(|| format!("creating {}", disk.display()))?;
    let mut builder = Builder::new(BufWriter::new(file));
    builder.follow_symlinks(false);
    // `./` first: the guest sets up the mount point from it (root, 0755, as
    // the tmpfs had before), and the disk never starts with RETURN_MAGIC.
    let mut root = Header::new_gnu();
    root.as_old_mut().name[..2].copy_from_slice(b"./");
    root.set_entry_type(EntryType::Directory);
    root.set_mode(0o755);
    root.set_uid(0);
    root.set_gid(0);
    root.set_size(0);
    root.set_mtime(
        fs::metadata(host)
            .map(|m| m.mtime().max(0) as u64)
            .unwrap_or(0),
    );
    root.set_cksum();
    builder.append(&root, io::empty())?;
    let mut lines = match manifest {
        Some(path) => Some(BufWriter::new(
            File::create(path).with_context(|| format!("creating {}", path.display()))?,
        )),
        None => None,
    };
    pack_dir(&mut builder, host, Path::new(""), skip, &mut lines)?;
    if let Some(lines) = lines {
        lines
            .into_inner()
            .map_err(|err| err.into_error())?
            .sync_all()?;
    }
    // No padding (BFS has no sparse files: it would all be written); a tar
    // is a whole number of 512-byte blocks, as a disk must be.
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
    lines: &mut Option<BufWriter<File>>,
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
            // Recorded so that copy-back never writes there either.
            if let Some(lines) = lines {
                let line = ManifestLine {
                    p: hex::encode(rel.as_os_str().as_bytes()),
                    snap: Snap::excluded(),
                };
                serde_json::to_writer(&mut *lines, &line)?;
                lines.write_all(b"\n")?;
            }
            continue;
        }
        let meta =
            fs::symlink_metadata(&full).with_context(|| format!("stat {}", full.display()))?;
        let Some(mut snap) = snap_of(&full, &meta) else {
            eprintln!(
                "kire: warning: skipping special file {} in volume",
                full.display()
            );
            continue;
        };
        let mut header = Header::new_gnu();
        header.set_mode(snap.m);
        header.set_uid(meta.uid() as u64);
        header.set_gid(meta.gid() as u64);
        header.set_mtime(meta.mtime().max(0) as u64);
        match snap.k {
            'l' => {
                header.set_entry_type(EntryType::Symlink);
                header.set_size(0);
                let target = fs::read_link(&full)?;
                builder.append_link(&mut header, &rel, &target)?;
            }
            'd' => {
                header.set_entry_type(EntryType::Directory);
                header.set_size(0);
                builder.append_data(&mut header, &rel, io::empty())?;
            }
            _ => {
                header.set_entry_type(EntryType::Regular);
                header.set_size(snap.s);
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&full)
                    .with_context(|| format!("opening {}", full.display()))?;
                // Exactly the size in the header, even if the file grows or
                // shrinks while it is read.
                let mut data = Hashing {
                    inner: file.take(snap.s).chain(io::repeat(0)).take(snap.s),
                    hash: Sha256::new(),
                };
                builder.append_data(&mut header, &rel, &mut data)?;
                // The tar keeps whole seconds: a guest edit in the same
                // second as a recent host mtime would look unchanged.
                if snap.t >= crate::util::now_unix() as i64 - 1 {
                    snap.h = Some(hex::encode(data.hash.finalize()));
                }
            }
        }
        if let Some(lines) = lines {
            let line = ManifestLine {
                p: hex::encode(rel.as_os_str().as_bytes()),
                snap: snap.clone(),
            };
            serde_json::to_writer(&mut *lines, &line)?;
            lines.write_all(b"\n")?;
        }
        if snap.k == 'd' {
            pack_dir(builder, root, &rel, skip, lines)?;
        }
    }
    Ok(())
}

struct Hashing<R> {
    inner: R,
    hash: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

/// The manifest: what was copied in, and the paths left out (kire's store).
fn load_manifest(path: &Path) -> Result<(BTreeMap<PathBuf, Snap>, Vec<PathBuf>)> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut out = BTreeMap::new();
    let mut excluded = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let line: ManifestLine =
            serde_json::from_str(&line).with_context(|| format!("reading {}", path.display()))?;
        let rel = PathBuf::from(OsStr::from_bytes(&hex::decode(&line.p)?));
        if line.snap.k == 'x' {
            excluded.push(rel);
        } else {
            out.insert(rel, line.snap);
        }
    }
    Ok((out, excluded))
}

// ----- the guest's write-back -----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Symlink,
}

impl Kind {
    fn code(self) -> char {
        match self {
            Kind::File => 'f',
            Kind::Dir => 'd',
            Kind::Symlink => 'l',
        }
    }
}

/// One entry of the returned tar.
#[derive(Clone, Debug)]
struct GuestEntry {
    rel: PathBuf,
    kind: Kind,
    mode: u32,
    mtime: i64,
    size: u64,
    /// Offset of the file's data on the disk (hard links: their target's).
    pos: u64,
    link: Option<Vec<u8>>,
}

/// The tar the guest wrote back, read and fully checked, or None if the disk
/// has no `KIREVOL1` header. Refuses (error) absolute or `..` paths,
/// duplicates, entries that come before their folder, and hard links to
/// anything but an earlier regular file.
fn read_guest_tar(disk: &Path) -> Result<Option<Vec<GuestEntry>>> {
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
    let mut archive = Archive::new(BufReader::new(file).take(len));
    let mut out: Vec<GuestEntry> = Vec::new();
    let mut index: HashMap<PathBuf, usize> = HashMap::new();
    for entry in archive.entries()? {
        let entry = entry?;
        let Some(rel) = entry_rel(&entry.path_bytes())? else {
            continue;
        };
        if index.contains_key(&rel) {
            bail!("refusing volume tar with {} twice", rel.display());
        }
        if let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            if !index.get(parent).is_some_and(|&i| out[i].kind == Kind::Dir) {
                bail!(
                    "refusing volume tar: {} comes before its folder",
                    rel.display()
                );
            }
        }
        let header = entry.header();
        let mut item = GuestEntry {
            rel: rel.clone(),
            kind: Kind::File,
            mode: header.mode().unwrap_or(0o644) & MODE_MASK,
            mtime: header.mtime().unwrap_or(0) as i64,
            size: 0,
            pos: 0,
            link: None,
        };
        match header.entry_type() {
            EntryType::Directory => item.kind = Kind::Dir,
            EntryType::Regular | EntryType::Continuous => {
                item.size = entry.size();
                item.pos = 16 + entry.raw_file_position();
                if item.pos - 16 + item.size > len {
                    bail!("refusing volume tar: {} runs past its end", rel.display());
                }
            }
            EntryType::Symlink => {
                item.kind = Kind::Symlink;
                item.link = Some(
                    entry
                        .link_name_bytes()
                        .context("symlink without a target")?
                        .into_owned(),
                );
            }
            EntryType::Link => {
                let target = entry_rel(&entry.link_name_bytes().unwrap_or_default())?
                    .context("refusing volume tar with a hard link to its root")?;
                let Some(&i) = index.get(&target).filter(|&&i| out[i].kind == Kind::File) else {
                    bail!(
                        "refusing volume tar: hard link {} to {}, which is not an earlier file",
                        rel.display(),
                        target.display()
                    );
                };
                let first = &out[i];
                item.mode = first.mode;
                item.mtime = first.mtime;
                item.size = first.size;
                item.pos = first.pos;
            }
            // Devices, fifos: not meaningful in a host folder.
            _ => continue,
        }
        index.insert(rel, out.len());
        out.push(item);
    }
    Ok(Some(out))
}

/// Relative, normalized path of a tar entry, or an error for absolute or
/// `..` paths. None for the root itself (".", "./").
fn entry_rel(raw: &[u8]) -> Result<Option<PathBuf>> {
    let path = Path::new(OsStr::from_bytes(raw));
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

// ----- applying it -----

/// A host path now.
#[derive(Debug)]
enum Host {
    Missing,
    /// An ancestor is not a real folder (gone, or a file or symlink now).
    Blocked,
    /// A special file, or unreadable.
    Other,
    Present(Snap),
}

fn host_state(root: &Path, rel: &Path) -> Host {
    let mut current = root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for component in parent.components() {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.is_dir() => {}
                _ => return Host::Blocked,
            }
        }
    }
    let full = root.join(rel);
    match fs::symlink_metadata(&full) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Host::Missing,
        Err(_) => Host::Other,
        Ok(meta) => snap_of(&full, &meta).map_or(Host::Other, Host::Present),
    }
}

/// The guest left this path as it was given (the guest keeps the mtimes it
/// was given; the check is the one rsync uses: type, mode, size, mtime).
fn guest_unchanged(g: &GuestEntry, r: &Snap, data: &File) -> bool {
    g.kind.code() == r.k
        && g.mode == r.m
        && match g.kind {
            Kind::File => {
                g.size == r.s
                    && g.mtime == r.t.max(0)
                    && r.h
                        .as_ref()
                        .is_none_or(|h| hash_of(data, g.pos, g.size).as_ref() == Some(h))
            }
            Kind::Symlink => g.link.as_deref().map(hex::encode) == r.l,
            Kind::Dir => true,
        }
}

/// The host path is still what was copied in.
fn host_unchanged(s: &Snap, r: &Snap) -> bool {
    s.k == r.k
        && s.m == r.m
        && s.i == r.i
        && match s.k {
            'f' => s.s == r.s && s.t == r.t && s.n == r.n,
            'l' => s.l == r.l,
            _ => true,
        }
}

/// The host path already is what the guest has (e.g. applied by an earlier,
/// interrupted copy-back).
fn host_equals_guest(s: &Snap, g: &GuestEntry, full: &Path, data: &File) -> bool {
    s.k == g.kind.code()
        && s.m == g.mode
        && match g.kind {
            Kind::File => s.s == g.size && s.t == g.mtime && same_bytes(full, data, g.pos, g.size),
            Kind::Symlink => s.l == g.link.as_deref().map(hex::encode),
            Kind::Dir => true,
        }
}

fn hash_of(data: &File, pos: u64, size: u64) -> Option<String> {
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; MIB as usize];
    let mut done = 0;
    while done < size {
        let n = (size - done).min(MIB) as usize;
        data.read_exact_at(&mut buf[..n], pos + done).ok()?;
        hash.update(&buf[..n]);
        done += n as u64;
    }
    Some(hex::encode(hash.finalize()))
}

fn same_bytes(full: &Path, data: &File, pos: u64, size: u64) -> bool {
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(full)
    else {
        return false;
    };
    let mut a = vec![0u8; MIB as usize];
    let mut b = vec![0u8; MIB as usize];
    let mut done = 0;
    while done < size {
        let n = (size - done).min(MIB) as usize;
        if file.read_exact(&mut a[..n]).is_err()
            || data.read_exact_at(&mut b[..n], pos + done).is_err()
            || a[..n] != b[..n]
        {
            return false;
        }
        done += n as u64;
    }
    true
}

/// What a copy-back did, so that a retry can tell its own work from host
/// edits made since. Each line: a path and the host's state after kire
/// changed it (`s`, null: removed), or, before a rewrite in place, an intent
/// (`i`). It is synced before each rewrite in place.
struct Journal {
    /// Path -> state right after kire changed it (None: removed).
    after: HashMap<PathBuf, Option<Snap>>,
    /// Rewrites in place that were started.
    intent: HashSet<PathBuf>,
    file: File,
}

#[derive(Serialize, Deserialize)]
struct JournalLine {
    p: String,
    #[serde(default)]
    s: Option<Snap>,
    #[serde(default)]
    i: bool,
}

impl Journal {
    fn open(path: &Path) -> Result<Journal> {
        let mut after = HashMap::new();
        let mut intent = HashSet::new();
        if let Ok(file) = File::open(path) {
            for line in BufReader::new(file).lines() {
                // A torn last line (killed while writing it) is ignored.
                let Ok(line) = serde_json::from_str::<JournalLine>(&line?) else {
                    continue;
                };
                let Ok(bytes) = hex::decode(&line.p) else {
                    continue;
                };
                let rel = PathBuf::from(OsStr::from_bytes(&bytes));
                if line.i {
                    intent.insert(rel);
                } else {
                    intent.remove(&rel);
                    after.insert(rel, line.s);
                }
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Journal {
            after,
            intent,
            file,
        })
    }

    /// The host still has exactly what kire left there.
    fn ours(&self, rel: &Path, host: &Host) -> bool {
        match (self.after.get(rel), host) {
            (Some(None), Host::Missing) => true,
            (Some(Some(snap)), Host::Present(s)) => host_unchanged(s, snap),
            _ => false,
        }
    }

    /// A rewrite in place was started and never finished: the file may be
    /// half written.
    fn interrupted(&self, rel: &Path) -> bool {
        self.intent.contains(rel)
    }

    fn write(&mut self, line: &JournalLine, sync: bool) -> io::Result<()> {
        let mut text = serde_json::to_string(line).map_err(io::Error::other)?;
        text.push('\n');
        self.file.write_all(text.as_bytes())?;
        if sync {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn intend(&mut self, rel: &Path) -> io::Result<()> {
        self.intent.insert(rel.to_path_buf());
        let line = JournalLine {
            p: hex::encode(rel.as_os_str().as_bytes()),
            s: None,
            i: true,
        };
        self.write(&line, true)
    }

    /// Record the host's state of `rel` now, after kire changed it.
    fn done(&mut self, root: &Path, rel: &Path) -> io::Result<()> {
        let snap = match host_state(root, rel) {
            Host::Present(s) => Some(s),
            _ => None,
        };
        self.intent.remove(rel);
        self.after.insert(rel.to_path_buf(), snap.clone());
        let line = JournalLine {
            p: hex::encode(rel.as_os_str().as_bytes()),
            s: snap,
            i: false,
        };
        self.write(&line, false)
    }
}

#[derive(Default, Debug)]
struct Applied {
    /// Paths left as the host has them, and why.
    kept: Vec<(PathBuf, &'static str)>,
    /// Paths that could not be changed.
    failed: Vec<String>,
}

/// Apply what the guest changed to `root`:
///
/// - a path the guest left as it was given is not touched;
/// - a path the guest changed or created is written only if the host's copy
///   is still what was copied in (or what an earlier, interrupted copy-back
///   left there; or absent, for a new path); otherwise the host's version is
///   kept and listed;
/// - a path that was copied in and is gone in the guest is deleted only if
///   the host's copy is unchanged (folders only when empty);
/// - paths created on the host during the run, and anything at or below a
///   path left out at copy-in (kire's store), are never touched;
/// - files and symlinks are replaced atomically (temp name + rename), except
///   that a changed regular file is rewritten in place (same inode: BFS
///   attributes and xattrs survive) when that can't fail half way for lack
///   of space: it has one link and the new contents fit in what it has plus
///   the free space. See `write_file`.
fn apply_changes(
    root: &Path,
    data: &File,
    guest: &[GuestEntry],
    recorded: &BTreeMap<PathBuf, Snap>,
    excluded: &[PathBuf],
    journal: &mut Journal,
) -> Result<Applied> {
    let mut out = Applied::default();
    let in_guest: HashSet<&Path> = guest.iter().map(|g| g.rel.as_path()).collect();

    // Deletions first, deepest first.
    for (rel, rec) in recorded.iter().rev() {
        if in_guest.contains(rel.as_path()) {
            continue;
        }
        let host = host_state(root, rel);
        let Host::Present(s) = &host else {
            continue; // gone already, or its folder is
        };
        if !(host_unchanged(s, rec) || journal.ours(rel, &host)) {
            out.kept.push((
                rel.clone(),
                if journal.interrupted(rel) {
                    "kire was interrupted while rewriting it: check it"
                } else {
                    "deleted in the container, changed on the host"
                },
            ));
            continue;
        }
        let full = root.join(rel);
        let result = if s.k == 'd' {
            fs::remove_dir(&full)
        } else {
            fs::remove_file(&full)
        };
        match result {
            Err(err) if s.k == 'd' && err.raw_os_error() == Some(libc::ENOTEMPTY) => out
                .kept
                .push((rel.clone(), "folder has files added on the host")),
            Err(err) => out
                .failed
                .push(format!("removing {}: {err}", full.display())),
            Ok(()) => journal.done(root, rel)?,
        }
    }

    // Creations and changes, in tar order (folders before their contents).
    let mut dirs: Vec<(PathBuf, u32, Option<i64>)> = Vec::new();
    for g in guest {
        if excluded.iter().any(|x| g.rel.starts_with(x)) {
            out.kept
                .push((g.rel.clone(), "left out of the volume (kire's store)"));
            continue;
        }
        let rec = recorded.get(&g.rel);
        if rec.is_some_and(|r| guest_unchanged(g, r, data)) {
            continue;
        }
        let full = root.join(&g.rel);
        let host = host_state(root, &g.rel);
        let go = match (&host, rec) {
            (Host::Blocked, _) => {
                out.kept.push((
                    g.rel.clone(),
                    "its folder was removed or replaced on the host",
                ));
                continue;
            }
            (Host::Present(s), _) if host_equals_guest(s, g, &full, data) => continue,
            _ if journal.ours(&g.rel, &host) => true,
            (Host::Missing, None) => true,
            (Host::Present(s), Some(r)) => host_unchanged(s, r),
            _ => false,
        };
        if !go {
            out.kept.push((
                g.rel.clone(),
                match (&host, rec) {
                    _ if journal.interrupted(&g.rel) => {
                        "kire was interrupted while rewriting it: check it"
                    }
                    (Host::Missing, _) => "deleted on the host",
                    (_, None) => "also created on the host",
                    _ => "changed on the host",
                },
            ));
            continue;
        }
        if let Err(err) = apply_one(root, &full, g, &host, data, &mut dirs, journal) {
            out.failed.push(format!("{}: {err}", full.display()));
        }
    }

    // Folder modes last (one may drop write permission), deepest first,
    // through an O_NOFOLLOW descriptor: never through a symlink.
    for (rel, mode, mtime) in dirs.into_iter().rev() {
        if !matches!(host_state(root, &rel), Host::Present(Snap { k: 'd', .. })) {
            continue;
        }
        let full = root.join(&rel);
        let result = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&full)
            .and_then(|dir| {
                dir.set_permissions(fs::Permissions::from_mode(mode))?;
                if let Some(mtime) = mtime {
                    set_mtime_fd(&dir, mtime);
                }
                Ok(())
            });
        match result {
            Ok(()) => journal.done(root, &rel)?,
            Err(err) => out.failed.push(format!("{}: {err}", full.display())),
        }
    }
    Ok(out)
}

/// Make room for a folder where the host has something else: an empty
/// folder is removed; a file or symlink is removed only for a folder (the
/// guest replaced it by one). Files and symlinks are otherwise replaced by
/// rename, so a failure never leaves the path empty.
fn remove_dir_if_any(full: &Path, host: &Host) -> io::Result<()> {
    match host {
        Host::Present(s) if s.k == 'd' => fs::remove_dir(full),
        _ => Ok(()),
    }
}

fn apply_one(
    root: &Path,
    full: &Path,
    g: &GuestEntry,
    host: &Host,
    data: &File,
    dirs: &mut Vec<(PathBuf, u32, Option<i64>)>,
    journal: &mut Journal,
) -> io::Result<()> {
    let rel = g.rel.as_path();
    match g.kind {
        Kind::Dir => {
            let created = match host {
                Host::Present(s) if s.k == 'd' => false,
                _ => {
                    if !matches!(host, Host::Missing) {
                        fs::remove_file(full)?;
                        journal.done(root, rel)?;
                    }
                    fs::create_dir(full)?;
                    fs::set_permissions(full, fs::Permissions::from_mode(0o700))?;
                    true
                }
            };
            journal.done(root, rel)?;
            dirs.push((rel.to_path_buf(), g.mode, created.then_some(g.mtime)));
        }
        Kind::Symlink => {
            remove_dir_if_any(full, host)?;
            let tmp = temp_name(full);
            std::os::unix::fs::symlink(
                OsStr::from_bytes(g.link.as_deref().unwrap_or_default()),
                &tmp,
            )?;
            set_mtime_nofollow(&tmp, g.mtime);
            if let Err(err) = fs::rename(&tmp, full) {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
            journal.done(root, rel)?;
        }
        Kind::File => {
            write_file(full, g, host, data, journal)?;
            journal.done(root, rel)?;
        }
    }
    Ok(())
}

/// Write a guest file to `full`. In place (same inode, so BFS attributes and
/// xattrs stay) when the host has a regular file there with one link and the
/// new contents fit without allocating more than the free space: then a
/// failure half way can only come from an I/O error or a kill, and the
/// journal's intent line makes a retry list the file instead of trusting
/// it. Otherwise through a temp file and rename, which replaces the old
/// file (or symlink) atomically but gives a new inode: a hard-linked file
/// (nlink > 1, which BFS never has) stops sharing its contents with names
/// outside the folder, and BFS attributes are not carried over. Not enough
/// space even for that: an error, the host file untouched.
fn write_file(
    full: &Path,
    g: &GuestEntry,
    host: &Host,
    data: &File,
    journal: &mut Journal,
) -> io::Result<()> {
    if let Host::Present(expected) = host {
        if expected.k == 'f' {
            match OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(full)
            {
                Ok(mut file) => {
                    let meta = file.metadata()?;
                    // Still what we decided on (another container or the
                    // user may have written it since).
                    if !snap_of(full, &meta).is_some_and(|now| host_unchanged(&now, expected)) {
                        return Err(io::Error::other("changed on the host while copying back"));
                    }
                    let growth = g.size.saturating_sub(meta.len());
                    if growth > free_space(&file)?.saturating_sub(MIB) {
                        return Err(io::Error::new(
                            io::ErrorKind::StorageFull,
                            "not enough free space to write it",
                        ));
                    }
                    if meta.nlink() == 1 {
                        journal.intend(&g.rel)?;
                        copy_data(data, g, &mut file)?;
                        file.set_len(g.size)?;
                        file.set_permissions(fs::Permissions::from_mode(g.mode))?;
                        set_mtime_fd(&file, g.mtime);
                        return Ok(());
                    }
                }
                // A read-only file we may not open for writing: replace it.
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {}
                Err(err) => return Err(err),
            }
        }
    }
    remove_dir_if_any(full, host)?;
    write_new(full, g, data)
}

fn free_space(file: &File) -> io::Result<u64> {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

fn temp_name(full: &Path) -> PathBuf {
    let parent = full.parent().unwrap_or(Path::new("."));
    parent.join(format!(".kire-tmp-{}", crate::util::random_hex(6)))
}

fn write_new(full: &Path, g: &GuestEntry, data: &File) -> io::Result<()> {
    let tmp = temp_name(full);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        copy_data(data, g, &mut file)?;
        file.sync_data()?;
        file.set_permissions(fs::Permissions::from_mode(g.mode))?;
        set_mtime_fd(&file, g.mtime);
        drop(file);
        fs::rename(&tmp, full)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn copy_data(data: &File, g: &GuestEntry, out: &mut File) -> io::Result<()> {
    let mut buf = vec![0u8; MIB as usize];
    let mut done = 0;
    while done < g.size {
        let n = (g.size - done).min(MIB) as usize;
        data.read_exact_at(&mut buf[..n], g.pos + done)?;
        out.write_all(&buf[..n])?;
        done += n as u64;
    }
    Ok(())
}

fn set_mtime_fd(file: &File, mtime: i64) {
    let time = libc::timespec {
        tv_sec: mtime as libc::time_t,
        tv_nsec: 0,
    };
    let times = [time, time];
    unsafe {
        libc::futimens(file.as_raw_fd(), times.as_ptr());
    }
}

fn set_mtime_nofollow(path: &Path, mtime: i64) {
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

    /// A write-back holding `tar_bytes`, as copied out of the guest's
    /// output disk (`spool_returned` is tested on its own).
    fn write_back(disk: &Path, tar_bytes: &[u8]) {
        let mut file = File::create(disk.with_extension("ret")).unwrap();
        file.write_all(RETURN_MAGIC).unwrap();
        file.write_all(&(tar_bytes.len() as u64).to_le_bytes())
            .unwrap();
        file.write_all(tar_bytes).unwrap();
    }

    /// A tar header with a raw name (Builder refuses `..` and absolute names).
    fn raw_entry(
        out: &mut Vec<u8>,
        name: &[u8],
        kind: EntryType,
        mode: u32,
        data: &[u8],
        link: &[u8],
    ) {
        let mut header = Header::new_old();
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.as_old_mut().linkname[..link.len()].copy_from_slice(link);
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(data.len() as u64);
        header.set_cksum();
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
    }

    /// A container dir with one rw volume of `host` (store elsewhere).
    struct Setup {
        work: PathBuf,
        mounts: Vec<MountSpec>,
        disk: PathBuf,
    }

    fn setup(host: &Path) -> Setup {
        let work = temp_dir("work").join("vol");
        let mounts = vec![MountSpec {
            source: host.to_string_lossy().to_string(),
            target: "/data".into(),
            readonly: false,
        }];
        let vols = prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent-store")).unwrap();
        let disk = vols[0].disk.clone();
        Setup { work, mounts, disk }
    }

    /// What the guest does: unpack the input tar, let `change` edit it, and
    /// pack it back (keeping the mtimes it was given).
    fn guest_run(setup: &Setup, change: impl FnOnce(&Path)) -> Vec<u8> {
        let guest = temp_dir("guest");
        let mut archive = Archive::new(File::open(&setup.disk).unwrap());
        archive.set_preserve_mtime(true);
        archive.set_preserve_permissions(true);
        archive.unpack(&guest).unwrap();
        change(&guest);
        let mut builder = Builder::new(Vec::new());
        builder.follow_symlinks(false);
        pack_dir(&mut builder, &guest, Path::new(""), None, &mut None).unwrap();
        fs::remove_dir_all(&guest).ok();
        builder.into_inner().unwrap()
    }

    #[cfg(target_os = "linux")]
    fn set_xattr(path: &Path) -> bool {
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let value = b"attr";
        unsafe {
            libc::setxattr(
                c.as_ptr(),
                c"user.kire".as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            ) == 0
        }
    }

    #[cfg(target_os = "linux")]
    fn get_xattr(path: &Path) -> Option<Vec<u8>> {
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut buf = [0u8; 64];
        let n = unsafe {
            libc::getxattr(
                c.as_ptr(),
                c"user.kire".as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        (n >= 0).then(|| buf[..n as usize].to_vec())
    }

    #[cfg(not(target_os = "linux"))]
    fn set_xattr(_: &Path) -> bool {
        false
    }

    #[cfg(not(target_os = "linux"))]
    fn get_xattr(_: &Path) -> Option<Vec<u8>> {
        None
    }

    fn ino(path: &Path) -> u64 {
        fs::symlink_metadata(path).unwrap().ino()
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn dev_names() {
        assert_eq!(dev_name(0), "vda");
        assert_eq!(dev_name(2), "vdc");
        assert_eq!(dev_name(25), "vdz");
        assert_eq!(dev_name(26), "vdaa");
    }

    #[test]
    fn packs_root_first_files_dirs_symlinks_and_modes() {
        let src = temp_dir("pack");
        fs::create_dir(src.join("sub")).unwrap();
        fs::write(src.join("sub/run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("sub/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();
        let work = temp_dir("packwork");
        let mut mounts = vec![MountSpec {
            source: src.to_string_lossy().to_string(),
            target: "/work".into(),
            readonly: true,
        }];
        let vols = prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent")).unwrap();
        assert_eq!(vols[0].dev, "vdc");
        assert_eq!(
            vols[0].config_entry(),
            serde_json::json!({"dev":"vdc","target":"/work","readonly":true})
        );
        let disk = &vols[0].disk;
        let names = entry_names(disk);
        assert_eq!(names[0], ("./".into(), EntryType::Directory, 0o755));
        assert!(names.contains(&("a.txt".into(), EntryType::Regular, 0o644)));
        assert!(names.contains(&("sub/run.sh".into(), EntryType::Regular, 0o755)));
        assert!(names
            .iter()
            .any(|(n, k, _)| n == "link" && *k == EntryType::Symlink));
        // No padding (BFS would write it all); read-only: no manifest, no
        // output disk.
        let tar_len = fs::metadata(disk).unwrap().len();
        assert!(tar_len % 512 == 0 && tar_len < 16 * 1024, "{tar_len}");
        assert!(!vols[0].manifest().exists());
        assert_eq!(vols[0].drives(), vec![(disk.clone(), "raw", true)]);
        finish_mounts(&work, &mounts, true).unwrap();
        assert!(!disk.exists());

        // Read-write: the same input disk (read-only), an empty qcow2 output
        // disk on the next device, and a manifest.
        mounts[0].readonly = false;
        let vols = prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent")).unwrap();
        assert_eq!(fs::metadata(&vols[0].disk).unwrap().len(), tar_len);
        let out = vols[0].out.clone().unwrap();
        assert!(fs::metadata(&out).unwrap().len() < MIB);
        assert_eq!(
            vols[0].drives(),
            vec![(vols[0].disk.clone(), "raw", true), (out, "qcow2", false)]
        );
        assert_eq!(
            vols[0].config_entry(),
            serde_json::json!({"dev":"vdc","out":"vdd","target":"/work","readonly":false})
        );
        let (recorded, _) = load_manifest(&vols[0].manifest()).unwrap();
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[Path::new("sub/run.sh")].m, 0o755);
        assert_eq!(
            recorded[Path::new("link")].l.as_deref(),
            Some(hex::encode("/etc/passwd").as_str())
        );
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&work).ok();
    }

    #[test]
    fn applies_what_the_guest_changed_keeping_inodes() {
        let host = temp_dir("apply");
        fs::write(host.join("same.txt"), b"same").unwrap();
        fs::write(host.join("edit.txt"), b"old").unwrap();
        fs::write(host.join("gone.txt"), b"x").unwrap();
        fs::create_dir_all(host.join("gonedir/inner")).unwrap();
        fs::write(host.join("gonedir/inner/f"), b"x").unwrap();
        fs::write(host.join("becomes_dir"), b"x").unwrap();
        fs::write(host.join("link1"), b"linked").unwrap();
        // BFS has no hard links.
        let linked = fs::hard_link(host.join("link1"), host.join("link2")).is_ok();
        if !linked {
            fs::write(host.join("link2"), b"linked").unwrap();
        }
        fs::create_dir(host.join("d")).unwrap();
        // An xattr stands in for BFS attributes: it lives on the inode.
        let has_xattrs = set_xattr(&host.join("edit.txt"));
        // Old mtimes: the guest's edits are told apart by mtime alone.
        set_mtime_nofollow(&host.join("same.txt"), 1_000_000);
        set_mtime_nofollow(&host.join("edit.txt"), 1_000_000);
        let (ino_same, ino_edit, ino_link) = (
            ino(&host.join("same.txt")),
            ino(&host.join("edit.txt")),
            ino(&host.join("link1")),
        );
        let s = setup(&host);
        let tar = guest_run(&s, |g| {
            fs::write(g.join("edit.txt"), b"new contents").unwrap();
            fs::set_permissions(g.join("edit.txt"), fs::Permissions::from_mode(0o600)).unwrap();
            fs::remove_file(g.join("gone.txt")).unwrap();
            fs::remove_dir_all(g.join("gonedir")).unwrap();
            fs::remove_file(g.join("becomes_dir")).unwrap();
            fs::create_dir(g.join("becomes_dir")).unwrap();
            fs::write(g.join("becomes_dir/f"), b"f").unwrap();
            fs::write(g.join("new.sh"), b"#!/bin/sh\n").unwrap();
            fs::set_permissions(g.join("new.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("/etc/shadow", g.join("ln")).unwrap();
            // The guest got link1 and link2 as two files; it edits one.
            fs::write(g.join("link1"), b"linked, edited").unwrap();
            fs::set_permissions(g.join("d"), fs::Permissions::from_mode(0o700)).unwrap();
        });
        write_back(&s.disk, &tar);
        finish_mounts(&s.work, &s.mounts, true).unwrap();

        assert_eq!(fs::read(host.join("edit.txt")).unwrap(), b"new contents");
        assert_eq!(mode(&host.join("edit.txt")), 0o600);
        // Unchanged and in-place changed files keep their inode.
        assert_eq!(ino(&host.join("same.txt")), ino_same);
        assert_eq!(ino(&host.join("edit.txt")), ino_edit);
        if has_xattrs {
            assert_eq!(
                get_xattr(&host.join("edit.txt")).as_deref(),
                Some(&b"attr"[..])
            );
        }
        // A hard-linked file is replaced, not written through: its other
        // names (maybe outside the folder) keep the old contents.
        assert_eq!(fs::read(host.join("link1")).unwrap(), b"linked, edited");
        assert_eq!(fs::read(host.join("link2")).unwrap(), b"linked");
        if linked {
            assert_ne!(ino(&host.join("link1")), ino_link);
            assert_eq!(ino(&host.join("link2")), ino_link);
        }
        assert_eq!(mode(&host.join("new.sh")), 0o755);
        assert_eq!(mode(&host.join("d")), 0o700);
        assert_eq!(
            fs::read_link(host.join("ln")).unwrap(),
            Path::new("/etc/shadow")
        );
        assert_eq!(fs::read(host.join("becomes_dir/f")).unwrap(), b"f");
        assert_eq!(
            names(&host),
            vec![
                "becomes_dir",
                "d",
                "edit.txt",
                "link1",
                "link2",
                "ln",
                "new.sh",
                "same.txt"
            ]
        );
        // Everything cleaned up.
        assert_eq!(names(&s.work), Vec::<String>::new());
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn host_changes_during_the_run_survive() {
        let host = temp_dir("hostwins");
        fs::write(host.join("both.txt"), b"original").unwrap();
        fs::write(host.join("hostonly.txt"), b"original").unwrap();
        fs::write(host.join("guestdel.txt"), b"original").unwrap();
        fs::write(host.join("hostdel.txt"), b"original").unwrap();
        fs::create_dir(host.join("dir")).unwrap();
        let s = setup(&host);
        let tar = guest_run(&s, |g| {
            fs::write(g.join("both.txt"), b"guest").unwrap();
            fs::remove_file(g.join("guestdel.txt")).unwrap();
            fs::write(g.join("hostdel.txt"), b"guest").unwrap();
            fs::write(g.join("created.txt"), b"guest").unwrap();
            fs::remove_dir(g.join("dir")).unwrap();
        });
        // Meanwhile on the host.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(host.join("both.txt"), b"host edit").unwrap();
        fs::write(host.join("hostonly.txt"), b"host edit").unwrap();
        fs::write(host.join("guestdel.txt"), b"host edit").unwrap();
        fs::remove_file(host.join("hostdel.txt")).unwrap();
        fs::write(host.join("created.txt"), b"host").unwrap();
        fs::write(host.join("hostnew.txt"), b"host").unwrap();
        fs::write(host.join("dir/hostfile"), b"host").unwrap();
        write_back(&s.disk, &tar);
        finish_mounts(&s.work, &s.mounts, true).unwrap();

        assert_eq!(fs::read(host.join("both.txt")).unwrap(), b"host edit");
        assert_eq!(fs::read(host.join("hostonly.txt")).unwrap(), b"host edit");
        assert_eq!(fs::read(host.join("guestdel.txt")).unwrap(), b"host edit");
        assert!(!host.join("hostdel.txt").exists());
        assert_eq!(fs::read(host.join("created.txt")).unwrap(), b"host");
        assert_eq!(fs::read(host.join("hostnew.txt")).unwrap(), b"host");
        assert_eq!(fs::read(host.join("dir/hostfile")).unwrap(), b"host");
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn applying_twice_changes_nothing_more() {
        let host = temp_dir("twice");
        fs::write(host.join("a"), b"old").unwrap();
        fs::write(host.join("b"), b"gone").unwrap();
        let s = setup(&host);
        let tar = guest_run(&s, |g| {
            fs::write(g.join("a"), b"new").unwrap();
            fs::remove_file(g.join("b")).unwrap();
            fs::write(g.join("c"), b"new").unwrap();
        });
        write_back(&s.disk, &tar);
        let (recorded, _) = load_manifest(&s.disk.with_extension("manifest")).unwrap();
        let ret = s.disk.with_extension("ret");
        let guest = read_guest_tar(&ret).unwrap().unwrap();
        let data = File::open(&ret).unwrap();
        // A resumed copy-back without a journal: what is already applied is
        // recognized, not reported as a host-side change.
        let journal = s.work.join("j");
        let first = apply_changes(
            &host,
            &data,
            &guest,
            &recorded,
            &[],
            &mut Journal::open(&journal).unwrap(),
        )
        .unwrap();
        assert!(
            first.kept.is_empty() && first.failed.is_empty(),
            "{first:?}"
        );
        fs::remove_file(&journal).unwrap();
        let second = apply_changes(
            &host,
            &data,
            &guest,
            &recorded,
            &[],
            &mut Journal::open(&journal).unwrap(),
        )
        .unwrap();
        assert!(
            second.kept.is_empty() && second.failed.is_empty(),
            "{second:?}"
        );
        assert_eq!(names(&host), vec!["a", "c"]);
        assert_eq!(fs::read(host.join("a")).unwrap(), b"new");
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    /// Run one copy-back by hand, as `copy_back` does, with a journal that
    /// persists between calls.
    fn apply_with(s: &Setup, host: &Path, guest: &[GuestEntry]) -> Applied {
        let (recorded, excluded) = load_manifest(&s.disk.with_extension("manifest")).unwrap();
        let data = File::open(s.disk.with_extension("ret")).unwrap();
        let mut journal = Journal::open(&s.disk.with_extension("journal")).unwrap();
        apply_changes(host, &data, guest, &recorded, &excluded, &mut journal).unwrap()
    }

    #[test]
    fn retry_finishes_the_rest_and_keeps_later_host_edits() {
        let host = temp_dir("retry");
        for name in ["a", "b", "c", "d"] {
            fs::write(host.join(name), b"old").unwrap();
        }
        let s = setup(&host);
        let tar = guest_run(&s, |g| {
            for name in ["a", "b", "c"] {
                fs::write(g.join(name), b"from the guest").unwrap();
            }
            fs::remove_file(g.join("d")).unwrap();
        });
        write_back(&s.disk, &tar);
        let mut guest = read_guest_tar(&s.disk.with_extension("ret"))
            .unwrap()
            .unwrap();
        // First attempt: `c` fails (its data can't be read).
        let good_pos = guest[2].pos;
        guest[2].pos = u64::MAX / 2;
        let first = apply_with(&s, &host, &guest);
        assert_eq!(first.failed.len(), 1, "{first:?}");
        assert_eq!(
            fs::read(host.join("c")).unwrap(),
            b"old",
            "failed path untouched"
        );
        assert!(!host.join("d").exists());
        File::create(s.work.join(PENDING)).unwrap();
        // Before the retry, the user edits what kire wrote, and recreates
        // what kire deleted.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(host.join("a"), b"user edit").unwrap();
        fs::write(host.join("d"), b"user again").unwrap();
        guest[2].pos = good_pos;
        let second = apply_with(&s, &host, &guest);
        assert!(second.failed.is_empty(), "{second:?}");
        assert_eq!(fs::read(host.join("a")).unwrap(), b"user edit");
        assert_eq!(fs::read(host.join("b")).unwrap(), b"from the guest");
        assert_eq!(fs::read(host.join("c")).unwrap(), b"from the guest");
        assert_eq!(fs::read(host.join("d")).unwrap(), b"user again");
        let kept: Vec<_> = second.kept.iter().map(|k| k.0.clone()).collect();
        assert_eq!(kept, vec![PathBuf::from("d"), PathBuf::from("a")]);
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn interrupted_rewrite_in_place_is_listed_not_trusted() {
        let host = temp_dir("torn");
        fs::write(host.join("a"), b"old contents").unwrap();
        let s = setup(&host);
        let tar = guest_run(&s, |g| fs::write(g.join("a"), b"new").unwrap());
        write_back(&s.disk, &tar);
        // Killed half way through rewriting `a` in place.
        File::create(s.work.join(PENDING)).unwrap();
        let mut journal = Journal::open(&s.disk.with_extension("journal")).unwrap();
        journal.intend(Path::new("a")).unwrap();
        drop(journal);
        fs::write(host.join("a"), b"ne").unwrap();
        // The next start retries: `a` is neither what was copied in nor what
        // kire finished writing, so it is left for the user to check.
        prepare_volumes(&s.work, &s.mounts, 2, Path::new("/nonexistent")).unwrap();
        assert_eq!(fs::read(host.join("a")).unwrap(), b"ne");
        assert!(!s.work.join(PENDING).exists());
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn a_failed_write_never_loses_the_host_file() {
        let host = temp_dir("nolose");
        fs::write(host.join("ro"), b"old").unwrap();
        fs::set_permissions(host.join("ro"), fs::Permissions::from_mode(0o444)).unwrap();
        fs::write(host.join("rw"), b"old").unwrap();
        fs::write(host.join("linked"), b"old").unwrap();
        let outside = temp_dir("nolose-out");
        let linked = fs::hard_link(host.join("linked"), outside.join("other-name")).is_ok();
        let s = setup(&host);
        let tar = guest_run(&s, |g| {
            for name in ["ro", "rw", "linked"] {
                fs::set_permissions(g.join(name), fs::Permissions::from_mode(0o644)).unwrap();
                fs::write(g.join(name), b"much longer new contents").unwrap();
            }
        });
        write_back(&s.disk, &tar);
        let mut guest = read_guest_tar(&s.disk.with_extension("ret"))
            .unwrap()
            .unwrap();
        for g in guest.iter_mut() {
            g.pos = u64::MAX / 2; // every data read fails
        }
        let out = apply_with(&s, &host, &guest);
        assert_eq!(out.failed.len(), 3, "{out:?}");
        // Read-only (replaced by rename) and hard-linked files are intact.
        assert_eq!(fs::read(host.join("ro")).unwrap(), b"old");
        assert_eq!(fs::read(host.join("linked")).unwrap(), b"old");
        let leftovers: Vec<_> = names(&host)
            .into_iter()
            .filter(|n| n.starts_with(".kire-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        // Done right, a hard link to a file outside the folder is not
        // written through.
        let guest = read_guest_tar(&s.disk.with_extension("ret"))
            .unwrap()
            .unwrap();
        let _ = fs::remove_file(s.disk.with_extension("journal"));
        let out = apply_with(&s, &host, &guest);
        assert!(out.failed.is_empty(), "{out:?}");
        assert_eq!(
            fs::read(host.join("linked")).unwrap(),
            b"much longer new contents"
        );
        if linked {
            assert_eq!(fs::read(outside.join("other-name")).unwrap(), b"old");
        }
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(&outside).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn in_place_write_checks_the_file_is_still_as_decided() {
        let host = temp_dir("race");
        fs::write(host.join("f"), b"old").unwrap();
        let expected = match host_state(&host, Path::new("f")) {
            Host::Present(s) => s,
            other => panic!("{other:?}"),
        };
        // Another writer changes it after the decision.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(host.join("f"), b"other").unwrap();
        let data = temp_dir("race-data").join("d");
        fs::write(&data, b"new").unwrap();
        let g = GuestEntry {
            rel: "f".into(),
            kind: Kind::File,
            mode: 0o644,
            mtime: 0,
            size: 3,
            pos: 0,
            link: None,
        };
        let mut journal = Journal::open(&data.with_extension("j")).unwrap();
        let err = write_file(
            &host.join("f"),
            &g,
            &Host::Present(expected),
            &File::open(&data).unwrap(),
            &mut journal,
        )
        .unwrap_err();
        assert!(err.to_string().contains("changed on the host"), "{err}");
        assert_eq!(fs::read(host.join("f")).unwrap(), b"other");
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(data.parent().unwrap()).ok();
    }

    #[test]
    fn no_setuid_onto_the_host_and_nothing_into_the_store() {
        let home = temp_dir("suid");
        let store = home.join("store");
        let work = store.join("containers/c1/vol");
        fs::create_dir_all(&work).unwrap();
        let mounts = vec![MountSpec {
            source: home.to_string_lossy().to_string(),
            target: "/root".into(),
            readonly: false,
        }];
        let vols = prepare_volumes(&work, &mounts, 2, &store).unwrap();
        let mut tar = Vec::new();
        raw_entry(&mut tar, b"tool", EntryType::Regular, 0o4755, b"x", b"");
        raw_entry(&mut tar, b"store/", EntryType::Directory, 0o755, b"", b"");
        raw_entry(
            &mut tar,
            b"store/blobs/",
            EntryType::Directory,
            0o755,
            b"",
            b"",
        );
        raw_entry(
            &mut tar,
            b"store/blobs/planted",
            EntryType::Regular,
            0o644,
            b"evil",
            b"",
        );
        tar.extend_from_slice(&[0u8; 1024]);
        write_back(&vols[0].disk, &tar);
        finish_mounts(&work, &mounts, true).unwrap();
        assert_eq!(mode(&home.join("tool")), 0o755);
        assert!(!store.join("blobs").exists());
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn spools_the_write_back_out_of_the_qcow2_disk() {
        let dir = temp_dir("spool");
        let mut bytes = RETURN_MAGIC.to_vec();
        let mut tar = Vec::new();
        raw_entry(&mut tar, b"f", EntryType::Regular, 0o644, b"hello", b"");
        tar.extend_from_slice(&[0u8; 1024]);
        bytes.extend_from_slice(&(tar.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&tar);
        // A fresh output disk (never written) has no write-back.
        let out = dir.join("out.qcow2");
        crate::vm::create_qcow2(&out, OUT_DISK_SIZE, None).unwrap();
        assert!(!spool_returned(&out, &dir.join("x.ret")).unwrap());
        // What QEMU does when the guest writes the first cluster: an L2
        // table and a data cluster at the end, pointed to by L1[0].
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&out)
            .unwrap();
        let mut header = [0u8; 48];
        file.read_exact(&mut header).unwrap();
        let cluster_bits = u32::from_be_bytes(header[20..24].try_into().unwrap());
        let cluster = 1u64 << cluster_bits;
        let l1_offset = u64::from_be_bytes(header[40..48].try_into().unwrap());
        let end = file.metadata().unwrap().len().div_ceil(cluster) * cluster;
        let (l2, data) = (end, end + cluster);
        let copied = 1u64 << 63;
        file.write_all_at(&(l2 | copied).to_be_bytes(), l1_offset)
            .unwrap();
        let mut l2_table = vec![0u8; cluster as usize];
        l2_table[..8].copy_from_slice(&(data | copied).to_be_bytes());
        file.write_all_at(&l2_table, l2).unwrap();
        let mut data_cluster = bytes.clone();
        data_cluster.resize(cluster as usize, 0);
        file.write_all_at(&data_cluster, data).unwrap();
        drop(file);
        let ret = dir.join("vol0.ret");
        assert!(spool_returned(&out, &ret).unwrap());
        assert_eq!(fs::read(&ret).unwrap(), bytes);
        let guest = read_guest_tar(&ret).unwrap().unwrap();
        assert_eq!(guest[0].rel, Path::new("f"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn symlink_swap_cannot_chmod_outside() {
        // The guest returns `d` as a 0777 folder, then `d` again as a
        // symlink to a host folder outside the volume.
        let outside = temp_dir("outside-chmod");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
        let host = temp_dir("swap");
        let s = setup(&host);
        let mut tar = Vec::new();
        raw_entry(&mut tar, b"d/", EntryType::Directory, 0o777, b"", b"");
        raw_entry(
            &mut tar,
            b"d",
            EntryType::Symlink,
            0o777,
            b"",
            outside.as_os_str().as_bytes(),
        );
        tar.extend_from_slice(&[0u8; 1024]);
        write_back(&s.disk, &tar);
        assert!(finish_mounts(&s.work, &s.mounts, true).is_err());
        assert_eq!(mode(&outside), 0o700);
        assert_eq!(names(&host), Vec::<String>::new());

        // The host swaps a folder for a symlink during the run; the guest
        // changes the folder's mode: the symlink is kept, nothing chmodded.
        fs::create_dir(host.join("e")).unwrap();
        let s = setup(&host);
        let tar = guest_run(&s, |g| {
            fs::set_permissions(g.join("e"), fs::Permissions::from_mode(0o777)).unwrap();
            fs::write(g.join("e/new"), b"x").unwrap();
        });
        fs::remove_dir(host.join("e")).unwrap();
        std::os::unix::fs::symlink(&outside, host.join("e")).unwrap();
        write_back(&s.disk, &tar);
        finish_mounts(&s.work, &s.mounts, true).unwrap();
        assert_eq!(mode(&outside), 0o700);
        assert_eq!(names(&outside), Vec::<String>::new());
        assert!(fs::symlink_metadata(host.join("e")).unwrap().is_symlink());
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn refuses_bad_tars_and_changes_nothing() {
        let host = temp_dir("trav");
        fs::write(host.join("existing"), b"keep me").unwrap();
        for (name, kind, link) in [
            (&b"../escape"[..], EntryType::Regular, &b""[..]),
            (b"a/../../escape", EntryType::Regular, b""),
            (b"/tmp/escape", EntryType::Regular, b""),
            (b"hl", EntryType::Link, b"../outside-file"),
            (b"hl", EntryType::Link, b"missing"),
            (b"fine.txt", EntryType::Regular, b""),
            (b"nodir/f", EntryType::Regular, b""),
        ] {
            let s = setup(&host);
            let mut tar = Vec::new();
            raw_entry(&mut tar, b"fine.txt", EntryType::Regular, 0o644, b"ok", b"");
            raw_entry(&mut tar, name, kind, 0o644, b"evil", link);
            tar.extend_from_slice(&[0u8; 1024]);
            write_back(&s.disk, &tar);
            let err = finish_mounts(&s.work, &s.mounts, true).unwrap_err();
            assert!(format!("{err:#}").contains("refusing"), "{err:#}");
            // Nothing applied, not even the safe entry before it.
            assert!(!host.join("fine.txt").exists());
            assert_eq!(fs::read(host.join("existing")).unwrap(), b"keep me");
            fs::remove_dir_all(s.work.parent().unwrap()).ok();
        }
        fs::remove_dir_all(&host).ok();
    }

    #[test]
    fn never_writes_through_host_symlinks() {
        let outside = temp_dir("outside2");
        let host = temp_dir("symlinks");
        // Symlinks in the host folder point out; the guest replaces them.
        std::os::unix::fs::symlink(&outside, host.join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("target"), host.join("file")).unwrap();
        let s = setup(&host);
        let tar = guest_run(&s, |g| {
            fs::remove_file(g.join("dir")).unwrap();
            fs::create_dir(g.join("dir")).unwrap();
            fs::write(g.join("dir/inner.txt"), b"inside").unwrap();
            fs::remove_file(g.join("file")).unwrap();
            fs::write(g.join("file"), b"inside").unwrap();
        });
        write_back(&s.disk, &tar);
        finish_mounts(&s.work, &s.mounts, true).unwrap();
        assert_eq!(names(&outside), Vec::<String>::new());
        assert!(fs::symlink_metadata(host.join("dir")).unwrap().is_dir());
        assert_eq!(fs::read(host.join("dir/inner.txt")).unwrap(), b"inside");
        assert!(fs::symlink_metadata(host.join("file")).unwrap().is_file());
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(&outside).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn store_inside_a_volume_is_left_out() {
        let home = temp_dir("home");
        fs::write(home.join("notes.txt"), b"x").unwrap();
        let store = home.join("store");
        let work = store.join("containers/c1/vol");
        fs::create_dir_all(&work).unwrap();
        let mounts = vec![MountSpec {
            source: home.to_string_lossy().to_string(),
            target: "/root".into(),
            readonly: false,
        }];
        let vols = prepare_volumes(&work, &mounts, 2, &store).unwrap();
        let names: Vec<String> = entry_names(&vols[0].disk)
            .into_iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(names, vec!["./", "notes.txt"]);
        // A volume inside the store is refused.
        let inside = vec![MountSpec {
            source: store.join("containers").to_string_lossy().to_string(),
            target: "/x".into(),
            readonly: true,
        }];
        let err = prepare_volumes(&work, &inside, 2, &store).unwrap_err();
        assert!(
            format!("{err:#}").contains("inside kire's store"),
            "{err:#}"
        );
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn header_over_stale_data_is_ignored_unless_the_guest_exited() {
        let host = temp_dir("stale");
        fs::write(host.join("f"), b"x").unwrap();
        let s = setup(&host);
        // A valid header over an empty tar: the guest was killed while
        // writing back. It did not send `exit`, so nothing is applied.
        write_back(&s.disk, &[0u8; 1024]);
        finish_mounts(&s.work, &s.mounts, false).unwrap();
        assert_eq!(fs::read(host.join("f")).unwrap(), b"x");
        assert_eq!(names(&s.work), Vec::<String>::new());
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn never_written_disk_with_a_file_named_like_the_magic() {
        let host = temp_dir("magicname");
        fs::write(host.join("KIREVOL1"), b"x").unwrap();
        fs::write(host.join("other"), b"y").unwrap();
        let s = setup(&host);
        let mut head = [0u8; 8];
        File::open(&s.disk).unwrap().read_exact(&mut head).unwrap();
        assert_ne!(&head, RETURN_MAGIC);
        assert!(read_guest_tar(&s.disk).unwrap().is_none());
        // Even if the guest claims it exited, the folder stays as it was.
        finish_mounts(&s.work, &s.mounts, true).unwrap();
        assert_eq!(names(&host), vec!["KIREVOL1", "other"]);
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn killed_vm_leaves_the_folder_untouched() {
        let host = temp_dir("killed");
        fs::write(host.join("f"), b"x").unwrap();
        let s = setup(&host);
        // The guest had written a full, valid write-back that deletes `f`,
        // but QEMU was killed before `exit` arrived.
        let tar = guest_run(&s, |g| fs::remove_file(g.join("f")).unwrap());
        write_back(&s.disk, &tar);
        finish_mounts(&s.work, &s.mounts, false).unwrap();
        assert_eq!(fs::read(host.join("f")).unwrap(), b"x");
        assert!(!s.work.join(PENDING).exists());
        assert!(!s.disk.exists());
        fs::remove_dir_all(&host).ok();
        fs::remove_dir_all(s.work.parent().unwrap()).ok();
    }

    #[test]
    fn bad_length_is_an_error() {
        let disk = temp_dir("badlen").join("vol0.raw");
        let mut bad = RETURN_MAGIC.to_vec();
        bad.extend_from_slice(&u64::MAX.to_le_bytes());
        bad.extend_from_slice(&[0u8; 100]);
        fs::write(&disk, bad).unwrap();
        assert!(read_guest_tar(&disk).is_err());
        fs::remove_dir_all(disk.parent().unwrap()).ok();
    }
}
