"""Synthetic fixtures. Never reads an existing user's PDF.
Needs PyMuPDF, pypdf, ReportLab, fontTools and DejaVuSans.ttf.
"""
import argparse
from io import BytesIO
from pathlib import Path
import hashlib
import re
from subprocess import run
import fitz
from fontTools.ttLib import TTFont as Font
from pypdf import PdfReader, PdfWriter
from pypdf.generic import ArrayObject, DecodedStreamObject, NameObject, NumberObject
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.pdfgen.canvas import Canvas

ROOT = Path(__file__).parent
FONT = Path('/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf')
FROM = 'Ready: café α'
TO = 'Ready: été Ω'
SPECIMEN = 'Glyph specimen: été Ω'
MISSING = 'Ready: été Ж'

def raw_cmap(chars_to_cid, bf_range='sequential'):
    mapping = dict(chars_to_cid)
    # Exercise one ordered, code-pair bfrange; everything else is explicit.
    low, high = mapping.pop('c'), mapping.pop('d')
    assert high == low + 1
    special = '<0063>' if bf_range=='sequential' else '[<0063> <0064>]'
    pairs = '\n'.join(f'<{cid:04X}> <{ch.encode("utf-16-be").hex().upper()}>' for ch,cid in sorted(mapping.items(),key=lambda e:e[1]))
    return (
        '/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n'
        '/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n'
        '/CMapName /ClerkUnicodeFixture def\n/CMapType 2 def\n'
        '1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n'
        f'1 beginbfrange\n<{low:04X}> <{high:04X}> {special}\nendbfrange\n'
        f'{len(mapping)} beginbfchar\n{pairs}\nendbfchar\n'
        'endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n'
    ).encode('ascii')

def stream(writer, data):
    s = DecodedStreamObject()
    s.set_data(data)
    return writer._add_object(s.flate_encode())

def simple():
    path = ROOT / 'simple-reportlab.pdf'
    pdfmetrics.registerFont(TTFont('SyntheticFixture', FONT))
    c = Canvas(str(path), invariant=1, pageCompression=1)
    c.setFont('SyntheticFixture', 24)
    c.drawString(60, 710, FROM)
    c.drawString(60, 650, SPECIMEN)
    c.save()
    return path
    
