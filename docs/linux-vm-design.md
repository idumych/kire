# Running Linux images in kire: design

How kire runs and builds Linux images, and the interfaces between its parts:
the VM kit, the guest init (`vm/init`) and the host side (`src/vm*.rs`).

## Goal

`kire run alpine:latest echo hi` works on Renku OS (x86_64 first, arm64
later): Linux images are pulled, built, run, exec'd into, stopped, logged and
pushed with the same commands as Haiku images. Haiku images keep running
exactly as today (chroot + team jail); nothing about them changes.

## Approach

Each Linux container runs in its own small Linux virtual machine, started by
kire with QEMU (`qemu-system-x86_64` / `qemu-system-aarch64`, HaikuPorts
qemu 8.2.2, `-accel nvmm` when `/dev/misc/nvmm` works, else `-accel tcg` with
a warning). Like podman on macOS, but one VM per container, no daemon.

Linux layers are **never unpacked on the host**: BFS can't hold device nodes,
Linux xattrs/capabilities or OCI whiteout semantics faithfully. The guest
unpacks them into ext4 itself.

## Pieces

| Piece | Where |
|---|---|
| VM kit: Linux kernel, static busybox, static `mke2fs`, initramfs, CI that builds and releases it | `vm/` (kernel config, build scripts), `.github/workflows/vm.yml` |
| Guest init (PID 1 in the VM): modes, protocol, mounts, network, users, signals, exec | `vm/init/` (Rust, std only + libc, static musl) |
| Host runtime: fetch kit, disks, QEMU command line, stdio relay, lifecycle (create/start/run/supervise/stop/rm/logs/ps/inspect/exec host side), ports, `--network none` | `src/vm.rs`, `src/vmrun.rs`, hooks in `container.rs`, `commands.rs`, `main.rs`, `registry.rs` |
| Volumes (`-v`) for Linux containers, `kire build` with a Linux `FROM` | `src/vmvol.rs`, `src/build.rs`, `src/vmbuild.rs` |
| End-to-end tests (run on Renku OS) | `tests/linux-vm.sh`, `tests/run-on-renku.sh` |

## The VM kit (contract between kit, init, host)

Released as GitHub release assets of the kire repository, tag `vmkit-<N>`
(N an integer, starting at 1), by `.github/workflows/vm.yml`:

    kire-vmkit-<N>-x86_64.tar.gz   kire-vmkit-<N>-aarch64.tar.gz
    (+ .sha256 files, and the exact source tarballs the kits were built from:
    linux, busybox, e2fsprogs, musl)

Each tarball contains:

    kernel          bzImage (x86_64) or Image (aarch64)
    initramfs.gz    newc cpio, gzip: /init (the guest init), /bin/busybox,
                    /sbin/mke2fs, busybox symlinks it needs
    VERSION         the integer N
    SOURCES         versions, upstream URLs and SHA-256 of the sources (Linux,
                    busybox, e2fsprogs, musl), which are also attached to the
                    same release

Built by `vm/build-kit.sh <arch>` (pinned, sha256-checked sources: Linux
6.12.123, busybox 1.38.0, e2fsprogs 1.47.4, all static against musl 1.2.6)
and by `.github/workflows/vm.yml` on a `vmkit-<N>` tag (`vm/VERSION` holds N).
`vm/mkinitramfs.sh INIT BUSYBOX MKE2FS OUT.gz` makes the initramfs alone; it
also holds `/dev/console` (so PID 1 starts with fds 0-2) and empty `/dev`,
`/proc`, `/sys`, `/run`, `/tmp`, `/newroot`, `/etc`. busybox links: `sh`,
`gzip`, `gunzip`, `zcat`, `tar`; any other applet as `/bin/busybox <applet>`.
busybox has no `mke2fs` applet: `/sbin/mke2fs` is e2fsprogs'. There is no
udev: find a virtio-serial port by its `/sys/class/virtio-ports/vportNpM/name`
and open `/dev/vportNpM`. `vm/test-kit.sh` boots a kernel with a test init
and checks the devices and file systems the init relies on.

