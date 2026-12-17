"""Regression transcripts for userspace ppkg command completion in QEMU."""
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "tools"))
from e2e import _ppkg_command_result


class CommandCompletion(unittest.TestCase):
    marker = r"ppkg: done - \d+ packages available"

    def test_initial_prompt_and_input_echo_do_not_complete_update(self):
        transcript = "pagh:/> ppkg update\n[INFO] log: 47 line(s) written\n"
        self.assertIsNone(_ppkg_command_result(transcript, self.marker))
        transcript += "lxrun: started Compat_Process pid 8\n"
        self.assertIsNone(_ppkg_command_result(transcript, self.marker))
        transcript += "ppkg: done - 68829 packages available\n"
        self.assertIsNone(_ppkg_command_result(transcript, self.marker))
        transcript += "[INFO] [tty] session 0: foreground pgid 8 -> 1\npagh:/> "
        self.assertTrue(_ppkg_command_result(transcript, self.marker))

    def test_error_is_a_failure_after_return_to_shell(self):
        transcript = "ppkg: verify FAIL stage=index cause=HashMismatch\npagh:/> "
        self.assertFalse(_ppkg_command_result(transcript, self.marker))

    def test_marker_followed_by_an_echoed_command_is_still_running(self):
        transcript = "ppkg: done - 3 packages available\npagh:/> ppkg install probe\n"
        self.assertIsNone(_ppkg_command_result(transcript, self.marker))

    def test_crlf_and_following_kernel_log_preserve_completion(self):
        transcript = "ppkg: done - 3 packages available\r\npagh:/> \r\n[INFO] log flushed\r\n"
        self.assertTrue(_ppkg_command_result(transcript, self.marker))


if __name__ == "__main__":
    unittest.main()