def composite(name, *, remap=False, non_bmp=False, bf_range='sequential'):
    # Let MuPDF perform the actual embedding/subsetting and glyph placement,
    # then replace its generated ToUnicode with a minimal conforming CMap.
    # More complex fixture also uses codes != glyph IDs.
    sample = SPECIMEN + (' 😀' if non_bmp else '')
    chars = sorted(set(FROM + sample))
    font = Font(FONT)
    cmap = font.getBestCmap()
    assert ord('Ж') in cmap
    glyph_id = {ch: font.getGlyphID(cmap[ord(ch)]) for ch in chars}
    keys = {ch: 0x3400+i for i,ch in enumerate(chars)} if remap else glyph_id
    doc = fitz.open()
    page = doc.new_page(width=595,height=842)
    page.insert_font(fontname='EmbeddedFixture', fontfile=str(FONT), set_simple=False)
    page.insert_text((60,130), FROM, fontname='EmbeddedFixture', fontsize=24)
    page.insert_text((60,190), sample, fontname='EmbeddedFixture', fontsize=24)
    doc.subset_fonts()
    writer = PdfWriter(clone_from=BytesIO(doc.tobytes(deflate=True,garbage=4)))
    page = writer.pages[0]
    font_dict = page['/Resources']['/Font']['/EmbeddedFixture']
    assert font_dict['/Subtype'] == '/Type0'
    assert font_dict['/Encoding'] == '/Identity-H'
    font_dict[NameObject('/ToUnicode')] = stream(writer, raw_cmap(keys, bf_range))
    descendant = font_dict['/DescendantFonts'][0].get_object()
    assert descendant['/Subtype'] == '/CIDFontType2'
    if remap:
        width_metrics = font['hmtx'].metrics
        units = font['head'].unitsPerEm
        max_cid = max(keys.values())
        cid_to_gid = bytearray((max_cid+1)*2)
        first_cid = min(keys.values())
        widths = []
        for ch,cid in sorted(keys.items(), key=lambda v:v[1]):
            gid = glyph_id[ch]
            cid_to_gid[cid*2:cid*2+2] = gid.to_bytes(2, 'big')
            widths.append(NumberObject(round(1000 * width_metrics[cmap[ord(ch)]][0]/units)))
        descendant[NameObject('/CIDToGIDMap')] = stream(writer, bytes(cid_to_gid))
        descendant[NameObject('/W')] = ArrayObject([NumberObject(first_cid),ArrayObject(widths)])
        codes_from = {glyph_id[ch]:keys[ch] for ch in chars}
        content = page.get_contents().get_data()
        def recode(match):
            src = bytes.fromhex(match[1].decode())
            ids = [int.from_bytes(src[i:i+2],'big') for i in range(0,len(src),2)]
            return b'<' + ''.join(f'{codes_from[i]:04x}' for i in ids).encode() + b'>'
        changed = re.sub(rb'<([0-9a-fA-F]+)>',recode,content)
        assert changed != content
        page[NameObject('/Contents')] = stream(writer, changed)
    else:
        descendant[NameObject('/CIDToGIDMap')] = NameObject('/Identity')

    path = ROOT / name
    with path.open('wb') as f:
        writer.write(f)
    # Evidence that both decoding and painting remained correct after mapping.
    p = PdfReader(path, strict=True).pages[0]
    assert p.extract_text().splitlines() == [FROM, sample],repr(p.extract_text())
    good = fitz.open(path)
    for reference, actual in zip(doc, good):
        reference_pm = reference.get_pixmap()
        actual_pm = actual.get_pixmap()
        if not remap:
            assert reference_pm.samples == actual_pm.samples
        else:
            # Remapping rounds advance widths to integer PDF glyph widths,
            # so very small glyph placement differences are permissible.
            from PIL import Image, ImageChops, ImageStat
            samples = [Image.frombytes('RGB',(p.width,p.height),p.samples) for p in [reference_pm,actual_pm]]
            diff = ImageChops.difference(*samples)
            print("  remap render difference:", diff.getbbox(), ImageStat.Stat(diff).mean); assert max(ImageStat.Stat(diff).mean) < 0.30
        assert actual.get_text().splitlines() == [FROM,sample],repr(actual.get_text())
    good.close()
    doc.close()
    return path

def prove(path):
    pdf = PdfReader(path, strict=True)
    page = pdf.pages[0]
    actual = page.extract_text().splitlines()
    assert actual[0] == FROM and actual[1].startswith(SPECIMEN) and 'Ж' not in ''.join(actual)
    out = run(['pdftotext', '-enc', 'UTF-8', str(path), '-'], check=True, capture_output=True)
    assert FROM in out.stdout.decode() and SPECIMEN in out.stdout.decode(),out.stdout
    for ref in page['/Resources']['/Font'].values():
        f=ref.get_object()
        if '/ToUnicode' not in f: continue
        cm=f['/ToUnicode'].get_data()
        assert b'<0416>' not in cm.upper()
        d=f['/FontDescriptor'] if f['/Subtype'] == '/TrueType' else f['/DescendantFonts'][0].get_object()['/FontDescriptor']
        embedded = d['/FontFile2'].get_data()
        assert len(Font(BytesIO(embedded)).getGlyphOrder()) > 1
        assert embedded[:4] == b'\x00\x01\x00\x00'
        print(path.name, f['/Subtype'], f.get('/Encoding'), 'ToUnicode', len(cm), 'bytes; embedded font',len(embedded),'bytes;', path.stat().st_size, 'PDF bytes')
    return hashlib.sha256(path.read_bytes()).hexdigest()

if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--font', type=Path, default=FONT,
                        help='a DejaVu Sans-compatible TrueType font file')
    parser.add_argument('--out', type=Path, default=ROOT / "generated",
                        help='directory for synthetic PDFs and baseline hashes')
    args = parser.parse_args()
    FONT = args.font.resolve(strict=True)
    ROOT = args.out.resolve()
    ROOT.mkdir(parents=True, exist_ok=True)
    paths = [simple(), composite('cid-identity.pdf'), composite('cid-remapped.pdf',remap=True,bf_range='array'),
             composite('cid-nonbmp.pdf',non_bmp=True)]
    checks = [(prove(path),path.name) for path in paths]
    (ROOT/'SHA256SUMS').write_text(''.join(f'{sha}  {name}\n' for sha,name in checks))
    print('Poppler, MuPDF and pypdf agree on selectable source text.')
