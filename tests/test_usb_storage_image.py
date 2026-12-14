#!/usr/bin/env python3
"""Host checks for the isolated FAT32 medium used by usb-storage E2E."""
from __future__ import annotations

import hashlib
import pathlib
import struct
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import usb_fat32  # noqa: E402


class UsbFat32ImageTests(unittest.TestCase):
    def test_generated_image_is_reproducible(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pagh-usb-image-repeat-") as directory:
            first = pathlib.Path(directory) / "first.img"
            second = pathlib.Path(directory) / "second.img"
            usb_fat32.create_usb_fat32_image(first)
            usb_fat32.create_usb_fat32_image(second)
            self.assertEqual(self._sha256(first), self._sha256(second))

    def test_generated_mbr_fat32_volume_contains_known_file(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pagh-usb-image-test-") as directory:
            image_path = pathlib.Path(directory) / "usb.img"
            info = usb_fat32.create_usb_fat32_image(image_path)
            with image_path.open("rb") as image:
                self.assertEqual(image_path.stat().st_size,
                                 (usb_fat32.PARTITION_START_LBA
                                  + usb_fat32.PARTITION_SECTORS) * 512)

                mbr = image.read(512)
                self.assertEqual(mbr[510:512], b"\x55\xaa")
                partition = 446
                self.assertEqual(mbr[partition + 4], 0x0c)
                self.assertEqual(struct.unpack_from("<I", mbr, partition + 8)[0],
                                 usb_fat32.PARTITION_START_LBA)
                self.assertEqual(struct.unpack_from("<I", mbr, partition + 12)[0],
                                 usb_fat32.PARTITION_SECTORS)

                image.seek(usb_fat32.PARTITION_START_LBA * 512)
                boot = image.read(512)
                self.assertEqual(boot[510:512], b"\x55\xaa")
                self.assertEqual(struct.unpack_from("<H", boot, 11)[0], 512)
                self.assertEqual(boot[13], 1)
                self.assertEqual(struct.unpack_from("<H", boot, 14)[0], 32)
                self.assertEqual(boot[16], 2)
                self.assertEqual(struct.unpack_from("<I", boot, 32)[0],
                                 usb_fat32.PARTITION_SECTORS)
                fat_sectors = struct.unpack_from("<I", boot, 36)[0]
                self.assertEqual(fat_sectors, info["fat_sectors"])
                self.assertEqual(boot[82:90], b"FAT32   ")

                image.seek((usb_fat32.PARTITION_START_LBA + 1) * 512)
                fsinfo = image.read(512)
                self.assertEqual(struct.unpack_from("<I", fsinfo, 0)[0], 0x4161_5252)
                self.assertEqual(struct.unpack_from("<I", fsinfo, 484)[0], 0x6141_7272)
                self.assertEqual(struct.unpack_from("<I", fsinfo, 508)[0], 0xaa55_0000)
                image.seek((usb_fat32.PARTITION_START_LBA + 6) * 512)
                self.assertEqual(image.read(512), boot)

                data_lba = (usb_fat32.PARTITION_START_LBA + 32
                            + 2 * fat_sectors)
                fat_offset = (usb_fat32.PARTITION_START_LBA + 32) * 512
                image.seek(fat_offset)
                first_fat = image.read(fat_sectors * 512)
                image.seek(fat_offset + fat_sectors * 512)
                self.assertEqual(image.read(fat_sectors * 512), first_fat)
                self.assertEqual(struct.unpack_from("<IIII", first_fat),
                                 (0x0fff_fff8, 0x0fff_ffff,
                                  0x0fff_ffff, 0x0fff_ffff))

                image.seek(data_lba * 512)
                root = image.read(512)
                self.assertEqual(root[0:11], b"PAGH E2E   ")
                self.assertEqual(root[11], 0x08)
                entry = root[32:64]
                self.assertEqual(entry[0:11], usb_fat32.TEST_FILENAME)
                self.assertEqual(entry[11], 0x20)
                self.assertEqual(struct.unpack_from("<H", entry, 20)[0], 0)
                self.assertEqual(struct.unpack_from("<H", entry, 26)[0], 3)
                payload_size = struct.unpack_from("<I", entry, 28)[0]
                self.assertEqual(payload_size, len(usb_fat32.TEST_PAYLOAD))

                image.seek((data_lba + 1) * 512)
                self.assertEqual(image.read(payload_size), usb_fat32.TEST_PAYLOAD)

                cluster_count = (usb_fat32.PARTITION_SECTORS - 32
                                 - 2 * fat_sectors)
                self.assertGreaterEqual(cluster_count, 65_525)
                self.assertEqual(info["data_clusters"], cluster_count)

    @staticmethod
    def _sha256(path: pathlib.Path) -> str:
        digest = hashlib.sha256()
        with path.open("rb") as image:
            for chunk in iter(lambda: image.read(1024 * 1024), b""):
                digest.update(chunk)
        return digest.hexdigest()


if __name__ == "__main__":
    unittest.main()
