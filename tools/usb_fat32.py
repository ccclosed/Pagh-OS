#!/usr/bin/env python3
"""Create a small, deterministic FAT32 MBR image for the USB-storage E2E."""
from __future__ import annotations

import pathlib
import struct


PARTITION_START_LBA = 2048
PARTITION_SECTORS = 196_608  # 96 MiB: enough clusters to be FAT32 by specification.
SECTOR_SIZE = 512
TEST_FILENAME = b"E2E     TXT"
TEST_PAYLOAD = b"PAGH_USB_STORAGE_READ_ONLY_E2E"


def _fat_size_sectors(total_sectors: int, reserved_sectors: int,
                      fat_count: int) -> int:
    """Find the smallest FAT size that can address every data cluster."""
    size = 1
    while True:
        data_clusters = total_sectors - reserved_sectors - fat_count * size
        entries_per_sector = SECTOR_SIZE // 4
        required = (data_clusters + 2 + entries_per_sector - 1) // entries_per_sector
        if required == size:
            return size
        size = required


def create_usb_fat32_image(path: pathlib.Path) -> dict[str, int | str]:
    """Write an MBR-partitioned FAT32 image containing ``/E2E.TXT``.

    This is a real FAT32 volume (including reserved sectors, two FAT copies,
    FSInfo, backup boot sector, a root directory cluster, and a data cluster),
    generated with the standard library so the e2e does not depend on host
    filesystem-formatting tools. The caller owns the temporary output path.
    """
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)

    reserved_sectors = 32
    fat_count = 2
    sectors_per_cluster = 1
    fat_sectors = _fat_size_sectors(PARTITION_SECTORS, reserved_sectors, fat_count)
    data_clusters = (PARTITION_SECTORS - reserved_sectors - fat_count * fat_sectors)
    if data_clusters < 65_525:
        raise ValueError(f"FAT32 needs at least 65,525 clusters, got {data_clusters}")

    image_sectors = PARTITION_START_LBA + PARTITION_SECTORS
    volume_bytes = PARTITION_SECTORS * SECTOR_SIZE
    boot = bytearray(SECTOR_SIZE)
    boot[0:3] = b"\xeb\x58\x90"
    boot[3:11] = b"MSDOS5.0"
    struct.pack_into("<H", boot, 11, SECTOR_SIZE)
    boot[13] = sectors_per_cluster
    struct.pack_into("<H", boot, 14, reserved_sectors)
    boot[16] = fat_count
    struct.pack_into("<H", boot, 17, 0)  # FAT32 has no fixed root-entry table.
    struct.pack_into("<H", boot, 19, 0)
    boot[21] = 0xF8
    struct.pack_into("<H", boot, 22, 0)
    struct.pack_into("<H", boot, 24, 63)
    struct.pack_into("<H", boot, 26, 255)
    struct.pack_into("<I", boot, 28, PARTITION_START_LBA)
    struct.pack_into("<I", boot, 32, PARTITION_SECTORS)
    struct.pack_into("<I", boot, 36, fat_sectors)
    struct.pack_into("<H", boot, 40, 0)  # mirrored FATs.
    struct.pack_into("<H", boot, 42, 0)  # FAT32 version 0.0.
    struct.pack_into("<I", boot, 44, 2)  # root directory starts at cluster 2.
    struct.pack_into("<H", boot, 48, 1)  # FSInfo sector.
    struct.pack_into("<H", boot, 50, 6)  # backup boot sector.
    boot[64] = 0x80
    boot[66] = 0x29
    struct.pack_into("<I", boot, 67, 0x5041_4748)
    boot[71:82] = b"PAGH E2E   "
    boot[82:90] = b"FAT32   "
    boot[510:512] = b"\x55\xaa"

    fsinfo = bytearray(SECTOR_SIZE)
    struct.pack_into("<I", fsinfo, 0, 0x4161_5252)
    struct.pack_into("<I", fsinfo, 484, 0x6141_7272)
    struct.pack_into("<I", fsinfo, 488, data_clusters - 2)
    struct.pack_into("<I", fsinfo, 492, 4)
    struct.pack_into("<I", fsinfo, 508, 0xAA55_0000)

    mbr = bytearray(SECTOR_SIZE)
    entry = 446
    mbr[entry] = 0  # non-bootable.
    mbr[entry + 1:entry + 4] = b"\xfe\xff\xff"
    mbr[entry + 4] = 0x0C  # FAT32 with LBA addressing.
    mbr[entry + 5:entry + 8] = b"\xfe\xff\xff"
    struct.pack_into("<I", mbr, entry + 8, PARTITION_START_LBA)
    struct.pack_into("<I", mbr, entry + 12, PARTITION_SECTORS)
    mbr[510:512] = b"\x55\xaa"

    # FAT[0]/FAT[1] are reserved; cluster 2 is the root directory and cluster 3
    # contains the known file. All values are 28-bit FAT entries.
    fat = bytearray(SECTOR_SIZE)
    struct.pack_into("<IIII", fat, 0, 0x0FFF_FFF8, 0x0FFF_FFFF,
                     0x0FFF_FFFF, 0x0FFF_FFFF)
    root = bytearray(SECTOR_SIZE)
    root[0:11] = b"PAGH E2E   "
    root[11] = 0x08  # volume label
    root[32:43] = TEST_FILENAME
    root[43] = 0x20  # archive attribute
    struct.pack_into("<H", root, 32 + 14, 0)  # creation time
    struct.pack_into("<H", root, 32 + 16, 0x5821)  # 2024-01-01
    struct.pack_into("<H", root, 32 + 18, 0x5821)  # last-access date
    struct.pack_into("<H", root, 32 + 22, 0)  # write time
    struct.pack_into("<H", root, 32 + 24, 0x5821)  # write date
    struct.pack_into("<H", root, 32 + 20, 0)  # first cluster high word
    struct.pack_into("<H", root, 32 + 26, 3)  # first cluster low word
    struct.pack_into("<I", root, 32 + 28, len(TEST_PAYLOAD))

    fat_lba = PARTITION_START_LBA + reserved_sectors
    data_lba = fat_lba + fat_count * fat_sectors
    root_lba = data_lba  # cluster 2
    file_lba = data_lba + sectors_per_cluster  # cluster 3
    with path.open("wb") as image:
        image.truncate(image_sectors * SECTOR_SIZE)
        image.seek(0)
        image.write(mbr)
        image.seek(PARTITION_START_LBA * SECTOR_SIZE)
        image.write(boot)
        image.seek((PARTITION_START_LBA + 1) * SECTOR_SIZE)
        image.write(fsinfo)
        image.seek((PARTITION_START_LBA + 6) * SECTOR_SIZE)
        image.write(boot)
        image.seek((PARTITION_START_LBA + 7) * SECTOR_SIZE)
        image.write(fsinfo)
        image.seek(fat_lba * SECTOR_SIZE)
        image.write(fat)
        image.seek((fat_lba + fat_sectors) * SECTOR_SIZE)
        image.write(fat)
        image.seek(root_lba * SECTOR_SIZE)
        image.write(root)
        image.seek(file_lba * SECTOR_SIZE)
        image.write(TEST_PAYLOAD)

    return {
        "partition_start_lba": PARTITION_START_LBA,
        "partition_sectors": PARTITION_SECTORS,
        "fat_sectors": fat_sectors,
        "data_clusters": data_clusters,
        "payload_bytes": len(TEST_PAYLOAD),
        "payload": TEST_PAYLOAD.decode("ascii"),
        "filename": "E2E.TXT",
        "volume_bytes": volume_bytes,
    }
