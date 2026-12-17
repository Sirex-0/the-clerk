# The Clerk

<img src="assets/the-clerk.svg" alt="The Clerk app mark" width="72" height="72">

The Clerk is a local Rust PDF workbench. It has a desktop interface and a command-line entry point. Files are processed on the device; the app does not upload documents.

## Install on Windows (x64)

1. Download and open **The Clerk Setup.exe**. It is a standalone installer: no ZIP extraction or companion folder is needed.
2. Choose whether to add a Start menu shortcut, then select **Install**.
3. Select **Open The Clerk** when setup finishes, or use the Start menu shortcut if you added it.

Setup installs for the current Windows account under `%LOCALAPPDATA%\Programs\The Clerk`. It does not need administrator access. It verifies the packaged app files and keeps earlier versions instead of replacing running executables.

The installer and app are unsigned, so Windows may show a warning. Only use a build from a source you trust. If `The Clerk Setup.exe.sha256` accompanies the installer, compare its checksum with the result of `Get-FileHash -Algorithm SHA256 -LiteralPath '.\The Clerk Setup.exe'` in PowerShell.

**Legacy ZIP:** If you received `The-Clerk-Windows-x64.zip` instead, extract the entire ZIP, then open **The Clerk Setup.exe** from the extracted folder. Leave the `payload` folder beside it until installation finishes.

[Preview the setup screen](packaging/setup-preview.png).

## Local OCR and optional tools

The **Offline OCR** Windows setup includes Poppler and Tesseract with English and orientation data. Basic English OCR runs on the device without changing Windows PATH. It preserves the original PDF and creates a separate searchable copy; pages that already have searchable text are left alone. For example, it does not recognize a scanned picture inside a page whose caption is already searchable. Advanced deskew or additional languages may require separately installed tools or language data. See [local-tools packaging and matching source](packaging/LOCAL-TOOLS.md).

App-only setup packages do not include the tools below. Use the release notes to see what your installer contains, and add separately installed tools only for the features you need:

- **Poppler:** Put `pdfinfo`, `pdftoppm`, and `pdftotext` on PATH for page organizer thumbnails, editor preview fallback, PDF rendering, comparison, redaction, and text extraction.
- **LibreOffice:** Put its program directory (which contains `soffice`) on PATH for DOCX/PPTX-to-PDF. XLSX-to-PDF uses an in-app, simplified spreadsheet layout and does not need LibreOffice.
- **OCR:** Tesseract needs language data for the codes you select. If your package doesn't include portable OCR tools, scanned pages also need a local OCRmyPDF installation and its dependencies. Advanced deskew can still require OCRmyPDF and its dependencies even when basic OCR tools are installed.

If a feature reports that `pdfinfo`, `pdftoppm` or `pdftotext` could not start, use **Check local tools** in that feature. It checks the utilities without opening your document. Repair the tools from your setup package or add the folder containing those Poppler executables to PATH, then restart The Clerk. A version check is not a guarantee that any particular PDF can be processed.

## Run from source

Install stable Rust. The optional tools above apply to source builds too.

```sh
cargo run --features desktop --bin the-clerk-gui
cargo run -- --help
cargo test
```

To package the installer natively on Windows x64, install Rust and MSVC Build Tools, then run `./packaging/build-windows.ps1` in PowerShell. To include the verified runtime, supply `-ToolsArchive "Local tools.zip"`.

## Desktop workspace

At the top of **Home**, **Quick tools** offers shortcuts to common tasks. Choose **Open PDF** or **Edit PDF**, or drop a single PDF into the window, to open the document workspace without running a tool.

**Recent files** sits below Quick tools. Select a document card to reopen it, or **Manage history** to view, forget, or clear up to 12 paths stored on this device. Home shows up to six cards, with filenames and their immediate folders. First-page thumbnails come only from pages already opened in the editor during the current session. Other cards use a file-type cover. The history does not store document contents.

