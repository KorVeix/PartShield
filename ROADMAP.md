# PartShield roadmap

The goal: a backup should take four clicks and one progress bar, with
everything else in an advanced mode.

## Before calling it 1.0

1. ~~Own repository with CI, README and license.~~ Done: `KorVeix/PartShield`,
   GPL-3.0.
2. A real backup of an everyday disk (Btrfs, ~653 GiB), restored and verified
   end to end on real hardware.

## Done

- Home screen with "Back up" and "Restore", an "Advanced" switch and a
  "Tools" menu.
- A welcome dialog in English at start-up: what PartShield does, how to use
  it, and a choice between normal and advanced mode.
- Simple backup: whole disk or partitions with checkboxes, destination on
  another disk, one progress bar, and a green, amber or red result.
- Whole disk: partition table (`sfdisk --dump`) plus each partition; Btrfs
  via send, everything else sector by sector.
- "Structure" step for ext2/3/4, vfat, exFAT, XFS and NTFS using their
  read-only fsck, so backups of those partitions can come out valid.
- Unclean NTFS (Windows hibernated or shut down with Fast Startup) and
  BitLocker are detected: a warning before copying, and the backup is never
  green.
- ext3 and ext4 are covered end to end like NTFS and FAT: backed up sector by
  sector, verified with `e2fsck` and a read-only mount, restored bit for bit.
  A filesystem with a pending journal (Linux hibernated or not shut down) is
  detected: a warning before copying, and the backup is amber, never green and
  no longer red.
- A whole-disk raw image is verified partition by partition (fsck and mount).
- The space estimate counts the scratch space verification needs, and
  measures the destination even when it isn't mounted.
- The live system is loaded into memory at boot, so a failing or unplugged
  boot USB can't break a backup that takes hours; a second menu entry boots
  without it. A "Refresh disks" button on the backup and restore screens.
- Restore from the GUI: a whole disk backed up partition by partition (with
  or without its backup set) or in a single file, onto a disk of the same
  size, a larger one, or a smaller one when the last partition is a Btrfs
  whose data fits. Confirmation by the target's model and serial number.

## v0.2

Scope of 0.1 is frozen. Everything below is planned and not started in
`master`, unless noted.

1. **Real progress**: done for copying, restoring, comparing and for the
   check of the backup files before a restore (percentage by bytes, speed
   and time left). Still without byte progress: `fsck`, `btrfs check` and
   `btrfs scrub`; and the advanced-mode backup screen.
2. **Used-block images** for NTFS, ext4 and the rest, instead of copying free
   space.
3. **LUKS unlocking** from the GUI, so the filesystem inside is backed up and
   verified.
4. **GParted on the ISO**: done, together with TestDisk, PhotoRec and
   ddrescue in the "Tools" menu. GParted runs on Wayland inside cage, so
   Xwayland wasn't needed, and as root because the interface already is.
5. **English interface** (gettext), Spanish kept as a translation.
6. **External drives mounted read-only at boot**, with existing backups
   detected.
7. **Advanced mode extras**: include snapshots, exclusions, sample size,
   signing keys, live log, re-verify an old backup.
8. Smaller items noted along the way:
   - Unclosed NTFS: consider unchecking it by default, not only warning.
   - Restore from the GUI: a single partition image, disks with an MBR
     table in a single file, and making the backup of a whole disk in a
     single file (today that backup is made from the command line).
   - Recreating a restored Btrfs with the original feature flags, and nested
     subvolumes with their original paths.
   - Hiding from the restore targets a disk whose mounts `lsblk` doesn't
     report (the restore itself already refuses a mounted disk).
   - The space estimate treats sector-by-sector scratch as full size, though
     it is written sparse.
   - vfat and exFAT structure checks are not exercised in CI (the container
     kernel can't mount them).

The sections below are the design notes for those items.

## Simple mode

The default: the live USB always starts in simple mode.

**Home screen:** two buttons, "Back up" and "Restore".

**Back up**, Acronis style:

1. **Source:** disk tree. The whole disk is selected by default; single
   partitions can be picked too.
2. **Destination:** external disks only, with a fits / doesn't fit warning.
3. **Progress:** one bar covering copy and verification, with percentage
   and time left.
4. **Result:**
   - 🟢 Verified: safe to restore.
   - 🟡 Backed up, but not fully verified.
   - 🔴 This backup is not valid.

**Restore:** pick the backup (newest first), pick the disk, start.

Anything that erases a disk asks for confirmation by model and serial
number, in simple mode too.

What simple mode decides on its own:

- All subvolumes, no snapshots.
- Send or raw depending on what's on the disk.
- Full verification, always; it can't be skipped.
- Signed report saved next to the backup.

## Advanced mode

Turned on with a switch at the top. It includes:

- What exists today: subvolume selection, method, and the detail of the five
  verification steps.
- Extras:
  - include snapshots
  - exclusions
  - sample size
  - signing keys
  - live log
  - re-verify an old backup
  - unlock LUKS

## External drives

- All of them are mounted **read-only** at boot, and existing backups on
  them are offered under "Restore".
- Only the chosen destination becomes read-write, and only while copying.
- A mounted source is unmounted automatically before copying.

## Tools

A separate button for utilities:

- **Partitions:** GParted.
- **Data recovery:** TestDisk (lost partitions), PhotoRec (deleted files)
  and ddrescue (a failing disk), each in a terminal inside the interface.
  ddrescue has no menus, so its entry opens a root shell with a short guide.
- Whatever isn't installed shows greyed out.
- Later: disk SMART status.

PartShield doesn't format disks. If the destination isn't usable, prepare
it first with GParted.

## Interface language

- English interface (gettext), chosen from the system language or at boot,
  with Spanish kept as a translation.

## Technical work

- **Whole-disk backup:** partition table plus each partition.
  - Btrfs, as today.
  - NTFS, EFI and the rest as an image of used blocks only (today the whole
    partition is copied, free space included).
  - Each partition is verified by restoring it.
- **Progress bar**: byte progress during `btrfs scrub` (poll
  `btrfs scrub status`) and the structure checks, the only steps that still
  don't move the bar.
- GParted and Xwayland on the ISO (the button already exists and turns on
  when GParted is installed).
