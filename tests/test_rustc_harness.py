"""Serial evidence must belong to this guest build and the requested stage."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'tools'))
from rustc_e2e import check_output
from e2e import boot_integrity, make_boot_tag


class RustCompilation(unittest.TestCase):
    versions = 'rustc 1.99.0-nightly\r\ncargo 1.99.0-nightly\r\n'
    hello = 'RUSTPROBE hello abc\r\n'
    link = 'RUSTPROBE cargo\n[INFO] compiling\nRUSTPROBE kernel\n'
    done = 'RUSTPROBE PASS\n'

    def test_hello(self):
        log = self.versions + self.hello + self.done
        self.assertTrue(check_output(log, 'abc', False))
        self.assertFalse(check_output(log, 'def', False))
        self.assertFalse(check_output(log, 'abc', True))

    def test_no_echo_or_failed_run(self):
        for extra in ['pagh:/> echo ', 'RUSTPROBE FAIL 8\n']:
            log = self.versions + extra + self.hello + self.done
            self.assertFalse(check_output(log, 'abc', False))

    def test_kernel_stages(self):
        log = self.versions + self.hello + self.link + self.done
        self.assertTrue(check_output(log, 'abc', True))
        for missing in [self.versions, self.hello, self.link, self.done]:
            self.assertFalse(check_output(log.replace(missing, ''), 'abc', True))
        for stage in ('RUSTPROBE cargo\n', 'RUSTPROBE kernel\n'):
            self.assertFalse(check_output(log.replace(stage, ''), 'abc', True))
            self.assertFalse(check_output(log.replace(stage, stage * 2), 'abc', True))
        self.assertFalse(check_output(log.replace(self.link, 'RUSTPROBE kernel\nRUSTPROBE cargo\n'),
                                      'abc', True))

    def test_identical_build_still_requires_reboot(self):
        digest = 'abc123' * 10 + '1234'
        first = make_boot_tag(digest).decode()
        second = make_boot_tag(digest, guest_build=True).decode()
        banner = '[INFO] serial\n[INFO] [BOOTID] '
        self.assertFalse(boot_integrity(banner + first, second)['verified'])
        self.assertTrue(boot_integrity(banner + second, second)['verified'])


if __name__ == '__main__':
    unittest.main()
