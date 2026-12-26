//! Per-instance OpenCore image: the shipped template (one per host CPU vendor) with this instance's
//! SMBIOS identity and the AMD_Vanilla `cpuid_cores_per_package` patch set to its vCPU count
//! (a mismatch hangs XNU while starting the application processors).
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// A window onto one partition of the image file, so fatfs sees a bare filesystem.
struct Part {
    f: File,
    start: u64,
    len: u64,
    pos: u64,
}

impl Read for Part {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.len.saturating_sub(self.pos) as usize);
        self.f.seek(SeekFrom::Start(self.start + self.pos))?;
        let k = self.f.read(&mut buf[..n])?;
        self.pos += k as u64;
        Ok(k)
    }
}

impl Write for Part {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.len.saturating_sub(self.pos) as usize);
        self.f.seek(SeekFrom::Start(self.start + self.pos))?;
        let k = self.f.write(&buf[..n])?;
        self.pos += k as u64;
        Ok(k)
    }
    fn flush(&mut self) -> std::io::Result<()> { self.f.flush() }
}

impl Seek for Part {
    fn seek(&mut self, p: SeekFrom) -> std::io::Result<u64> {
        let np = match p {
            SeekFrom::Start(x) => x as i64,
            SeekFrom::End(x) => self.len as i64 + x,
            SeekFrom::Current(x) => self.pos as i64 + x,
        };
        if np < 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = np as u64;
        Ok(self.pos)
    }
}

/// First FAT partition from the MBR, or the whole image if it is a bare FAT volume.
fn fat_partition(f: &mut File) -> Result<(u64, u64)> {
    let mut mbr = [0u8; 512];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut mbr)?;
    let total = f.metadata()?.len();
    if &mbr[54..59] == b"FAT16" || &mbr[54..59] == b"FAT12" || &mbr[82..87] == b"FAT32" {
        return Ok((0, total));
    }
    anyhow::ensure!(mbr[510] == 0x55 && mbr[511] == 0xAA, "no MBR signature");
    for i in 0..4 {
        let e = &mbr[446 + 16 * i..462 + 16 * i];
        if matches!(e[4], 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E | 0xEF) {
            let lba = u32::from_le_bytes(e[8..12].try_into()?) as u64;
            let n = u32::from_le_bytes(e[12..16].try_into()?) as u64;
            return Ok((lba * 512, n * 512));
        }
    }
    bail!("no FAT partition in the OpenCore image")
}

pub struct Identity<'a> {
    pub serial: &'a str,
    pub mlb: &'a str,
    pub uuid: &'a str,
    pub rom: [u8; 6],
}

/// Apply this instance's settings to a parsed config.plist.
pub fn patch_config(cfg: &mut plist::Value, vcpus: u32, id: &Identity) -> Result<()> {
    let root = cfg.as_dictionary_mut().context("config.plist root")?;
    let mut cores_patched = false;
    if let Some(patches) = root
        .get_mut("Kernel")
        .and_then(|k| k.as_dictionary_mut())
        .and_then(|k| k.get_mut("Patch"))
        .and_then(|p| p.as_array_mut())
    {
        for p in patches {
            let Some(d) = p.as_dictionary_mut() else { continue };
            let is_cores = d.get("Comment").and_then(|c| c.as_string()).is_some_and(|c| c.contains("cores_per_package"));
            if is_cores {
                // mov edx, imm32
                d.insert("Replace".into(), plist::Value::Data(vec![0xBA, vcpus as u8, 0, 0, 0]));
                cores_patched = true;
            }
        }
    }
    let g = root
        .get_mut("PlatformInfo")
        .and_then(|p| p.as_dictionary_mut())
        .and_then(|p| p.get_mut("Generic"))
        .and_then(|g| g.as_dictionary_mut())
        .context("PlatformInfo/Generic missing")?;
    g.insert("SystemSerialNumber".into(), id.serial.into());
    g.insert("MLB".into(), id.mlb.into());
    g.insert("SystemUUID".into(), id.uuid.to_uppercase().into());
    g.insert("ROM".into(), plist::Value::Data(id.rom.to_vec()));
    let _ = cores_patched; // Intel templates carry no topology patch
    Ok(())
}

