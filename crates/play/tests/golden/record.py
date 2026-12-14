"""Record golden values from goopdl 1.2.1 for crates/play tests.

Usage: venv/bin/python -I record.py <client-dir> <out-dir>
"""
import base64
import dataclasses
import hashlib
import json
import random
import sys
from pathlib import Path

import httpx

client_dir, out = Path(sys.argv[1]), Path(sys.argv[2])
sys.path.insert(0, str(client_dir))

from goopdl import aastoken, api, auth, protobuf, profiles  # noqa: E402

P = auth._proto_bytes
V = auth._proto_varint


def write(name, value):
    (out / name).write_text(json.dumps(value, indent=1, sort_keys=True) + "\n")


def nums(v):
    return str(v) if isinstance(v, int) else v


# ---------------------------------------------------------------- transport
class Fake:
    def __init__(self, responses):
        self.responses = list(responses)
        self.requests = []

    def _send(self, method, url, content=None, data=None, headers=None, **_):
        req = httpx.Request(method, url, content=content, data=data, headers=headers)
        hdrs = sorted([k.decode().lower(), v.decode()] for k, v in req.headers.raw
                      if k.decode().lower() not in ("host", "content-length"))
        self.requests.append({"method": method, "url": str(req.url), "headers": hdrs,
                              "body": req.content.hex()})
        status, body, rh = self.responses.pop(0)
        return httpx.Response(status, content=body, headers=rh or {}, request=req)

    def post(self, url, **kw):
        return self._send("POST", url, **kw)

    def get(self, url, **kw):
        return self._send("GET", url, **kw)


def install(fake):
    httpx.post = fake.post
    httpx.get = fake.get


def run(fn, responses):
    fake = Fake(responses)
    install(fake)
    try:
        result = {"ok": fn()}
    except Exception as exc:  # noqa: BLE001
        result = {"error": type(exc).__name__}
    result["requests"] = fake.requests
    result["responses"] = [[s, b.hex(), sorted((rh or {}).items())] for s, b, rh in responses]
    return result


# ---------------------------------------------------------------- protobuf
def decode(data):
    try:
        fields = protobuf.ProtoDecoder(data).read_all_ordered()
    except Exception as exc:  # noqa: BLE001
        return {"error": type(exc).__name__}
    return {"fields": [[str(fn), wt, v.hex() if isinstance(v, bytes) else str(v)] for fn, wt, v in fields]}


rng = random.Random(1234)
valid = [
    V(1, 150) + P(2, b"hello") + b"\x1d\x01\x02\x03\x04" + b"\x19" + bytes(range(8)),
    b"\x0b" + V(1, 5) + P(2, "x") + b"\x0c" + V(3, 1),  # group 1
    b"\x0b\x13\x08\x01\x14\x0c",  # nested groups
    b"\x0b\x14\x0c",  # mismatched end group inside group is ignored
    b"\x08" + b"\xff" * 9 + b"\x01",  # 10-byte varint, > 2**64
    b"\x08" + b"\xff" * 10 + b"\x01",  # too long
    b"\x0c",  # end group at top level
    b"\x0e", b"\x0f",  # wire types 6/7
    b"\x12\x05ab",  # truncated length
    b"\x0b\x11", b"\x0b\x12\x7f",  # group skip past end
    b"\x00\x00",  # field 0
    b"\x0b\x0e\x0c",  # unknown wire type inside group
    b"",
]
cases = list(valid)
for _ in range(400):
    base = bytearray(rng.choice(valid) if rng.random() < 0.5 else bytes(rng.randrange(256) for _ in range(rng.randrange(1, 24))))
    for _ in range(rng.randrange(0, 3)):
        if base:
            base[rng.randrange(len(base))] = rng.randrange(256)
    cases.append(bytes(base))
write("proto_decode.json", [{"input": c.hex(), **decode(c)} for c in cases])

strings_cases = [
    P(1, "https://play.googleapis.com/x") + P(2, b"\xff\xfe" + P(3, "inner")) + P(4, "tab\tnot") + P(5, "nl\nok"),
    P(1, b"\x80" + b"\x12\x03abc"),
    b"\x12\x05ab",
]
write("extract_strings.json", [{"input": c.hex(), "strings": protobuf.extract_strings(c)} for c in strings_cases])

