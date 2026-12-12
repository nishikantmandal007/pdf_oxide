import collections
import glob
import sys
import time

import pdf_oxide
import pymupdf

TOLERANCE = 0.05
pattern = sys.argv[1] if len(sys.argv) > 1 else "/Users/nishikantmandal007/Documents/Documents_dataset/pdf/*/*_005p.pdf"
totals = collections.Counter()
worst = size_worst = 0.0
seconds = collections.Counter()


def visible(char):
    return char.strip() and char != "\xa0"


for path in sorted(glob.glob(pattern)):
    maya = pdf_oxide.MayaDocument.open(path)
    with pymupdf.open(path) as document:
        for number, page in enumerate(document):
            totals["pages"] += 1
            started = time.perf_counter()
            glyphs = [g for g in maya.extract_glyphs(number) if visible(g["unicode"])]
            seconds["maya"] += time.perf_counter() - started
            started = time.perf_counter()
            reference = [
                (ch["c"], ch["origin"], span["size"])
                for block in page.get_text("rawdict", flags=pymupdf.TEXT_PRESERVE_WHITESPACE)["blocks"]
                for line in block.get("lines", [])
                for span in line["spans"]
                for ch in span["chars"]
                if visible(ch["c"])
            ]
            seconds["pymupdf"] += time.perf_counter() - started
            totals["reference"] += len(reference)
            totals["maya"] += len(glyphs)
            totals["replacement"] += sum(g["unicode"] == "�" for g in glyphs)
            pool = collections.defaultdict(list)
            for g in glyphs:
                pool[g["unicode"]].append(g)
            for char, (x, y), size in reference:
                candidates = pool.get(char, [])
                best = min(
                    range(len(candidates)),
                    key=lambda i: max(abs(candidates[i]["origin"][0] - x), abs(candidates[i]["origin"][1] - y)),
                    default=None,
                )
                if best is None:
                    continue
                g = candidates[best]
                delta = max(abs(g["origin"][0] - x), abs(g["origin"][1] - y))
                if delta <= TOLERANCE:
                    candidates.pop(best)
                    totals["matched"] += 1
                    worst = max(worst, delta)
                    size_worst = max(size_worst, abs(g["effective_size"] - size))
missing = totals["reference"] - totals["matched"]
extra = totals["maya"] - totals["matched"]
print(f"pages {totals['pages']}  pymupdf chars {totals['reference']}  maya glyphs {totals['maya']}  matched {totals['matched']}")
print(f"missing {missing}  extra {extra}  U+FFFD {totals['replacement']}  tolerance {TOLERANCE} pt")
print(f"worst origin delta {worst:.4f} pt  worst size delta {size_worst:.4f} pt")
print(f"extraction seconds  maya {seconds['maya']:.2f}  pymupdf rawdict {seconds['pymupdf']:.2f}")
sys.exit(1 if missing or extra or totals["replacement"] else 0)
