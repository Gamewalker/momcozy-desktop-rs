"""Regenerate the synthetic APK fixtures (needs `openssl` and decoder.so.bin).

    python3 make_fixtures.py   # run inside tests/fixtures

The APKs carry a hand-written binary AndroidManifest.xml, a v1 JAR signature
made with openssl and, for some, a crafted APK Signing Block (v2/v3 blocks are
parsed but never verified by androguard, so only their structure matters).
Keys are random per run: afterwards re-record expected.json with androguard
4.1.4 and python-prepare/ with the original prepare_apk.py.
"""
import io
import struct
import subprocess
import tempfile
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ANDROID = "http://schemas.android.com/apk/res/android"
ATTR_IDS = {"name": 0x01010003, "value": 0x01010024, "versionCode": 0x0101021B,
            "versionName": 0x0101021C, "minSdkVersion": 0x0101020C}
T_REF, T_STRING, T_FLOAT, T_DEC, T_BOOL = 0x01, 0x03, 0x04, 0x10, 0x12


def axml(root):
    """root = (tag, [(ns, name, type, value)], [children])."""
    strings = list(ATTR_IDS)
    def s(x):
        if x not in strings:
            strings.append(x)
        return strings.index(x)
    s("android"), s(ANDROID)
    def walk(node):
        tag, attrs, kids = node
        s(tag)
        for ns, name, typ, val in attrs:
            s(name)
            if typ == T_STRING:
                s(val)
        for k in kids:
            walk(k)
    walk(root)
    def chunk(typ, header, body):
        return struct.pack("<HHI", typ, len(header) + 8, len(header) + len(body) + 8) + header + body
    data = b"".join(struct.pack("<H", len(x)) + x.encode("utf-16-le") + b"\0\0" for x in strings)
    data += b"\0" * (-len(data) % 4)
    offsets, pos = [], 0
    for x in strings:
        offsets.append(pos)
        pos += 2 + 2 * len(x) + 2
    pool_header = struct.pack("<IIIII", len(strings), 0, 0, 28 + 4 * len(strings), 0)
    pool = chunk(0x0001, pool_header, b"".join(struct.pack("<I", o) for o in offsets) + data)
    resmap = chunk(0x0180, b"", b"".join(struct.pack("<I", i) for i in ATTR_IDS.values()))
    body = []
    def node_line():
        return struct.pack("<II", 1, 0xFFFFFFFF)
    def emit(node):
        tag, attrs, kids = node
        raw = b""
        for ns, name, typ, val in attrs:
            nsi = s(ANDROID) if ns else 0xFFFFFFFF
            if typ == T_STRING:
                raw += struct.pack("<IIIHBBI", nsi, s(name), s(val), 8, 0, typ, s(val))
            else:
                raw += struct.pack("<IIIHBBI", nsi, s(name), 0xFFFFFFFF, 8, 0, typ, val)
        ext = struct.pack("<IIHHHHHH", 0xFFFFFFFF, s(tag), 20, 20, len(attrs), 0, 0, 0)
        body.append(chunk(0x0102, node_line(), ext + raw))
        for k in kids:
            emit(k)
        body.append(chunk(0x0103, node_line(), struct.pack("<II", 0xFFFFFFFF, s(tag))))
    ns = struct.pack("<II", s("android"), s(ANDROID))
    emit(root)
    xml = pool + resmap + chunk(0x0100, node_line(), ns) + b"".join(body) + chunk(0x0101, node_line(), ns)
    return chunk(0x0003, b"", xml)


def manifest(package, code, name, min_sdk, metadata, split=None):
    attrs = [(False, "package", T_STRING, package),
             (True, "versionCode", T_DEC, code),
             (True, "versionName", T_STRING, name)]
    if split:
        attrs.append((False, "split", T_STRING, split))
    meta = [("meta-data", [(True, "name", T_STRING, k), (True, "value", typ, v)], [])
            for k, typ, v in metadata]
    kids = [("uses-sdk", [(True, "minSdkVersion", T_DEC, min_sdk)], []),
            ("application", [], meta)]
    return axml(("manifest", attrs, kids))


def bmp():
    head = b"BM" + struct.pack("<IHHI", 70, 0, 0, 54) + b"\0" * 40
    return head + bytes(range(7, 7 + 16 * 5, 5))


def openssl(*args):
    subprocess.run(["openssl", *args], check=True, capture_output=True)


def keypair(tmp, name, kind):
    key, cert = tmp / (name + ".key"), tmp / (name + ".pem")
    newkey = ["-newkey", "rsa:2048"] if kind == "rsa" else ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256"]
    openssl("req", "-x509", *newkey, "-nodes", "-keyout", str(key), "-out", str(cert),
            "-days", "36500", "-subj", f"/CN=Momcozy {name}/O=Fixture/C=DE", "-set_serial", "4242")
    der = tmp / (name + ".der")
    openssl("x509", "-in", str(cert), "-outform", "DER", "-out", str(der))
    return key, cert, der.read_bytes()


def sign_v1(tmp, sf, key, cert, attrs):
    src, out = tmp / "sf", tmp / "sig"
    src.write_bytes(sf)
    extra = [] if attrs else ["-noattr"]
    openssl("cms", "-sign", "-binary", "-nodetach", *extra, "-md", "sha256", "-in", str(src),
            "-signer", str(cert), "-inkey", str(key), "-outform", "DER", "-out", str(out))
    return out.read_bytes()


