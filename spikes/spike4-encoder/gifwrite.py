"""Minimal GIF89a writer: global palette, sub-rect frames, transparency.

Frames: list of dicts {indices: 2D uint8 numpy array, x, y, delay_cs,
transparent_index or None}. Disposal method 1 (do not dispose).
"""
import struct


def _lzw(indices, min_code_size=8):
    """GIF LZW compression of a flat iterable of palette indices."""
    clear = 1 << min_code_size
    eoi = clear + 1
    out = bytearray()
    bitbuf = 0
    bitlen = 0

    def emit(code, size):
        nonlocal bitbuf, bitlen
        bitbuf |= code << bitlen
        bitlen += size
        while bitlen >= 8:
            out.append(bitbuf & 0xFF)
            bitbuf >>= 8
            bitlen -= 8

    table = {}  # (prefix_code, pixel) -> code
    next_code = eoi + 1
    code_size = min_code_size + 1
    emit(clear, code_size)
    prefix = None
    for px in indices:
        if prefix is None:
            prefix = px
            continue
        key = (prefix, px)
        code = table.get(key)
        if code is not None:
            prefix = code
            continue
        emit(prefix, code_size)
        if next_code < 4096:
            table[key] = next_code
            next_code += 1
            if next_code > (1 << code_size) and code_size < 12:
                code_size += 1
        else:
            emit(clear, code_size)
            table = {}
            next_code = eoi + 1
            code_size = min_code_size + 1
        prefix = px
    if prefix is not None:
        emit(prefix, code_size)
    emit(eoi, code_size)
    if bitlen > 0:
        out.append(bitbuf & 0xFF)
    return bytes(out)


def _sub_blocks(data):
    out = bytearray()
    for i in range(0, len(data), 255):
        chunk = data[i:i + 255]
        out.append(len(chunk))
        out += chunk
    out.append(0)
    return bytes(out)


def write_gif(path, width, height, palette, frames, loop=0):
    """palette: list of 256 (r,g,b). frames as described above."""
    assert len(palette) == 256
    out = bytearray(b"GIF89a")
    out += struct.pack("<HHBBB", width, height, 0xF7, 0, 0)
    for (r, g, b) in palette:
        out += bytes((r, g, b))
    # NETSCAPE2.0 looping
    out += b"\x21\xFF\x0BNETSCAPE2.0\x03\x01" + struct.pack("<H", loop) + b"\x00"
    for fr in frames:
        delay = max(2, int(fr["delay_cs"]))
        transp = fr.get("transparent_index")
        packed = (1 << 2) | (1 if transp is not None else 0)  # disposal=1
        out += b"\x21\xF9\x04" + bytes((packed,)) + struct.pack("<H", delay)
        out += bytes((transp if transp is not None else 0,)) + b"\x00"
        idx = fr["indices"]
        h, w = idx.shape
        out += b"\x2C" + struct.pack("<HHHHB", fr["x"], fr["y"], w, h, 0)
        out.append(8)  # LZW minimum code size
        out += _sub_blocks(_lzw(idx.ravel().tolist(), 8))
    out += b"\x3B"
    with open(path, "wb") as fh:
        fh.write(out)
    return len(out)
