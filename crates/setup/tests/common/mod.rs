//! Shared fixtures: deterministic randomness and a fake Momcozy/Tuya cloud
//! answering exactly like tests/golden/record.py's responder.
#![allow(dead_code)]
use momcozy_setup::{Error, HttpRequest, dumps};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::Path;

/// record.py's `os.urandom`: byte k of one stream is (k*131+17) & 0xff.
#[derive(Default)]
pub struct Stream(pub Cell<usize>);

impl Stream {
    pub fn fill(&self, buf: &mut [u8]) -> Result<(), Error> {
        for byte in buf.iter_mut() {
            let k = self.0.get();
            *byte = ((k * 131 + 17) & 0xff) as u8;
            self.0.set(k + 1);
        }
        Ok(())
    }
}

pub fn urldecode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

pub fn form(body: &str) -> BTreeMap<String, String> {
    body.split('&')
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap();
            (urldecode(k), urldecode(v))
        })
        .collect()
}

pub struct Cloud {
    pub n: String,
    pub e: String,
    pub requests: RefCell<Vec<HttpRequest>>,
}

impl Cloud {
    pub fn new(n: &str, e: &str) -> Self {
        Cloud {
            n: n.into(),
            e: e.into(),
            requests: RefCell::new(Vec::new()),
        }
    }

    pub fn respond(&self, request: &HttpRequest) -> Result<Vec<u8>, Error> {
        self.requests.borrow_mut().push(request.clone());
        let url = &request.url;
        let result = if url.ends_with("/api/app/user/login/v3") {
            json!({"code": 200, "result": {"token": "momcozy-token", "userId": 7, "name": "\u{dc}n\u{ef}code"}})
        } else if url.ends_with("/api/app/third/tuya/user") {
            json!({"code": 200, "result": {"region": "EU", "uid": "eu123", "token": "tuya-pass-token"}})
        } else if url.contains("queryDevices") {
            json!({"code": 200, "result": {"deviceList": [{"metadata": {"extDeviceId": "bf111"}},
                                                          {"metadata": {"extDeviceId": "bf\u{e4}222"}}]}})
        } else {
            let form = form(std::str::from_utf8(request.body.as_deref().unwrap()).unwrap());
            if form["clientId"] == "badkey" {
                json!({"success": false, "errorCode": "SING_VALIDATE_FALED", "t": 1700000000000u64})
            } else {
                match form["a"].as_str() {
                    "thing.m.user.username.token.get" => json!({"success": true,
                        "result": {"exponent": self.e, "publicKey": self.n, "token": "tok-1"}, "t": 1700000000000u64}),
                    "thing.m.user.uid.password.login.reg" => json!({"success": true,
                        "result": {"sid": "sid-1", "ecode": "ecode-1", "partnerIdentity": "p-1", "extra": 1.5}}),
                    "tuya.m.device.get" => {
                        let post: Value = serde_json::from_str(&form["postData"]).unwrap();
                        json!({"success": true, "result": {"devId": post["devId"], "name": "Kamera"}})
                    }
                    _ => {
                        json!({"success": true, "result": {"p2pConfig": {"ices": []}, "lat": 52.125,
                                                             "big": 1e16, "small": 1.5e-05}})
                    }
                }
            }
        };
        Ok(dumps(&result).into_bytes())
    }
}

/// All files below `root` except APKs, keyed by relative path with `/`.
pub fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.extension().is_none_or(|e| e != "apk") {
                let key = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(key, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