An open PDF has **Edit**, **Organize**, **Convert**, **View**, **Protect**, and **Tools** on the left. The document stays in the middle and page thumbnails appear on the right when there is room. **Organize** gives the page grid the main workspace. Zoom with **+ / −**, the percentage control, **Fit Page**, **Fit Width**, or Ctrl+mouse wheel (Command+mouse wheel on Mac). **Tools** contains Optimize, OCR, Compare, Merge, and Batch. Compare treats the open PDF as **Before** and asks for the **After** PDF; opening Batch adds the current file to the queue without running it. **Search tools** (Ctrl+K on Windows) finds commands by name or common terms and opens their controls without applying them.

### Edit a PDF and save a copy

1. On **Home**, choose **Edit PDF** and open a file. Under **Edit → Edit text on page**, click supported text in the preview. Type the replacement directly on the page and press **Enter** or select **Apply draft**. **Esc** closes the field without applying its changes.
2. Select **Save edited copy** and use a new filename. The Clerk changes the selected text in the PDF itself, not a box drawn over it. It checks the source again before saving, and never overwrites the original or an existing output. Switch to **Saved copy** in the preview to review the exported page.
3. To change matching text by string instead, use **Edit → Find & Replace**. For page order, use **Organize → Organize pages** and drag the thumbnails or use the move controls. Undo and Redo apply to the pending page order.

Direct editing stages one text run per save. It includes supported PDF lines split into several normally kerned fragments. It works with searchable text and font mappings that let the replacement fit without moving surrounding content. It does not reflow paragraphs or edit scanned, outlined, or otherwise unsupported text. If the page cannot offer a safe click target, the app explains why and leaves the PDF unchanged.

On Windows, the editor tries the built-in PDF renderer for supported, unencrypted PDFs up to 128 MiB and falls back to Poppler if needed. Direct editing needs a page preview. Find & Replace can still work without one.

In a batch, **Cancel** stops new work and discards the active result if it has not been published. Completed files stay in place.

The desktop app uses a light workspace, Inter for its interface, and the supplied Clerk mark. PDFs keep their own fonts. [Impeccable’s product UI guidance](https://github.com/pbakaus/impeccable) informed the design; it is not a runtime dependency.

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
| OCR | Add searchable text locally with Tesseract and skip pages already containing text; advanced deskew uses OCRmyPDF |
| Image size presets | Photo under 50 KB: JPEG; image under 20 KB: lossless WebP with transparency |
| Batch | Optimize PDFs or run either size preset on multiple files, with progress and Cancel |

Find & Replace changes supported text rather than drawing a cover over it. It can match a literal phrase stored in adjacent strings within one unadjusted text operation; it does not join separate lines or text positioned with spacing adjustments. It reports the number of replacements after saving. Embedded TrueType fonts need a readable character map and all replacement glyphs already present in the PDF. A missing glyph or unsupported encoding fails without writing an output. It cannot edit scans, outlined text, encrypted files, or every font and layout. It does not reshape text or reflow paragraphs. See the [synthetic font tests](tests/fonts/README.md) to reproduce the checks.

Cropping, overwriting text, watermarks, and page numbers are not redaction. Redaction permanently removes pixels in the selected rectangle in a new copy and flattens every page, discarding selectable text, links, forms, and metadata. Review that output before sharing.

OCR can add a searchable layer to scans, but it does not turn them into reliably editable PDF text. Check important names, numbers, and tables against the scan. Opt-in deskew may rerender a tilted page; strongly tilted, blurred, handwritten, or low-contrast scans can still produce errors.

Keep source documents and inspect exported files before relying on them. Edit only unsigned copies. Page selection and merging produce page-only documents, not full copies of metadata, bookmarks, attachments, or forms. Review Excel PDFs before sharing: hidden rows or columns in visible sheets can be included. Only use trusted Office inputs: LibreOffice runs in a fresh profile, not a network sandbox.

Image compression produces no output when the limit cannot be met with the chosen format and resize settings. Formats such as PNG and WebP use lossless encoding here; a smaller resolution may be needed to meet a tight cap. If the unchanged original already fits, its metadata can remain. Plain-background removal is color-based, not an AI cutout tool for complex scenes.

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
