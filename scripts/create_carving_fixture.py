#!/usr/bin/env python3

import struct
import zlib
from pathlib import Path

OUTPUT = Path("test-images/test-carving-valid.img")


def png_chunk(kind: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(kind + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", crc)


def make_png() -> bytes:
    signature = b"\x89PNG\r\n\x1a\n"
    ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
    raw_pixel = b"\x00\xff\x00\x00"
    idat = zlib.compress(raw_pixel)

    return (
        signature
        + png_chunk(b"IHDR", ihdr)
        + png_chunk(b"IDAT", idat)
        + png_chunk(b"IEND", b"")
    )


def make_jpeg() -> bytes:
    # Minimal JPEG structure accepted by RecuvaX's structural validator.
    return (
        b"\xff\xd8"
        + b"\xff\xc0\x00\x0b"
        + b"\x08\x00\x01\x00\x01\x01"
        + b"\x01\x11\x00"
        + b"\xff\xda\x00\x08"
        + b"\x01\x01\x00\x00\x3f\x00"
        + b"\x00"
        + b"\xff\xd9"
    )


def make_pdf() -> bytes:
    header = b"%PDF-1.4\n"
    objects = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n",
    ]

    body = header
    offsets = []

    for obj in objects:
        offsets.append(len(body))
        body += obj

    xref_offset = len(body)

    xref = (
        b"xref\n"
        + b"0 3\n"
        + b"0000000000 65535 f \n"
        + b"".join(
            f"{offset:010d} 00000 n \n".encode()
            for offset in offsets
        )
        + b"trailer\n"
        + b"<< /Size 3 /Root 1 0 R >>\n"
        + b"startxref\n"
        + str(xref_offset).encode()
        + b"\n%%EOF\n"
    )

    return body + xref


def main():
    OUTPUT.parent.mkdir(parents=True, exist_ok=True)

    noise_before = b"RECUVAX-CARVING-TEST-BEGIN\n"
    noise_middle = b"\nRANDOM-NOISE-BETWEEN-FILES\n"
    noise_after = b"\nRECUVAX-CARVING-TEST-END\n"

    jpeg = make_jpeg()
    png = make_png()
    pdf = make_pdf()

    image = (
        noise_before
        + jpeg
        + noise_middle
        + png
        + noise_middle
        + pdf
        + noise_after
    )

    OUTPUT.write_bytes(image)

    print(f"Created: {OUTPUT}")
    print(f"Image size: {len(image)} bytes")
    print(f"JPEG: {len(jpeg)} bytes")
    print(f"PNG : {len(png)} bytes")
    print(f"PDF : {len(pdf)} bytes")


if __name__ == "__main__":
    main()
