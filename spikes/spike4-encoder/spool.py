"""Spool format candidates: changed-rect chunks + timestamps.

Chunk framing (crash recovery): [u32 payload_len][u32 crc32][payload].
Reader stops at the first incomplete/corrupt chunk and returns every
complete chunk before it -- a crash mid-write loses at most one chunk.

Payload: u32 pts_cs, u16 x, u16 y, u16 w, u16 h, u8 codec, codec data.
Codecs: 0=PNG crop, 1=WebP-lossless crop, 2=QOI crop, 3=QOI+zlib crop.
Keyframe (full frame) first and every KEYFRAME_EVERY frames, or when
the changed rect covers >60% of the canvas.
"""
import io
import struct
import time
import zlib

import numpy as np
from PIL import Image

KEYFRAME_EVERY = 100
CODECS = {"png": 0, "webp-lossless": 1, "qoi": 2, "qoi+zlib": 3}
CODEC_NAMES = {v: k for k, v in CODECS.items()}


# --- QOI (https://qoiformat.org) encode/decode, RGB only ---------------
def qoi_encode(arr):
    h, w, _ = arr.shape
    px = arr.reshape(-1, 3)
    out = bytearray(b"qoif" + struct.pack(">II", w, h) + bytes((3, 0)))
    index = [(0, 0, 0)] * 64
    prev = (0, 0, 0)
    run = 0
    for i in range(len(px)):
        cur = (int(px[i, 0]), int(px[i, 1]), int(px[i, 2]))
        if cur == prev:
            run += 1
            if run == 62 or i == len(px) - 1:
                out.append(0xC0 | (run - 1))
                run = 0
            continue
        if run:
            out.append(0xC0 | (run - 1))
            run = 0
        slot = (cur[0] * 3 + cur[1] * 5 + cur[2] * 7 + 11) % 64
        if index[slot] == cur:
            out.append(slot)
        else:
            index[slot] = cur
            dr, dg, db = (cur[0] - prev[0], cur[1] - prev[1],
                          cur[2] - prev[2])
            if -2 <= dr <= 1 and -2 <= dg <= 1 and -2 <= db <= 1:
                out.append(0x40 | ((dr + 2) << 4) | ((dg + 2) << 2) | (db + 2))
            elif -32 <= dg <= 31 and -8 <= dr - dg <= 7 and -8 <= db - dg <= 7:
                out.append(0x80 | (dg + 32))
                out.append(((dr - dg + 8) << 4) | (db - dg + 8))
            else:
                out.append(0xFE)
                out += bytes(cur)
        prev = cur
    out += b"\x00" * 7 + b"\x01"
    return bytes(out)


def qoi_decode(data):
    assert data[:4] == b"qoif"
    w, h = struct.unpack(">II", data[4:12])
    px = np.zeros((h * w, 3), dtype=np.uint8)
    index = [(0, 0, 0)] * 64
    prev = (0, 0, 0)
    pos, i = 14, 0
    end = len(data) - 8
    while pos < end and i < h * w:
        b = data[pos]
        pos += 1
        if b == 0xFE:
            cur = (data[pos], data[pos + 1], data[pos + 2])
            pos += 3
            px[i] = cur
            i += 1
            prev = cur
            index[(cur[0] * 3 + cur[1] * 5 + cur[2] * 7 + 11) % 64] = cur
        elif b & 0xC0 == 0xC0:
            run = (b & 0x3F) + 1
            px[i:i + run] = prev
            i += run
        elif b & 0xC0 == 0x00:
            cur = index[b & 0x3F]
            px[i] = cur
            i += 1
            prev = cur
        elif b & 0xC0 == 0x40:
            cur = ((prev[0] + ((b >> 4 & 3) - 2)) & 0xFF,
                   (prev[1] + ((b >> 2 & 3) - 2)) & 0xFF,
                   (prev[2] + ((b & 3) - 2)) & 0xFF)
            px[i] = cur
            i += 1
            prev = cur
            index[(cur[0] * 3 + cur[1] * 5 + cur[2] * 7 + 11) % 64] = cur
        else:  # 0x80 luma
            dg = (b & 0x3F) - 32
            b2 = data[pos]
            pos += 1
            cur = ((prev[0] + dg + ((b2 >> 4) - 8)) & 0xFF,
                   (prev[1] + dg) & 0xFF,
                   (prev[2] + dg + ((b2 & 0xF) - 8)) & 0xFF)
            px[i] = cur
            i += 1
            prev = cur
            index[(cur[0] * 3 + cur[1] * 5 + cur[2] * 7 + 11) % 64] = cur
    return px.reshape(h, w, 3)