# ---------------------------------------------------------------- profile
selected = profiles.get_priority_profiles("arm64")[0]
profile = profiles.patch_profile_country(selected[1], "DE")
config = auth._device_configuration(profile)
auth.time.time = lambda: 1765700000.75
write("profile.json", {
    "name": selected[0],
    "priority": [k for k, _ in profiles.get_priority_profiles("arm64")],
    "patched": profile,
    "device_configuration": config.hex(),
    "checkin_request": auth._checkin_request(profile, config, "de_DE").hex(),
    "google_auth_user_agent": auth._google_auth_user_agent(profile),
    "finsky_user_agent": auth._finsky_user_agent(profile),
})

# ---------------------------------------------------------------- aastoken
EMAIL, OAUTH = "test.user+x@example.org", "oauth2_4/0AVG7fiQ-ab_c.d~e*f g/h=="
aas = {}
for key, body, status in (
    ("token", b"SID=BAD\nLSID=BAD\nToken=aas_et/AKppINa-x_y\nfoo\n", 200),
    ("error", b"Error=BadAuthentication\n", 403),
    ("error_weird", b"Error=Bad Auth!\n", 403),
    ("empty_token_error", b"Token=\nError=NeedsBrowser\n", 200),
    ("none_ok", b"Foo=bar\n", 200),
    ("none_500", b"oops", 500),
    ("crlf", b"Token=aas_et/crlf\r\n", 200),
):
    aas[key] = run(lambda: aastoken.fetch_aas_token(EMAIL, OAUTH), [(status, body, None)])
aastoken.secrets.token_bytes = lambda n: bytes(range(1, n + 1))
aas["password"] = run(lambda: aastoken.fetch_aas_token(EMAIL, "pässword*~ "), [(200, b"Token=aas_et/pw\n", None)])
aas["encrypted"] = aastoken.encrypt_password(EMAIL, "pässword*~ ")
write("aastoken.json", aas)

# ---------------------------------------------------------------- direct auth
AAS = "aas_et/AKppINa-x_y.z~*"
checkin_ok = b"\x08\x01" + b"\x39" + (0x3a1b2c3d4e5f6071).to_bytes(8, "little") + P(12, "consistency-tok")
upload_ok = P(1, P(28, P(1, "config-token")))
auth_ok = b"SID=x\nAuth=ya29.fake-bearer\nExpiry=0\n"
toc_ok = P(1, P(6, P(22, "dfe-cookie-value")))


def direct():
    return auth._direct_auth(EMAIL, AAS, arch="arm64", country="DE", proxy=None, profile_name=None)


da = {
    "ok": run(direct, [(200, checkin_ok, None), (200, upload_ok, None), (200, auth_ok, None), (200, toc_ok, None)]),
    "toc_fail": run(direct, [(200, checkin_ok, None), (200, upload_ok, None), (200, auth_ok, None), (500, b"", None)]),
    "toc_bad": run(direct, [(200, checkin_ok, None), (200, upload_ok, None), (200, auth_ok, None), (200, b"\x0a\x05ab", None)]),
    "varint_id": run(direct, [(200, b"\x38\xd2\x09" + P(12, "c"), None), (200, upload_ok, None), (200, auth_ok, None), (200, toc_ok, None)]),
    "checkin_500": run(direct, [(500, b"", None)]),
    "checkin_no_id": run(direct, [(200, P(12, "c"), None)]),
    "checkin_string_id": run(direct, [(200, P(7, "x") + P(12, "c"), None)]),
    "checkin_bad_utf8": run(direct, [(200, b"\x38\x01" + P(12, b"\xff"), None)]),
    "upload_403": run(direct, [(200, checkin_ok, None), (403, b"", None)]),
    "upload_missing": run(direct, [(200, checkin_ok, None), (200, P(1, b""), None)]),
    "auth_401": run(direct, [(200, checkin_ok, None), (200, upload_ok, None), (401, b"Error=BadAuthentication\n", None)]),
    "auth_no_bearer": run(direct, [(200, checkin_ok, None), (200, upload_ok, None), (200, b"SID=x\n", None)]),
}
write("direct_auth.json", da)

# ---------------------------------------------------------------- api
BUNDLE = da["ok"]["ok"]


def details_body(docid, vc, extra=b""):
    app = V(3, vc) + P(4, "3.4.0")
    doc = P(1, docid) + P(5, "Momcozy") + P(13, P(1, app)) + extra
    return P(1, P(2, P(4, doc)))


