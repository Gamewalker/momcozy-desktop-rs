//! `APK.get_certificates()` of androguard 4.1.4: verified v1 (JAR/PKCS#7)
//! certificates, then every v2, v3 and v3.1 block certificate, de-duplicated
//! by SHA-256 in that order.
use crate::azip::ZipEntry;
use crate::ber::{self, Tlv};
use crate::pyio::{Cur, Fatal, R, fatal};
use sha2::Digest;

const V2: u32 = 0x7109_871A;
const V3: u32 = 0xF053_68C0;
const V31: u32 = 0x1B93_AD61;

pub fn certificates(zip: &ZipEntry, raw: &[u8], min_sdk: Option<&str>) -> R<Vec<Vec<u8>>> {
    let mut all = v1_certificates(zip, min_sdk)?;
    let blocks = signing_blocks(raw)?;
    let first = |id: u32| blocks.iter().find(|(k, _)| *k == id).map(|(_, v)| *v);
    if let Some(block) = first(V2) {
        all.extend(block_certificates(block, false)?);
    }
    if let Some(block) = first(V3) {
        all.extend(block_certificates(block, true)?);
        // The original only reaches the v3.1 block when a v3 block exists.
        if let Some(block) = first(V31) {
            all.extend(block_certificates(block, true)?);
        }
    }
    let mut seen: Vec<[u8; 32]> = Vec::new();
    let mut out = Vec::new();
    for der in all {
        // `x509.Certificate.load`: the first TLV, which must be a SEQUENCE.
        let tlv = ber::parse(&der)?;
        if tlv.tag != 0x30 {
            return fatal("certificate is not a SEQUENCE");
        }
        let fp: [u8; 32] = sha2::Sha256::digest(tlv.raw).into();
        if !seen.contains(&fp) {
            seen.push(fp);
            out.push(tlv.raw.to_vec());
        }
    }
    Ok(out)
}

/// `parse_v2_v3_signature`: the id/value pairs of the APK Signing Block.
fn signing_blocks(raw: &[u8]) -> R<Vec<(u32, &[u8])>> {
    let mut f = Cur::new(raw);
    let len = f.len();
    if len < 21 {
        return fatal("negative seek value");
    }
    let mut pos = len - 21;
    let mut central: Option<u32> = None;
    while pos > 0 {
        pos -= 1;
        f.seek(pos)?;
        if f.read(4) == b"PK\x05\x06" {
            for _ in 0..4 {
                f.u16()?;
            }
            f.u32()?;
            central = Some(f.u32()?);
            break;
        }
    }
    let Some(central) = central.filter(|&c| c != 0) else {
        return Ok(Vec::new());
    };
    let end = i128::from(central);
    f.seek(end)?;
    if f.read(4) != b"PK\x01\x02" {
        return fatal("No Central Dir at specified offset");
    }
    f.seek(end - 24)?;
    let size = f.u64()?;
    if f.read(16) != b"APK Sig Block 42" {
        return Ok(Vec::new());
    }
    f.seek(end - (i128::from(size) + 8))?;
    if f.u64()? != size {
        return fatal("Sizes at beginning and end does not match!");
    }
    let mut blocks = Vec::new();
    while f.tell() < end - 24 {
        let size = f.u64()?;
        let key = f.u32()?;
        blocks.push((key, f.read(i128::from(size) - 4)));
    }
    Ok(blocks)
}

fn length_prefixed<'a>(c: &mut Cur<'a>) -> R<&'a [u8]> {
    let n = c.u32()?;
    Ok(c.read(i128::from(n)))
}

/// `parse_signatures_or_digests` (only its exceptions matter here).
fn signatures_or_digests(bytes: &[u8]) -> R<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut c = Cur::new(bytes);
    let total = i128::from(c.u32()?);
    while c.tell() < total {
        c.u32()?;
        length_prefixed(&mut c)?;
    }
    Ok(())
}

