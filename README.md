# The Clerk

<img src="assets/the-clerk.svg" alt="The Clerk app mark" width="72" height="72">

The Clerk is a local Rust PDF workbench. It has a desktop interface and a command-line entry point. Files are processed on the device; the app does not upload documents.

## Run

Install stable Rust. Put the Poppler tools `pdfinfo`, `pdftoppm`, and `pdftotext` on PATH for rendering and text extraction. For DOCX/PPTX-to-PDF, install LibreOffice and put its program directory (containing `soffice`) on PATH. XLSX-to-PDF uses an in-app, simplified spreadsheet layout. The desktop interface uses a light theme.

```sh
cargo run --features desktop --bin the-clerk-gui
cargo run -- --help
cargo test
```

## Tools

| Operation | Intended output |
| --- | --- |
| Optimize | Lossless rewrite of a PDF; compressed scans may not shrink |
| PDF → JPG | One image per page; choose a render resolution |
| JPG → PDF | Assemble JPEGs in order without recompressing them; original image metadata may be retained |
| PDF → Word | Editable text in DOCX; does not reproduce complex layouts |
| PDF → PowerPoint | One rendered page per slide in PPTX, not editable slide objects |
| PDF → Excel | Best-effort extraction into XLSX, not an original spreadsheet reconstruction |
| Word, PowerPoint → PDF | Local LibreOffice conversion for unencrypted DOCX and PPTX |
| Excel → PDF | Native XLSX conversion of displayed cell values; Excel formatting and charts are not reproduced; formulas use cached values only |
| PDF ↔ HTML | Text-first export and import; HTML import does not render CSS or load external content |
| Edit PDF pages | Merge, reorder, extract, rotate and crop pages; omit pages to remove them |
| Page numbers / watermarks | Add visible numbering or a text watermark to selected pages |
| Edit existing text | Find and replace printable ASCII in supported editable PDF text; no paragraph reflow |
| Passwords | Protect an unencrypted copy and unlock an encrypted copy with the known password |
| Permanent redaction | Black out a rectangle on selected pages and build a new image-only PDF for the whole document |
| Sign visibly | Stamp a typed name on a new copy; not a certificate or proof of identity |
| Compare | Local HTML report for visual differences; not a semantic or accessibility comparison |

Find & Replace changes supported text rather than drawing a cover over it. It cannot edit scans, outlined text, encrypted files, or every font and layout. Cropping, overwriting text, watermarks, and page numbers are not redaction. Redaction permanently removes pixels in the selected rectangle in a new copy and flattens every page, discarding selectable text, links, forms, and metadata. Review that output before sharing. The Clerk does not perform OCR. Keep source documents and inspect exported files before relying on them. Edit only unsigned copies. Page selection and merging produce page-only documents, not full copies of metadata, bookmarks, attachments, or forms. Review Excel PDFs before sharing: hidden rows or columns in visible sheets can be included. Only use trusted Office inputs: LibreOffice runs in a fresh profile, not a network sandbox.

## Interface

The light desktop workspace uses a grouped tool rail, a file queue, and one primary action for the active task. The design pass used [Impeccable’s product UI guidance](https://github.com/pbakaus/impeccable); Impeccable is not a runtime dependency.

## CLI examples

```sh
cargo run -- optimize original.pdf smaller.pdf
cargo run -- pdf-to-jpg original.pdf rendered 150
cargo run -- jpg-to-pdf album.pdf first.jpg second.jpg
cargo run -- pdf-to-docx original.pdf original.docx
cargo run -- pdf-to-pptx original.pdf original.pptx
cargo run -- pdf-to-xlsx original.pdf original.xlsx
cargo run -- office-to-pdf original.docx converted.pdf
cargo run -- pdf-to-html original.pdf original.html
cargo run -- html-to-pdf original.html converted.pdf
cargo run -- select-pages original.pdf excerpt.pdf 3,1,2
cargo run -- rotate original.pdf rotated.pdf 90 1,2
cargo run -- merge combined.pdf first.pdf second.pdf
cargo run -- crop original.pdf cropped.pdf 12 12 12 12
cargo run -- number-pages original.pdf numbered.pdf 1
cargo run -- watermark original.pdf marked.pdf DRAFT
cargo run -- replace-text original.pdf updated.pdf "Old title" "New title" 1
cargo run -- stamp-signature original.pdf signed-copy.pdf "Example Name" 1
cargo run -- compare original.pdf updated.pdf compare.html
cargo run -- redact original.pdf redacted.pdf 30 40 110 25 144 1
```