`src/vm.rs` pins N and the two SHA-256 sums, and downloads the kit from
`VMKIT_URL_BASE/vmkit-<N>/kire-vmkit-<N>-<arch>.tar.gz`. `VMKIT_URL_BASE` is
currently the releases of github.com/idumych/kire, where the kits were
built; upstream kire would publish its own `vmkit-<N>` releases (the
workflow does that on a tag) and change that constant.
`KIRE_VMKIT_URL=<base>` downloads from a mirror instead (the pinned sums are
checked either way). `KIRE_VMKIT=/path/to/dir` (a directory holding `kernel`
and `initramfs.gz`) skips the download, for development. Unpacked kits live
in `<store>/vmkit/<N>-<arch>/`; a lock file next to it lets only one kire
download and install a kit at a time.

Kernel: an LTS kernel (6.12.x), built-in (no modules): virtio-pci,
virtio-mmio, virtio-blk, virtio-net, virtio-console, virtio-rng, ext4 (also
serves ext2), overlayfs, tmpfs, devtmpfs (+automount), devpts, proc, sysfs,
cgroup2, unix sockets, IPv4, IPv6, netfilter not needed, 8250 serial,
x86 ACPI poweroff / arm64 PSCI, `CONFIG_PANIC_TIMEOUT=-1`. Boots in well under
a second under KVM.

## Disks

All disks are virtio-blk, attached in this order, so guest names are fixed:

| Guest | Host file | Mode |
|---|---|---|
| `/dev/vda` | the disk being worked on (see modes) | rw |
| `/dev/vdb` | config block (raw) | ro |
| `/dev/vdc`… | layer blobs (unpack mode) or volume tars (run/build modes), in the order the config lists them | ro or rw |

Host formats: image and container disks are **qcow2** (BFS has no sparse
files; qcow2 grows as needed). Layer blobs are attached as `format=raw`
straight from `<store>/blobs/sha256/<hex>` (gzip or plain tar).
All `-drive` options include `file.locking=off`.

**Config block** (`/dev/vdb`, raw file): bytes 0..8 = ASCII `KIRECFG1`,
bytes 8..12 = little-endian u32 length L, then L bytes of UTF-8 JSON, padded
with zeros to a multiple of 512.

## Modes (config JSON `"mode"`)

### `unpack` — build an image disk

Host creates an empty qcow2 (like `qemu-img create -f qcow2 <f> 64G`; kire
writes the qcow2 header itself, so qemu-img is not needed) as vda, and
attaches the image's layer blobs as vdc… in order.

```json
{"mode":"unpack","layers":[{"dev":"vdc","media_type":"application/vnd.oci.image.layer.v1.tar+gzip"}],"mkfs":true}
```

`"mkfs": false` (incremental unpack for `kire build`): vda is a qcow2 backed by
a previous disk that already holds the ext4; don't run mke2fs, just mount and
apply the layers. `true` always formats; absent formats only a vda without
an ext2/3/4 superblock (details under "Guest init" below). Optional
`"uuid"` (8-4-4-4-12 hex): the new filesystem's UUID and directory hash
seed, so unpacking the same image twice gives the same filesystem metadata.

Init: `mke2fs -t ext4 -q -E lazy_itable_init=1 /dev/vda`, mount it, apply each
layer in order (gunzip if gzip; OCI whiteouts `.wh.<name>` delete, `.wh..wh..opq`
clears the directory; ownership, modes, xattrs, device nodes, hard links kept),
sync, unmount, write the result, power off.

Host keeps the result as `<store>/images/<manifest-hex>/linux.qcow2`,
read-only from then on. Built once per image, reused by all its containers.

### `run` — a container

vda = `<store>/containers/<id>/disk.qcow2`, created with
`qemu-img create -f qcow2 -b <image linux.qcow2> -F qcow2 disk.qcow2`. The
container's changes persist across stop/start and vanish with `rm`.

