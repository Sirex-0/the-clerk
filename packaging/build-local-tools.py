#!/usr/bin/env python3
"""Build the Clerk's offline Windows tools ZIP from verified UCRT64 archives.

Build-time requirements: Python 3.11+, zstandard, GNU objdump with PE support.
This does not run anything from the archives, extract paths verbatim, or
download packages at install time. See LOCAL-TOOLS.md for the source release.
"""
import argparse
import hashlib
import json
import pathlib
import re
import subprocess
import tarfile
import tempfile
import zipfile

import zstandard

HERE = pathlib.Path(__file__).resolve().parent
EXES = {"pdfinfo.exe", "pdftoppm.exe", "pdftotext.exe", "tesseract.exe"}
# NSS's built-in roots and internal soft token use runtime loads, not PE imports.
NSS_RUNTIME = {"freebl3.dll", "nssckbi.dll", "softokn3.dll"}
TESSDATA = {"eng.traineddata", "osd.traineddata"}
PDF_FONT_SHA256 = "c7845420925a23d88ed830a63957b8af85a66a8daf8d9fc90e843673b2ef1a59"
MAX_FILES = 4096
MAX_FILE = 128 * 1024 * 1024
MAX_PACKED = 192 * 1024 * 1024
MAX_EXPANDED = 448 * 1024 * 1024
WINDOWS_DLLS = set("""
    advapi32 bcrypt bcryptprimitives cabinet cfgmgr32 combase comctl32 comdlg32
    crypt32 cryptbase cryptui d2d1 dbghelp dnsapi dwmapi dwrite gdi32 gdi32full
    hid imm32 iphlpapi kernel32 kernelbase mpr msimg32 msvcrt mswsock ncrypt netapi32
    normaliz ntdll ole32 oleacc oleaut32 powrprof psapi rpcrt4 secur32 setupapi
    shcore shell32 shlwapi ucrtbase user32 userenv usp10 version winhttp wininet winmm
    winscard winspool wintrust wldap32 ws2_32 wtsapi32 xmllite
""".split())


def digest(path):
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def is_system_dll(dll):
    return dll.removesuffix(".dll") in WINDOWS_DLLS or dll.startswith(
        ("api-ms-win-", "ext-ms-win-")
    )


def safe_leaf(leaf):
    return re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9+_ .-]*", leaf) and not leaf.endswith((".", " "))


