# ext2 recovery and host import

This pagh-only patch reserves bitmap padding correctly, rounds inode geometry for host
compatibility and reconciles free-space counters from bitmaps on mount.

## Boot formatting is allowed only on a genuinely blank device

`boot.rs::init_fs` formats a device **only when it is blank**, and the decision is
`fs::format_policy` (issue #33). It used to format whenever `Ext2Fs::mount` failed and the
ext2 magic was absent at byte 1024 — which on a real machine is the machine's *own*
disk: the NVMe path takes the first active namespace (the whole disk, not a partition),
and byte 1024 of a GPT disk holds the partition-entry array, so a partitioned disk was
classified "blank" and erased.

The rules, in order:

1. a **mountable ext2 superblock** (a parsable `read_sb_gds`, not merely the magic) means
   "this is a filesystem" — never format, and an ext2/ext4 volume with a missing or
   corrupt pagh WAL is rejected instead of erased; ext4 shares the `0xEF53` magic and is
   covered by this same rule. This is the one refusal the opt-in marker cannot lift;
   an operator who wants such a device back zeroes its start (`wipefs -a`), which makes
   it blank and therefore formattable without any marker;
2. an **MBR/GPT partition table** (boot signature at byte 510, or `EFI PART` at LBA 1) is
   refused by name — this is the real-hardware case;
3. any other **non-zero data** in the probed 1 MiB window is refused by name;
4. an **all-zero** device is formatted, and so is any device carrying the explicit
   opt-in marker below, whatever layout the probe reported for it.

### Taking over a disk that already has data

Formatting a device that is not blank requires a deliberate, unmistakable act by the
operator — writing the marker into sector 0 of that device:

```sh
printf 'PAGH-FORMAT' | sudo dd of=/dev/nvme0n1 bs=1 conv=notrunc
```

Nothing else enables it: there is no bootloader flag, no config file, and the kernel
never writes those bytes itself. Omit the marker and the device is refused with a line
naming what was found on it, plus a line naming the two ways forward. There is
deliberately no "format anyway" prompt, because this kernel boots with no console input
available at that point.

The marker is destructive in itself: it overwrites the first 11 bytes of sector 0 — on a
partitioned disk that is the bootstrap area of the protective MBR (and of a partition's
boot sector, if the disk is used that way). That is the same sector the marker has to
occupy to be found, so the command above is only for a disk whose contents you have
already decided to lose.

Boot probes at most 1 MiB, and only after a mount failure, so the happy path pays
nothing for the check.


## Multi-group layout

The filesystem now spans multiple 32768-block groups sized from the real device capacity
(a 1 GiB disk formats to ≈8 groups), with backup superblock and group-descriptor copies
per group. Free-block/inode counters are reconciled from the bitmaps on every mount.

## Journal capacity vs. large writes

The WAL journal area is fixed at 64 blocks (`FMT_LOG_BLOCKS`), and `Journal::commit`
requires `count + 3 <= log_blocks` (descriptor + data + commit, plus a spare slot so the
ring can never fill exactly), so a transaction carries at most **61 dirty blocks**. The
source of truth is `src/fs/journal.rs::commit` and `src/fs/ext2/transaction.rs`.

`write_file` therefore commits large files in bounded chunks of up to `TX_DATA_BLOCKS = 64`
data blocks plus metadata per transaction instead of one whole-file transaction. The data
blocks are not journaled at all: they are written to their final location before the
metadata transaction commits (ordered mode), so only metadata (bitmaps, inode table,
indirect blocks, superblock + group descriptors) counts against the 61-block cap.
Whole-file atomicity is not required by any caller: the package installer removes partial
files on error, and each chunk commit is still crash-atomic.
