# Optional Windows local-tools bundle

The Windows installer can carry offline Poppler (`pdfinfo`, `pdftoppm`,
`pdftotext`) and Tesseract. It stages a SHA-256-pinned `Local tools.zip` into the
versioned install folder. The executables are built by MSYS2 for **Windows x64
UCRT** and are invoked as separate processes. No system installation,
environment-path change, or installer-time download is needed.

## Provenance and rebuilding the ZIP

The versioned `local-tools-lock.json` identifies the exact matching
[MSYS2 UCRT64](https://repo.msys2.org/mingw/ucrt64/) package archives. The
registry database signature was checked with the published
[MSYS2 packager signing fingerprint](https://www.msys2.org/dev/keyring/)
`5F944B027F7FE2091985AA2EFA11531AA0AA7F57` against the pinned MSYS2 keyring
release `20261203`, archive SHA-256
`d282502300a6acb35f370947a317f790c51915c41489fdc96275df8233bac540`.
Download the file named by `archive` for each entry from the `repo` in the
lock into one cache directory. The build checks the exact size and SHA-256
before reading every package. Use the same package snapshot, not a mix of
independent current registry downloads.

The `pdf.ttf` renderer asset is required by Tesseract. Extract
`tesseract-5.5.5/tessdata/pdf.ttf` from the
[Tesseract 5.5.5 source](https://codeload.github.com/tesseract-ocr/tesseract/tar.gz/refs/tags/5.5.5)
SHA-256 `b02cf6f37cfc95be5bf7e4b2d39e51997b1ac41f7beb4e2bd16777bb67561c79`.
The bundler checks the extracted font's SHA-256 too. The other data files are
English and orientation models from MSYS2, and Poppler's CMaps.

On a build machine with Python 3.11+, the `zstandard` Python module, and GNU
`objdump` with x64 PE support:

```sh
python3 packaging/build-local-tools.py --cache "$PACKAGE_CACHE" \
  --pdf-font "$PACKAGE_CACHE/pdf.ttf" --output 'Local tools.zip' > local-tools-manifest.json
```

The build is read-only with respect to the downloaded packages. It extracts
only ordinary allowlisted files, checks PE architecture, and walks the actual
Windows import tables. The NSS DLLs loaded at runtime are included explicitly.
The result is an app-private helper folder, not an MSYS2 environment.

## Distribution and QA

Place `The-Clerk-Local-Tools-Source.zip` beside any published or shared setup
containing this bundle. It supplies the original, exact MSYS2 corresponding
source files, patches, recipes, checksums, signatures, and notices for the
redistributed binaries. Do not omit it when sharing the installer; a reference
to a project home page alone is not the corresponding source. Runtime licenses
and component source URLs are listed in the installed `tools/licenses/` folder.
If refreshing the packages, verify registry signatures and rebuild both files.

PE architecture/import verification on Linux is not a Windows execution test.
Before calling a new bundle Windows-tested, exercise application-relative runs
of `pdfinfo`, `pdftoppm`, `pdftotext`, `tesseract --list-langs`, and a full scanned
PDF OCR run on a clean Windows x64 system with no corresponding external tools
on PATH. Confirm the output remains a visible, searchable PDF and the input
file is unchanged.