/// `parse_v2_signing_block` / `parse_v3_signing_block`: all signer certificates.
fn block_certificates(block: &[u8], v3: bool) -> R<Vec<Vec<u8>>> {
    let mut c = Cur::new(block);
    if i128::from(c.u32()?) + 4 != c.len() {
        return fatal("size of sequence and blocksize does not match");
    }
    let mut certs = Vec::new();
    while c.tell() < c.len() {
        c.u32()?;
        let mut signed = Cur::new(length_prefixed(&mut c)?);
        signatures_or_digests(length_prefixed(&mut signed)?)?;
        let len_certs = i128::from(signed.u32()?);
        let start = signed.tell();
        while signed.tell() < start + len_certs {
            certs.push(length_prefixed(&mut signed)?.to_vec());
        }
        if v3 {
            signed.u32()?;
            signed.u32()?;
        }
        length_prefixed(&mut signed)?;
        if v3 {
            c.u32()?;
            c.u32()?;
        }
        signatures_or_digests(length_prefixed(&mut c)?)?;
        length_prefixed(&mut c)?;
    }
    Ok(certs)
}

/// `os.path.splitext(path)[0]`.
fn splitext_root(path: &str) -> &str {
    let sep = path.rfind('/').map_or(0, |i| i + 1);
    let Some(dot) = path.rfind('.').filter(|&d| d > sep) else {
        return path;
    };
    if path[sep..dot].bytes().all(|b| b == b'.') {
        path
    } else {
        &path[..dot]
    }
}

fn v1_certificates(zip: &ZipEntry, min_sdk: Option<&str>) -> R<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    for name in zip.names() {
        let rest = name.strip_prefix("META-INF/");
        let signed = rest.is_some_and(|r| [".DSA", ".EC", ".RSA"].iter().any(|e| r.ends_with(e)));
        let sf = format!(
            "{}.SF",
            name.rsplit_once('.').map_or(name.as_str(), |(a, _)| a)
        );
        if signed
            && zip.contains(&sf)
            && let Some(cert) = certificate_der(zip, name, min_sdk)?
        {
            out.push(cert);
        }
    }
    Ok(out)
}

fn file(zip: &ZipEntry, name: &str) -> R<Vec<u8>> {
    zip.read(name)?
        .ok_or_else(|| Fatal(format!("FileNotPresent: {name}")))
}

/// `get_certificate_der`.
fn certificate_der(zip: &ZipEntry, name: &str, min_sdk: Option<&str>) -> R<Option<Vec<u8>>> {
    let pkcs7 = file(zip, name)?;
    let sf = file(zip, &format!("{}.SF", splitext_root(name)))?;
    let info = ber::seq(&ber::parse(&pkcs7)?, 0x30)?;
    if info.len() < 2 || ber::oid(&info[0])? != "1.2.840.113549.1.7.2" || info[1].tag != 0xA0 {
        return fatal("ContentInfo does not hold SignedData");
    }
    let signed = ber::seq(&ber::parse(info[1].content)?, 0x30)?;
    let (Some(encap), Some(last)) = (signed.get(2), signed.last()) else {
        return fatal("SignedData is incomplete");
    };
    if signed.len() < 4 || last.tag != 0x31 {
        return fatal("SignedData has no signerInfos");
    }
    let signer_infos = ber::children(last.content)?;
    let Some(first) = signer_infos.first() else {
        return Ok(None);
    };
    let first_only = match min_sdk {
        None => true,
        Some(text) => {
            crate::pyio::py_int(text)
                .ok_or_else(|| Fatal(format!("invalid literal for int(): {text:?}")))?
                < 24
        }
    };
    let tried = if first_only {
        std::slice::from_ref(first)
    } else {
        &signer_infos[..]
    };
    let certs: Vec<Tlv> = match signed[3..signed.len() - 1].iter().find(|t| t.tag == 0xA0) {
        Some(set) => ber::children(set.content)?,
        None => Vec::new(),
    };
    let mut verified = None;
    for si in tried {
        match verify_signer(encap, &certs, si, &sf) {
            Err(Caught) => return Ok(None),
            Ok(Some(cert)) if verified.is_none() => verified = Some(cert),
            Ok(_) => {}
        }
    }
    Ok(verified)
}

