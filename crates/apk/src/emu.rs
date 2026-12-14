//! Port of `decode_tuya_key.py`: load the unmodified ARM64 decoder library,
//! stub its libc imports and run `read_keys_from_content` in Unicorn.
//! Decoded keys are returned to the caller and never printed or logged.
use crate::pyfmt::{self, Val};
use goblin::container::{Container, Ctx, Endian};
use goblin::elf::{Elf, Symtab, program_header::PT_LOAD, section_header::SHT_RELA};
use std::collections::BTreeMap;
use unicorn_engine::{Arch, Mode, Prot, RegisterARM64, Unicorn};

const BASE: u64 = 0x10_0000;
const STACK: u64 = 0x80_0000;
const HEAP: u64 = 0x100_0000;
const HEAP_SIZE: u64 = 0x100_0000;
const STUB: u64 = 0x400_0000;
const STOP: u64 = STUB + 0xff00;
const STEPS: usize = 5_000_000;
const RET: [u8; 4] = [0xc0, 0x03, 0x5f, 0xd6];
/// Longest region Unicorn could read in one call here (the heap).
const MAX_SPAN: u64 = HEAP_SIZE;

type E<T> = Result<T, String>;

fn uc<T>(r: Result<T, unicorn_engine::uc_error>) -> E<T> {
    r.map_err(|e| format!("unicorn: {e:?}"))
}

#[derive(Default)]
struct State {
    cursor: u64,
    sizes: BTreeMap<u64, u64>,
    hooks: BTreeMap<u64, String>,
    error: Option<String>,
}

type Emu<'a> = Unicorn<'a, State>;

fn alloc(u: &mut Emu, n: u64) -> E<u64> {
    let s = u.get_data_mut();
    let p = s.cursor;
    let step = (u128::from(n.max(1)) + 15) & !15;
    let next = u128::from(p) + step;
    if next >= u128::from(HEAP + HEAP_SIZE) {
        return Err("heap limit".into());
    }
    s.cursor = next as u64;
    s.sizes.insert(p, n);
    Ok(p)
}

fn read(u: &Emu, addr: u64, len: u64) -> E<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > MAX_SPAN {
        return Err("unicorn: READ_UNMAPPED".into());
    }
    uc(u.mem_read_as_vec(addr, len as usize))
}

fn write(u: &mut Emu, addr: u64, bytes: &[u8]) -> E<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    uc(u.mem_write(addr, bytes))
}