```json
{"mode":"run",
 "argv":["/bin/sh","-c","echo hi"],
 "env":[["PATH","/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]],
 "cwd":"/",
 "user":"",               // OCI user string: "", "1000", "1000:1000", "nginx", "nginx:www"; init resolves names in the container's /etc/passwd and /etc/group
 "hostname":"3f2a9c1b0d4e",
 "tty":false, "stdin":false, "rows":24, "cols":80,
 "network":"user",        // "user" or "none"
 "dns":["10.0.2.3"],
 "volumes":[{"dev":"vdc","target":"/work","readonly":true}],
 "keep_running":false}    // true: init stays up after the command exits only if exec sessions are open (unused in v1)
```

Init: mount vda as `/newroot` (ext4), mount proc, sysfs, devtmpfs,
devpts (`newinstance,ptmxmode=0666`), `/dev/shm` tmpfs, cgroup2 into it; set
hostname; if network is `user`: bring up `lo`, `eth0` 10.0.2.15/24, default
route 10.0.2.2, bind-mount `/etc/resolv.conf` (from `dns`), `/etc/hosts`
and `/etc/hostname`; mount volumes (below); chroot; resolve user; spawn the
command (stdio below);
forward signals; reap; when the command exits: report the exit code, sync,
unmount, power off.

### `build` — one `RUN` step of `kire build`

vda = a fresh qcow2 whose backing file is the current build image disk (so the
step sees the full image). vdc = an empty disk (a qcow2 the host creates,
`layer_max` + 8 bytes) that receives the layer.

```json
{"mode":"build", "...all run keys...", "layer_dev":"vdc", "layer_max":1073741824}
```

Init mounts vda read-only as the lower dir of an overlay (`upper`/`work` on a
fresh ext4 made with mke2fs on a second blank qcow2 `vdd`, see `"scratch_dev"`),
runs the command like `run` mode, then writes the upper dir as an **uncompressed
OCI layer tar** (overlay whiteouts → `.wh.` files, opaque dirs →
`.wh..wh..opq`) to `layer_dev`, preceded by an 8-byte little-endian length.
Host reads it, gzips it, computes digests, and applies it to make the next
build disk (unpack mode, incremental: vda backing = previous disk, one layer).

### Volumes (`-v`) on the disk

Each volume is a raw input disk, attached read-only; a rw volume also gets
an output disk right after it (`vdc`, `vdd`… after any other disks, in `-v`
order; config `"dev"` and `"out"`).

In: the host folder as a plain tar, no padding (a tar is whole 512-byte
blocks). Its first entry is always `./` (dir, 0755, root). kire's own store
is never packed: a volume inside it is refused, a volume containing it
(`-v ~:/root`) leaves it out (and copy-back never writes there). Each file
is packed at the size it had when stat'ed.

Output disk: an empty qcow2 of 64 GiB virtual size. Why: BFS has no sparse
files, so the old layout (room to grow on the raw input disk, 2× the folder,
min 64 MiB) was really written on every start and still capped how much a
run could add. A qcow2 grows only as the guest writes, so the only limit is
the guest's tmpfs (its memory); the host reads it back with the same
`Qcow2Reader` as build-step outputs. The input disk stays exactly the tar.