/// The Apple boot-args NVRAM variable OpenCore writes at every boot.
const APPLE_BOOT_VAR_GUID: &str = "7C436110-AB2A-4BBB-A880-FE41995C9F82";

/// Boot the default entry without showing the picker (unattended builds).
pub fn no_picker(cfg: &mut plist::Value) -> Result<()> {
    let b = cfg
        .as_dictionary_mut()
        .and_then(|r| r.get_mut("Misc"))
        .and_then(|m| m.as_dictionary_mut())
        .and_then(|m| m.get_mut("Boot"))
        .and_then(|b| b.as_dictionary_mut())
        .context("Misc/Boot missing in config.plist")?;
    b.insert("ShowPicker".into(), false.into());
    b.insert("Timeout".into(), plist::Value::Integer(0.into()));
    Ok(())
}

/// SIP setting OpenCore writes when NVRAM has none (fresh OVMF vars). Lite instances boot BaseSystem,
/// whose opendirectoryd only serves user lookups (libinfo) with SIP relaxed (0x67, round 1 X3).
pub fn set_csr(cfg: &mut plist::Value, v: u32) -> Result<()> {
    let g = cfg
        .as_dictionary_mut()
        .and_then(|r| r.get_mut("NVRAM"))
        .and_then(|n| n.as_dictionary_mut())
        .and_then(|n| n.get_mut("Add"))
        .and_then(|a| a.as_dictionary_mut())
        .and_then(|a| a.get_mut(APPLE_BOOT_VAR_GUID))
        .and_then(|g| g.as_dictionary_mut())
        .context("NVRAM/Add/<apple boot GUID> missing in config.plist")?;
    g.insert("csr-active-config".into(), plist::Value::Data(v.to_le_bytes().to_vec()));
    Ok(())
}

/// Append `extra` to the template's boot-args (e.g. `-s` for the builder's single-user stage).
pub fn add_boot_args(cfg: &mut plist::Value, extra: &str) -> Result<()> {
    let v = cfg
        .as_dictionary_mut()
        .and_then(|r| r.get_mut("NVRAM"))
        .and_then(|n| n.as_dictionary_mut())
        .and_then(|n| n.get_mut("Add"))
        .and_then(|a| a.as_dictionary_mut())
        .and_then(|a| a.get_mut(APPLE_BOOT_VAR_GUID))
        .and_then(|g| g.as_dictionary_mut())
        .context("NVRAM/Add/<apple boot GUID> missing in config.plist")?;
    let cur = v.get("boot-args").and_then(|b| b.as_string()).unwrap_or("").to_string();
    v.insert("boot-args".into(), format!("{cur} {extra}").trim().to_string().into());
    Ok(())
}

pub fn make_instance_image(template: &Path, out: &Path, vcpus: u32, id: &Identity) -> Result<()> {
    // This VM belongs to one WSM instance. The template's interactive picker adds a measured
    // 10-second timeout before macOS starts and has no useful choice for an instance overlay.
    // The template logs to screen, serial and a file on the ESP (Target 0x4B); measured: the kernel
    // starts 0.5 s earlier with logging off. Kernel output still reaches the serial log.
    make_image(template, out, vcpus, id, |cfg| {
        no_picker(cfg)?;
        set_log_target(cfg, 0)
    })
}

/// Like `make_instance_image`, then `edit` adjusts the config further (the base builder's
/// single-user boot-args and no picker).
pub fn make_image(
    template: &Path,
    out: &Path,
    vcpus: u32,
    id: &Identity,
    edit: impl FnOnce(&mut plist::Value) -> Result<()>,
) -> Result<()> {
    std::fs::copy(template, out).with_context(|| format!("copying {}", template.display()))?;
    edit_config(out, |cfg| {
        patch_config(cfg, vcpus, id)?;
        edit(cfg)
    })?;
    sanitize_fat_volume(out)?;
    Ok(())
}

