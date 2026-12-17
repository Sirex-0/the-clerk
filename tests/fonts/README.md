# Synthetic font fixtures

The optional generator creates its own PDFs with a local TrueType font. It does not read user documents, require hosted software, or ship any font binary. The tests exercise a one-byte ReportLab TrueType subset and horizontal two-byte CID fonts with identity and explicit glyph mappings. A separate fixture contains a supplementary Unicode character.

Requires Python packages PyMuPDF, pypdf, ReportLab, fontTools, Pillow and Poppler's pdftotext. Point the generator at a local DejaVu Sans TTF (or compatible test font).

```sh
python tests/fonts/generate.py --font /path/to/DejaVuSans.ttf --out /tmp/clerk-font-fixtures
cargo build --locked --bin the-clerk
target/debug/the-clerk replace-text /tmp/clerk-font-fixtures/cid-identity.pdf /tmp/clerk-font-fixtures/edited.pdf 'Ready: café α' 'Ready: été Ω' 1
pdftotext /tmp/clerk-font-fixtures/edited.pdf -
python tests/fonts/check_clerk.py --dir /tmp/clerk-font-fixtures target/debug/the-clerk
```

Expect the replacement line and the unchanged glyph specimen to remain searchable. Trying the replacement `Ready: été Ж` should fail with no output, because the fixture has no mapping for Ж even though the source TrueType font supports it.
