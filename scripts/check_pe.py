#!/usr/bin/env python3
"""检查 Windows 可执行文件的 PE 子系统与导入表。

便携版要求：
1. GUI 子系统（2），否则双击会带出控制台窗口；
2. 只导入 Windows 自带系统 DLL，不能依赖 VC++ 运行库（VCRUNTIME140.dll 等），
   否则“解压即用”的绿色便携承诺在干净机器上不成立。
"""

import sys

GUI = 2
CONSOLE = 3

# Windows 11 自带、允许被导入的系统 DLL（小写）。
SYSTEM_DLLS = {
    "advapi32.dll",
    "bcrypt.dll",
    "bcryptprimitives.dll",
    "combase.dll",
    "comctl32.dll",
    "dbghelp.dll",
    "dwmapi.dll",
    "gdi32.dll",
    "gdi32full.dll",
    "imm32.dll",
    "kernel32.dll",
    "kernelbase.dll",
    "msvcrt.dll",
    "ntdll.dll",
    "ole32.dll",
    "oleaut32.dll",
    "rpcrt4.dll",
    "sechost.dll",
    "shell32.dll",
    "shlwapi.dll",
    "user32.dll",
    "uxtheme.dll",
    "win32u.dll",
    "winhttp.dll",
    "winmm.dll",
    "ws2_32.dll",
}

SYSTEM_PREFIXES = ("api-ms-win-", "ext-ms-win-")


def rva_to_offset(rva, sections):
    for va, vsize, raw_off, raw_size in sections:
        span = max(vsize, raw_size)
        if va <= rva < va + span:
            return raw_off + (rva - va)
    return None


def imported_dlls(data):
    """解析 PE 导入表，返回被导入的 DLL 名（小写）。"""
    offset = int.from_bytes(data[0x3C:0x40], "little")
    coff = offset + 4
    num_sections = int.from_bytes(data[coff + 2:coff + 4], "little")
    opt_size = int.from_bytes(data[coff + 16:coff + 18], "little")
    opt = coff + 20
    magic = int.from_bytes(data[opt:opt + 2], "little")
    data_dirs = opt + (112 if magic == 0x20B else 96)
    import_rva = int.from_bytes(data[data_dirs + 8:data_dirs + 12], "little")
    sections_off = opt + opt_size
    sections = []
    for index in range(num_sections):
        base = sections_off + index * 40
        vsize = int.from_bytes(data[base + 8:base + 12], "little")
        va = int.from_bytes(data[base + 12:base + 16], "little")
        raw_size = int.from_bytes(data[base + 16:base + 20], "little")
        raw_off = int.from_bytes(data[base + 20:base + 24], "little")
        sections.append((va, vsize, raw_off, raw_size))
    dlls = []
    if import_rva == 0:
        return dlls
    desc_off = rva_to_offset(import_rva, sections)
    while desc_off is not None and desc_off + 20 <= len(data):
        desc = data[desc_off:desc_off + 20]
        if desc == b"\x00" * 20:
            break
        name_rva = int.from_bytes(desc[12:16], "little")
        if name_rva == 0:
            break
        name_off = rva_to_offset(name_rva, sections)
        if name_off is None:
            break
        end = data.find(b"\x00", name_off)
        if end < 0:
            break
        dlls.append(data[name_off:end].decode("ascii", "replace").lower())
        desc_off += 20
    return dlls


def is_system_dll(name):
    return name in SYSTEM_DLLS or name.startswith(SYSTEM_PREFIXES)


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

    dlls = imported_dlls(data)
    if not dlls:
        print("FAIL  no import table entries found")
        return 1
    foreign = [name for name in dlls if not is_system_dll(name)]
    print("imports: " + ", ".join(sorted(set(dlls))))
    if foreign:
        print("FAIL  non-system runtime dependencies: " + ", ".join(sorted(set(foreign))))
        print("      enable +crt-static or bundle the runtime; portable build must be self-contained")
        return 1
    print("PASS  GUI subsystem + system-only imports")
    return 0


if __name__ == "__main__":
    sys.exit(main())
