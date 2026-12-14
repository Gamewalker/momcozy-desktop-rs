"""Record golden vectors from the original Python setup helper (read-only import).

Usage (venv with argon2-cffi==25.1.0 cryptography==50.0.0):
    python -I record.py <original-repo>/client python.json
Patches only os.urandom/random._urandom, time.time and urllib's HTTPS handler;
run_script executes each original client script in-process.
"""
import email.message, io, json, os, random, runpy, sys, tempfile, time, urllib.parse, urllib.request, urllib.response
from pathlib import Path

CLIENT = Path(sys.argv[1])
OUT = Path(sys.argv[2])
sys.path.insert(0, str(CLIENT))
sys.dont_write_bytecode = True

# Deterministic randomness: byte k of one global stream is (k*131+17) & 0xff.
counter = [0]
def urandom(n):
    out = bytes(((counter[0] + i) * 131 + 17) & 0xff for i in range(n))
    counter[0] += n
    return out
os.urandom = urandom
random._urandom = urandom
time.time = lambda: 1700000000.5

from cryptography.hazmat.primitives.asymmetric import rsa
KEY = rsa.generate_private_key(public_exponent=65537, key_size=1024)
PN = KEY.private_numbers()

requests = []
def respond(req):
    url = req.full_url
    body = req.data.decode() if req.data else None
    requests.append({"method": req.get_method(), "url": url,
                     "headers": [[k, v] for k, v in req.header_items()], "body": body})
    if url.endswith("/api/app/user/login/v3"):
        result = {"code": 200, "result": {"token": "momcozy-token", "userId": 7, "name": "Ünïcode"}}
    elif url.endswith("/api/app/third/tuya/user"):
        result = {"code": 200, "result": {"region": "EU", "uid": "eu123", "token": "tuya-pass-token"}}
    elif "queryDevices" in url:
        result = {"code": 200, "result": {"deviceList": [{"metadata": {"extDeviceId": "bf111"}}, {"metadata": {"extDeviceId": "bfä222"}}]}}
    else:
        form = dict(urllib.parse.parse_qsl(body))
        action = form["a"]
        if form["clientId"] == "badkey":
            result = {"success": False, "errorCode": "SING_VALIDATE_FALED", "t": 1700000000000}
        elif action == "thing.m.user.username.token.get":
            result = {"success": True, "result": {"exponent": str(PN.public_numbers.e), "publicKey": str(PN.public_numbers.n), "token": "tok-1"}, "t": 1700000000000}
        elif action == "thing.m.user.uid.password.login.reg":
            result = {"success": True, "result": {"sid": "sid-1", "ecode": "ecode-1", "partnerIdentity": "p-1", "extra": 1.5}}
        elif action == "tuya.m.device.get":
            result = {"success": True, "result": {"devId": json.loads(form["postData"])["devId"], "name": "Kamera"}}
        else:
            result = {"success": True, "result": {"p2pConfig": {"ices": []}, "lat": 52.125, "big": 1e16, "small": 1.5e-05}}
    raw = json.dumps(result).encode()
    response = urllib.response.addinfourl(io.BytesIO(raw), email.message.Message(), url, 200)
    response.msg = "OK"
    return response

urllib.request.HTTPSHandler.https_open = lambda self, req: respond(req)

import setup_wizard as wizard
from setup_errors import SetupError

def in_process(name, stage, *args):
    os.environ["MOMCOZY_DATA_DIR"] = str(stage)
    for module in ("state", "tuya_mobile", "momcozy_login"):
        sys.modules.pop(module, None)
    sys.argv = [name, *map(str, args)]
    try:
        runpy.run_path(str(CLIENT / (name + ".py")), run_name="__main__")
    except SystemExit as exit:
        if exit.code not in (None, 0):
            raise SetupError("setup_failed", "Setup step failed: " + name + ". Check the corresponding login or app data.") from None
    except Exception:
        raise SetupError("setup_failed", "Setup step failed: " + name + ". Check the corresponding login or app data.") from None
wizard.run_script = in_process

def handle(request):
    try:
        return wizard.handle(request)
    except SetupError as error:
        return {"ok": False, "error": error.code, "message": error.message}
    except Exception:
        return {"ok": False, "error": "setup_failed", "message": "Setup could not complete. Check the supplied files and USB connection."}

def tree(root):
    return {str(p.relative_to(root)): p.read_text() for p in sorted(root.rglob("*")) if p.is_file() and not p.name.endswith(".apk")}

golden = {"rsa": {"n": str(PN.public_numbers.n), "e": str(PN.public_numbers.e), "d": str(PN.d), "p": str(PN.p), "q": str(PN.q)}}
SIGNING = {"appKey": "fixtureappkey", "signingKey": "com.lute.momcozy_AA:BB_embedded_secret", "deviceId": "old", "appVersion": "3.4.0", "appVersionCode": "30402"}