/// An exception the original catches (`ValueError`, `TypeError`, ...):
/// the whole signature file yields no certificate.
struct Caught;

impl From<Fatal> for Caught {
    fn from(_: Fatal) -> Self {
        Caught
    }
}

#[derive(Clone, Copy)]
enum Hash {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    fn from_oid(oid: &str) -> Option<Hash> {
        Some(match oid {
            "1.2.840.113549.2.5" => Hash::Md5,
            "1.3.14.3.2.26" => Hash::Sha1,
            "2.16.840.1.101.3.4.2.4" => Hash::Sha224,
            "2.16.840.1.101.3.4.2.1" => Hash::Sha256,
            "2.16.840.1.101.3.4.2.2" => Hash::Sha384,
            "2.16.840.1.101.3.4.2.3" => Hash::Sha512,
            _ => return None,
        })
    }

    fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Hash::Md5 => md5::Md5::digest(data).to_vec(),
            Hash::Sha1 => sha1::Sha1::digest(data).to_vec(),
            Hash::Sha224 => sha2::Sha224::digest(data).to_vec(),
            Hash::Sha256 => sha2::Sha256::digest(data).to_vec(),
            Hash::Sha384 => sha2::Sha384::digest(data).to_vec(),
            Hash::Sha512 => sha2::Sha512::digest(data).to_vec(),
        }
    }

    fn pkcs1(self) -> rsa::Pkcs1v15Sign {
        match self {
            Hash::Md5 => rsa::Pkcs1v15Sign::new::<md5::Md5>(),
            Hash::Sha1 => rsa::Pkcs1v15Sign::new::<sha1::Sha1>(),
            Hash::Sha224 => rsa::Pkcs1v15Sign::new::<sha2::Sha224>(),
            Hash::Sha256 => rsa::Pkcs1v15Sign::new::<sha2::Sha256>(),
            Hash::Sha384 => rsa::Pkcs1v15Sign::new::<sha2::Sha384>(),
            Hash::Sha512 => rsa::Pkcs1v15Sign::new::<sha2::Sha512>(),
        }
    }
}

struct CertRef<'a> {
    raw: &'a [u8],
    issuer: Tlv<'a>,
    serial: Vec<u8>,
    spki: Tlv<'a>,
}

fn cert_fields<'a>(cert: &Tlv<'a>) -> R<CertRef<'a>> {
    let outer = ber::seq(cert, 0x30)?;
    let Some(tbs) = outer.first() else {
        return fatal("empty certificate");
    };
    let tbs = ber::seq(tbs, 0x30)?;
    let skip = usize::from(tbs.first().is_some_and(|t| t.tag == 0xA0));
    let field = |i: usize| {
        tbs.get(skip + i)
            .copied()
            .ok_or_else(|| Fatal("short tbsCertificate".into()))
    };
    let serial = field(0)?;
    if serial.tag != 0x02 {
        return fatal("serial is not an INTEGER");
    }
    Ok(CertRef {
        raw: cert.raw,
        issuer: field(2)?,
        serial: ber::int_canonical(serial.content),
        spki: field(5)?,
    })
}