def details():
    d = api.get_details("com.lute.momcozy", BUNDLE, country="DE")
    return {"package": d.package, "version_code": d.version_code}


apis = {
    "details_ok": run(details, [(200, details_body("com.lute.momcozy", 30402, P(14, V(1, 1))), None)]),
    "details_other": run(details, [(200, details_body("wrong.package", 7), None)]),
    "details_no_doc": run(details, [(200, P(1, P(2, b"")), None)]),
    "details_bad_rating": run(details, [(200, details_body("x", 1, P(14, b"\x12\x05ab")), None)]),
    "details_404": run(details, [(404, b"", None)]),
    "details_401": run(details, [(401, b"", None)]),
    "details_500": run(details, [(500, b"", None)]),
    "details_302": run(details, [(302, b"", {"location": "https://example.org"})]),
}


def buy():
    return api.purchase("com.lute.momcozy", 30402, BUNDLE, country="DE")


apis.update({
    "purchase_ok": run(buy, [(200, P(1, P(4, P(55, "dtok-123_x"))), None)]),
    "purchase_204": run(buy, [(204, b"", None)]),
    "purchase_403": run(buy, [(403, b"junk", None)]),
    "purchase_401": run(buy, [(401, b"", None)]),
    "purchase_bad": run(buy, [(200, b"\x0a\x09ab", None)]),
})

sha = base64.urlsafe_b64encode(hashlib.sha256(b"x").digest()).decode().rstrip("=")
add = (
    V(1, 123456) + P(2, "sha1base") + P(3, "https://play.googleapis.com/download/base?x=1")
    + P(5, P(1, "MarketDA") + P(2, "cookie-val"))
    + P(4, P(1, "Legacy") + P(2, "legacy-val"))
    + P(4, V(1, 0) + V(2, 5) + V(3, 9) + P(4, "https://play.googleapis.com/obb"))
    + P(18, V(1, 2) + V(2, 99) + P(3, "https://play.googleapis.com/gz-base"))
    + P(15, P(1, "config.arm64_v8a") + V(2, 3) + P(4, "s1") + P(5, "https://play.googleapis.com/split") + P(9, sha))
    + P(15, P(1, "nourl") + V(2, 3))
    + P(15, V(2, 4) + P(5, "https://evil.example/split"))
    + P(15, V(2, 5) + P(5, "https://x.ggpht.com/s") + P(8, V(1, 2) + V(2, 7) + P(3, "https://x.ggpht.com/gz")))
    + P(19, sha) + V(29, 30402)
    + P(21, V(1, 3) + P(2, "dexsha") + P(3, "https://play.googleapis.com/dex"))
)


def delivery(token="dtok-123_x"):
    return lambda: dataclasses.asdict(api.get_delivery("com.lute.momcozy", 30402, BUNDLE, country="DE", delivery_token=token))


api.time.sleep = lambda s: SLEEPS.append(s)
SLEEPS = []
apis.update({
    "delivery_ok": run(delivery(), [(200, P(1, P(21, V(1, 1) + P(2, add))), None)]),
    "delivery_no_token": run(delivery(""), [(200, P(1, P(5, P(2, add))), None)]),
    "delivery_gz_field13": run(delivery(), [(200, P(1, P(21, P(2, P(3, "https://a.google.com/b") + P(13, "https://a.gvt1.com/gz") + V(1, 3)))), None)]),
    "delivery_tree": run(delivery(), [(200, P(1, P(9, P(3, "http://insecure.google.com/") + P(4, "https://r1.googleusercontent.com/apk"))), None)]),
    "delivery_status2": run(delivery(), [(200, P(1, P(21, V(1, 2))), None)]),
    "delivery_status3": run(delivery(), [(200, P(1, P(21, V(1, 3))), None)]),
    "delivery_empty": run(delivery(), [(200, b"", None)]),
    "delivery_nonascii": run(delivery(), [(200, P(1, P(21, P(2, P(3, "https://a.google.com/b") + P(2, b"\xc3\xa9")))), None)]),
    "delivery_dex_nonascii": run(delivery(), [(200, P(1, P(21, P(2, P(3, "https://a.google.com/b") + P(21, P(3, "https://a.google.com/d") + P(2, b"\xc3\xa9"))))), None)]),
    "delivery_404": run(delivery(), [(404, b"", None)]),
    "delivery_401": run(delivery(), [(401, b"", None)]),
    "delivery_500": run(delivery(), [(500, b"", None)]),
    "delivery_429_then_ok": run(delivery(), [(429, b"", {"retry-after": "2.5"}), (429, b"", {"retry-after": "99"}), (200, P(1, P(21, P(2, add))), None)]),
    "delivery_429x3": run(delivery(), [(429, b"", None)] * 3),
})
apis["sleeps"] = SLEEPS
write("api.json", apis)