with tempfile.TemporaryDirectory() as temp:
    root = Path(temp).resolve()
    # Scenario configure: happy path.
    counter[0] = 0; requests.clear()
    data = root / "configure"; data.mkdir()
    (data / ".setup-signing.private.json").write_text(json.dumps(SIGNING))
    response = handle({"command": "configure", "dataDir": str(data), "username": "user@example.org",
                       "password": "pässword \"x\"", "basePort": "21000"})
    golden["configure"] = {"response": response, "requests": requests[:], "files": tree(data)}

    # Scenario fallback: promoted cache, bad current signing, SDK retried.
    counter[0] = 0; requests.clear()
    cache = root / "cache"
    src = root / "src"; src.mkdir()
    (src / "base.apk").write_bytes(b"base 3.4.0"); (src / "arm64.apk").write_bytes(b"arm 3.4.0")
    (src / "signing.private.json").write_text(json.dumps(SIGNING))
    import app_cache
    app_cache.remember_candidate(cache, src / "base.apk", src / "arm64.apk", src / "signing.private.json")
    app_cache.promote(cache, src / "signing.private.json")
    golden["cacheAfterPromote"] = tree(cache)
    data = root / "fallback"; data.mkdir()
    bad = dict(SIGNING, appKey="badkey", appVersion="9.9.9")
    (data / ".setup-signing.private.json").write_text(json.dumps(bad))
    response = handle({"command": "configure", "dataDir": str(data), "appCacheDir": str(cache),
                       "username": "user@example.org", "password": "pw", "audioFormat": "copy"})
    golden["fallback"] = {"counterStart": 0, "response": response, "requests": requests[:], "files": tree(data), "cache": tree(cache)}

    # Scenario importConfig.
    counter[0] = 0
    source = root / "source"; source.mkdir()
    (source / "cameras.private.json").write_text('﻿["bridge-1.private.json", "bridge-2.private.json"]', encoding="utf-8")
    for i in (1, 2):
        config = {"signing-key": "k", "sid": "s", "ecode": "e", "partner": "p", "app-key": "a",
                  "device-id": "dev" + str(i), "ch-key": "c", "camera-id": "camé" + str(i),
                  "camera-name": "bm04_" + str(i), "port": 18553 + i, "listen-host": "0.0.0.0",
                  "rtsp-user": "u", "rtsp-password": "secret", "ffmpeg-path": "/x", "talkback": True}
        (source / f"bridge-{i}.private.json").write_text(json.dumps(config))
    target = root / "import"
    response = handle({"command": "importConfig", "configDir": str(source), "dataDir": str(target), "basePort": 30000})
    golden["importConfig"] = {"response": response, "files": tree(target)}

    # Error responses.
    errors = {}
    for label, request in {
        "unknown": {"command": "private-password-value"},
        "noDataDir": {"command": "configure"},
        "haMode": {"command": "importConfig", "configDir": str(source), "dataDir": str(root / "ha"), "targetMode": "ha"},
        "badAudio": {"command": "importConfig", "configDir": str(source), "dataDir": str(root / "audio"), "audioFormat": "mp3"},
        "portHigh": {"command": "importConfig", "configDir": str(source), "dataDir": str(root / "porthigh"), "basePort": 65535},
        "portLow": {"command": "importConfig", "configDir": str(source), "dataDir": str(root / "portlow"), "basePort": 1023},
        "signingMissing": {"command": "configure", "dataDir": str(root / "empty")},
        "country": {"command": "configure", "dataDir": str(root / "configure"), "replaceExisting": True, "username": "u", "password": "p", "country": "US"},
        "credentials": {"command": "configure", "dataDir": str(root / "configure"), "replaceExisting": True, "username": "", "password": "p"},
        "cacheMissing": {"command": "prepareCached", "dataDir": str(root / "cachemissing")},
        "invalidSigning": {"command": "importSigning", "dataDir": str(root / "sig"), "signingPath": str(source / "cameras.private.json")},
    }.items():
        errors[label] = handle(request)
    golden["errors"] = errors

# Unit vectors.
from momcozy_login import password_hash
golden["passwordHash"] = {p: password_hash(p) for p in ["", "secret", "pässword", "a" * 100, "\U0001F600 emoji"]}

with tempfile.TemporaryDirectory() as temp:
    os.environ["MOMCOZY_DATA_DIR"] = temp
    Path(temp, "signing.private.json").write_text(json.dumps(SIGNING))
    for module in ("state", "tuya_mobile", "momcozy_login"):
        sys.modules.pop(module, None)
    import tuya_mobile
    counter[0] = 0; requests.clear()
    tuya_mobile.call("smartlife.p.time.get")
    tuya_mobile.call("tuya.m.device.get", {"devId": "bfä 1&2=3+4", "n": [1, True, None]}, sid="sid x")
    tuya_mobile.call("thing.m.user.username.token.get", {"countryCode": "EU", "isUid": True}, version="2.0")
    golden["tuyaCalls"] = requests[:]

OUT.write_text(json.dumps(golden, indent=1, ensure_ascii=False), encoding="utf-8")
print("recorded", list(golden))