/// Rewrite `EFI/OC/config.plist` inside an existing OpenCore image.
pub fn edit_config(image: &Path, edit: impl FnOnce(&mut plist::Value) -> Result<()>) -> Result<()> {
    let mut f = OpenOptions::new().read(true).write(true).open(image)?;
    let (start, len) = fat_partition(&mut f)?;
    let fs = fatfs::FileSystem::new(Part { f, start, len, pos: 0 }, fatfs::FsOptions::new())
        .context("opening the OpenCore FAT volume")?;
    let dir = fs.root_dir();
    let mut raw = Vec::new();
    dir.open_file("EFI/OC/config.plist")?.read_to_end(&mut raw)?;
    let mut cfg = plist::Value::from_reader(std::io::Cursor::new(&raw)).context("parsing config.plist")?;
    edit(&mut cfg)?;
    let mut xml = Vec::new();
    cfg.to_writer_xml(&mut xml)?;
    let mut w = dir.create_file("EFI/OC/config.plist")?;
    w.truncate()?;
    w.write_all(&xml)?;
    w.flush()?;
    drop(w);
    drop(dir);
    fs.unmount()?;
    Ok(())
}

/// Copy an OpenCore image's files into a fresh `mib`-MiB image with the same MBR layout. The
/// round-2 template is a 503 MiB FAT16 partition holding <1 MB of files, copied for every instance
/// and builder run; the files, not the free space, are what OVMF and OpenCore need.
pub fn repack(src: &Path, dst: &Path, mib: u64) -> Result<()> {
    let mut f = File::open(src)?;
    let mut mbr = [0u8; 512];
    f.read_exact(&mut mbr)?;
    let (start, len) = fat_partition(&mut f)?;
    anyhow::ensure!(start == 63 * 512, "unexpected partition start {start}");
    let from = fatfs::FileSystem::new(Part { f, start, len, pos: 0 }, fatfs::FsOptions::new())?;
    let mut label = [b' '; 11];
    for (d, s) in label.iter_mut().zip(from.volume_label_as_bytes()) { *d = *s; }
    let total = mib << 20;
    let plen = total - start;
    for e in 0..4 {
        let o = 446 + 16 * e;
        if matches!(mbr[o + 4], 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E | 0xEF) {
            // Mark the OpenCore boot partition as EFI System (0xEF) so macOS DiskArbitration/FSKit
            // does not auto-mount and fsck_msdos-modify it across reboots.
            mbr[o + 4] = 0xEF;
            mbr[o + 12..o + 16].copy_from_slice(&((plen / 512) as u32).to_le_bytes());
            break;
        }
    }
    let mut out = OpenOptions::new().create(true).read(true).write(true).truncate(true).open(dst)?;
    out.set_len(total)?;
    out.write_all(&mbr)?;
    fatfs::format_volume(Part { f: out.try_clone()?, start, len: plen, pos: 0 },
        fatfs::FormatVolumeOptions::new().volume_label(label))?;
    let to = fatfs::FileSystem::new(Part { f: out, start, len: plen, pos: 0 }, fatfs::FsOptions::new())?;
    fn copy<A: fatfs::ReadWriteSeek, B: fatfs::ReadWriteSeek>(a: &fatfs::Dir<A>, b: &fatfs::Dir<B>) -> Result<()> {
        for e in a.iter() {
            let e = e?;
            let name = e.file_name();
            if name == "." || name == ".." { continue; }
            if e.is_dir() {
                copy(&e.to_dir(), &b.create_dir(&name)?)?;
            } else {
                let mut data = Vec::new();
                e.to_file().read_to_end(&mut data)?;
                let mut w = b.create_file(&name)?;
                w.truncate()?;
                w.write_all(&data)?;
            }
        }
        Ok(())
    }
    copy(&from.root_dir(), &to.root_dir())?;
    to.unmount()?;
    sanitize_fat_volume(dst)?;
    validate_opencore_image(dst)?;
    Ok(())
}