For a rw volume the host also writes a manifest next to the disk
(`containers/<id>/vol/vol<i>.manifest`): one JSON line per path with type,
mode, size, mtime (s, ns), inode and symlink target, plus a SHA-256 of the
contents for files whose mtime is within a second of the copy-in (the tar
keeps whole seconds, so a guest edit in that second could not be told
apart, as with git's "racily clean" entries). Paths left out are recorded
as such.

Out (rw volumes, after the command and all its processes ended): the guest
sends `{"t":"writeback"}`, writes the tar from byte 16 of the output disk,
syncs, writes the header at byte 0 (`KIREVOL1`, u64 LE length N; N bytes of
uncompressed tar, relative names), syncs again, and only then sends `exit`.

Copy-back (`src/vmvol.rs`, after QEMU exited) happens only if the guest sent
`exit` and the header is valid; after a killed VM, a crash or an `error`, the
folder is left untouched (with a warning if it was rw). The host first
copies header and tar out of the qcow2 into `vol<i>.ret` (raw). The tar is
checked whole (absolute or `..` names, a path twice, an entry before its
folder, a hard link to anything but an earlier file: refused, nothing
changed). Modes are masked with 0o1777 (no setuid/setgid onto the host);
owners are never changed. Then, comparing the guest's tar, the manifest and
the host folder as it is now:

- a path the guest left as it was given (same type and mode; files: same
  size and mtime, and contents when hashed; symlinks: same target) is not
  touched, whatever the host did to it;
- a path the guest changed or created is written only if the host's copy is
  still what was copied in (same type, mode, inode; files: size and mtime to
  the ns; symlinks: target), or absent for a new path. Otherwise the host's
  version is kept and listed in a warning ("changed on the host", "also
  created on the host", "deleted on the host");
- a path that was copied in and is gone in the guest is deleted only if the
  host's copy is unchanged; folders only when empty (a folder that got new
  files on the host is kept);
- paths created on the host during the run, and anything at or below a path
  left out at copy-in, are never touched; two containers sharing a rw
  volume don't overwrite each other: the second one's changes to paths the
  first changed are kept out;
- files and symlinks are replaced atomically: written under a temp name and
  renamed over the old one, so a failure leaves the old file. The one
  exception is a changed regular file that is a regular file with one link
  on the host: it is rewritten in place (same inode, so BFS attributes and
  xattrs survive) when the new contents fit in its size plus the free space
  (checked with `fstatvfs`), so it can't run out of space half way; just
  before writing, its metadata on the open descriptor must still be what the
  decision was based on. A file with more than one link (other names may be
  outside the folder; BFS has none) is replaced by rename, so its other
  names keep the old contents. Replacing by rename gives a new inode: BFS
  attributes of a file that could not be rewritten in place are not carried
  over (that is only read-only files, which root never meets on Haiku, and
  hard-linked files; copying attributes would need the Haiku `fs_*_attr`
  calls, untested so far, so it is left out). Not enough free space for the
  new contents: that path fails and the old file stays;
- nothing is done through a symlink: every parent is checked to be a real
  folder, files are opened with `O_NOFOLLOW` (on Haiku too: the VFS refuses
  a symlink with `B_LINK_LIMIT` in `check_open_mode`), folder modes are set
  last (deepest first) through an `O_NOFOLLOW|O_DIRECTORY` descriptor.

Journal (`vol<i>.journal`): after each change, the path and the host's state
right after it (or "removed"); before a rewrite in place, an intent line,
synced. If kire is killed during copy-back or a path fails, the input and
returned files, manifest and journal are kept with a synced
`copyback-pending` marker; `--rm` then keeps the container and says
`kire start <name>` retries and `kire rm <name>` drops the changes. The next
start finishes the copy-back first: a path counts as kire's own only if the
host still has exactly the state the journal recorded; anything the user
changed since is kept and listed; a file whose rewrite in place was started
and not finished is listed ("kire was interrupted while rewriting it: check
it"), never trusted. If that retry fails too, kire warns and drops it. A
copy-back problem never changes the container's exit code.

`kire stop` waits (up to 30 min) instead of killing QEMU at its timeout when
the guest has sent `writeback`, so a large volume under TCG is not lost.

### `kire build` on the host (`src/build.rs`, `src/vmbuild.rs`)

- COPY/ADD never need a VM: the layer tar is made from the build context.
  Docker's destination rules (existing directory without a trailing `/`,
  symlinked parents such as `/bin -> usr/bin`, parents keeping the image's
  mode/owner, `--chown` names from the image's /etc/passwd and /etc/group)
  are resolved against an index of the image built from the layer tars'
  headers (whiteouts applied); no layer is unpacked.
- RUN: the build disk (base `linux.qcow2`, then incremental unpack-mode
  disks, one per run of new layers) gets a fresh qcow2 on top as vda;
  vdc = output qcow2 of `KIRE_BUILD_LAYER_MAX` (default 1 GiB, at most
  64 GiB) + 8 bytes, which takes only the space the layer does (BFS has no
  sparse files, so a raw file would be written out in full); kire reads it
  back itself; vdd = blank qcow2 scratch.
- COPY/ADD options: `--chown` and `--chmod` (octal; also applied to copied
  directories), ARG/ENV-expanded. Any other option (`--from`, `--link`, …)
  is an error rather than being ignored. A step whose layer has no entries is recorded
  as an empty-layer history entry.
- ADD does not fetch URLs or unpack local archives (same as for Haiku).

## Channels (virtio-serial)

One `virtio-serial-pci` (`-device virtio-serial-device` on aarch64 virt with
mmio, or pci there too) with named ports. Each port is a QEMU
`-chardev socket,path=<sock>` (client mode: kire listens on the socket before
starting QEMU, and QEMU connects while it starts, so no guest output can be
lost before kire is attached). Sockets live in `<store>/run/<id>/` (paths
stay short, under 100 bytes), next to `api.sock`, where the container's
supervisor (the foreground `kire run`, or `kire __supervise`) serves
`kire exec` and `kire stop`: one line-JSON client per connection sends
`{"t":"exec",…}` (without "id"; the supervisor assigns one and strips it from
the replies) then exec_stdin/exec_stdin_eof/exec_signal, or a single
`{"t":"signal","sig":N}`.

| Port name | Direction | Content |
|---|---|---|
| `kire.ctl` | both | line-delimited JSON messages, below |
| `kire.stdout` | guest→host | the command's stdout bytes (or the pty when `tty`) |
| `kire.stderr` | guest→host | the command's stderr (unused when `tty`) |
| `kire.stdin` | host→guest | stdin bytes; EOF is sent as a ctl message (sockets can't half-close through virtio-serial reliably) |

Kernel console: `console=hvc0` on a separate `virtconsole` port routed to
`<store>/containers/<id>/logs/vm.log` (debug), plus `KIRE_VM_DEBUG=1` adds a
serial console to stderr.

**ctl messages** (one JSON object per line):

guest→host:

    {"t":"ready"}                         init is up, before starting the command
    {"t":"started","pid":123}
    {"t":"exit","code":0}                 the command ended; code = exit status, or 128+signal
    {"t":"error","msg":"..."}             init could not start the command (host reports exit 127 for "not found", 126 otherwise, kind given in "kind":"notfound"|"other")
    {"t":"exec_started","id":"e1","pid":130}
    {"t":"exec_exit","id":"e1","code":0}
    {"t":"done"}                          unpack/build finished successfully
    {"t":"log","msg":"..."}               init diagnostics → vm.log

host→guest:

    {"t":"stdin_eof"}
    {"t":"signal","sig":15}               to the command's process group
    {"t":"resize","rows":40,"cols":120}
    {"t":"exec","id":"e1","argv":[...],"env":[...],"cwd":"/","user":"","tty":false}
    {"t":"exec_stdin","id":"e1","data":"<base64>"}  / {"t":"exec_stdin_eof","id":"e1"}
    {"t":"exec_signal","id":"e1","sig":15}

Exec output comes back as `{"t":"exec_out","id":"e1","fd":1|2,"data":"<base64>"}`
on ctl (exec is low-volume; the main command gets the dedicated ports).

Exit: after `exit`, init syncs, unmounts, and powers off (`reboot(RB_POWER_OFF)`);
QEMU runs with `-no-reboot` and exits. The host takes the exit code from
the `exit` message; if QEMU dies without one, exit code 125 and the error
"VM exited without a result" (with the tail of vm.log in the supervisor log).

## Host QEMU command (x86_64)

    qemu-system-x86_64 -nodefaults -no-user-config -display none -no-reboot
      -serial none -monitor none (KIRE_VM_DEBUG=1: -serial stdio, console=ttyS0)
      -accel nvmm|tcg|kvm -cpu max (host under kvm, for development on Linux)
      -M q35 (try microvm later) -m 512M (option --memory) -smp 2 (--cpus)
      -kernel kernel -initrd initramfs.gz
      -append "console=hvc0 quiet panic=-1 rdinit=/init"
      -drive if=none,id=vda,file=disk.qcow2,format=qcow2,file.locking=off -device virtio-blk-pci,drive=vda,addr=0x08.0,multifunction=on
      -drive if=none,id=vdb,file=config.raw,format=raw,readonly=on,file.locking=off -device virtio-blk-pci,drive=vdb,addr=0x08.1
      ... vdc… (disk n at slot 0x08+n/8, function n%8: probed, and named, in order)
      -device virtio-serial-pci,addr=0x02
      -chardev socket,id=ch_ctl,path=…/ctl.sock  -device virtserialport,chardev=ch_ctl,name=kire.ctl
      (same for stdout, stderr, stdin)
      -chardev file,id=con,path=…/vm.log,append=on -device virtconsole,chardev=con
      -netdev user,id=n0[,hostfwd=tcp::HOST-:CONT…] -device virtio-net-pci,netdev=n0,addr=0x03   (absent for --network none)
      -device virtio-rng-pci,addr=0x04

aarch64: `qemu-system-aarch64 -M virt -cpu max -accel tcg` (no NVMM on arm64),
same devices.

The QEMU process is the container's "pid" in `state.json` (so `ps`,
`is_alive` and `stop`'s kill fallback keep working); state gains
`"runtime":"linux-vm"`. `stop` sends `signal 15` over ctl (through
`api.sock`), waits the timeout, then kills QEMU; if the guest has sent
`{"t":"writeback"}` (it is writing rw volumes back), it allows up to 30
more minutes before the SIGKILL. `stop` then waits, without a time limit,
until the supervisor has finished (it copies rw volumes into the host
folders after QEMU exits), so a `stop` followed by `start` or `rm` never
races the copy-back.

**Locks** (advisory `flock`s, released when the holder exits, so a killed
kire leaves none behind):

- `<container>/run.lock`: held by the process that runs a Linux container
  (foreground `kire run`/`start`, or the supervisor, which inherits it from
  `kire start -d`) until it has saved the final state, volume copy-back
  included. `start` refuses while it is held; `rm` refuses too (`rm -f`
  stops the container and waits for it). Haiku containers have no run lock.
- `<store>/images/<hex>/linux.qcow2.lock`: held while the image disk is
  made, so two kire processes never both make it; the second waits and
  reuses the first one's disk. The disk is never replaced once made.
- `<store>/images/<hex>/linux.qcow2.users`: held shared by every kire
  process using the image disk, exclusively by `kire vm prune` while it
  deletes one, so prune skips disks in use (including by builds).
- `<store>/tmp/<unpack|build…>/in-use.lock`: held by an unpack or build VM's
  work directory; prune deletes only unlocked ones (and unlocked
  `linux.qcow2.tmp-*` leftovers of interrupted unpacks).

The container's
`config.json` keeps the OCI-style `process` section (args, env, cwd,
`user.username`) plus a `"kire.vm"` object: memory_mb, cpus, network, ports,
tty, interactive, user, hostname. Logs: `logs/vm.log` (guest console and
init `log` messages), `logs/qemu.log` (QEMU's own output), `logs/stdio.log`
(the command's output when detached).

## CLI changes

- `run`/`create` accept Linux images; new options `--memory`/`-m`, `--cpus`,
  `-p [IP:]HOST:CONTAINER[/tcp|udp]`, `--network user|none` (Linux only; error
  on Haiku images), and `-i`/`-t` (also on `exec`; accepted and ignored for
  Haiku images, whose foreground runs already inherit the terminal).
  `run -d -i` keeps the command's stdin open (never EOF), like `docker run -di`.
- `kire info` shows the VM kit version, accelerator (nvmm/tcg) and QEMU path.
- `kire vm fetch` downloads and verifies the kit; `kire vm prune` deletes
  cached image disks.
- The pull warning "can't run on Haiku" goes away for `linux/amd64` (and
  `linux/arm64` on arm64 hosts); other platforms still warn.
- Default platform when pulling a multi-arch image stays haiku first, then
  linux/<host arch>.

## Limits (documented, not bugs)

- `-v` is copy-in/copy-out, not live: the host folder is packed into a tar
  disk at start; for read-write volumes the guest packs it back at exit and
  kire applies what the container changed (see "Volumes on the disk"):
  host-side changes made during the run are kept, and a VM that did not
  finish cleanly changes nothing.
- One VM per container: about 1 s to start with NVMM, much slower under TCG.
- No GPU, no `--privileged`, no host networking; UDP port publishing only if
  QEMU's slirp supports it (`hostfwd=udp:`).

## Conventions

- Match kire's style: anyhow, small free functions, no new crates. The
  guest init uses std + libc only.

## Guest init: what it implements (vm/init)

Clarifications of the contracts above, as implemented and tested by
`vm/init/test/run-vm.sh` (QEMU + KVM, alpine:3.20). Host code must follow
these.

**Ports and connection.** Guest reads on a virtio port return 0 while the
host side is not connected, and guest writes block until it is. So the
host must connect to all four sockets (`ctl`, `stdout`, `stderr`, `stdin`),
even in tty mode or without `-i`, and keep reading `stdout`/`stderr`, or
the command blocks on output. Init writes all of the command's output to
the ports **before** it sends `exit`; the host should keep draining
`stdout`/`stderr` until QEMU has exited, then use the `exit` code.

**ready** is sent in every mode, right after the config block was read;
all four ports are open by then. Host→guest bytes written before the guest
opened its port are held by QEMU as long as the host keeps its socket open,
and discarded if the host closes it first; kire writes to ctl and
`kire.stdin` only after `ready` anyway. In `unpack` mode the host gets
`ready`, then `done` (or `error`).

**unpack.** Optional `"mkfs"`: `true` always formats vda, `false` never
does (a vda without an ext4 filesystem is then an error); absent, vda gets
`mke2fs` only when it has no ext2/3/4 superblock. So "incremental unpack"
is: new qcow2 backed by the previous disk as vda (`"mkfs": false`), the
one new layer as vdc. Compression is detected from the blob's first bytes
(gzip, or plain tar); zstd is refused with an error, and so is any gzip
error (bad CRC or length), even when the tar inside ended cleanly. Whiteouts follow the
OCI spec (they never remove entries of the same layer; opaque dirs keep what
the same layer adds, before or after the marker). Kept: owner, mode incl.
setuid, mtime, xattrs (`SCHILY.xattr.*`), char/block devices, fifos, hard
links, symlinks; GNU long names and pax long paths. Layers are applied
inside a chroot of the new root, so absolute symlinks resolve in the image.

**run.** `/dev` is a tmpfs with null, zero, full, random, urandom, tty,
ptmx→pts/ptmx, fd/stdin/stdout/stderr links, `pts` (devpts newinstance) and
`shm`, not a devtmpfs (that would show the VM's disks). `/proc`, `/sys`
(read-only), cgroup2 at `/sys/fs/cgroup`. `/etc/hosts`, `/etc/hostname`,
`/etc/resolv.conf` are bind-mounted from files in init's own tmpfs (the
image's files are not changed; an absent file gets an empty stub; a
symlink there is followed inside the container root and the mount goes on
its target, created empty if missing, as runc does). Mount points and the
missing `cwd` are looked up inside the container root too: symlinks in the
path (Debian's `/var/run -> /run`) resolve as the container sees them,
never to init's own directories. `"dns": []` with network `user`
→ `nameserver 10.0.2.3`. Env: PATH, HOSTNAME, HOME (from passwd) and, with
tty, TERM=xterm are added when missing. A missing `cwd` is created (every missing component) owned by the
resolved uid:gid, as BuildKit does for WORKDIR, in run and build mode. User
strings resolve like runc: unknown names are an error (kind `other`),
unknown numeric uids run with gid 0. The command runs as a session leader
(`setsid`); `signal` goes to its process group (falls back to the pid).
When it exits, everything else in the VM is killed (SIGKILL), output is
flushed, rw volumes are written back, then `exit` is sent. `exit` code is
the status, or 128+signal. `"stdin": true` gives the command a pipe (or the
pty) fed from `kire.stdin`. `{"t":"stdin_eof","bytes":N}`: init forwards
exactly N bytes (counted from the start) and then closes the pipe (tty:
sends ^D); if fewer have arrived and the port stays silent for 2 s, it logs
"stdin: X of N bytes arrived" and closes anyway. Without `bytes`, it drains
the port until it has been quiet for 100 ms. The host must keep its end of
the stdin socket open until QEMU exits: when the socket closes, QEMU drops
whatever it has not passed to the guest yet.
A command that can't be started gives `{"t":"error","kind":"notfound"}`
(not found in PATH) or `"other"`, after `ready`.

**exec** (ctl message) optional keys: `env` absent → the container's env;
`user` absent → the container's user; `cwd` "" → the container's cwd;
`"stdin"` (default **true**: a pipe that stays open until
`exec_stdin_eof`; send `"stdin":false` for /dev/null, i.e. no `-i`);
`tty` (pty; output comes as `fd` 1). `exec_signal` goes to the exec's
process group. If the exec cannot start, there is no `exec_started`, only
`{"t":"exec_exit","id":…,"code":127|126,"kind":"notfound"|"other","error":"…"}`.
`exec_exit` comes after the last `exec_out` of that id. Execs still running
when the main command exits are killed without an `exec_exit`.

**build.** Disks: vda = image disk (mounted read-only as the overlay's
lower dir), `layer_dev` (default `vdc`), `scratch_dev` (default `vdd`,
blank; init runs mke2fs on it), volumes after those. If the command exits
0, the upper dir is written to `layer_dev` as: u64 LE length N, then N bytes
of uncompressed tar (entries relative, dirs end in `/`, no `./` entry;
whiteouts as empty `.wh.<name>` files, opaque dirs as `<dir>/.wh..wh..opq`;
overlay's own `trusted.overlay.*` xattrs dropped; the mount points and stub
files init created, if still empty, are left out, and so are dirs that are
in upper only because of copy-up: same mode and owner as in lower, not
opaque, nothing packed below them. A `RUN true` gives an empty tar. Then `exit` (code 0) and
`done`. A nonzero exit: `exit` only, no layer. If the layer does not fit in
`layer_max` or on the disk: `error` (kind `other`), no `exit`.

**Volumes** (`vdN` from `volumes[].dev`): in = a plain tar at byte 0 (zero
padding after it is fine), extracted into a tmpfs mounted at `target`
(volumes live in guest RAM: keep them well under `--memory`), remounted
read-only for `readonly`. The input's `./` entry sets the mount point's
owner and mode. Out (rw only, after the command and all its processes
ended, before `exit`), to `volumes[].out` (absent: `dev`):
`{"t":"writeback"}`, then the tar from byte 16, sync,
then `KIREVOL1`, u64 LE length N at byte 0, sync (N bytes of tar: relative
names, dirs/files/symlinks/hard links, modes, owners, mtimes). If it does
not fit on the disk or can't be written, the first 16 bytes are zeroed and
a `log` message "volume <target> too large to copy back" (or "could not be
copied back") is sent. The layer of `build` mode is written the same way:
data, sync, length, sync. Read the disk after QEMU exited, and only if
`exit` came.

**Errors** anywhere (bad config, mount failure, panic) → `{"t":"error",
"kind":"other","msg":…}`, then power off. Init's own diagnostics go to the
console (vm.log); important ones also as `{"t":"log"}`.