/// `APK.canonical_name` (android=False).
/// shortcut: no NFKD normalisation; only differs for non-ASCII compatibility characters.
fn canonical_name(name: &Tlv) -> R<String> {
    const STANDARD: [(&str, &str); 9] = [
        ("2.5.4.3", "cn"),
        ("2.5.4.6", "c"),
        ("2.5.4.7", "l"),
        ("2.5.4.8", "st"),
        ("2.5.4.9", "street"),
        ("2.5.4.10", "o"),
        ("2.5.4.11", "ou"),
        ("0.9.2342.19200300.100.1.1", "uid"),
        ("0.9.2342.19200300.100.1.25", "dc"),
    ];
    let hex = |raw: &[u8]| {
        format!(
            "#{}",
            raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
        )
    };
    let mut rdns = Vec::new();
    for rdn in ber::seq(name, 0x30)?.iter().rev() {
        let mut avas: Vec<(u8, String, String)> = Vec::new();
        for ava in ber::seq(rdn, 0x31)? {
            let parts = ber::seq(&ava, 0x30)?;
            let (Some(at), Some(av)) = (parts.first(), parts.get(1)) else {
                return fatal("short AVA");
            };
            let dotted = ber::oid(at)?;
            let standard = STANDARD.iter().find(|(o, _)| *o == dotted).map(|(_, t)| *t);
            let (o, t) = match standard {
                Some(t) => (0, t.to_string()),
                None => (1, dotted),
            };
            let directory = matches!(av.tag, 0x14 | 0x13 | 0x1C | 0x0C | 0x1E | 0x16);
            if o == 0 && t != "dc" && !directory || t == "dc" && av.tag != 0x16 {
                return fatal("unexpected attribute value type");
            }
            let nv = if o == 1 || t == "dc" || !matches!(av.tag, 0x0C | 0x13) {
                hex(av.raw)
            } else {
                let native = if av.tag == 0x0C {
                    String::from_utf8(av.content.to_vec()).map_err(|_| Fatal("utf-8".into()))?
                } else {
                    av.content.iter().map(|&b| char::from(b)).collect()
                };
                let mut ev = String::new();
                for c in native.chars() {
                    if ",+<>;\"\\".contains(c) {
                        ev.push('\\');
                    }
                    ev.push(c);
                }
                if ev.starts_with('#') {
                    ev.insert(0, '\\');
                }
                let mut collapsed = String::new();
                for c in ev.chars() {
                    if !(c == ' ' && collapsed.ends_with(' ')) {
                        collapsed.push(c);
                    }
                }
                collapsed
                    .trim_matches(|c: char| c <= ' ')
                    .to_uppercase()
                    .to_lowercase()
            };
            avas.push((o, t, nv));
        }
        avas.sort();
        rdns.push(
            avas.iter()
                .map(|(_, t, nv)| format!("{t}={nv}"))
                .collect::<Vec<_>>()
                .join("+"),
        );
    }
    Ok(rdns.join(","))
}

/// `verify_signer_info_against_sig_file`: `Ok(None)` skips this signer.
fn verify_signer(
    encap: &Tlv,
    certs: &[Tlv],
    si: &Tlv,
    sf: &[u8],
) -> Result<Option<Vec<u8>>, Caught> {
    let fields = ber::seq(si, 0x30)?;
    let field = |i: usize| fields.get(i).copied().ok_or(Caught);
    // find_certificate
    let sid = ber::seq(&field(1)?, 0x30)?;
    let (Some(issuer), Some(serial)) = (sid.first(), sid.get(1)) else {
        return Err(Caught);
    };
    let issuer = canonical_name(issuer)?;
    let serial = ber::int_canonical(serial.content);
    let mut matching = None;
    for cert in certs.iter().filter(|c| c.tag == 0x30) {
        let c = cert_fields(cert)?;
        if canonical_name(&c.issuer)? == issuer && c.serial == serial {
            matching = Some(c);
            break;
        }
    }
    let alg = ber::seq(&field(2)?, 0x30)?;
    let hash = Hash::from_oid(&ber::oid(alg.first().ok_or(Caught)?)?).ok_or(Caught)?;
    let cert = matching.ok_or(Caught)?;
    let attrs = fields.iter().skip(3).find(|t| t.tag == 0xA0);
    let signature = fields
        .iter()
        .skip(3)
        .find(|t| t.tag == 0x04)
        .ok_or(Caught)?
        .content;
    let attr_list = match attrs {
        Some(a) => ber::children(a.content)?,
        None => Vec::new(),
    };
    if attr_list.is_empty() {
        return verify_signature(&cert, signature, sf, hash);
    }
    let mut dict: Vec<(String, Vec<Tlv>)> = Vec::new();
    for attr in &attr_list {
        let parts = ber::seq(attr, 0x30)?;
        let oid = ber::oid(parts.first().ok_or(Caught)?)?;
        if dict.iter().any(|(k, _)| *k == oid) {
            return Err(Caught);
        }
        dict.push((oid, ber::seq(parts.get(1).ok_or(Caught)?, 0x31)?));
    }
    let value = |oid: &str| {
        dict.iter()
            .find(|(k, _)| k == oid)
            .and_then(|(_, v)| v.first().copied())
    };
    let content_type = value("1.2.840.113549.1.9.3").ok_or(Caught)?;
    let encap_type = ber::seq(encap, 0x30)?;
    if ber::oid(&content_type)? != ber::oid(encap_type.first().ok_or(Caught)?)? {
        return Ok(None);
    }
    let expected = value("1.2.840.113549.1.9.4").ok_or(Caught)?;
    if expected.tag != 0x04 {
        return Err(Caught);
    }
    if hash.digest(sf) != expected.content {
        return Ok(None);
    }
    let Some(raw) = attrs.map(|a| a.raw) else {
        return Err(Caught);
    };
    let mut signed = raw.to_vec();
    signed[0] = 0x31;
    verify_signature(&cert, signature, &signed, hash)
}