# ---------------------------------------------------------------- play_download.google_url
import play_download  # noqa: E402

urls = [
    "https://play.googleapis.com/a", "https://PLAY.GoogleApis.com/a", "https://google.com/x",
    "https://r3---sn-abc.gvt1.com/x?y=1", "https://lh3.ggpht.com/x", "https://x.googleusercontent.com/",
    "https://play.googleapis.com:443/a", "HTTPS://play.googleapis.com/a",
    "http://play.googleapis.com/a", "https://googleapis.com.evil.test/a", "https://evilgoogle.com/a",
    "https://u:p@play.googleapis.com/a", "https://u@play.googleapis.com/a", "https://127.0.0.1/a",
    "https://play.googleapis.com:8443/a", "https://play.googleapis.com:0/a", "", "https:///a",
    "https://play.googleapis.com.:443/a", "https://.google.com/a", "ftp://google.com/a",
    "https://[::1]/a", "https://xn--ggle-0nda.com/", "https://a.gvt1.com#frag", "//google.com/a",
    "https://google.com:abc/", "https://play.googleapis.com:00443/a", "https://google.com\\@evil.com/",
]
res = []
for url in urls:
    try:
        play_download.google_url(url)
        res.append([url, "ok"])
    except Exception as exc:  # noqa: BLE001
        res.append([url, getattr(exc, "code", type(exc).__name__)])
write("google_url.json", res)
print("recorded")

# ---------------------------------------------------------------- download_file digest metadata
import io  # noqa: E402
import tempfile  # noqa: E402
from types import SimpleNamespace  # noqa: E402
from unittest.mock import patch  # noqa: E402

good = base64.urlsafe_b64encode(hashlib.sha256(b"x").digest()).decode()
good1 = base64.urlsafe_b64encode(hashlib.sha1(b"x").digest()).decode()
digests = []
for sha256, sha1 in (
    (good.rstrip("="), ""), (good, ""), (good + "=", ""), (good.rstrip("=") + "====", ""),
    (good.replace("-", "+").replace("_", "/").rstrip("="), ""), (good.rstrip("=")[:-1] + "Z", ""),
    (good.rstrip("=")[:-1], ""), (good.rstrip("=") + "A", ""), ("é" + good[1:], ""), (" " + good.rstrip("="), ""),
    ("", good1.rstrip("=")), ("", good1), ("", ""), ("", good.rstrip("=")), (good1.rstrip("="), ""),
    ("a=bc" + good.rstrip("=")[4:], ""),
):
    spec = SimpleNamespace(size=1, url="https://play.googleapis.com/f", gzipped_url="", sha1=sha1, sha256=sha256)
    with tempfile.TemporaryDirectory() as temp, patch.object(play_download.urllib.request, "build_opener") as opener:
        opener.return_value.open.return_value = io.BytesIO(b"x")
        try:
            play_download.download_file(spec, Path(temp) / "f.apk")
            outcome = "ok"
        except Exception as exc:  # noqa: BLE001
            outcome = getattr(exc, "message", type(exc).__name__)
    digests.append({"sha256": sha256, "sha1": sha1, "outcome": outcome})
write("digest.json", digests)

# ---------------------------------------------------------------- test RSA key for EncryptedPasswd
from cryptography.hazmat.primitives.asymmetric import rsa  # noqa: E402

key = rsa.generate_private_key(public_exponent=65537, key_size=1024)
numbers = key.private_numbers()
n, e, d = numbers.public_numbers.n, numbers.public_numbers.e, numbers.d
nb, eb = n.to_bytes(128, "big"), e.to_bytes(3, "big")
binary = len(nb).to_bytes(4, "big") + nb + len(eb).to_bytes(4, "big") + eb
write("rsa_test_key.json", {"binary": binary.hex(), "d": format(d, "x"), "n": format(n, "x")})
print("recorded extras")