# --- chunk codec dispatch ------------------------------------------------
def encode_crop(img, codec):
    if codec == "png":
        buf = io.BytesIO()
        img.save(buf, "PNG", optimize=False)
        return buf.getvalue()
    if codec == "webp-lossless":
        buf = io.BytesIO()
        img.save(buf, "WEBP", lossless=True, quality=100, method=4)
        return buf.getvalue()
    if codec == "qoi":
        return qoi_encode(np.asarray(img))
    if codec == "qoi+zlib":
        return zlib.compress(qoi_encode(np.asarray(img)), 6)
    raise ValueError(codec)


def decode_crop(data, codec_id):
    name = CODEC_NAMES[codec_id]
    if name in ("png", "webp-lossless"):
        return np.asarray(Image.open(io.BytesIO(data)).convert("RGB"))
    if name == "qoi":
        return qoi_decode(data)
    return qoi_decode(zlib.decompress(data))


def write_spool(frames, codec, path):
    """frames: [(pts, RGB image)]. Returns stats."""
    t0 = time.perf_counter()
    prev = None
    chunks = 0
    with open(path, "wb") as fh:
        for i, (pts, img) in enumerate(frames):
            arr = np.asarray(img)
            h, w, _ = arr.shape
            keyframe = prev is None or i % KEYFRAME_EVERY == 0
            if not keyframe:
                diff = np.any(arr != prev, axis=2)
                if not diff.any():
                    rect = None  # identical frame: timestamp-only chunk
                else:
                    ys, xs = np.nonzero(diff)
                    x0, x1 = int(xs.min()), int(xs.max()) + 1
                    y0, y1 = int(ys.min()), int(ys.max()) + 1
                    if (x1 - x0) * (y1 - y0) > 0.6 * w * h:
                        keyframe = True
                    else:
                        rect = (x0, y0, x1, y1)
            if keyframe:
                rect = (0, 0, w, h)
            if rect is None:
                payload = struct.pack("<IHHHHB", round(pts * 100),
                                      0, 0, 0, 0, CODECS[codec])
            else:
                x0, y0, x1, y1 = rect
                data = encode_crop(img.crop(rect), codec)
                payload = struct.pack("<IHHHHB", round(pts * 100),
                                      x0, y0, x1 - x0, y1 - y0,
                                      CODECS[codec]) + data
            fh.write(struct.pack("<II", len(payload),
                                 zlib.crc32(payload) & 0xFFFFFFFF))
            fh.write(payload)
            chunks += 1
            prev = arr
    import os
    return {"bytes": os.path.getsize(path), "chunks": chunks,
            "write_s": time.perf_counter() - t0}


def read_spool(path):
    """Returns (frames, recovered_chunks, truncated_bool).
    frames: [(pts_s, RGB image)] reconstructed."""
    data = open(path, "rb").read()
    pos = 0
    canvas = None
    frames = []
    truncated = False
    while pos < len(data):
        if pos + 8 > len(data):
            truncated = True
            break
        length, crc = struct.unpack("<II", data[pos:pos + 8])
        payload = data[pos + 8:pos + 8 + length]
        if len(payload) < length or zlib.crc32(payload) & 0xFFFFFFFF != crc:
            truncated = True
            break
        pos += 8 + length
        pts_cs, x, y, w, h, codec_id = struct.unpack("<IHHHHB", payload[:13])
        if w == 0:
            frames.append((pts_cs / 100, Image.fromarray(canvas.copy())))
            continue
        crop = decode_crop(payload[13:], codec_id)
        if canvas is None or (x == 0 and y == 0 and crop.shape[:2] != canvas.shape[:2]):
            canvas = np.zeros((crop.shape[0], crop.shape[1], 3), dtype=np.uint8)
        canvas[y:y + h, x:x + w] = crop
        frames.append((pts_cs / 100, Image.fromarray(canvas.copy())))
    return frames, len(frames), truncated