struct FatLayout {
    part_start: u64,
    bps: u64,
    spc: u64,
    nfats: u64,
    root_ents: u64,
    spf: u64,
    is_fat32: bool,
    root_clus: u32,
    total_clusters: u64,
    fat1_off: u64,
    root_off: u64,
    data_off: u64,
}

impl FatLayout {
    fn parse(f: &mut File) -> Result<(Self, Vec<u8>)> {
        let (part_start, _) = fat_partition(f)?;
        let mut vbr = [0u8; 512];
        f.seek(SeekFrom::Start(part_start))?;
        f.read_exact(&mut vbr)?;
        let bps = u16::from_le_bytes([vbr[11], vbr[12]]) as u64;
        let spc = vbr[13] as u64;
        let rsvd = u16::from_le_bytes([vbr[14], vbr[15]]) as u64;
        let nfats = vbr[16] as u64;
        let root_ents = u16::from_le_bytes([vbr[17], vbr[18]]) as u64;
        let tot16 = u16::from_le_bytes([vbr[19], vbr[20]]) as u64;
        let spf16 = u16::from_le_bytes([vbr[22], vbr[23]]) as u64;
        let tot32 = u32::from_le_bytes([vbr[32], vbr[33], vbr[34], vbr[35]]) as u64;
        let spf32 = u32::from_le_bytes([vbr[36], vbr[37], vbr[38], vbr[39]]) as u64;
        let root_clus = u32::from_le_bytes([vbr[44], vbr[45], vbr[46], vbr[47]]);
        anyhow::ensure!(bps == 512 && spc > 0 && nfats > 0, "unsupported FAT BPB geometry");
        let tot_sec = if tot16 != 0 { tot16 } else { tot32 };
        let spf = if spf16 != 0 { spf16 } else { spf32 };
        let root_dir_sec = (root_ents * 32).div_ceil(bps);
        let data_sec = tot_sec.checked_sub(rsvd + nfats * spf + root_dir_sec).context("invalid FAT sector count")?;
        let total_clusters = data_sec / spc;
        anyhow::ensure!(total_clusters >= 4085, "FAT12 is unsupported");
        let is_fat32 = total_clusters >= 65525;
        let fat1_off = part_start + rsvd * bps;
        let root_off = part_start + (rsvd + nfats * spf) * bps;
        let data_off = root_off + root_dir_sec * bps;
        let fat_bytes = (spf * bps) as usize;
        let mut fat1 = vec![0u8; fat_bytes];
        f.seek(SeekFrom::Start(fat1_off))?;
        f.read_exact(&mut fat1)?;
        Ok((Self { part_start, bps, spc, nfats, root_ents, spf, is_fat32, root_clus, total_clusters, fat1_off, root_off, data_off }, fat1))
    }

    fn cluster_bytes(&self) -> usize { (self.spc * self.bps) as usize }

    fn cluster_offset(&self, clus: u32) -> u64 {
        self.data_off + (clus as u64 - 2) * self.spc * self.bps
    }

    fn next_cluster(&self, fat1: &[u8], clus: u32) -> Option<u32> {
        if self.is_fat32 {
            let o = (clus as usize) * 4;
            let v = u32::from_le_bytes(fat1.get(o..o + 4)?.try_into().ok()?) & 0x0FFF_FFFF;
            Some(v)
        } else {
            let o = (clus as usize) * 2;
            let v = u16::from_le_bytes(fat1.get(o..o + 2)?.try_into().ok()?) as u32;
            Some(v)
        }
    }

    fn chain(&self, fat1: &[u8], start: u32) -> Result<Vec<u32>> {
        let eoc = if self.is_fat32 { 0x0FFF_FFF8 } else { 0xFFF8 };
        let mut out = Vec::new();
        let mut c = start;
        while c >= 2 && c < eoc {
            anyhow::ensure!((c as u64) < self.total_clusters + 2, "out-of-range cluster {c}");
            anyhow::ensure!(!out.contains(&c), "cluster cycle at {c}");
            out.push(c);
            c = self.next_cluster(fat1, c).context("truncated FAT")?;
        }
        Ok(out)
    }