def signing_block(v2_certs, v3_certs):
    def lp(b):
        return struct.pack("<I", len(b)) + b
    def signer(certs, v3):
        digests = lp(lp(struct.pack("<I", 0x0103) + lp(b"\x11" * 32)))
        signed = digests + lp(b"".join(lp(c) for c in certs))
        if v3:
            signed += struct.pack("<II", 24, 0x7FFFFFFF)
        signed += lp(b"")
        out = lp(signed)
        if v3:
            out += struct.pack("<II", 24, 0x7FFFFFFF)
        out += lp(lp(struct.pack("<I", 0x0103) + lp(b"\x22" * 64))) + lp(b"\x30\x00")
        return lp(out)
    pairs = b""
    for key, certs, v3 in ((0x7109871A, v2_certs, False), (0xF05368C0, v3_certs, True)):
        if certs:
            value = lp(signer(certs, v3))
            pairs += struct.pack("<QI", len(value) + 4, key) + value
    size = len(pairs) + 8 + 16
    return struct.pack("<Q", size) + pairs + struct.pack("<Q", size) + b"APK Sig Block 42"


def build(path, files, block=b""):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        for name, data in files:
            info = zipfile.ZipInfo(name, (2020, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_STORED if name.endswith((".so", ".bmp")) else zipfile.ZIP_DEFLATED
            z.writestr(info, data)
    raw = buf.getvalue()
    if block:
        eocd = raw.rfind(b"PK\x05\x06")
        cd = struct.unpack("<I", raw[eocd + 16:eocd + 20])[0]
        raw = raw[:cd] + block + raw[cd:eocd + 16] + struct.pack("<I", cd + len(block)) + raw[eocd + 20:]
    path.write_bytes(raw)


def apk(path, man, payload, signers, block=b"", tamper=False):
    mf = b"Manifest-Version: 1.0\r\nCreated-By: fixture\r\n\r\n"
    sf = b"Signature-Version: 1.0\r\nCreated-By: fixture\r\n\r\n"
    files = [("AndroidManifest.xml", man), *payload, ("META-INF/MANIFEST.MF", mf),
             ("META-INF/CERT.SF", sf + (b"X" if tamper else b""))]
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        for name, (key, cert, _), attrs in signers:
            files.append((f"META-INF/{name}", sign_v1(tmp, sf, key, cert, attrs)))
    build(path, files, block)


def main():
    so = (HERE / "decoder.so.bin").read_bytes()
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        rsa = keypair(tmp, "rsa", "rsa")
        ec = keypair(tmp, "ec", "ec")
        other = keypair(tmp, "other", "rsa")
        meta = [("THING_SMART_APPKEY", T_STRING, "fixtureappkey"),
                ("THING_SMART_SECRET", T_STRING, "fixturesecret"),
                ("com.example.ref", T_REF, 0x7F0A0001),
                ("com.example.float", T_FLOAT, struct.unpack("<I", struct.pack("<f", 1.5))[0]),
                ("com.example.flag", T_BOOL, 0xFFFFFFFF),
                ("com.example.int", T_DEC, 0xFFFFFFFE)]
        base = manifest("com.lute.momcozy", 424242, "9.8.7", 21, meta)
        payload = [("assets/t_s.bmp", bmp()), ("classes.dex", b"dex\n035\0")]
        native = [("lib/arm64-v8a/libthing_security_algorithm.so", so)]
        # Base with v1 (RSA, no signed attributes) + v2/v3 blocks carrying the same certificate.
        apk(HERE / "momcozy-base.apk.bin", base, payload, [("CERT.RSA", rsa, False)],
            signing_block([rsa[2]], [rsa[2]]))
        # ARM64 config split of the same build, v2-only, same certificate.
        split = manifest("com.lute.momcozy", 424242, "9.8.7", 21, [], split="config.arm64_v8a")
        build(HERE / "momcozy-arm64.apk.bin", [("AndroidManifest.xml", split), *native],
              signing_block([rsa[2]], []))
        # Universal APK: base + native library, v1 EC signature with signed attributes, minSdk 26.
        apk(HERE / "momcozy-universal.apk.bin", manifest("com.lute.momcozy", 424242, "9.8.7", 26, meta),
            payload + native, [("CERT.EC", ec, True)], signing_block([ec[2]], [other[2]]))
        # Tampered .SF: the v1 signature no longer verifies, so only v2 certificates remain.
        apk(HERE / "momcozy-badsig.apk.bin", base, payload + native, [("CERT.RSA", rsa, True)],
            signing_block([other[2]], []), tamper=True)
        # Wrong package, and a split from another build.
        apk(HERE / "other-package.apk.bin", manifest("com.example.other", 1, "1.0", 21, meta), payload,
            [("CERT.RSA", rsa, False)])
        build(HERE / "momcozy-arm64-other-build.apk.bin",
              [("AndroidManifest.xml", manifest("com.lute.momcozy", 424243, "9.8.8", 21, [], "config.arm64_v8a")),
               *native], signing_block([rsa[2]], []))


if __name__ == "__main__":
    main()