def copy_member(archive, member, destination):
    if not member.isfile() or not 0 < member.size <= MAX_FILE:
        raise ValueError(f"Not a bounded ordinary package file: {member.name}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with archive.extractfile(member) as source, destination.open("xb") as out:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            out.write(chunk)


def imports(path):
    result = subprocess.run(
        ["objdump", "-p", str(path)], check=True, encoding="utf-8", errors="replace",
        capture_output=True, timeout=25,
    ).stdout
    if "file format pei-x86-64" not in result or "PE32+" not in result:
        raise ValueError(f"Expected Windows x64 PE32+: {path.name}")
    if re.search(r"(?m)^Entry d (?!0+\s+0+\s+).*Delay Import", result):
        raise ValueError(f"Unexpected delay-load import table: {path.name}")
    return set(dll.lower() for dll in re.findall(r"(?im)^\s*DLL Name:\s*(\S+)\s*$", result))


def build(options):
    lock = json.loads(options.lock.read_text(encoding="utf-8"))
    if options.output.exists():
        raise FileExistsError(options.output)
    if options.pdf_font.stat().st_size != 572 or digest(options.pdf_font) != PDF_FONT_SHA256:
        raise ValueError("Tesseract PDF font differs from the pinned 5.5.5 upstream file")
    with tempfile.TemporaryDirectory(prefix="clerk-windows-tools-") as temporary:
        stage = pathlib.Path(temporary)
        binaries, data, licenses = {}, {}, {}
        for pkg in lock["packages"]:
            name = pkg["name"].removeprefix("mingw-w64-ucrt-x86_64-")
            if not safe_leaf(name) or not safe_leaf(pkg["archive"]):
                raise ValueError("Unexpected package name in lock")
            package = options.cache / pkg["archive"]
            if package.stat().st_size != pkg["size"] or digest(package) != pkg["sha256"]:
                raise ValueError(f"Package does not match its verified SHA-256: {package.name}")
            with package.open("rb") as binary, tarfile.open(
                fileobj=zstandard.ZstdDecompressor().stream_reader(binary), mode="r|"
            ) as tar:
                for member in tar:
                    if not member.isfile() or not member.size:
                        continue
                    path = pathlib.PurePosixPath(member.name)
                    pieces = path.parts
                    if any(part in {".", ".."} or not safe_leaf(part) for part in pieces):
                        continue
                    lower = path.name.lower()
                    if pieces[:2] == ("ucrt64", "bin") and len(pieces) == 3 and (
                        lower in EXES or lower.endswith(".dll")
                    ):
                        if lower in binaries:
                            raise ValueError(f"Duplicate Windows binary provider: {lower}")
                        local = stage / "candidate-bin" / path.name
                        copy_member(tar, member, local)
                        binaries[lower] = (local, name)
                    elif pieces[:3] == ("ucrt64", "share", "tessdata") and lower in TESSDATA and len(pieces) == 4:
                        entry = f"tessdata/{lower}"
                        local = stage / entry
                        copy_member(tar, member, local)
                        data[entry] = (local, name)
                    elif pieces[:3] == ("ucrt64", "share", "poppler") and name == "poppler-data":
                        entry = "/".join(pieces[1:])
                        local = stage / entry
                        copy_member(tar, member, local)
                        data[entry] = (local, name)
                    elif pieces[:3] == ("ucrt64", "share", "licenses") and len(pieces) >= 4:
                        entry = "/".join(("licenses", name, *pieces[3:]))
                        local = stage / entry
                        copy_member(tar, member, local)
                        licenses[entry] = (local, name)

        pending = set(EXES | NSS_RUNTIME)
        closure = {}
        system = set()
        unexpected = set()
        while pending:
            dll = pending.pop()
            if dll in closure or dll in system or dll in unexpected:
                continue
            if dll not in binaries:
                if "msys-2.0" in dll or not is_system_dll(dll):
                    unexpected.add(dll)
                else:
                    system.add(dll)
                continue
            local, name = binaries[dll]
            closure[dll] = (local, name)
            pending.update(imports(local))
        if unexpected:
            raise ValueError(f"Unresolved non-system Windows DLLs: {', '.join(sorted(unexpected))}")
        if not all(f"tessdata/{name}" in data for name in TESSDATA):
            raise ValueError("OCR model data missing")
        runtime = {f"bin/{name}": item for name, item in closure.items()}
        runtime.update(data)
        used = {name for _, name in runtime.values()}
        runtime.update({path: info for path, info in licenses.items() if info[1] in used})
        packed = {path: file for path, (file, _) in runtime.items()}
        packed["tessdata/pdf.ttf"] = options.pdf_font
        notices = stage / "source-notices.txt"
        lines = [
            "The Clerk local tool bundle (Windows x64 / UCRT)",
            "", "These independent tools are not linked into The Clerk.",
            "Keep the matching The-Clerk-Local-Tools-Source.zip beside the installer when distributing it.",
            "Each corresponding MSYS2 source archive (upstream source, recipe, and patches) is listed below.",
            "Source package directory: https://repo.msys2.org/mingw/sources/",
            f"Signed MSYS2 package DB SHA-256: {lock['db_sha256']}",
            f"MSYS2 package DB OpenPGP signer: {lock['db_signer']}", "",
            "Tesseract pdf.ttf: Apache-2.0, Tesseract 5.5.5 source, tessdata/pdf.ttf",
            f"SHA-256: {PDF_FONT_SHA256}", "",
        ]
        for pkg in lock["packages"]:
            if pkg["name"].removeprefix("mingw-w64-ucrt-x86_64-") not in used:
                continue
            lines.extend((pkg["archive"], f"  License: {', '.join(pkg['license'])}",
                          f"  Package SHA-256: {pkg['sha256']}", f"  Upstream: {pkg['homepage']}",
                          f"  Source: {lock['source_repo']}/{pkg['source']}", ""))
        notices.write_text("\n".join(lines), encoding="utf-8")
        packed["licenses/source-notices.txt"] = notices
        if len(packed) > MAX_FILES or sum(p.stat().st_size for p in packed.values()) > MAX_EXPANDED:
            raise ValueError("Local tools exceed launcher payload limits")
        entries = {}
        library_entries = []
        with zipfile.ZipFile(options.output, "x", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as bundle:
            for name, path in sorted(packed.items()):
                if len(name) > 220 or any(not safe_leaf(part) for part in name.split("/")):
                    raise ValueError(f"Unsafe setup payload entry: {name}")
                info = zipfile.ZipInfo(name, (2026, 1, 1, 0, 0, 0))
                info.compress_type = zipfile.ZIP_DEFLATED
                info.external_attr = 0o100644 << 16
                bundle.writestr(info, path.read_bytes(), compresslevel=6)
                entries[name] = digest(path)
                if name.lower().endswith(".dll"):
                    library_entries.append(name)
        if options.output.stat().st_size > MAX_PACKED:
            raise ValueError("Compressed local-tools ZIP exceeds setup limit")
        metadata = {"bundle_sha256": digest(options.output), "used_packages": sorted(used),
                    "system_imports": sorted(system), "dlls": library_entries, "entry_sha256": entries}
        print(json.dumps(metadata, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lock", type=pathlib.Path, default=HERE / "local-tools-lock.json")
    parser.add_argument("--cache", required=True, type=pathlib.Path)
    parser.add_argument("--pdf-font", required=True, type=pathlib.Path)
    parser.add_argument("--output", required=True, type=pathlib.Path)
    build(parser.parse_args())