/// `verify_signature`: the certificate when the signature checks out.
fn verify_signature(
    cert: &CertRef,
    signature: &[u8],
    data: &[u8],
    hash: Hash,
) -> Result<Option<Vec<u8>>, Caught> {
    use p256::ecdsa::signature::hazmat::PrehashVerifier;
    use rsa::pkcs8::DecodePublicKey;
    let spki = ber::seq(&cert.spki, 0x30)?;
    let alg = ber::seq(spki.first().ok_or(Caught)?, 0x30)?;
    let kind = ber::oid(alg.first().ok_or(Caught)?)?;
    let digest = hash.digest(data);
    let der = cert.spki.raw;
    let ok = match kind.as_str() {
        "1.2.840.113549.1.1.1" => {
            let key = rsa::PublicKey::from_public_key_der(der).map_err(|_| Caught)?;
            key.verify(hash.pkcs1(), &digest, signature).is_ok()
        }
        "1.2.840.10040.4.1" => {
            let key = dsa::VerifyingKey::from_public_key_der(der).map_err(|_| Caught)?;
            dsa::Signature::try_from(signature)
                .is_ok_and(|s| key.verify_prehash(&digest, &s).is_ok())
        }
        "1.2.840.10045.2.1" => {
            let curve = alg.get(1).map(ber::oid).transpose()?.ok_or(Caught)?;
            match curve.as_str() {
                "1.2.840.10045.3.1.7" => {
                    let key =
                        p256::ecdsa::VerifyingKey::from_public_key_der(der).map_err(|_| Caught)?;
                    p256::ecdsa::Signature::from_der(signature)
                        .is_ok_and(|s| key.verify_prehash(&digest, &s).is_ok())
                }
                "1.3.132.0.34" => {
                    let key =
                        p384::ecdsa::VerifyingKey::from_public_key_der(der).map_err(|_| Caught)?;
                    p384::ecdsa::Signature::from_der(signature)
                        .is_ok_and(|s| key.verify_prehash(&digest, &s).is_ok())
                }
                "1.3.132.0.35" => {
                    let key =
                        p521::ecdsa::VerifyingKey::from_public_key_der(der).map_err(|_| Caught)?;
                    p521::ecdsa::Signature::from_der(signature)
                        .is_ok_and(|s| key.verify_prehash(&digest, &s).is_ok())
                }
                // shortcut: other named curves are rare in APKs; treated as unsupported keys.
                _ => return Err(Caught),
            }
        }
        _ => return Err(Caught),
    };
    Ok(ok.then(|| cert.raw.to_vec()))
}
