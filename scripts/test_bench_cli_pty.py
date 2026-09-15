"""Regression checks for recognizing the input generation in PTY output."""

import unittest

from bench_cli_pty import latest_prompt_segment


class PromptRecognitionTest(unittest.TestCase):
    def test_candidate_with_query_prefix_is_not_the_input_prompt(self):
        self.assertIsNone(latest_prompt_segment("\r\n> needlemark.txt\r", "needlemark"))

    def test_last_complete_input_prompt_is_used_after_progressive_redraws(self):
        output = (
            "\r> needlema\r\n  1 matches · 101 files\r\n> needlemark.txt\r"
            "\r> needlemark\r\n  searching 101 files…\r"
            "\r> needlemark\r\n  1 matches · 101 files\r\n> needlemark.txt\r"
        )
        segment = latest_prompt_segment(output, "needlemark")
        self.assertEqual(segment, "\r\n  1 matches · 101 files\r\n> needlemark.txt\r")


if __name__ == "__main__":
    unittest.main()
