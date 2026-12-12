import glob, os, struct, sys, zlib
root, unicode_root, out = sys.argv[1], sys.argv[2], sys.argv[3]
files = {}
for path in sorted(glob.glob(f"{root}/Adobe-*/CMap/*")) + sorted(glob.glob(f"{unicode_root}/pdf2unicode/*")):
    name = os.path.basename(path)
    assert name not in files, name
    files[name] = open(path, "rb").read()
index, blob = [], b""
for name, data in sorted(files.items()):
    packed = zlib.compress(data, 9)
    index.append((name.encode(), len(blob), len(packed)))
    blob += packed
head = struct.pack("<I", len(index)) + b"".join(struct.pack("<B", len(n)) + n + struct.pack("<II", o, l) for n, o, l in index)
open(out, "wb").write(head + blob)
print(len(index), "cmaps", len(head + blob), "bytes")
