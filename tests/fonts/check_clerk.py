"""Check an implementation against independently generated PDF sources."""
import argparse
from hashlib import sha256
from pathlib import Path
from subprocess import run
from tempfile import TemporaryDirectory
import fitz
from pypdf import PdfReader

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--dir', type=Path, default=Path(__file__).parent / 'generated',
                    help='directory containing the generated PDFs and SHA256SUMS')
parser.add_argument('clerk', type=Path, help='path to the-clerk executable')
parser.add_argument('fixtures', nargs='*', default=['simple-reportlab.pdf','cid-identity.pdf'],
                    help='fixtures expected to support editing')
args = parser.parse_args()
root = args.dir.resolve(strict=True)
exe = args.clerk.resolve(strict=True)
fixtures = dict(line.split('  ',1)[::-1] for line in (root/'SHA256SUMS').read_text().splitlines())

def glyph_ids(page, char):
    return [gid for span in page.get_texttrace() for code, gid, *_ in span['chars'] if code==ord(char)]

with TemporaryDirectory() as out:
    out = Path(out)
    for name in args.fixtures:
        src = root/name
        dst = out/name
        negative = out / ('missing-' + name)
        before = sha256(src.read_bytes()).hexdigest()
        assert before == fixtures[name],f'Modified source {name}'
        good = run([exe,'replace-text',src,dst,'Ready: café α','Ready: été Ω'], capture_output=True)
        assert good.returncode == 0,good.stderr.decode()
        reader = PdfReader(dst, strict=True)
        after = reader.pages[0].extract_text().splitlines()
        expected = ['Ready: été Ω','Glyph specimen: été Ω'+(' 😀' if name=='cid-nonbmp.pdf' else '')]
        assert after==expected,(name,after)
        with fitz.open(src) as a, fitz.open(dst) as b:
            original = glyph_ids(a[0], 'Ω')
            actual = glyph_ids(b[0], 'Ω')
            assert len(original)==1 and original[0]>0
            assert actual==original*2,(name,original,actual)
            assert not glyph_ids(b[0], 'α')
            # The whole specimen line must render identically.
            rect = fitz.Rect(50, 161, a[0].rect.width-50, 224)
            assert a[0].get_pixmap(clip=rect).samples == b[0].get_pixmap(clip=rect).samples
        bad = run([exe,'replace-text',src,negative,'Ready: café α','Ready: été Ж'], capture_output=True)
        assert bad.returncode!=0 and not negative.exists(),(name,bad.returncode)
        assert before==sha256(src.read_bytes()).hexdigest(),f'Modified source {name}'
        print(name,'✓ correct new text and original glyph outline; absent glyph rejected, source unchanged')
