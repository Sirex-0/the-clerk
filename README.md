# The Clerk

<img src="assets/the-clerk.svg" alt="The Clerk app mark" width="72" height="72">

The Clerk is a local Rust PDF workbench. It has a desktop interface and a command-line entry point. Files are processed on the device; the app does not upload documents.

## Windows setup

Extract `The-Clerk-Windows-x64.zip` completely, then open **The Clerk Setup.exe**. Keep the `payload` folder beside the launcher. Setup installs for the current user without admin rights and can create a Start menu shortcut. It verifies both packaged executables and retains previous app versions rather than replacing running binaries.

The app and setup are unsigned. Use only a package you trust and compare the ZIP with its SHA-256 file when needed. Poppler, LibreOffice, OCRmyPDF and Tesseract are optional system tools and are not bundled. To build the same package on Windows x64 with Rust and MSVC Build Tools, run `./packaging/build-windows.ps1` in PowerShell.

[Preview the setup screen](packaging/setup-preview.png) (rendered in the test workspace).

## Run from source

Install stable Rust. Put the Poppler tools `pdfinfo`, `pdftoppm`, and `pdftotext` on PATH for rendering and text extraction. For DOCX/PPTX-to-PDF, install LibreOffice and put its program directory (containing `soffice`) on PATH. XLSX-to-PDF uses an in-app, simplified spreadsheet layout. For OCR, install OCRmyPDF, Tesseract, the language packs you need, and the dependencies required by your OCRmyPDF installation. Keep the commands on PATH. The desktop interface uses a light theme.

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
| Edit existing text | Find and replace case-sensitive Unicode text in supported standard and embedded TrueType PDF fonts; no paragraph reflow |
| Passwords | Protect an unencrypted copy and unlock an encrypted copy with the known password |
| Permanent redaction | Black out a rectangle on selected pages and build a new image-only PDF for the whole document |
| Sign visibly | Stamp a typed name on a new copy; not a certificate or proof of identity |
| Compare | Local HTML report for visual differences; not a semantic or accessibility comparison |
| Resize images | Fit to bounds without distortion or stretch to exact pixel dimensions |
| Convert images | Still JPEG, PNG, WebP or BMP; JPEG output uses a white background for transparency |
| Compress images | Hard decimal KB maximum (1 KB = 1,000 bytes); optionally reduce resolution |
| Remove image background | Edge-connected removal for near-solid JPEG/PNG backdrops, exported as transparent PNG |
| OCR | Add searchable text locally with OCRmyPDF and Tesseract; skip pages already containing text |
| Image size presets | Photo under 50 KB: JPEG; image under 20 KB: lossless WebP with transparency |
| Batch | Optimize PDFs or run either size preset on multiple files, with progress and Cancel |

Find & Replace changes supported text rather than drawing a cover over it. Embedded TrueType fonts need a readable character map and all replacement glyphs already present in the PDF. A missing glyph or unsupported encoding fails without writing an output. It cannot edit scans, outlined text, encrypted files, or every font and layout. It does not reshape text or reflow paragraphs. See the [synthetic font tests](tests/fonts/README.md) to reproduce the checks.

Cropping, overwriting text, watermarks, and page numbers are not redaction. Redaction permanently removes pixels in the selected rectangle in a new copy and flattens every page, discarding selectable text, links, forms, and metadata. Review that output before sharing.

OCR can add a searchable layer to scans, but it does not turn them into reliably editable PDF text. Check important names, numbers, and tables against the scan. Opt-in deskew may rerender a tilted page; strongly tilted, blurred, handwritten, or low-contrast scans can still produce errors.

Keep source documents and inspect exported files before relying on them. Edit only unsigned copies. Page selection and merging produce page-only documents, not full copies of metadata, bookmarks, attachments, or forms. Review Excel PDFs before sharing: hidden rows or columns in visible sheets can be included. Only use trusted Office inputs: LibreOffice runs in a fresh profile, not a network sandbox.

Image compression produces no output when the limit cannot be met with the chosen format and resize settings. Formats such as PNG and WebP use lossless encoding here; a smaller resolution may be needed to meet a tight cap. If the unchanged original already fits, its metadata can remain. Plain-background removal is color-based, not an AI cutout tool for complex scenes.

## Interface

The light desktop workspace uses warm paper, dark ink text, and ink-blue accents. The app mark uses the original supplied artwork: a folded paper sheet and C on an ink-blue tile. Its grouped tool rail, file queue, and single primary action keep the current task in view. The design pass used [Impeccable’s product UI guidance](https://github.com/pbakaus/impeccable); Impeccable is not a runtime dependency.

Drop files anywhere inside the app window. **Recent files** in the sidebar can reopen up to 12 locally stored input paths without running a tool, and you can clear the list. Use **Organize pages** to preview thumbnails and reorder them by dragging or using the move controls. Undo and Redo apply to the pending page order before export. The Clerk always saves document and image results as new files; it does not overwrite inputs or existing outputs. In a batch, Cancel stops new work and discards the active result if it has not been published; completed files stay in place.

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
cargo run -- resize-image photo.png small.png 800 600 fit
cargo run -- convert-image photo.png photo.webp webp
cargo run -- compress-image photo.png upload.jpg 100 resize
cargo run -- remove-background headshot.jpg cutout.png 28
cargo run -- image-preset photo.png upload.jpg photo50
cargo run -- image-preset icon.png upload.webp image20
cargo run -- ocr scanned.pdf searchable.pdf eng 300
cargo run -- ocr tilted.pdf deskewed.pdf eng 300 deskew
```
