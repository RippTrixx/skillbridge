//! Minimal ustar reader/writer for `.cartridge` files (no extra crate).
//! Regular files and directories only; paths up to 255 bytes.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path};

use crate::{Error, Result};

const BLOCK: usize = 512;

fn header(path: &str, size: u64, is_dir: bool) -> Result<[u8; BLOCK]> {
    let mut h = [0u8; BLOCK];
    let bytes = path.as_bytes();
    let (prefix, name) = if bytes.len() <= 100 {
        ("", path)
    } else {
        // Split at a '/' so that name <= 100 and prefix <= 155.
        let cut = path[..path.len().min(156)]
            .rfind('/')
            .filter(|&i| path.len() - i - 1 <= 100)
            .ok_or_else(|| Error::Other(format!("path too long for .cartridge: {path}")))?;
        (&path[..cut], &path[cut + 1..])
    };
    h[..name.len()].copy_from_slice(name.as_bytes());
    let mode = if is_dir { "0000755\0" } else { "0000644\0" };
    h[100..108].copy_from_slice(mode.as_bytes());
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    h[136..148].copy_from_slice(format!("{:011o}\0", super::now_ms() / 1000).as_bytes());
    h[156] = if is_dir { b'5' } else { b'0' };
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    Ok(h)
}

fn walk(base: &Path, dir: &Path, skip: &[&str], out: &mut File) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        if skip.iter().any(|s| name == *s) {
            continue;
        }
        let p = e.path();
        let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
        let ft = e.file_type()?;
        if ft.is_dir() {
            out.write_all(&header(&format!("{rel}/"), 0, true)?)?;
            walk(base, &p, skip, out)?;
        } else if ft.is_file() {
            let data = fs::read(&p)?;
            out.write_all(&header(&rel, data.len() as u64, false)?)?;
            out.write_all(&data)?;
            let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
            out.write_all(&vec![0u8; pad])?;
        }
    }
    Ok(())
}

/// Archive `src` into `out`, skipping any entry whose name is in `skip`
/// (at any depth for `.git`, `state` only at the top is enough in practice).
pub fn write_dir(src: &Path, out: &Path, skip: &[&str]) -> Result<()> {
    let tmp = out.with_extension("cartridge.tmp");
    let mut f = File::create(&tmp)?;
    walk(src, src, skip, &mut f)?;
    f.write_all(&[0u8; BLOCK * 2])?;
    drop(f);
    fs::rename(tmp, out)?;
    Ok(())
}

fn field(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Extract an archive into `dst`, refusing absolute paths and `..`.
pub fn extract(archive: &Path, dst: &Path) -> Result<()> {
    let mut data = Vec::new();
    File::open(archive)?.read_to_end(&mut data)?;
    fs::create_dir_all(dst)?;
    let mut i = 0;
    while i + BLOCK <= data.len() {
        let h = &data[i..i + BLOCK];
        if h.iter().all(|&b| b == 0) {
            break;
        }
        let name = field(&h[0..100]);
        let prefix = field(&h[345..500]);
        let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let size = u64::from_str_radix(field(&h[124..136]).trim(), 8)
            .map_err(|_| Error::Other("corrupt .cartridge header".into()))? as usize;
        let kind = h[156];
        i += BLOCK;
        let rel = Path::new(path.trim_end_matches('/'));
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(Error::Other(format!("unsafe path in .cartridge: {path}")));
        }
        let target = dst.join(rel);
        if kind == b'5' {
            fs::create_dir_all(&target)?;
        } else if kind == b'0' || kind == 0 {
            if i + size > data.len() {
                return Err(Error::Other("truncated .cartridge".into()));
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, &data[i..i + size])?;
        }
        i += size.div_ceil(BLOCK) * BLOCK;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_skips_private_dirs() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        fs::create_dir_all(src.join("playbooks")).unwrap();
        fs::create_dir_all(src.join("state")).unwrap();
        fs::write(src.join("workspace.toml"), "x = 1").unwrap();
        let deep = src.join("a".repeat(60)).join("b".repeat(60));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("f.md"), "long path").unwrap();
        fs::write(src.join("state/secret.json"), "{}").unwrap();
        let out = t.path().join("x.cartridge");
        write_dir(&src, &out, &["state"]).unwrap();
        let dst = t.path().join("dst");
        extract(&out, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("workspace.toml")).unwrap(), "x = 1");
        assert!(dst.join("a".repeat(60)).join("b".repeat(60)).join("f.md").is_file());
        assert!(!dst.join("state").exists());
    }
}
