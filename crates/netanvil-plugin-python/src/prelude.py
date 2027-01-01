"""Runs once in every new interpreter, before the plugin's script.

The host has put `log` and the name of the script's file, `FILE`, here.
"""

import io
import sys

# Later output is dropped. Scripts often print for every request.
MAX_PRINTED_LINES = 1000
# A line that does not end is logged in parts.
MAX_LINE_LENGTH = 10_000


class TimeLimitExceeded(BaseException):
    """Raised in a call that takes too long, until the call ends.

    Not an `Exception`, so that handlers for those do not catch it.
    """


class Log(io.TextIOBase):
    """Takes what the script prints to the log of the host."""

    def __init__(self):
        self.rest = ""
        self.printed = 0

    def writable(self):
        return True

    def write(self, text):
        *lines, self.rest = (self.rest + text).split("\n")
        if len(self.rest) > MAX_LINE_LENGTH:
            lines.append(self.rest)
            self.rest = ""
        for line in lines:
            if self.printed < MAX_PRINTED_LINES:
                self.printed += 1
                log(line)
                if self.printed == MAX_PRINTED_LINES:
                    log(None)
        return len(text)


sys.stdout = sys.stderr = sys.__stdout__ = sys.__stderr__ = Log()
# The terminal belongs to the host.
sys.stdin = sys.__stdin__ = None


def describe(error):
    """An exception as text, with the last line of the script that it passed."""
    line = None
    trace = error.__traceback__
    while trace is not None:
        if trace.tb_frame.f_code.co_filename == FILE:
            line = trace.tb_lineno
        trace = trace.tb_next
    text = str(error)
    text = f"{type(error).__name__}: {text}" if text else type(error).__name__
    return text if line is None else f"{text} (line {line})"
