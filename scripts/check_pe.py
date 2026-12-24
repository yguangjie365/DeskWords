#!/usr/bin/env python3
"""检查 Windows 可执行文件的 PE 子系统。

便携版要求 GUI 子系统（2），否则双击会带出控制台窗口。
"""

import sys

GUI = 2
CONSOLE = 3


def main():
    if len(sys.argv) != 2:
        print("usage: check_pe.py <exe>")
        return 2
    path = sys.argv[1]
    data = open(path, "rb").read()
    if data[:2] != b"MZ":
        print(f"FAIL  {path}: not a PE file")
        return 1
    offset = int.from_bytes(data[0x3C:0x40], "little")
    if data[offset:offset + 4] != b"PE\0\0":
        print(f"FAIL  {path}: missing PE signature")
        return 1
    machine = int.from_bytes(data[offset + 4:offset + 6], "little")
    magic = int.from_bytes(data[offset + 24:offset + 26], "little")
    subsystem = int.from_bytes(data[offset + 24 + 0x44:offset + 24 + 0x46], "little")
    print(f"machine=0x{machine:04x} optional_magic=0x{magic:04x} subsystem={subsystem}")
    if machine != 0x8664:
        print("FAIL  expected x86-64")
        return 1
    if subsystem != GUI:
        label = "console" if subsystem == CONSOLE else "unknown"
        print(f"FAIL  subsystem is {label}; release build must use windows subsystem")
        return 1
    print("PASS  GUI subsystem")
    return 0


if __name__ == "__main__":
    sys.exit(main())