    fn read_chain(&self, f: &mut File, fat1: &[u8], start: u32) -> Result<(Vec<u32>, Vec<u8>)> {
        let ch = self.chain(fat1, start)?;
        let cbytes = self.cluster_bytes();
        let mut buf = vec![0u8; ch.len() * cbytes];
        for (i, &c) in ch.iter().enumerate() {
            f.seek(SeekFrom::Start(self.cluster_offset(c)))?;
            f.read_exact(&mut buf[i * cbytes..(i + 1) * cbytes])?;
        }
        Ok((ch, buf))
    }
}

/// Strip illegal LFN (`0x0F`) entries before `.` and `..` in every FAT subdirectory (emitted by
/// `fatfs 0.3.6::create_dir`), compacting directory entries so `.` is at byte 0 and `..` at byte 32.
pub fn sanitize_fat_volume(image: &Path) -> Result<()> {
    let mut f = OpenOptions::new().read(true).write(true).open(image)?;
    let (lay, fat1) = FatLayout::parse(&mut f)?;
    fn walk_dir(f: &mut File, lay: &FatLayout, fat1: &[u8], clus: Option<u32>) -> Result<()> {
        let (chain, raw) = match clus {
            Some(c) => lay.read_chain(f, fat1, c)?,
            None if lay.is_fat32 => lay.read_chain(f, fat1, lay.root_clus)?,
            None => {
                let mut buf = vec![0u8; (lay.root_ents * 32) as usize];
                f.seek(SeekFrom::Start(lay.root_off))?;
                f.read_exact(&mut buf)?;
                (Vec::new(), buf)
            }
        };
        let mut kept: Vec<[u8; 32]> = Vec::new();
        let mut pending_lfn: Vec<[u8; 32]> = Vec::new();
        let mut subdirs: Vec<u32> = Vec::new();
        for &ent in raw.as_chunks::<32>().0 {
            if ent[0] == 0x00 { break; }
            if ent[0] == 0xE5 { pending_lfn.clear(); continue; }
            if ent[11] == 0x0F { pending_lfn.push(ent); continue; }
            let is_dot = &ent[0..11] == b".          " || &ent[0..11] == b"..         ";
            if clus.is_some() && is_dot {
                pending_lfn.clear();
                kept.push(ent);
            } else {
                kept.append(&mut pending_lfn);
                kept.push(ent);
                if (ent[11] & 0x10) != 0 && (ent[11] & 0x08) == 0 && !is_dot {
                    let hi = u16::from_le_bytes([ent[20], ent[21]]) as u32;
                    let lo = u16::from_le_bytes([ent[26], ent[27]]) as u32;
                    let sub = (hi << 16) | lo;
                    if sub >= 2 { subdirs.push(sub); }
                }
            }
        }
        if clus.is_some() {
            let mut out = vec![0u8; raw.len()];
            for (i, ent) in kept.iter().enumerate() {
                out[i * 32..(i + 1) * 32].copy_from_slice(ent);
            }
            if out != raw {
                let cbytes = lay.cluster_bytes();
                for (i, &c) in chain.iter().enumerate() {
                    f.seek(SeekFrom::Start(lay.cluster_offset(c)))?;
                    f.write_all(&out[i * cbytes..(i + 1) * cbytes])?;
                }
            }
        }
        for sub in subdirs {
            walk_dir(f, lay, fat1, Some(sub))?;
        }
        Ok(())
    }
    walk_dir(&mut f, &lay, &fat1, None)?;
    f.flush()?;
    Ok(())
}

