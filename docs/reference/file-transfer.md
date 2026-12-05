# File transfer

This page covers `copy_to_vm`, `copy_dir_to_vm`, `copy_from_vm` and `copy_dir_from_vm`, and the host directories they
use. A push copies from the host into a guest. A pull copies from a guest onto the host. The copy tools move the data
directly, without passing it through the conversation. To move files another way, such as with `scp`, get the guest's
address from [`vm_addresses`](tools.md#vm_addresses).

## Host directories

Copies read and write only in host directories that the config file lists. The server hides a copy tool while its
directories are not configured, and read-only mode hides all four.

### Push directories

List the host directories that an agent may push files from in `host_share_dirs`. A push reads only from there.

Two tools that copy a host file into the libvirt pool instead of a guest read from these directories too:
`create_vm` with `disk_image`, and `template_create` with `image`. They resolve the path as `copy_to_vm` does, symlinks
included, and refuse a file that lies in a storage pool's directory. [Boot from a disk
image](vm-management.md#boot-from-a-disk-image) and [Import an image as a
template](vm-management.md#import-an-image-as-a-template) give their other rules.

To allow pushes only from the project you are working in, set `share_project_dir = true` instead. Claude Code starts
the server in the session's project directory, and that directory becomes the only share. The server ignores the
setting when that directory is `/`, your home directory or a parent of it. In HTTP mode there is one shared server, so
the project is wherever you started it.

### Pull directories

> [!CAUTION]
> Do not bind-mount a pull directory at a second place, and mount nothing inside one. An overwrite deletes the
> replaced tree together with whatever is mounted in it.

List the host directories that a pull may write into in `host_pull_dirs`. A pull writes only there. A guest controls
what a pull writes, so keep pull directories apart from everything else:

```toml
host_share_dirs = ["/home/me/projects/app"]
host_pull_dirs = ["/home/me/vm-pulls"]
```

A pull directory must not overlap a share directory, the shared project directory, an ISO directory or the target of any
libvirt storage pool. It overlaps when it equals, contains or lies inside one of them. The check compares resolved
paths, so it cannot see a bind mount that shows the same directory at two places.

Pull directories may nest. A pull never writes to a pull directory itself or to a path that holds one. A path inside
nested pull directories belongs to the innermost.

The first pull directory also holds the server's [console logs](console-and-waits.md#console-logs) in `console/`. A
pull into or onto that directory is refused, so no pull can replace or delete a log.

Each pull directory gets a private staging directory, `.vmm-staging/`, where pulls build their copies before they move
them into place. Its filesystem must support `renameat2` with `RENAME_NOREPLACE` and `RENAME_EXCHANGE`. `renameat2` is
the Linux call that renames a file without replacing an existing one, or swaps two names in one step. Local filesystems
such as ext4, xfs, btrfs and tmpfs support it.

### Start-up refusals

The server checks the pull directories at start-up and refuses to start when one fails. The message names the
directory. These are the causes and the fixes:

| Cause | The message says | Fix |
| -- | -- | -- |
| A pull directory overlaps a share directory, the shared project directory, an ISO directory or a storage pool. | `host_pull_dirs: <dir> overlaps <dir> in <setting>; a guest could write there` | Choose a pull directory that none of those contain or lie in. |
| A pull directory is missing or is not a directory. | `host_pull_dirs: cannot access <dir>` or `host_pull_dirs: <dir> is not a directory` | Create the directory, or correct the path. |
| The filesystem lacks `renameat2` support. | `the filesystem does not support renameat2 with <flag>` | Choose a pull directory on a local filesystem such as ext4, xfs, btrfs or tmpfs. |
| `.vmm-staging` exists but is not a directory, or belongs to another user. | `<path> is not a directory` or `<path> belongs to another user` | Remove it, or choose a pull directory of the account that runs the server. |

## The four tools

### `copy_to_vm`

`copy_to_vm` pushes one host file into a guest. It streams the file in 64 KiB guest agent requests. The server resolves
the host path, including symlinks and `..`, before it checks the share, so a link that points outside a share is
refused. The parent directory in the guest must exist.

On a Linux guest, a new file gets mode 644 and an existing file keeps its mode. Run `chmod +x` through `exec` for
scripts.

### `copy_dir_to_vm`

`copy_dir_to_vm` pushes a host directory into a guest, for example a checkout. A Linux guest needs `tar`. The server
sends the directory as a `tar` archive. A Linux guest unpacks it beside the target as `.vmm-<random>.d`. [Directory
transfers on Windows](#directory-transfers-on-windows) describes a Windows guest.

A symlink goes along only when it stays inside the tree. The server skips other links, FIFOs, sockets and devices, and
names them in the reply. Files keep their host modes, without setuid and setgid bits, and belong to the user that the
guest agent runs as. A failed push leaves the old target in place.

### `copy_from_vm`

`copy_from_vm` pulls one guest file into a pull directory. The file arrives with mode 644 and appears only once it is
complete. The server creates missing parent directories with mode 755. It never follows symlinks on the host side. A
pull never replaces a directory with a file.

### `copy_dir_from_vm`

`copy_dir_from_vm` pulls a directory from a guest. A Linux guest packs it into a `tar` archive in `/var/tmp`, or in
`/tmp` when `/var/tmp` is missing, and the server deletes the archive afterwards.

The guest controls the archive, so the server unpacks it itself. Files arrive with mode 644, and directories arrive with
mode 755. The server skips links, devices and FIFOs, and names them in the reply.

The pull fails, and writes nothing, for an archive with any of these:

- absolute paths or `..` paths;
- paths over 4096 bytes or 256 levels;
- repeated paths;
- sparse files.

A file that changed while `tar` read it gives a warning, not a failure.

## Arguments that change what a copy replaces

> [!CAUTION]
> `replace: true` and `overwrite: true` delete the existing target as a whole when the new tree takes its
> place. Check the target path first.

| Argument | Tool | Default | Effect |
| -- | -- | -- | -- |
| `replace` | `copy_dir_to_vm` | `false` | Without it, an existing target is refused. With it, the push swaps the whole new tree in, so files deleted on the host do not linger. It never replaces `/` or a directory directly below it. |
| `overwrite` | `copy_from_vm` | `false` | Without it, the pull is refused when a file exists at the host path. With it, the pull replaces the file. It never replaces a directory, a symlink or a special file. |
| `overwrite` | `copy_dir_from_vm` | `false` | Without it, the pull is refused when a directory exists at the host path. With it, the pull replaces the directory as a whole. It never replaces a file. |
| `respect_gitignore` | `copy_dir_to_vm` | `true` | Leaves out what `.gitignore` and `.git/info/exclude` rules ignore, in the tree and in its parent directories inside the share. |
| `include_git` | `copy_dir_to_vm` | `false` | Sends `.git` directories too. |
| `exclude` | both directory tools | none | Leaves out more paths, as gitignore patterns. A pull applies them on the host, so excluded files still cross the channel and count towards the limits. |

This `copy_dir_to_vm` call pushes a checkout and leaves out its `target/` directory:

```json
{
  "vm": "debian-test",
  "host_path": "/home/me/projects/app",
  "guest_path": "/home/user/app",
  "exclude": [
    "target/"
  ]
}
```

This `copy_dir_from_vm` call pulls the build output back and replaces an earlier pull of it:

```json
{
  "vm": "debian-test",
  "guest_path": "/home/user/app/out",
  "host_path": "/home/me/vm-pulls/out",
  "overwrite": true
}
```

## Limits

`limits.max_pull_bytes` caps one pull: the archive while the guest builds it, and the files written. The server stops a
guest `tar` whose archive grows past the cap. `limits.max_pull_entries` caps the entries of a directory pull, counting
the directories that their paths imply. [`config.example.toml`](../../config.example.toml) holds the defaults.

## Background copies

Every copy waits up to `limits.max_wait_secs`. A longer copy goes on in the background and replies with a transfer ID.
Call `wait_for` with a lone `transfer_done` condition to learn how it ended. A template import from `template_create`
runs the same way, with the template's name as its owner; see [Import an image as a
template](vm-management.md#import-an-image-as-a-template). A capture of a VM runs the same way, with the VM as its
owner; see [Capture a VM as a template](vm-management.md#capture-a-vm-as-a-template).

At most `limits.max_transfers` copies run at once, and the server keeps the newest 64 results. A background copy lives
in the server process, so it ends when the server does.

A push that is cut short, for example by the VM stopping, can leave `.vmm-*` entries in the guest. They sit beside the
target on Linux and in `%SystemRoot%\Temp` on Windows. Delete them through `exec`.

## Directory transfers on Windows

A Linux guest needs `tar`. A Windows guest uses its own `%SystemRoot%\System32\tar.exe`, which Windows 10 1803 and
later ship. The server runs it directly through the guest agent, and runs PowerShell only for the steps around it.

The guest agent fails a command whose arguments are not ASCII. A pull from such a path, for example
`C:\Windows\Temp\vmm-été`, therefore runs `tar.exe` from PowerShell instead.

### Windows paths

A Windows `guest_path` is a drive path such as `C:\work\app`, with `\` or `/` between components. The server refuses
these:

- relative and drive-relative paths (`C:work`);
- UNC and device paths (`\\server\share`, `\\?\C:\`);
- `..`, control characters, and any of `< > " | ? *`;
- a component that ends in a dot or a space.

A push never replaces a drive root, and `replace` also refuses the directories directly below one, compared without
regard to case.

### Names that a push skips

`tar.exe` unpacks some names without an error, but onto a device, another file or another name. A push to Windows skips
these names and names them in the reply:

- reserved device names such as `CON` or `nul.txt`;
- names with a control character or one of `< > : " | ? * \`;
- names that end in a dot or a space;
- names that are not valid UTF-8;
- names shaped like 8.3 short names, such as `LONGFI~1.TXT`;
- a name that differs from an earlier one in its directory only in case.

A push also skips every symlink, because the archive cannot say whether a link points to a file or a directory. A name
outside the guest's code page, such as a Japanese name on a Western guest, fails the push in `tar.exe`.

### How a push places files

Every pushed file and directory arrives writable. Host modes do not carry over.

A push writes its archive and unpacks it in `%SystemRoot%\Temp`, so the system drive needs room for both. Only `SYSTEM`
and `Administrators` can write those directories, and no other guest user may rename or delete them.

A helper that the push compiles in the guest then does everything in the target's parent in one step. It creates
missing parents, moves the tree in, gives it the access list its parent passes on, and deletes a replaced tree. The
helper holds each directory on the way open and acts only on open handles. A guest user who may rename entries in the
parent, such as its owner, therefore cannot redirect the push.

### Targets that a push refuses

A push refuses a target whose path passes through a junction, a symbolic link or a mount point. It also refuses a
reserved device name such as `CON` as the target or as one of its parents. A folder of a cloud-file provider, such as
OneDrive, is no such link and works.

A target on another drive than `%SystemRoot%` is copied there instead of moved, which is slower. A guest whose
PowerShell runs in Constrained Language Mode cannot load the helper, and its pushes fail.

Windows refuses to rename a directory while a file in it is open. A `replace` of a tree in use therefore fails after
one retry and leaves the old tree in place.

### How a pull reads files

The guest packs in `%SystemRoot%\Temp`, usually `C:\Windows\Temp`, where only `SYSTEM` and `Administrators` can read the
archive.

`tar.exe` follows junctions, so a junction in the pulled tree brings its target's content along until a cap stops it. A
junction to the tree itself fails the pull. Any non-zero exit of `tar.exe` fails the pull, including a file that
another program holds open. A name in the tree outside the guest's code page fails it too. `tar.exe` prints no reason
for that case, and the pull's error names the cause.

The server polls the archive's size through PowerShell. An archive can pass `limits.max_pull_bytes` by about a second
of writing before `tar.exe` stops. The host still writes nothing past the cap.

`tar.exe` creates paths over 260 characters, which programs without long-path support, such as Explorer, cannot open.
