"""Compare Maya's displayed page bounds with PyMuPDF and check strict coverage."""

import argparse
from pathlib import Path

import pymupdf

from pdf_oxide import MayaDocument


TOLERANCE_PT = 0.01
DEFAULT_CORPUS = (
    Path.home() / "Documents/Documents_dataset/pdf",
    Path.home() / "MDP/pdf_oxide_eval/baseline_005",
)


def rotated_pdf() -> bytes:
    """Build four pages with inherited, offset boxes and all quarter turns."""
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R] /Count 4 "
        b"/MediaBox [10 20 210 320] /CropBox [30 60 180 270] /Rotate 90 "
        b"/Resources <<>> >>",
        b"<< /Type /Page /Parent 2 0 R /Rotate 0 /Contents 7 0 R >>",
        b"<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>",
        b"<< /Type /Page /Parent 2 0 R /Rotate 180 /Contents 7 0 R >>",
        b"<< /Type /Page /Parent 2 0 R /Rotate 270 /Contents 7 0 R >>",
        b"<< /Length 3 >>\nstream\nq Q\nendstream",
    ]
    pdf = bytearray(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for index, obj in enumerate(objects, 1):
        offsets.append(len(pdf))
        pdf.extend(f"{index} 0 obj\n".encode() + obj + b"\nendobj\n")
    xref = len(pdf)
    size = len(offsets) + 1
    pdf.extend(f"xref\n0 {size}\n0000000000 65535 f \n".encode())
    for offset in offsets:
        pdf.extend(f"{offset:010d} 00000 n \n".encode())
    pdf.extend(f"trailer\n<< /Root 1 0 R /Size {size} >>\nstartxref\n{xref}\n%%EOF\n".encode())
    return bytes(pdf)


def check_document(data: bytes, label: str) -> tuple[int, float]:
    """Check every page and return the page count and largest rect error."""
    maya = MayaDocument.from_bytes(data)
    largest_error = 0.0
    with pymupdf.open(stream=data, filetype="pdf") as reference:
        assert maya.page_count() == len(reference), label
        for index, page in enumerate(reference):
            context = f"{label} page {index + 1}"
            expected = tuple(page.rect)
            actual = maya.page_rect(index)
            errors = [abs(a - b) for a, b in zip(actual, expected)]
            assert len(actual) == 4 and all(e <= TOLERANCE_PT for e in errors), (
                context,
                actual,
                expected,
            )
            largest_error = max(largest_error, *errors)
            assert len(maya.page_transform(index)) == 6, context
            try:
                report = maya.page_content_report(index)
            except RuntimeError as error:
                raise AssertionError(f"{context} strict coverage failed ({error})") from error
            assert report["coverage_ok"] and report["bytes_consumed"] == report["bytes"], (
                context,
                report,
            )
        return len(reference), largest_error


def corpus_paths(roots: list[Path]) -> list[Path]:
    """Find all 005p PDFs in the supplied corpus roots."""
    paths = set()
    for root in roots:
        matches = [root] if root.is_file() else list(root.rglob("*005p.pdf"))
        if not matches:
            raise FileNotFoundError(f"No 005p PDFs in {root}")
        paths.update(path.resolve() for path in matches)
    return sorted(paths)


def main() -> None:
    """Run the requested corpus and the in-memory rotated fixture."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--corpus", type=Path, nargs="+", default=list(DEFAULT_CORPUS))
    options = parser.parse_args()
    files = corpus_paths(options.corpus)
    print(f"PyMuPDF {pymupdf.VersionBind}")
    pages, max_error = 0, 0.0
    for path in files:
        count, error = check_document(path.read_bytes(), path.name)
        pages += count
        max_error = max(max_error, error)
    print(
        f"Corpus {len(files)} files, {pages} pages. "
        f"Max rect delta {max_error:.6f} pt. Strict coverage OK."
    )
    count, error = check_document(rotated_pdf(), "synthetic rotations")
    print(
        f"Synthetic rotations 0/90/180/270, {count} pages. "
        f"Max rect delta {error:.6f} pt. Strict coverage OK."
    )


if __name__ == "__main__":
    main()