/// Validate FAT1==FAT2 consistency and strict `.`/`..` directory placement in all subdirectories.
/// Returns all discovered uppercase paths (e.g. `"/EFI/BOOT/BOOTX64.EFI"`) mapped to `(attr, size)`.
pub fn validate_fat_volume(image: &Path) -> Result<std::collections::HashMap<String, (u8, u32)>> {
    let mut f = File::open(image)?;
    let (lay, fat1) = FatLayout::parse(&mut f)?;
    if lay.nfats >= 2 {
        let mut fat2 = vec![0u8; (lay.spf * lay.bps) as usize];
        f.seek(SeekFrom::Start(lay.fat1_off + lay.spf * lay.bps))?;
        f.read_exact(&mut fat2)?;
        anyhow::ensure!(fat1 == fat2, "FAT1 and FAT2 do not match");
    }
    let mut paths = std::collections::HashMap::new();
    fn check_dir(
        f: &mut File,
        lay: &FatLayout,
        fat1: &[u8],
        clus: Option<u32>,
        prefix: &str,
        paths: &mut std::collections::HashMap<String, (u8, u32)>,
    ) -> Result<()> {
        let raw = match clus {
            Some(c) => lay.read_chain(f, fat1, c)?.1,
            None if lay.is_fat32 => lay.read_chain(f, fat1, lay.root_clus)?.1,
            None => {
                let mut buf = vec![0u8; (lay.root_ents * 32) as usize];
                f.seek(SeekFrom::Start(lay.root_off))?;
                f.read_exact(&mut buf)?;
                buf
            }
        };
        let mut lfn: Vec<String> = Vec::new();
        let (mut saw_dot, mut saw_dotdot) = (false, false);
        for (idx, chunk) in raw.as_chunks::<32>().0.iter().enumerate() {
            let off = idx * 32;
            if chunk[0] == 0x00 { break; }
            if chunk[0] == 0xE5 { lfn.clear(); continue; }
            let attr = chunk[11];
            if attr == 0x0F {
                let mut units = [0u16; 13];
                for (k, slot) in [1..11, 14..26, 28..32].into_iter().flat_map(|r| r.step_by(2)).enumerate() {
                    units[k] = u16::from_le_bytes([chunk[slot], chunk[slot + 1]]);
                }
                let end = units.iter().position(|&u| u == 0 || u == 0xFFFF).unwrap_or(13);
                lfn.push(String::from_utf16_lossy(&units[..end]));
                continue;
            }
            let short = &chunk[0..11];
            let name = if lfn.is_empty() {
                let b = String::from_utf8_lossy(&chunk[0..8]).trim_end().to_string();
                let e = String::from_utf8_lossy(&chunk[8..11]).trim_end().to_string();
                if e.is_empty() { b } else { format!("{b}.{e}") }
            } else {
                lfn.iter().rev().cloned().collect::<String>()
            };
            let hi = u16::from_le_bytes([chunk[20], chunk[21]]) as u32;
            let lo = u16::from_le_bytes([chunk[26], chunk[27]]) as u32;
            let entry_clus = (hi << 16) | lo;
            let size = u32::from_le_bytes([chunk[28], chunk[29], chunk[30], chunk[31]]);
            if let Some(dir_clus) = clus {
                if short == b".          " {
                    anyhow::ensure!(off == 0, "{prefix}: '.' at byte {off}, expected 0");
                    anyhow::ensure!(lfn.is_empty(), "{prefix}: illegal LFN before '.'");
                    anyhow::ensure!(attr & 0x10 != 0 && entry_clus == dir_clus, "{prefix}: invalid '.' entry");
                    saw_dot = true;
                } else if short == b"..         " {
                    anyhow::ensure!(off == 32, "{prefix}: '..' at byte {off}, expected 32");
                    anyhow::ensure!(lfn.is_empty(), "{prefix}: illegal LFN before '..'");
                    anyhow::ensure!(attr & 0x10 != 0, "{prefix}: invalid '..' entry");
                    saw_dotdot = true;
                }
            }
            lfn.clear();
            if attr & 0x08 != 0 || short == b".          " || short == b"..         " { continue; }
            let full = format!("{prefix}{name}").to_uppercase();
            paths.insert(full.clone(), (attr, size));
            if attr & 0x10 != 0 {
                anyhow::ensure!(entry_clus >= 2, "{full}: directory cluster {entry_clus} invalid");
                check_dir(f, lay, fat1, Some(entry_clus), &format!("{full}/"), paths)?;
            } else if size > 0 {
                let ch = lay.chain(fat1, entry_clus)?;
                anyhow::ensure!(ch.len() * lay.cluster_bytes() >= size as usize, "{full}: truncated FAT chain");
            }
        }
        if clus.is_some() {
            anyhow::ensure!(saw_dot && saw_dotdot, "{prefix}: missing '.' or '..'");
        }
        let _ = lay.part_start;
        Ok(())
    }
    check_dir(&mut f, &lay, &fat1, None, "/", &mut paths)?;
    Ok(paths)
}