fn read64(u: &Emu, addr: u64) -> E<u64> {
    let b = read(u, addr, 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(&b);
    Ok(u64::from_le_bytes(a))
}

fn cstr(u: &Emu, mut p: u64) -> E<Vec<u8>> {
    let mut out = Vec::new();
    while p != 0 && out.len() < 100_000 {
        let b = read(u, p, 1)?[0];
        if b == 0 {
            break;
        }
        out.push(b);
        p = p.wrapping_add(1);
    }
    Ok(out)
}

fn data(u: &mut Emu, b: &[u8]) -> E<u64> {
    let p = alloc(u, b.len() as u64 + 1)?;
    let mut z = b.to_vec();
    z.push(0);
    write(u, p, &z)?;
    Ok(p)
}

fn checked(addr: i128) -> E<u64> {
    u64::try_from(addr).map_err(|_| "address out of range".to_string())
}

/// `__vsprintf_chk(dst, flag, slen, fmt, va_list)`.
fn vsprintf(u: &mut Emu, a: &[u64; 8]) -> E<u64> {
    let fmt = cstr(u, a[3])?;
    if !fmt.is_ascii() {
        return Err("'ascii' codec can't decode format".into());
    }
    let va = read(u, a[4], 32)?;
    let word =
        |i: usize| u64::from_le_bytes(<[u8; 8]>::try_from(&va[i..i + 8]).unwrap_or_default());
    let (mut stack, grtop) = (i128::from(word(0)), i128::from(word(8)));
    let mut groff = i128::from(i32::from_le_bytes([va[24], va[25], va[26], va[27]]));
    let mut values = Vec::new();
    for kind in pyfmt::conversions(&fmt) {
        let value = if groff < 0 {
            let v = read64(u, checked(grtop + groff)?)?;
            groff += 8;
            v
        } else {
            let v = read64(u, checked(stack)?)?;
            stack += 8;
            v
        };
        values.push(match kind {
            b's' => Val::Str(cstr(u, value)?.into_iter().map(char::from).collect()),
            b'd' => Val::Int(i128::from(value as u32 as i32)),
            b'x' | b'X' | b'u' | b'o' | b'c' => Val::Int(i128::from(value as u32)),
            _ => Val::Int(i128::from(value)),
        });
    }
    let cooked: String = pyfmt::cook(&fmt).into_iter().map(char::from).collect();
    let rendered = pyfmt::percent(&cooked, &values)?;
    let bytes: Vec<u8> = rendered
        .chars()
        .map(|c| u8::try_from(u32::from(c)).map_err(|_| "'latin-1' codec can't encode".to_string()))
        .collect::<E<_>>()?;
    let mut z = bytes.clone();
    z.push(0);
    write(u, a[0], &z)?;
    Ok(bytes.len() as u64)
}

fn import(u: &mut Emu, name: &str) -> E<u64> {
    let mut a = [0u64; 8];
    for (i, slot) in a.iter_mut().enumerate() {
        *slot = uc(u.reg_read(RegisterARM64::X0 as i32 + i as i32))?;
    }
    Ok(match name {
        "malloc" => alloc(u, a[0])?,
        "calloc" => {
            let n = u128::from(a[0]) * u128::from(a[1]);
            alloc(u, u64::try_from(n).map_err(|_| "heap limit".to_string())?)?
        }
        "free" | "__cxa_atexit" | "__cxa_finalize" | "printf" => 0,
        "realloc" => {
            let p = alloc(u, a[1])?;
            let keep = u
                .get_data()
                .sizes
                .get(&a[0])
                .copied()
                .unwrap_or(0)
                .min(a[1]);
            let old = read(u, a[0], keep)?;
            write(u, p, &old)?;
            p
        }
        "memcpy" | "__memcpy_chk" | "memmove" => {
            let b = read(u, a[1], a[2])?;
            write(u, a[0], &b)?;
            a[0]
        }
        "memset" | "__memset_chk" => {
            if a[2] > MAX_SPAN {
                return Err("unicorn: WRITE_UNMAPPED".into());
            }
            write(u, a[0], &vec![a[1] as u8; a[2] as usize])?;
            a[0]
        }
        "strlen" | "__strlen_chk" => cstr(u, a[0])?.len() as u64,
        "strchr" | "__strchr_chk" => {
            let mut s = cstr(u, a[0])?;
            s.push(0);
            s.iter()
                .position(|&b| b == a[1] as u8)
                .map_or(0, |ix| a[0].wrapping_add(ix as u64))
        }
        "strcat" | "__strcat_chk" => {
            let at = a[0].wrapping_add(cstr(u, a[0])?.len() as u64);
            let mut tail = cstr(u, a[1])?;
            tail.push(0);
            write(u, at, &tail)?;
            a[0]
        }
        "abs" => u64::from((a[0] as u32 as i32).unsigned_abs()),
        "labs" => (a[0] as i64).unsigned_abs(),
        "__vsprintf_chk" => vsprintf(u, &a)?,
        _ => return Err(format!("Unimplemented import: {name}")),
    })
}

/// pyelftools: the `.dynsym` section, named through its `sh_link` string table.
fn dynsym(elf: &Elf, bytes: &[u8]) -> E<Vec<(String, u64, usize)>> {
    let sh = elf
        .section_headers
        .iter()
        .find(|s| elf.shdr_strtab.get_at(s.sh_name) == Some(".dynsym"))
        .ok_or("no .dynsym section")?;
    let strtab = elf
        .section_headers
        .get(sh.sh_link as usize)
        .ok_or("no .dynsym string table")?;
    let ctx = Ctx::new(
        if elf.is_64 {
            Container::Big
        } else {
            Container::Little
        },
        if elf.little_endian {
            Endian::Little
        } else {
            Endian::Big
        },
    );
    let entsize = if elf.is_64 { 24 } else { 16 };
    let count = (sh.sh_size / entsize) as usize;
    let syms =
        Symtab::parse(bytes, sh.sh_offset as usize, count, ctx).map_err(|e| e.to_string())?;
    let start = strtab.sh_offset as usize;
    let end = start
        .saturating_add(strtab.sh_size as usize)
        .min(bytes.len());
    let names = bytes.get(start..end).ok_or("bad string table")?;
    Ok(syms
        .iter()
        .map(|s| {
            let tail = names.get(s.st_name..).unwrap_or_default();
            let name = tail.split(|&b| b == 0).next().unwrap_or_default();
            (
                String::from_utf8_lossy(name).into_owned(),
                s.st_value,
                s.st_shndx,
            )
        })
        .collect())
}

fn load(u: &mut Emu, so: &[u8]) -> E<u64> {
    let elf = Elf::parse(so).map_err(|e| e.to_string())?;
    for ph in elf.program_headers.iter().filter(|p| p.p_type == PT_LOAD) {
        let range = ph.file_range();
        let seg = so
            .get(range.start..range.end.min(so.len()))
            .ok_or("segment outside file")?;
        write(u, BASE.wrapping_add(ph.p_vaddr), seg)?;
    }
    let syms = dynsym(&elf, so)?;
    for (idx, relocs) in &elf.shdr_relocs {
        if elf.section_headers.get(*idx).map(|s| s.sh_type) != Some(SHT_RELA) {
            continue;
        }
        for rel in relocs.iter() {
            let (name, value, shndx) = syms.get(rel.r_sym).ok_or("symbol index out of range")?;
            let add = i128::from(rel.r_addend.unwrap_or(0));
            let address = if rel.r_type == 1027 {
                checked(i128::from(BASE) + add)?
            } else if *shndx != 0 {
                checked(i128::from(BASE) + i128::from(*value) + add)?
            } else {
                let stub = STUB + 4 * u.get_data().hooks.len() as u64;
                u.get_data_mut().hooks.insert(stub, name.clone());
                write(u, stub, &RET)?;
                stub
            };
            write(u, BASE.wrapping_add(rel.r_offset), &address.to_le_bytes())?;
        }
    }
    let entry = syms
        .iter()
        .find(|(n, _, _)| n == "read_keys_from_content")
        .ok_or("StopIteration")?;
    Ok(BASE.wrapping_add(entry.1))
}

/// Run the decoder: `so` is the native library, `appkey` the SDK app key and
/// `bmp` the `assets/t_s.bmp` asset. Returns the decoded key strings.
pub fn decode(so: &[u8], appkey: &str, bmp: &[u8]) -> E<Vec<String>> {
    let mut u = uc(Unicorn::new_with_data(
        Arch::ARM64,
        Mode::ARM,
        State {
            cursor: HEAP,
            ..State::default()
        },
    ))?;
    for (addr, size) in [
        (BASE, 0x10_0000),
        (STACK, 0x10_0000),
        (HEAP, HEAP_SIZE),
        (STUB, 0x1_0000),
    ] {
        uc(u.mem_map(addr, size, Prot::ALL))?;
    }
    uc(u.reg_write(RegisterARM64::SP, STACK + 0xf_0000))?;
    uc(u.reg_write(RegisterARM64::TPIDR_EL0, STACK))?;
    let entry = load(&mut u, so)?;
    // The original hooks every instruction but only acts on stubs and STOP.
    uc(
        u.add_code_hook(STUB, STUB + 0xffff, |u: &mut Emu, address, _size| {
            if address == STOP {
                let _ = u.emu_stop();
                return;
            }
            let Some(name) = u.get_data().hooks.get(&address).cloned() else {
                return;
            };
            let result = import(u, &name).and_then(|r| uc(u.reg_write(RegisterARM64::X0, r)));
            if let Err(e) = result {
                u.get_data_mut().error = Some(e);
                let _ = u.emu_stop();
            }
        }),
    )?;
    let out = alloc(&mut u, 16)?;
    let count = alloc(&mut u, 16)?;
    let key = data(&mut u, appkey.as_bytes())?;
    let image = data(&mut u, bmp)?;
    for (reg, value) in [
        (RegisterARM64::X0, key),
        (RegisterARM64::X1, out),
        (RegisterARM64::X2, count),
        (RegisterARM64::X3, image),
        (RegisterARM64::LR, STOP),
    ] {
        uc(u.reg_write(reg, value))?;
    }
    let run = uc(u.emu_start(entry, STOP, 0, STEPS));
    if let Some(e) = u.get_data_mut().error.take() {
        return Err(e);
    }
    run?;
    let status = uc(u.reg_read(RegisterARM64::X0))?;
    let raw = read(&u, count, 4)?;
    let num = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if status != 0 || num == 0 || num >= 20 {
        return Err("Unsupported decoder result; no keys produced.".into());
    }
    let ptr = read64(&u, out)?;
    (0..u64::from(num))
        .map(|i| {
            let p = read64(&u, ptr.wrapping_add(8 * i))?;
            String::from_utf8(cstr(&u, p)?).map_err(|_| "key is not UTF-8".to_string())
        })
        .collect()
}

/// `selfTest`: `mov x0,#42; nop`, stopped through a code hook.
pub fn self_test() -> bool {
    let run = || -> Result<u64, unicorn_engine::uc_error> {
        let mut u = Unicorn::new(Arch::ARM64, Mode::ARM)?;
        u.mem_map(0x10000, 0x1000, Prot::ALL)?;
        u.mem_write(0x10000, &[0x40, 0x05, 0x80, 0xd2, 0x1f, 0x20, 0x03, 0xd5])?;
        u.add_code_hook(1, 0, |u: &mut Unicorn<()>, address, _| {
            if address == 0x10004 {
                let _ = u.emu_stop();
            }
        })?;
        u.emu_start(0x10000, 0x10008, 0, 0)?;
        u.reg_read(RegisterARM64::X0)
    };
    run().is_ok_and(|x0| x0 == 42)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `bmp()` of `tests/fixtures/make_fixtures.py`.
    fn bmp() -> Vec<u8> {
        let mut b = b"BM".to_vec();
        b.extend_from_slice(&70u32.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&[0; 40]);
        b.extend((0..16).map(|i| 7 + 5 * i));
        b
    }

    /// Outcomes recorded by running `decode_tuya_key.py` on the same library.
    #[test]
    fn matches_python_decoder() {
        let so = include_bytes!("../tests/fixtures/decoder.so.bin");
        let ok = decode(so, "ok", &bmp());
        assert_eq!(
            ok,
            Ok(vec![
                "6f70".into(),
                "tag--42-deadbeef-  007|ab  |Z|0000BEEF|+5|10:suffix".into(),
                "abc".into()
            ])
        );
        let unsupported = Err("Unsupported decoder result; no keys produced.".to_string());
        assert_eq!(
            decode(so, "!i", &bmp()),
            Err("Unimplemented import: puts".into())
        );
        assert_eq!(decode(so, "!h", &bmp()), Err("heap limit".into()));
        assert_eq!(decode(so, "!l", &bmp()), unsupported);
        assert_eq!(decode(so, "!c", &bmp()), unsupported);
        assert_eq!(decode(so, "!x", &bmp()), unsupported);
        assert!(decode(b"not an elf", "ok", &bmp()).is_err());
    }
}