/// Validate that `image` is a structurally valid FAT ESP containing required OpenCore boot files.
pub fn validate_opencore_image(image: &Path) -> Result<()> {
    let paths = validate_fat_volume(image)?;
    for dir in ["/EFI", "/EFI/BOOT", "/EFI/OC"] {
        let (attr, _) = paths.get(dir).with_context(|| format!("missing directory {dir}"))?;
        anyhow::ensure!(attr & 0x10 != 0, "{dir} is not a directory");
    }
    for file in ["/EFI/BOOT/BOOTX64.EFI", "/EFI/OC/OPENCORE.EFI", "/EFI/OC/CONFIG.PLIST"] {
        let (attr, size) = paths.get(file).with_context(|| format!("missing file {file}"))?;
        anyhow::ensure!(attr & 0x10 == 0 && *size > 0, "{file} is empty or a directory");
    }
    Ok(())
}

/// `Misc/Debug/Target`: where OpenCore writes its log (0 = nowhere).
pub fn set_log_target(cfg: &mut plist::Value, target: i64) -> Result<()> {
    let d = cfg
        .as_dictionary_mut()
        .and_then(|r| r.get_mut("Misc"))
        .and_then(|m| m.as_dictionary_mut())
        .and_then(|m| m.get_mut("Debug"))
        .and_then(|b| b.as_dictionary_mut())
        .context("Misc/Debug missing in config.plist")?;
    d.insert("Target".into(), plist::Value::Integer(target.into()));
    Ok(())
}

/// Remove one word from the boot-args (e.g. `-v`).
pub fn remove_boot_arg(cfg: &mut plist::Value, word: &str) -> Result<()> {
    let v = cfg
        .as_dictionary_mut()
        .and_then(|r| r.get_mut("NVRAM"))
        .and_then(|n| n.as_dictionary_mut())
        .and_then(|n| n.get_mut("Add"))
        .and_then(|a| a.as_dictionary_mut())
        .and_then(|a| a.get_mut(APPLE_BOOT_VAR_GUID))
        .and_then(|g| g.as_dictionary_mut())
        .context("NVRAM/Add/<apple boot GUID> missing in config.plist")?;
    let cur = v.get("boot-args").and_then(|b| b.as_string()).unwrap_or("").to_string();
    let kept: Vec<&str> = cur.split_whitespace().filter(|w| *w != word).collect();
    v.insert("boot-args".into(), kept.join(" ").into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_cores_and_identity() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Kernel</key><dict><key>Patch</key><array>
<dict><key>Comment</key><string>algrey | Force cpuid_cores_per_package to constant (user-specified) | 13.3+</string>
<key>Replace</key><data>uggAAAA=</data></dict></array></dict>
<key>PlatformInfo</key><dict><key>Generic</key><dict><key>MLB</key><string>x</string></dict></dict>
</dict></plist>"#;
        let mut v = plist::Value::from_reader(std::io::Cursor::new(&xml[..])).unwrap();
        let id = Identity { serial: "C02ABCDEFGHJ", mlb: "C02123456789ABCDE", uuid: "aa-bb", rom: [1, 2, 3, 4, 5, 6] };
        patch_config(&mut v, 4, &id).unwrap();
        let d = v.as_dictionary().unwrap();
        let p = &d["Kernel"].as_dictionary().unwrap()["Patch"].as_array().unwrap()[0];
        assert_eq!(p.as_dictionary().unwrap()["Replace"].as_data().unwrap(), &[0xBA, 4, 0, 0, 0]);
        let g = d["PlatformInfo"].as_dictionary().unwrap()["Generic"].as_dictionary().unwrap();
        assert_eq!(g["MLB"].as_string().unwrap(), "C02123456789ABCDE");
        assert_eq!(g["SystemUUID"].as_string().unwrap(), "AA-BB");
    }

    #[test]
    fn appends_boot_args() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>NVRAM</key><dict><key>Add</key><dict>
<key>7C436110-AB2A-4BBB-A880-FE41995C9F82</key><dict><key>boot-args</key><string>-v keepsyms=1</string></dict>
</dict></dict></dict></plist>"#;
        let mut v = plist::Value::from_reader(std::io::Cursor::new(&xml[..])).unwrap();
        add_boot_args(&mut v, "-s").unwrap();
        let ba = v.as_dictionary().unwrap()["NVRAM"].as_dictionary().unwrap()["Add"].as_dictionary().unwrap()
            [APPLE_BOOT_VAR_GUID].as_dictionary().unwrap()["boot-args"].as_string().unwrap().to_string();
        assert_eq!(ba, "-v keepsyms=1 -s");
    }

    #[test]
    fn repack_sanitizes_fat_and_sets_esp_type() {
        let tmp = std::env::temp_dir().join(format!("wsm-oc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("src.img");
        let dst = tmp.join("dst.img");
        let total = 32u64 << 20;
        let start = 63 * 512u64;
        let plen = total - start;
        let mut mbr = [0u8; 512];
        mbr[446] = 0x80;
        mbr[446 + 4] = 0x06;
        mbr[446 + 8..446 + 12].copy_from_slice(&63u32.to_le_bytes());
        mbr[446 + 12..446 + 16].copy_from_slice(&((plen / 512) as u32).to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        {
            let mut f = OpenOptions::new().create(true).read(true).write(true).truncate(true).open(&src).unwrap();
            f.set_len(total).unwrap();
            f.write_all(&mbr).unwrap();
            fatfs::format_volume(Part { f: f.try_clone().unwrap(), start, len: plen, pos: 0 },
                fatfs::FormatVolumeOptions::new().volume_label(*b"EFI        ")).unwrap();
            let fs = fatfs::FileSystem::new(Part { f, start, len: plen, pos: 0 }, fatfs::FsOptions::new()).unwrap();
            {
                let root = fs.root_dir();
                let efi = root.create_dir("EFI").unwrap();
                let boot = efi.create_dir("BOOT").unwrap();
                let oc = efi.create_dir("OC").unwrap();
                for (d, n, data) in [(&boot, "BOOTx64.efi", b"boot" as &[u8]), (&oc, "OpenCore.efi", b"oc"), (&oc, "config.plist", b"<plist/>")] {
                    let mut w = d.create_file(n).unwrap();
                    w.write_all(data).unwrap();
                }
            }
            fs.unmount().unwrap();
        }
        // Source created directly by fatfs 0.3.6 must fail strict validation due to LFNs before '.'/'..'.
        assert!(validate_opencore_image(&src).is_err());

        repack(&src, &dst, 16).unwrap();
        validate_opencore_image(&dst).unwrap();
        let out_bytes = std::fs::read(&dst).unwrap();
        assert_eq!(out_bytes[446 + 4], 0xEF);

        let mut cfg = plist::Value::from_reader(std::io::Cursor::new(
            br#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Misc</key><dict><key>Debug</key><dict><key>Target</key><integer>75</integer></dict></dict></dict></plist>"#.as_slice(),
        )).unwrap();
        set_log_target(&mut cfg, 0).unwrap();
        assert_eq!(cfg.as_dictionary().unwrap()["Misc"].as_dictionary().unwrap()["Debug"].as_dictionary().unwrap()["Target"].as_signed_integer(), Some(0));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
